//! Loading `rupsd.yaml` and the profiles, and turning the resolved
//! settings into what each part needs (see docs/settings.md).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rupsd_driver_hid::driver::{HidSettings, key_specs as hid_keys};
use rupsd_driver_hid::profiles::{EMBEDDED, driver_spec};
use rupsd_model::profile_db::{Origin, ProfileDb};
use rupsd_model::settings::{
    DeviceInputs, EffectiveSettings, KeyRegistry, Layer, SettingValue, UserConfig, UserConfigError,
    resolve_device, resolve_host,
};
use rupsd_model::yaml::YamlError;
use rupsd_policy::PolicyConfig;
use rupsd_types::{Health, HealthState, SourceSettings};

use super::{Paths, StartupError};
use crate::hostenv::HostKind;
use crate::manager::flatten_match;
use crate::worker::WorkerSettings;

/// Label of the user file in errors and `explain`.
pub const CONFIG_FILE: &str = "rupsd.yaml";

/// `actions.poweroff.*`, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerOffSettings {
    pub enabled: bool,
    pub command_backend: bool,
    pub command: Option<Vec<String>>,
    pub attempt_timeout: Duration,
    pub host_stop_time: Duration,
    pub wake_after: Option<Duration>,
}

/// `outputs.mqtt.*`, resolved. Present only when `host` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MqttSettings {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub ca_file: Option<String>,
    pub username: Option<String>,
    pub password_file: Option<String>,
    pub client_id: String,
    pub heartbeat: Duration,
    pub entity_prefix: Option<String>,
    /// `outputs.mqtt.commands`: the device commands taken over MQTT.
    pub commands: Vec<String>,
}

/// The profile db of a config, built when asked for and dropped when no
/// one holds it any more. Parsed it is about half a MiB, and only
/// identifying a device, a reload and `explain` read it: a daemon that
/// keeps it for its whole run pays that for nothing.
#[derive(Debug)]
pub struct Profiles {
    /// The `profiles.d` sources the load kept (bad ones skipped).
    extra: Vec<(String, String)>,
    cache: std::sync::Mutex<std::sync::Weak<ProfileDb>>,
}

impl Profiles {
    fn new(extra: Vec<(String, String)>, built: &Arc<ProfileDb>) -> Profiles {
        Profiles {
            extra,
            cache: std::sync::Mutex::new(Arc::downgrade(built)),
        }
    }

    /// The db: the one in use if any, else built again from the same
    /// sources (the same db: they loaded cleanly before).
    pub fn get(&self) -> Arc<ProfileDb> {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(db) = cache.upgrade() {
            return db;
        }
        let db = Arc::new(build_db(&self.extra));
        *cache = Arc::downgrade(&db);
        db
    }
}

fn build_db(extra: &[(String, String)]) -> ProfileDb {
    let mut sources: Vec<(Origin, &str, &str)> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    sources.extend(
        extra
            .iter()
            .map(|(n, t)| (Origin::ProfilesD, n.as_str(), t.as_str())),
    );
    ProfileDb::new(&[driver_spec()], &sources)
}

/// Everything read from the config directory.
#[derive(Debug)]
pub struct Config {
    pub user: UserConfig,
    pub registry: KeyRegistry,
    pub host: EffectiveSettings,
    pub db: Profiles,
    pub node: String,
    /// `devices.<name>.match`, flattened.
    pub matches: BTreeMap<String, BTreeMap<String, String>>,
    pub policy: PolicyConfig,
    pub hid: HidSettings,
    pub poweroff: PowerOffSettings,
    pub mqtt: Option<MqttSettings>,
    /// `outputs.nut.*`; present only when `outputs.nut.enabled` is true.
    pub nut: Option<rupsd_output_nut::NutConfig>,
    /// `actions.hooks.*`, checked.
    pub hooks: Vec<super::hooks::HookDef>,
    pub source: ConfigSource,
    /// The text of `rupsd.yaml` when it was read from disk and loaded
    /// cleanly: what the last-good copy is written from.
    pub raw: Option<String>,
    /// A digest of the `profiles.d` files read: a reload compares it to
    /// tell whether the profile db changed.
    pub profiles_digest: u64,
}

/// Name of the last-good copy inside the state dir.
pub const LAST_GOOD: &str = "rupsd.yaml.last-good";

impl Config {
    /// The error of the bad `rupsd.yaml` the daemon started on the last-good
    /// copy for, if it did.
    pub fn fallback_error(&self) -> Option<String> {
        match &self.source {
            ConfigSource::LastGood(f) => Some(f.error.clone()),
            _ => None,
        }
    }
}

/// Where the settings came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// No `rupsd.yaml`: the built-in defaults.
    Defaults,
    File,
    /// `rupsd.yaml` failed; the copy of the last good load is in use.
    LastGood(Fallback),
}

/// Why the last-good copy is in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fallback {
    pub error: String,
    /// 1-based line of a syntax error, when the error has one.
    pub line: Option<u64>,
    /// The copy's mtime, RFC 3339 UTC, when it can be read.
    pub loaded_at: Option<String>,
}

impl ConfigSource {
    /// The `config` object of `explain`.
    pub fn explain_json(&self) -> serde_json::Value {
        let (source, error) = match self {
            ConfigSource::Defaults => ("defaults", None),
            ConfigSource::File => ("file", None),
            ConfigSource::LastGood(f) => ("last_good", Some(f.error.as_str())),
        };
        serde_json::json!({"source": source, "error": error})
    }
}

/// On the last-good copy: the error log, the one `config_invalid` event and
/// the degraded `config` health entry. `None` otherwise.
pub fn report_fallback(source: &ConfigSource, ev: &super::Events) -> Option<Health> {
    let ConfigSource::LastGood(f) = source else {
        return None;
    };
    match f.line {
        Some(line) => tracing::error!(
            line,
            "rupsd.yaml: {}; running on the last-good copy",
            f.error
        ),
        None => tracing::error!("rupsd.yaml: {}; running on the last-good copy", f.error),
    }
    ev.emit(crate::events::config_invalid(
        &ev.at(),
        &f.error,
        f.line,
        f.loaded_at.as_deref(),
    ));
    Some(Health {
        state: HealthState::Degraded,
        detail: format!("{}; running on the last-good copy", f.error),
    })
}

/// An error that is about the user's `rupsd.yaml`.
struct UserError {
    msg: String,
    line: Option<u64>,
}

fn fail(msg: impl Into<String>) -> StartupError {
    StartupError::Config(msg.into())
}

/// The core keys plus the keys of every driver, output and action.
pub fn registry() -> Result<KeyRegistry, StartupError> {
    let e = |e: rupsd_model::settings::RegisterError| fail(format!("{}: {}", e.key, e.reason));
    let mut reg = KeyRegistry::core();
    reg.add_driver("hid", hid_keys()).map_err(e)?;
    reg.add_output("mqtt", rupsd_output_mqtt::key_specs())
        .map_err(e)?;
    reg.add_output("nut", rupsd_output_nut::key_specs())
        .map_err(e)?;
    reg.add_action("poweroff", rupsd_action_host::key_specs())
        .map_err(e)?;
    Ok(reg)
}

fn join_errors(v: &[rupsd_model::settings::SettingsError]) -> String {
    v.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Every `*.yaml` of the profiles dir and of its direct subdirectories
/// (`<brand>/<id>.yaml`, as in the repository's `profiles/`), path and
/// text, sorted by path. A missing dir is fine; an unreadable dir or file
/// is logged and skipped (a bad profile never stops the daemon).
fn read_profiles(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for sub in read_profile_dir(dir, &mut out) {
        read_profile_dir(&sub, &mut out);
    }
    out.sort();
    out
}

/// Pushes the `*.yaml` files of `dir` onto `out`; returns its subdirectories.
fn read_profile_dir(dir: &Path, out: &mut Vec<(String, String)>) -> Vec<std::path::PathBuf> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::error!("cannot read {}: {e}; profiles there skipped", dir.display());
            return Vec::new();
        }
    };
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
            continue;
        }
        if path.extension().is_some_and(|x| x == "yml") {
            tracing::warn!(
                "{} is not loaded: profiles must end in .yaml",
                path.display()
            );
            continue;
        }
        if path.extension().is_none_or(|x| x != "yaml") || !path.is_file() {
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => out.push((path.display().to_string(), text)),
            Err(e) => tracing::error!("cannot read {}: {e}; profile skipped", path.display()),
        }
    }
    subdirs.sort();
    subdirs
}

fn text_of(h: &EffectiveSettings, key: &str) -> Option<String> {
    match &h.get(key)?.value {
        SettingValue::Str(s) | SettingValue::Path(s) => Some(s.clone()),
        _ => None,
    }
}

fn bool_of(h: &EffectiveSettings, key: &str) -> Option<bool> {
    match h.get(key)?.value {
        SettingValue::Bool(b) => Some(b),
        _ => None,
    }
}

fn argv_of(h: &EffectiveSettings, key: &str) -> Option<Vec<String>> {
    match &h.get(key)?.value {
        SettingValue::Argv(v) => Some(v.clone()),
        _ => None,
    }
}

fn names_of(h: &EffectiveSettings, key: &str) -> BTreeSet<Arc<str>> {
    match h.get(key).map(|r| &r.value) {
        Some(SettingValue::List(v)) => v.iter().map(|s| Arc::from(s.as_str())).collect(),
        _ => BTreeSet::new(),
    }
}

/// `-` and `_` only, lower case: the node charset.
fn node_from_hostname(h: &str) -> String {
    let s: String = h
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    s.trim_matches('-').to_owned()
}

/// `node` setting, else the hostname outside containers; a container
/// has no stable hostname, so it must be named.
fn node_id(
    host: &EffectiveSettings,
    kind: HostKind,
    hostname: Option<&str>,
) -> Result<String, StartupError> {
    if let Some(n) = text_of(host, "node") {
        return Ok(n);
    }
    if kind == HostKind::Docker {
        return Err(fail(
            "node: required in a container (set `node` in rupsd.yaml or RUPSD_NODE)",
        ));
    }
    hostname
        .map(node_from_hostname)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| fail("node: no hostname to use; set `node` in rupsd.yaml or RUPSD_NODE"))
}

fn duration_or(h: &EffectiveSettings, key: &str, default: Duration) -> Duration {
    h.duration(key).unwrap_or(default)
}

/// Everything that comes from `rupsd.yaml` alone (or the last-good copy),
/// read once and handed on, so `runtime` and the rest share one text.
#[derive(Debug)]
pub struct Picked {
    user: UserConfig,
    registry: KeyRegistry,
    host: EffectiveSettings,
    matches: BTreeMap<String, BTreeMap<String, String>>,
    policy: PolicyConfig,
    source: ConfigSource,
    raw: Option<String>,
}

/// The 1-based line out of a parser message ("... at line 3 column 1").
fn line_of(msg: &str) -> Option<u64> {
    let rest = msg.split_once("line ")?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

type Matches = BTreeMap<String, BTreeMap<String, String>>;
type Checked = (UserConfig, EffectiveSettings, Matches, PolicyConfig);

/// The process environment as UTF-8 pairs; others cannot be config.
fn env_vars() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

/// Parse, resolve and check one text of `rupsd.yaml`: every load error that
/// is about the user file (syntax, keys, bounds, cross-key, policy).
fn check_user(registry: &KeyRegistry, text: &str) -> Result<Checked, UserError> {
    let plain = |msg: String| UserError { msg, line: None };
    let mut user = UserConfig::from_yaml(text, CONFIG_FILE).map_err(|e| UserError {
        line: match &e {
            UserConfigError::Yaml(YamlError::Parse(m)) => line_of(m),
            _ => None,
        },
        msg: e.to_string(),
    })?;
    user.apply_env(env_vars())
        .map_err(|e| plain(e.to_string()))?;
    let host = resolve_host(registry, &user, CONFIG_FILE).map_err(|e| plain(join_errors(&e)))?;
    let mut matches = BTreeMap::new();
    // Every `devices.<name>` entry, pinned or not: the manager must agree
    // with the engine on which names the config holds.
    for (name, e) in &user.devices {
        let flat = match &e.match_block {
            Some(m) => flatten_match(m).map_err(|e| plain(format!("devices.{name}.match: {e}")))?,
            None => BTreeMap::new(),
        };
        matches.insert(name.clone(), flat);
    }
    let policy = policy_config(registry, &host, &user).map_err(|e| plain(e.to_string()))?;
    policy.validate().map_err(|e| plain(e.to_string()))?;
    super::hooks::parse(&user.hooks).map_err(plain)?;
    nut_settings(&host, &user).map_err(plain)?;
    Ok((user, host, matches, policy))
}

fn mtime_rfc3339(path: &Path) -> Option<String> {
    let t = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let secs = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some(crate::events::rfc3339(secs))
}

/// The one place that decides which text the daemon runs on: `rupsd.yaml`,
/// or the last-good copy when the file fails. Both
/// `load_host` and `load` go through it, so they always agree.
pub fn pick(paths: &Paths) -> Result<Picked, StartupError> {
    let registry = registry()?;
    let file = paths.config_dir.join(CONFIG_FILE);
    let (text, defaults) = match std::fs::read_to_string(&file) {
        Ok(t) => (Ok(t), false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Ok("schema: 1\n".to_owned()), true),
        Err(e) => (
            Err(UserError {
                msg: format!("cannot read {}: {e}", file.display()),
                line: None,
            }),
            false,
        ),
    };
    let err = match text.and_then(|t| check_user(&registry, &t).map(|r| (t, r))) {
        Ok((text, (user, host, matches, policy))) => {
            return Ok(Picked {
                user,
                registry,
                host,
                matches,
                policy,
                source: if defaults {
                    ConfigSource::Defaults
                } else {
                    ConfigSource::File
                },
                raw: (!defaults).then_some(text),
            });
        }
        Err(e) => e,
    };
    let copy = paths.state_dir.join(LAST_GOOD);
    match std::fs::read_to_string(&copy) {
        Ok(t) => match check_user(&registry, &t) {
            Ok((user, host, matches, policy)) => {
                return Ok(Picked {
                    user,
                    registry,
                    host,
                    matches,
                    policy,
                    source: ConfigSource::LastGood(Fallback {
                        error: err.msg,
                        line: err.line,
                        loaded_at: mtime_rfc3339(&copy),
                    }),
                    raw: None,
                });
            }
            Err(e) => tracing::error!("{}: {}; it cannot be used", copy.display(), e.msg),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::error!("cannot read {}: {e}", copy.display()),
    }
    Err(fail(err.msg))
}

/// Keep `text` as the last-good copy: a temp file in the same dir, fsync,
/// rename. The caller treats a failure as a warning.
pub fn write_last_good(state_dir: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = state_dir.join(format!("{LAST_GOOD}.tmp"));
    let mut f = std::fs::File::create(&tmp)?;
    let done = f
        .write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| std::fs::rename(&tmp, state_dir.join(LAST_GOOD)));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done?;
    if let Ok(d) = std::fs::File::open(state_dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

impl Picked {
    /// The host settings: `rupsd daemon` reads `runtime` from them before
    /// it can build the `HostEnv` that `load` needs.
    pub fn host(&self) -> &EffectiveSettings {
        &self.host
    }

    /// Why the last-good copy was picked over `rupsd.yaml`, if it was.
    pub fn fallback(&self) -> Option<&Fallback> {
        match &self.source {
            ConfigSource::LastGood(f) => Some(f),
            _ => None,
        }
    }
}

/// The profile db the daemon selects from: the embedded profiles and
/// `profiles.d`, each bad `profiles.d` source skipped and logged; with a
/// digest of the `profiles.d` texts. `rupsd dump` uses the same one.
pub fn profile_db(profiles_dir: &Path) -> Result<(ProfileDb, u64), StartupError> {
    profile_db_kept(profiles_dir).map(|(db, digest, _)| (db, digest))
}

/// `profiles.d` sources: file label and text.
type Sources = Vec<(String, String)>;

/// [`profile_db`], with the `profiles.d` sources it kept.
fn profile_db_kept(profiles_dir: &Path) -> Result<(ProfileDb, u64, Sources), StartupError> {
    let profiles = read_profiles(profiles_dir);
    let profiles_digest = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        profiles.hash(&mut h);
        h.finish()
    };
    let kept = |skip: &BTreeSet<usize>| -> Vec<(String, String)> {
        profiles
            .iter()
            .enumerate()
            .filter(|(i, _)| !skip.contains(i))
            .map(|(_, p)| p.clone())
            .collect()
    };
    let build = |skip: &BTreeSet<usize>| build_db(&kept(skip));
    let embedded_errors = |db: &ProfileDb| {
        db.errors()
            .iter()
            .filter(|i| EMBEDDED.iter().any(|(n, _)| *n == i.source))
            .map(|i| format!("{}: {}", i.source, i.message))
            .collect::<Vec<_>>()
    };
    // A bad `profiles.d` profile is skipped, never fatal,
    // and the db is rebuilt without it. A bad profile can also break
    // embedded ones (a shadow with a higher version and a missing parent):
    // find the source whose removal clears them. Only errors left on
    // embedded profiles after that are a build bug and stay fatal.
    let mut skip = BTreeSet::new();
    let db = loop {
        let db = build(&skip);
        let bad: Vec<usize> = (0..profiles.len())
            .filter(|i| !skip.contains(i))
            .filter(|i| db.errors().iter().any(|e| e.source == profiles[*i].0))
            .collect();
        if !bad.is_empty() {
            for i in &bad {
                for e in db.errors().iter().filter(|e| e.source == profiles[*i].0) {
                    tracing::error!(source = %e.source, "profile skipped: {}", e.message);
                }
            }
            skip.extend(bad);
            continue;
        }
        let have = embedded_errors(&db).len();
        if have == 0 {
            break db;
        }
        let culprit = (0..profiles.len()).filter(|i| !skip.contains(i)).find(|i| {
            let mut s = skip.clone();
            s.insert(*i);
            embedded_errors(&build(&s)).len() < have
        });
        match culprit {
            Some(i) => {
                tracing::error!(source = %profiles[i].0, "profile skipped: it breaks embedded profiles");
                skip.insert(i);
            }
            None => break db,
        }
    };
    let embedded_bad = embedded_errors(&db);
    if !embedded_bad.is_empty() {
        return Err(StartupError::Profile(embedded_bad.join("; ")));
    }
    for w in db.warnings() {
        tracing::warn!(source = %w.source, "profile: {}", w.message);
    }

    Ok((db, profiles_digest, kept(&skip)))
}

/// What a standalone `rupsd dump` picks the profile from, the way the
/// daemon would: the same config text and profile db, the device named
/// as `identified` would name it (read-only: nothing is written) and its
/// `devices.<name>.profile` pin.
pub fn dump_profiles(paths: &Paths) -> Result<rupsd_driver_hid::dump::DumpProfiles, StartupError> {
    let picked = pick(paths)?;
    let (db, _) = profile_db(&paths.profiles_dir)?;
    let (store, _) = crate::manager::NameStore::load(&paths.state_dir.join("names.json"));
    let manager = std::sync::Mutex::new(crate::manager::DeviceManager::new(store, picked.matches));
    let pins: BTreeMap<String, String> = picked
        .user
        .devices
        .iter()
        .filter_map(|(n, d)| d.profile.clone().map(|p| (n.clone(), p)))
        .collect();
    Ok(rupsd_driver_hid::dump::DumpProfiles {
        db: Arc::new(db),
        pinned: Arc::new(move |id| {
            let name = manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .peek_alone(id);
            pins.get(&name).cloned()
        }),
    })
}

/// Read, parse, resolve and cross-check everything the daemon starts from.
pub fn load(
    paths: &Paths,
    picked: Picked,
    kind: HostKind,
    hostname: Option<&str>,
) -> Result<Config, StartupError> {
    let Picked {
        user,
        registry,
        host,
        matches,
        policy,
        source,
        raw,
    } = picked;

    let (db, profiles_digest, kept) = profile_db_kept(&paths.profiles_dir)?;
    // Held only until the end of the load: later users build it again.
    let built = Arc::new(db);
    let db = Profiles::new(kept, &built);

    let node = node_id(&host, kind, hostname)?;
    let hid = HidSettings {
        rescan: duration_or(&host, "drivers.hid.rescan", HidSettings::default().rescan),
        ring_size: host
            .int("diagnostics.ring_size")
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(HidSettings::default().ring_size),
        ..HidSettings::default()
    };
    let poweroff = PowerOffSettings {
        enabled: bool_of(&host, "actions.poweroff.enabled").unwrap_or(false),
        command_backend: text_of(&host, "actions.poweroff.backend").as_deref() == Some("command"),
        command: argv_of(&host, "actions.poweroff.command"),
        attempt_timeout: duration_or(
            &host,
            "actions.poweroff.attempt_timeout",
            Duration::from_secs(15),
        ),
        host_stop_time: duration_or(
            &host,
            "actions.poweroff.host_stop_time",
            Duration::from_secs(60),
        ),
        wake_after: host.duration("actions.poweroff.wake_after"),
    };
    let mqtt = mqtt_settings(&host, &node)?;
    let nut = nut_settings(&host, &user).map_err(fail)?;
    let hooks = super::hooks::parse(&user.hooks).map_err(fail)?;
    let mut cfg = Config {
        user,
        registry,
        host,
        db,
        node,
        matches,
        policy,
        hid,
        poweroff,
        mqtt,
        nut,
        hooks,
        source,
        raw,
        profiles_digest,
    };
    // During a self-test the runtime floor is what a shutdown needs.
    cfg.policy.hold_floor = super::hooks::hold_floor(&cfg);
    Ok(cfg)
}

/// `outputs.nut.*`, resolved; `None` unless `outputs.nut.enabled`.
fn nut_settings(
    host: &EffectiveSettings,
    user: &UserConfig,
) -> Result<Option<rupsd_output_nut::NutConfig>, String> {
    let users = match user.output_users.get("nut") {
        Some(v) => rupsd_output_nut::parse_users(v)?,
        None => BTreeMap::new(),
    };
    if bool_of(host, "outputs.nut.enabled") != Some(true) {
        return Ok(None);
    }
    let d = rupsd_output_nut::Limits::default();
    let count = |k: &str, default: usize| {
        host.int(k)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(default)
    };
    let listen = text_of(host, "outputs.nut.listen").unwrap_or_else(|| "127.0.0.1:3493".into());
    let listen = listen
        .parse()
        .map_err(|_| format!("outputs.nut.listen: {listen:?} is not an address:port"))?;
    let allow = match host.get("outputs.nut.allow").map(|r| &r.value) {
        Some(SettingValue::List(v)) => v
            .iter()
            .map(|s| s.parse().map_err(|e| format!("outputs.nut.allow: {e}")))
            .collect::<Result<Vec<_>, _>>()?,
        _ => Vec::new(),
    };
    let cfg = rupsd_output_nut::NutConfig {
        listen,
        allow,
        users,
        limits: rupsd_output_nut::Limits {
            connections: count("outputs.nut.limits.connections", d.connections),
            per_address: count("outputs.nut.limits.per_address", d.per_address),
            reserved: count("outputs.nut.limits.reserved", d.reserved),
            pre_login_timeout: duration_or(
                host,
                "outputs.nut.limits.pre_login_timeout",
                d.pre_login_timeout,
            ),
            idle_timeout: duration_or(host, "outputs.nut.limits.idle_timeout", d.idle_timeout),
            max_line: count("outputs.nut.limits.max_line", d.max_line),
            ..d
        },
        hostsync: duration_or(host, "outputs.nut.hostsync", Duration::from_secs(15)),
    };
    cfg.validate()?;
    Ok(Some(cfg))
}

fn mqtt_settings(
    host: &EffectiveSettings,
    node: &str,
) -> Result<Option<MqttSettings>, StartupError> {
    let Some(broker) = text_of(host, "outputs.mqtt.host") else {
        return Ok(None);
    };
    let tls = bool_of(host, "outputs.mqtt.tls").unwrap_or(false);
    let port = match host.int("outputs.mqtt.port") {
        Some(p) => u16::try_from(p).map_err(|_| fail("outputs.mqtt.port: out of range"))?,
        None if tls => 8883,
        None => 1883,
    };
    Ok(Some(MqttSettings {
        host: broker,
        port,
        tls,
        ca_file: text_of(host, "outputs.mqtt.ca_file"),
        username: text_of(host, "outputs.mqtt.username"),
        password_file: text_of(host, "outputs.mqtt.password_file"),
        client_id: text_of(host, "outputs.mqtt.client_id")
            .unwrap_or_else(|| format!("rupsd-{node}")),
        heartbeat: duration_or(host, "outputs.mqtt.heartbeat", Duration::from_secs(30)),
        entity_prefix: text_of(host, "outputs.mqtt.entity_prefix").filter(|p| !p.is_empty()),
        commands: match host.get("outputs.mqtt.commands").map(|r| &r.value) {
            Some(SettingValue::List(v)) => v.clone(),
            _ => Vec::new(),
        },
    }))
}

/// Host values for the engine; per-source overrides come from the user
/// layer of the configured devices (a profile's `policy.*` is known only
/// after the device matched, which is after the engine was built).
fn policy_config(
    registry: &KeyRegistry,
    host: &EffectiveSettings,
    user: &UserConfig,
) -> Result<PolicyConfig, StartupError> {
    let d = PolicyConfig::default();
    let int = |k: &str| host.int(k).and_then(|n| u32::try_from(n).ok());
    let mut sources = BTreeMap::new();
    let mut charge = BTreeMap::new();
    let mut runtime = BTreeMap::new();
    let mut lb_debounce = BTreeMap::new();
    let mut ignore_lb = BTreeSet::new();
    for (name, entry) in &user.devices {
        let power = entry
            .settings
            .get("power_value")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let key: Arc<str> = Arc::from(name.as_str());
        sources.insert(key.clone(), power);
        let eff = resolve_device(
            registry,
            host,
            &DeviceInputs {
                name,
                driver: entry.driver.as_deref().unwrap_or("hid"),
                chain: &[],
                user,
                user_source: CONFIG_FILE,
            },
        )
        .map_err(|e| fail(join_errors(&e)))?;
        let set = source_settings(&eff);
        if let Some(n) = set.charge_low {
            charge.insert(key.clone(), n);
        }
        if let Some(t) = set.runtime_low {
            runtime.insert(key.clone(), t);
        }
        if let Some(t) = set.lb_debounce {
            lb_debounce.insert(key.clone(), t);
        }
        if set.ignore_lb {
            ignore_lb.insert(key);
        }
    }
    let hid_defaults = HidSettings::default();
    Ok(PolicyConfig {
        min_supplies: int("policy.min_supplies"),
        sources,
        source_charge_low: charge,
        charge_low: int("policy.charge_low").unwrap_or(d.charge_low),
        stale_after: duration_or(host, "policy.stale_after", d.stale_after),
        runtime_low: duration_or(host, "policy.runtime_low", d.runtime_low),
        source_runtime_low: runtime,
        deadtime: duration_or(host, "policy.deadtime", d.deadtime),
        ob_confirm: duration_or(host, "policy.ob_confirm", d.ob_confirm),
        settle: duration_or(host, "policy.settle", d.settle),
        threshold_hold: duration_or(host, "policy.threshold_hold", d.threshold_hold),
        lb_debounce: d.lb_debounce,
        source_lb_debounce: lb_debounce,
        ignore_device_lb: ignore_lb,
        max_on_battery: host.duration("policy.max_on_battery"),
        blind_on_line_after: host.duration("policy.blind_on_line_after"),
        accept_derived: names_of(host, "policy.accept_derived"),
        restore_wait: hid_defaults.claim_deadline + WorkerSettings::default().poll_interval,
        grace: duration_or(host, "policy.grace", d.grace),
        // Set by `load`, which knows the power-off action and the hooks.
        hold_floor: d.hold_floor,
        boot_id: String::new(),
        live: false,
    })
}

/// The per-device policy values of one resolved device. A value no layer
/// above the built-in set stays `None`: the engine uses the host's.
pub fn source_settings(eff: &EffectiveSettings) -> SourceSettings {
    let set = |k: &str| eff.get(k).filter(|r| r.layer != Layer::Builtin);
    SourceSettings {
        charge_low: set("policy.charge_low")
            .and_then(|_| eff.int("policy.charge_low"))
            .and_then(|n| u32::try_from(n).ok()),
        runtime_low: set("policy.runtime_low").and_then(|_| eff.duration("policy.runtime_low")),
        lb_debounce: set("status.lb_debounce").and_then(|_| eff.duration("status.lb_debounce")),
        ignore_lb: matches!(
            eff.get("status.ignore_device_lb").map(|r| &r.value),
            Some(SettingValue::Bool(true))
        ),
        hold_max: set("self_test.hold_max").and_then(|_| eff.duration("self_test.hold_max")),
    }
}

/// The device's effective settings with its matched profile chain. A chain
/// that does not resolve (a profile value that breaks a cross-key bound) is
/// logged by profile and key and dropped: host and user layers were checked
/// at startup, so the empty chain resolves. The one result serves the engine,
/// the pipeline and `explain`.
pub fn resolve_or_user_layer(
    cfg: &Config,
    name: &str,
    chain: &[&rupsd_model::profile::Profile],
    profile: Option<&str>,
) -> EffectiveSettings {
    let resolve = |chain: &[&rupsd_model::profile::Profile]| {
        resolve_device(
            &cfg.registry,
            &cfg.host,
            &DeviceInputs {
                name,
                driver: "hid",
                chain,
                user: &cfg.user,
                user_source: CONFIG_FILE,
            },
        )
    };
    match resolve(chain) {
        Ok(e) => e,
        Err(errs) => {
            let msg: Vec<_> = errs.iter().map(ToString::to_string).collect();
            tracing::error!(
                device = name,
                profile = profile.unwrap_or("-"),
                "device settings: {}; the profile's settings are not used",
                msg.join("; ")
            );
            resolve(&[]).unwrap_or_else(|errs| {
                let msg: Vec<_> = errs.iter().map(ToString::to_string).collect();
                tracing::error!(
                    device = name,
                    "device settings: {}; using host values",
                    msg.join("; ")
                );
                EffectiveSettings::default()
            })
        }
    }
}

/// Worker timing from a device's resolved settings. The resolver has
/// checked the cross-key bounds (interval at most `stale_after` / 3, the
/// cycle budget), so a profile cannot make stale detection unsound.
pub fn worker_settings_of(cfg: &Config, eff: &EffectiveSettings) -> WorkerSettings {
    let d = WorkerSettings::default();
    WorkerSettings {
        reopen_after_failures: eff
            .int("lifecycle.reopen_after_failures")
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(d.reopen_after_failures),
        poll_interval: duration_or(eff, "poll.interval", d.poll_interval),
        on_battery_interval: duration_or(eff, "poll.on_battery_interval", d.on_battery_interval),
        full_every: duration_or(eff, "poll.full_every", d.full_every),
        cycle_budget: duration_or(eff, "poll.cycle_budget", d.cycle_budget),
        stale_after: duration_or(&cfg.host, "policy.stale_after", d.stale_after),
    }
}

/// Worker timing before a profile matched: the user layer only
///. `on_identified` sends the matched values later.
pub fn worker_settings(cfg: &Config, name: &str) -> WorkerSettings {
    let eff = resolve_device(
        &cfg.registry,
        &cfg.host,
        &DeviceInputs {
            name,
            driver: "hid",
            chain: &[],
            user: &cfg.user,
            user_source: CONFIG_FILE,
        },
    );
    match eff {
        Ok(eff) => worker_settings_of(cfg, &eff),
        Err(_) => WorkerSettings::default(),
    }
}
