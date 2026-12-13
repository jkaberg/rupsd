//! `reload`: reread `rupsd.yaml` and the
//! profiles through the same `pick` and `load` as startup, then apply what
//! can change while the daemon runs and report what needs a restart.
//!
//! A bad file changes nothing. The policy loop owns the engine and the
//! action mode, so the swap of those happens there (`ReloadMsg`); the
//! supervisor follows the published config for devices.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rupsd_model::settings::{DeviceEntry, UserConfig};
use rupsd_types::{Health, HealthState};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::config::{self, Config, ConfigSource, PowerOffSettings};
use super::devices::ExplainStore;
use super::policy::ReloadMsg;
use super::{Events, Paths};
use crate::control::ErrorCode;
use crate::control::server::ReloadFn;
use crate::hostenv::HostKind;

type Failure = (ErrorCode, String);

/// How long the policy loop gets to answer.
const LOOP_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Reloader {
    pub paths: Paths,
    pub kind: HostKind,
    pub hostname: Option<String>,
    pub events: Events,
    /// The running config. A reload publishes the new one here.
    pub cfg: watch::Sender<Arc<Config>>,
    pub to_loop: mpsc::Sender<ReloadMsg>,
    /// `explain`'s `config` object.
    pub explain_config: Arc<Mutex<Value>>,
    /// Identified devices (their names), for the profile report.
    pub explain: ExplainStore,
    /// Keys whose file value waits for a restart, with that value.
    pub pending: Arc<Mutex<std::collections::BTreeMap<String, String>>>,
    /// The error `config_invalid` was last emitted for, if the daemon is
    /// on the last-good copy for it: the same error is told once.
    pub reported: Mutex<Option<String>>,
    /// One reload at a time.
    pub gate: tokio::sync::Mutex<()>,
}

/// A key in `rupsd.yaml` a running daemon can follow. Names a thing that is
/// built once (`node`, `runtime`, `outputs`, `drivers`, `diagnostics`, the
/// action's command and timings) are not here.
fn live(key: &str) -> bool {
    key == "actions.poweroff.enabled"
        || (key.starts_with("policy.") && key != "policy.min_supplies")
        || ["poll.", "lifecycle.", "status."]
            .iter()
            .any(|p| key.starts_with(p))
}

fn diff_keys<'a>(
    old: &'a std::collections::BTreeMap<String, Value>,
    new: &'a std::collections::BTreeMap<String, Value>,
) -> BTreeSet<&'a str> {
    old.keys()
        .chain(new.keys())
        .filter(|k| old.get(*k) != new.get(*k))
        .map(String::as_str)
        .collect()
}

/// What changed between two loads, by dotted key.
#[derive(Debug, Default)]
struct Changes {
    applied: Vec<String>,
    restart_needed: Vec<String>,
}

impl Changes {
    fn key(&mut self, key: String, is_live: bool) {
        if is_live {
            self.applied.push(key);
        } else {
            self.restart_needed.push(key);
        }
    }
}

fn changes(old: &UserConfig, new: &UserConfig) -> Changes {
    let mut c = Changes::default();
    for k in diff_keys(&old.host, &new.host) {
        c.key(k.to_owned(), live(k));
    }
    for k in diff_keys(&old.device_defaults, &new.device_defaults) {
        c.key(k.to_owned(), live(k));
    }
    for k in diff_keys(&old.hooks, &new.hooks) {
        c.applied.push(format!("actions.hooks.{k}"));
    }
    let names = |u: &UserConfig| u.devices.keys().cloned().collect::<BTreeSet<_>>();
    if names(old) != names(new) {
        c.restart_needed.push("devices".to_owned());
    }
    for (name, o) in &old.devices {
        let Some(n) = new.devices.get(name) else {
            continue;
        };
        if (
            &o.driver,
            &o.match_block,
            &o.connection,
            &o.profile,
            &o.structured,
        ) != (
            &n.driver,
            &n.match_block,
            &n.connection,
            &n.profile,
            &n.structured,
        ) {
            c.restart_needed.push(format!("devices.{name}"));
        }
        for k in diff_keys(&o.settings, &n.settings) {
            c.key(format!("devices.{name}.{k}"), k != "power_value" && live(k));
        }
    }
    c.applied.sort();
    c.restart_needed.sort();
    c
}

/// The new user layer with what needs a restart kept as it runs: the set of
/// names, each entry's wiring and its `power_value`.
fn user_in_force(old: &UserConfig, new: &UserConfig) -> UserConfig {
    let mut user = new.clone();
    for (o, n) in [
        (&old.host, &mut user.host),
        (&old.device_defaults, &mut user.device_defaults),
    ] {
        let held: Vec<String> = diff_keys(o, &new_of(n))
            .iter()
            .map(|k| (*k).to_owned())
            .collect();
        for k in held.into_iter().filter(|k| !live(k)) {
            match o.get(&k) {
                Some(v) => n.insert(k, v.clone()),
                None => n.remove(&k),
            };
        }
    }
    user.devices = old
        .devices
        .iter()
        .map(|(name, o)| {
            let entry = match new.devices.get(name) {
                Some(n) => {
                    let mut settings = n.settings.clone();
                    match o.settings.get("power_value") {
                        Some(v) => settings.insert("power_value".to_owned(), v.clone()),
                        None => settings.remove("power_value"),
                    };
                    DeviceEntry {
                        settings,
                        ..o.clone()
                    }
                }
                None => o.clone(),
            };
            (name.clone(), entry)
        })
        .collect();
    user
}

/// The config the daemon runs on after a reload: everything built once at
/// startup (`node`, the driver, MQTT, the device names, the action's command
/// and timings) stays, the rest is the new load.
fn in_force(old: &Config, mut new: Config) -> (Config, std::collections::BTreeMap<String, String>) {
    // What needs a restart keeps its running value; the file's value is
    // reported by `explain` as `pending_restart`.
    let mut pending = std::collections::BTreeMap::new();
    for (o, n) in [
        (&old.user.host, &new.user.host),
        (&old.user.device_defaults, &new.user.device_defaults),
    ] {
        for k in diff_keys(o, n).into_iter().filter(|k| !live(k)) {
            let file = new
                .host
                .values
                .get(k)
                .map(|r| r.value.to_string())
                .or_else(|| n.get(k).map(Value::to_string))
                .unwrap_or_else(|| "unset".to_owned());
            pending.insert(k.to_owned(), file);
        }
    }
    for k in pending.keys() {
        match old.host.values.get(k) {
            Some(r) => new.host.values.insert(k.clone(), r.clone()),
            None => new.host.values.remove(k),
        };
    }
    let cfg = Config {
        user: user_in_force(&old.user, &new.user),
        node: old.node.clone(),
        matches: old.matches.clone(),
        hid: old.hid,
        mqtt: old.mqtt.clone(),
        nut: old.nut.clone(),
        poweroff: PowerOffSettings {
            enabled: new.poweroff.enabled,
            ..old.poweroff.clone()
        },
        ..new
    };
    (cfg, pending)
}

/// Give up on a reply atomically: close the receiver, then take what was
/// sent before the close. `Some` means the loop already applied the reload;
/// `None` means it has not and, seeing the closed channel, never will.
pub fn settle<T>(rx: &mut oneshot::Receiver<T>) -> Option<T> {
    rx.close();
    rx.try_recv().ok()
}

fn new_of(
    m: &std::collections::BTreeMap<String, Value>,
) -> std::collections::BTreeMap<String, Value> {
    m.clone()
}

fn set(m: &Mutex<Value>, v: Value) {
    *m.lock().unwrap_or_else(PoisonError::into_inner) = v;
}

impl Reloader {
    /// The `reload` op and SIGHUP. The work runs in a task of its own: a
    /// caller that stops waiting never leaves it half done.
    pub async fn reload(self: &Arc<Self>) -> Result<Value, Failure> {
        let me = self.clone();
        match tokio::spawn(async move { me.run().await }).await {
            Ok(r) => r,
            Err(e) => Err((ErrorCode::Internal, format!("the reload failed: {e}"))),
        }
    }

    /// For `Shared::with_reload`.
    pub fn hook(self: &Arc<Self>) -> ReloadFn {
        let me = self.clone();
        Arc::new(move || {
            let me = me.clone();
            Box::pin(async move { me.reload().await })
        })
    }

    async fn reject(&self, msg: &str, line: Option<u64>, loaded_at: Option<&str>) -> Failure {
        let first = {
            let mut r = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
            let first = r.as_deref() != Some(msg);
            *r = Some(msg.to_owned());
            first
        };
        tracing::error!("reload: {msg}; running on the last-good config");
        if first {
            self.events.emit(crate::events::config_invalid(
                &self.events.at(),
                msg,
                line,
                loaded_at,
            ));
        }
        // The source stays what the daemon runs on; only the error is new.
        let mut c = self.cfg.borrow().source.explain_json();
        c["error"] = json!(msg);
        set(&self.explain_config, c);
        let _ = self
            .to_loop
            .send(ReloadMsg::Health(Some(Health {
                state: HealthState::Degraded,
                detail: format!("{msg}; running on the last-good config"),
            })))
            .await;
        (ErrorCode::ConfigInvalid, msg.to_owned())
    }

    async fn run(&self) -> Result<Value, Failure> {
        let _one = self.gate.lock().await;
        let picked = match config::pick(&self.paths) {
            Ok(p) => p,
            Err(e) => return Err(self.reject(&e.to_string(), None, None).await),
        };
        if let Some(f) = picked.fallback() {
            let (error, line, at) = (f.error.clone(), f.line, f.loaded_at.clone());
            return Err(self.reject(&error, line, at.as_deref()).await);
        }
        let new = match config::load(&self.paths, picked, self.kind, self.hostname.as_deref()) {
            Ok(c) => c,
            Err(e) => return Err(self.reject(&e.to_string(), None, None).await),
        };
        let old = self.cfg.borrow().clone();
        let ch = changes(&old.user, &new.user);
        let profiles_changed = old.profiles_digest != new.profiles_digest;
        let raw = new.raw.clone();
        let source: ConfigSource = new.source.clone();
        let (next, pending) = in_force(&old, new);
        let next = Arc::new(next);

        let (tx, rx) = oneshot::channel();
        let msg = ReloadMsg::Apply {
            policy: Box::new(next.policy.clone()),
            enabled: next.poweroff.enabled,
            reply: tx,
        };
        if self.to_loop.send(msg).await.is_err() {
            return Err((
                ErrorCode::Internal,
                "the daemon is not handling requests".into(),
            ));
        }
        let mut rx = rx;
        let reply = match tokio::time::timeout(LOOP_TIMEOUT, &mut rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                return Err((
                    ErrorCode::Internal,
                    "the daemon is not handling requests".into(),
                ));
            }
            // Busy means not applied: close the reply so the loop never
            // applies it later, unless it already did.
            Err(_) => match settle(&mut rx) {
                Some(r) => r,
                None => {
                    return Err((ErrorCode::Busy, "the daemon did not answer in time".into()));
                }
            },
        };
        if let Err(r) = reply {
            return Err((r.code, r.msg));
        }
        // Applied: the copy follows, then the devices.
        if let Some(text) = &raw
            && let Err(e) = config::write_last_good(&self.paths.state_dir, text)
        {
            tracing::warn!(error = %e, "cannot write the last-good copy of rupsd.yaml");
        }
        *self.reported.lock().unwrap_or_else(PoisonError::into_inner) = None;
        set(&self.explain_config, source.explain_json());
        for w in super::hooks::budget_warnings(&next) {
            tracing::warn!(key = %w.key, "{}", w.message);
        }
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = pending;
        self.cfg.send_replace(next);
        let joined: Vec<String> = self
            .explain
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        tracing::info!(applied = ?ch.applied, restart_needed = ?ch.restart_needed, "config reloaded");
        Ok(json!({
            "applied": ch.applied,
            "restart_needed": ch.restart_needed,
            "profiles": {
                "changed": profiles_changed,
                "joined_keep": if profiles_changed { joined } else { Vec::new() },
            },
        }))
    }
}
