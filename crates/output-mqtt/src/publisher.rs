//! Pure publish planner: decides what goes to the
//! broker and when. No clock, no I/O: callers pass `now` and the wall-clock
//! `ts` for the envelope.
//!
//! The debounce is an internal constant ([`DEBOUNCE`]), not a setting; its
//! tuning is open. `PlanConfig.debounce` exists only
//! as a test seam.
use crate::cleanup::Cleanup;
use crate::discovery::{self, DiscoveryConfig};
use crate::payload::{MetaExtra, event_json, meta_body, policy_body, state_body, with_envelope};
use crate::topics::Topics;
use rupsd_types::{
    BootTime, DeviceView, LifecycleState, OutputInput, PolicyState, ProfileId, Scope,
};
use serde_json::{Map, Value as Json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Internal debounce window (not a setting).
pub const DEBOUNCE: Duration = Duration::from_millis(500);

/// Default collection window of the startup retained cleanup.
pub const CLEANUP_WINDOW: Duration = Duration::from_secs(2);

/// How long a device's first discovery config waits for the rest of its
/// variables: the first view holds only what the first partial read gave.
pub const DISCOVERY_HOLD: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Qos {
    AtMostOnce,
    AtLeastOnce,
}

/// One message to publish (also used for the last will).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub topic: String,
    pub payload: String,
    pub retained: bool,
    pub qos: Qos,
}

#[derive(Debug, Clone)]
pub struct PlanConfig {
    pub topics: Topics,
    /// Test seam; production uses [`DEBOUNCE`].
    pub debounce: Duration,
    pub heartbeat: Duration,
    /// How long startup cleanup collects retained topics; production uses
    /// [`CLEANUP_WINDOW`].
    pub cleanup_window: Duration,
}

/// What a topic carries: JSON (envelope added at publish) or a plain string.
#[derive(Debug, Clone)]
enum Content {
    Json(Map<String, Json>),
    /// Meta is rendered only when published; change detection compares
    /// `key`, a copy with `values.*.ts` stripped.
    Meta {
        view: Box<DeviceView>,
        extra: MetaExtra,
        key: Map<String, Json>,
    },
    Plain(&'static str),
}

impl PartialEq for Content {
    fn eq(&self, other: &Content) -> bool {
        match (self, other) {
            (Content::Json(a), Content::Json(b)) => a == b,
            (Content::Meta { key: a, .. }, Content::Meta { key: b, .. }) => a == b,
            (Content::Plain(a), Content::Plain(b)) => a == b,
            _ => false,
        }
    }
}

impl Content {
    fn meta(view: &DeviceView, extra: MetaExtra) -> Content {
        let mut key = meta_body(view, &extra, &|_| String::new());
        if let Some(Json::Object(values)) = key.get_mut("values") {
            for v in values.values_mut() {
                if let Json::Object(o) = v {
                    o.remove("ts");
                }
            }
        }
        Content::Meta {
            view: Box::new(view.clone()),
            extra,
            key,
        }
    }
}

/// Latest value of one retained topic: never more than one is kept.
#[derive(Debug, Default)]
struct Slot {
    latest: Option<Content>,
    published: Option<Content>,
    /// `latest` equals `published`: kept up to date on every write, so the
    /// wake and due checks never compare whole payloads.
    fresh: bool,
    last_at: Option<BootTime>,
    /// The client refused the last publish; it is owed until sent.
    refused: bool,
}

impl Slot {
    fn due(&self, now: BootTime, cfg: &PlanConfig) -> bool {
        let Some(latest) = &self.latest else {
            return false;
        };
        let since = |at: BootTime, d: Duration| at.checked_add(d).is_none_or(|due| now >= due);
        if !self.fresh {
            return match (latest, self.last_at) {
                (Content::Plain(_), _) | (_, None) => true,
                (_, Some(at)) => since(at, cfg.debounce),
            };
        }
        match (latest, self.last_at) {
            (Content::Json(_) | Content::Meta { .. }, Some(at)) => since(at, cfg.heartbeat),
            _ => false,
        }
    }

    fn wake(&self, cfg: &PlanConfig) -> Option<BootTime> {
        let latest = self.latest.as_ref()?;
        let at = self.last_at?;
        match (latest, self.fresh) {
            (Content::Json(_) | Content::Meta { .. }, false) => at.checked_add(cfg.debounce),
            (Content::Json(_) | Content::Meta { .. }, true) => at.checked_add(cfg.heartbeat),
            _ => None,
        }
    }

    fn publish(
        &mut self,
        topic: &str,
        now: BootTime,
        ts: &str,
        wall: &dyn Fn(BootTime) -> String,
    ) -> Option<Publish> {
        let latest = self.latest.clone()?;
        let payload = match &latest {
            Content::Json(m) => with_envelope(m, ts),
            Content::Meta { view, extra, .. } => with_envelope(&meta_body(view, extra, wall), ts),
            Content::Plain(s) => (*s).to_owned(),
        };
        self.published = Some(latest);
        self.fresh = true;
        self.last_at = Some(now);
        self.refused = false;
        Some(Publish {
            topic: topic.to_owned(),
            payload,
            retained: true,
            qos: Qos::AtLeastOnce,
        })
    }
}

/// The planner. It keeps only the latest value per topic; a change that
/// cannot go out yet replaces the one waiting, nothing queues.
#[derive(Debug)]
pub struct Plan {
    cfg: PlanConfig,
    connected: bool,
    slots: BTreeMap<String, Slot>,
    extras: BTreeMap<String, MetaExtra>,
    disc: Option<Disc>,
    /// Removals asked for while disconnected, sent on connect.
    pending_removals: BTreeSet<String>,
    cleanup: Cleanup,
    /// Empty-payload clears (removals, cleanup) the client refused; resent
    /// on every tick until accepted.
    owed_clears: BTreeMap<String, Publish>,
    /// Configured and seen devices: never cleared by the cleanup.
    current: BTreeSet<String>,
    opt_in: Vec<String>,
    accepted: BTreeMap<String, BTreeSet<String>>,
}

/// Discovery state: what to (re)send and what HA last got. Not retained,
/// so nothing here is replayed by the broker.
#[derive(Debug)]
struct Disc {
    cfg: DiscoveryConfig,
    views: BTreeMap<String, DeviceView>,
    policy: Option<PolicyState>,
    /// Devices whose config must be checked; `node` for the node device.
    dirty: BTreeSet<String>,
    node_dirty: bool,
    sent: BTreeMap<String, String>,
    /// Variables seen per device since its profile last changed (sticky).
    known: BTreeMap<String, (Option<ProfileId>, BTreeSet<String>)>,
    /// Resend everything at this time (connect, HA birth).
    resend_at: Option<BootTime>,
    /// Config topics the client refused: owed until sent again.
    owed: BTreeSet<String>,
    /// Devices whose first config is held back, with the time of their first
    /// view. Gone once the config has gone out.
    holding: BTreeMap<String, BootTime>,
    /// Devices whose config went out at least once (never held again).
    announced: BTreeSet<String>,
    /// `outputs.mqtt.commands`, and what each device's gate accepts now:
    /// a button exists for a command in both.
    opt_in: Vec<String>,
    accepted: BTreeMap<String, BTreeSet<String>>,
    /// Action check keys put in a node config this run or named by the
    /// previous run's retained policy. Those not current are retracted in
    /// every node config for the rest of the run.
    action_keys: BTreeSet<String>,
}

impl Disc {
    fn buttons(&self, ups: &str) -> Vec<&str> {
        let Some(acc) = self.accepted.get(ups) else {
            return Vec::new();
        };
        rupsd_types::command::COMMAND_NAMES
            .into_iter()
            .filter(|c| self.opt_in.iter().any(|o| o == c) && acc.contains(*c))
            .collect()
    }
}

impl Disc {
    fn resend(&mut self) {
        self.sent.clear();
        self.dirty = self.views.keys().cloned().collect();
        self.node_dirty = self.policy.is_some();
        self.resend_at = None;
    }

    fn node_sent(&self) -> bool {
        let topic = format!(
            "homeassistant/device/rupsd_{}/config",
            self.cfg.topics.node()
        );
        self.sent.contains_key(&topic)
    }

    fn flush(&mut self, now: BootTime) -> Vec<Publish> {
        if self.resend_at.is_some_and(|at| now >= at) {
            self.resend();
        }
        let mut out = Vec::new();
        if std::mem::take(&mut self.node_dirty)
            && let Some(p) = &self.policy
        {
            let current: BTreeSet<String> = p
                .actions
                .iter()
                .map(|a| discovery::action_key(&a.name))
                .collect();
            let retired = self.action_keys.difference(&current).cloned().collect();
            let m = discovery::node_config_with(&self.cfg, p, &retired);
            self.action_keys.extend(current);
            if self.sent.get(&m.topic) != Some(&m.payload) {
                self.sent.insert(m.topic.clone(), m.payload.clone());
                out.push(m);
            }
        }
        // UPS devices reference the node device via_device: hold them until
        // it has been published.
        if !self.node_sent() {
            return out;
        }
        for ups in std::mem::take(&mut self.dirty) {
            if let Some(at) = self.holding.get(&ups)
                && at.checked_add(DISCOVERY_HOLD).is_none_or(|due| now < due)
            {
                self.dirty.insert(ups);
                continue;
            }
            let empty = BTreeSet::new();
            let known = self.known.get(&ups).map_or(&empty, |k| &k.1);
            let buttons = self.buttons(&ups);
            let Some(m) = self
                .views
                .get(&ups)
                .and_then(|v| discovery::device_config_with(&self.cfg, v, known, &buttons))
            else {
                // No config to send: nothing is owed, nothing is waited for.
                self.holding.remove(&ups);
                if let Ok(t) = discovery::device_topic(&self.cfg, &ups) {
                    self.owed.remove(&t);
                }
                continue;
            };
            self.holding.remove(&ups);
            self.announced.insert(ups);
            if self.sent.get(&m.topic) != Some(&m.payload) {
                self.sent.insert(m.topic.clone(), m.payload.clone());
                out.push(m);
            }
        }
        self.owed.retain(|t| !self.sent.contains_key(t));
        out
    }
}

impl Plan {
    pub fn new(cfg: PlanConfig) -> Plan {
        Plan {
            cleanup: Cleanup::new(cfg.topics.clone(), cfg.cleanup_window),
            current: BTreeSet::new(),
            owed_clears: BTreeMap::new(),
            opt_in: Vec::new(),
            accepted: BTreeMap::new(),
            cfg,
            connected: false,
            slots: BTreeMap::new(),
            extras: BTreeMap::new(),
            disc: None,
            pending_removals: BTreeSet::new(),
        }
    }

    /// Turn on Home Assistant discovery.
    pub fn enable_discovery(&mut self, cfg: DiscoveryConfig) {
        self.disc = Some(Disc {
            cfg,
            views: BTreeMap::new(),
            policy: None,
            dirty: BTreeSet::new(),
            node_dirty: false,
            sent: BTreeMap::new(),
            known: BTreeMap::new(),
            resend_at: self.connected.then_some(BootTime(Duration::ZERO)),
            owed: BTreeSet::new(),
            holding: BTreeMap::new(),
            announced: BTreeSet::new(),
            opt_in: self.opt_in.clone(),
            accepted: self.accepted.clone(),
            action_keys: BTreeSet::new(),
        });
    }

    /// The commands opted in over MQTT (`outputs.mqtt.commands`).
    pub fn set_commands(&mut self, opt_in: Vec<String>) {
        self.opt_in.clone_from(&opt_in);
        if let Some(d) = &mut self.disc
            && d.opt_in != opt_in
        {
            d.opt_in = opt_in;
            d.dirty.extend(d.views.keys().cloned());
        }
    }

    /// The commands each device's gate would accept now, by device name.
    pub fn set_accepted(&mut self, accepted: BTreeMap<String, BTreeSet<String>>) {
        self.accepted.clone_from(&accepted);
        if let Some(d) = &mut self.disc {
            let changed: Vec<String> = d
                .views
                .keys()
                .filter(|u| d.accepted.get(*u) != accepted.get(*u))
                .cloned()
                .collect();
            d.accepted = accepted;
            d.dirty.extend(changed);
        }
    }

    /// A configured or seen device name.
    pub fn knows(&self, ups: &str) -> bool {
        self.current.contains(ups)
    }

    pub fn topics(&self) -> &crate::topics::Topics {
        &self.cfg.topics
    }

    /// HA announced itself: resend all discovery after `delay` (the caller
    /// draws it from [`discovery::birth_delay`]). Subscribing to
    /// `homeassistant/status` and calling this on a birth message is done by
    /// the adapter.
    pub fn on_ha_birth(&mut self, now: BootTime, delay: Duration) {
        if let Some(d) = &mut self.disc {
            d.resend_at = Some(now.checked_add(delay).unwrap_or(now));
        }
    }

    /// The UPS is gone (config change or retained cleanup): tell HA
    /// with an empty config and clear its retained topics. While disconnected
    /// the removal is queued and goes out on connect.
    pub fn remove_device(&mut self, ups: &str) -> Vec<Publish> {
        let Ok(dt) = self.cfg.topics.device(ups) else {
            return Vec::new();
        };
        for t in [&dt.availability, &dt.state, &dt.meta] {
            self.slots.remove(t);
        }
        self.extras.remove(ups);
        self.current.remove(ups);
        if let Some(d) = &mut self.disc {
            d.views.remove(ups);
            d.known.remove(ups);
            d.holding.remove(ups);
            d.announced.remove(ups);
            d.dirty.remove(ups);
            if let Ok(m) = discovery::removal(&d.cfg, ups) {
                d.sent.remove(&m.topic);
            }
            if let Ok(t) = discovery::device_topic(&d.cfg, ups) {
                d.owed.remove(&t);
            }
        }
        if !self.connected {
            self.pending_removals.insert(ups.to_owned());
            return Vec::new();
        }
        self.pending_removals.remove(ups);
        let mut out = Vec::new();
        if let Some(d) = &self.disc
            && let Ok(m) = discovery::removal(&d.cfg, ups)
        {
            out.push(m);
        }
        for topic in [dt.availability, dt.state, dt.meta] {
            out.push(Publish {
                topic,
                payload: String::new(),
                retained: true,
                qos: Qos::AtLeastOnce,
            });
        }
        out
    }

    /// Feed the device names found in our own retained topics that the
    /// config no longer has (retained cleanup) into removals.
    pub fn remove_devices<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) -> Vec<Publish> {
        names
            .into_iter()
            .flat_map(|n| self.remove_device(n))
            .collect()
    }

    /// Every name the daemon has: the configured `devices.<name>` keys AND
    /// every name persisted in `names.json`. A UPS that is slow to enumerate
    /// keeps its sticky name and must never be cleared.
    /// The adapter feeds it from the manager and `names.json`.
    pub fn set_devices<'a>(&mut self, known_names: impl IntoIterator<Item = &'a str>) {
        self.current
            .extend(known_names.into_iter().map(str::to_owned));
    }

    /// Filter to subscribe to for the startup cleanup, once per connect.
    pub fn take_subscription(&mut self) -> Option<String> {
        self.cleanup.take_subscribe()
    }

    /// Filter to unsubscribe from once the cleanup window has closed.
    pub fn take_unsubscription(&mut self) -> Option<String> {
        self.cleanup.take_unsubscribe()
    }

    /// One message received on the cleanup subscription.
    pub fn on_incoming(&mut self, now: BootTime, topic: &str, payload: &[u8], retained: bool) {
        self.cleanup.incoming(now, topic, payload, retained);
    }

    /// Retained `offline` on the node availability topic.
    pub fn last_will(&self) -> Publish {
        Publish {
            topic: self.cfg.topics.availability(),
            payload: "offline".into(),
            retained: true,
            qos: Qos::AtLeastOnce,
        }
    }

    pub fn set_meta_extra(&mut self, ups: &str, extra: MetaExtra) {
        self.extras.insert(ups.to_owned(), extra);
    }

    /// Broker session is up: node `online`, then every known topic again.
    pub fn on_connect(
        &mut self,
        now: BootTime,
        ts: &str,
        wall: &dyn Fn(BootTime) -> String,
    ) -> Vec<Publish> {
        self.connected = true;
        self.cleanup.start(now);
        if let Some(d) = &mut self.disc {
            d.resend_at = Some(now);
        }
        for s in self.slots.values_mut() {
            s.published = None;
            s.fresh = false;
            s.last_at = None;
        }
        let mut out = vec![Publish {
            topic: self.cfg.topics.availability(),
            payload: "online".into(),
            retained: true,
            qos: Qos::AtLeastOnce,
        }];
        for ups in std::mem::take(&mut self.pending_removals) {
            out.extend(self.remove_device(&ups));
        }
        out.extend(self.tick(now, ts, wall));
        out
    }

    /// The client could not take this message (queue full). Retained state,
    /// discovery configs and clears (empty payloads) stay owed and go out on a
    /// later `tick`, immediately and without debounce; returns false for
    /// messages that are not replayed (events), which the caller counts as
    /// dropped.
    pub fn on_dropped(&mut self, m: &Publish) -> bool {
        if let Some(s) = self.slots.get_mut(&m.topic) {
            s.published = None;
            s.fresh = false;
            s.last_at = None;
            s.refused = true;
            return true;
        }
        if m.payload.is_empty() {
            self.owed_clears.insert(m.topic.clone(), m.clone());
            return true;
        }
        if let Some(d) = &mut self.disc
            && d.sent.remove(&m.topic).is_some()
        {
            d.dirty = d.views.keys().cloned().collect();
            d.node_dirty = d.policy.is_some();
            d.owed.insert(m.topic.clone());
            return true;
        }
        false
    }

    /// True while something the client refused is still unsent.
    pub fn has_backlog(&self) -> bool {
        self.slots.values().any(|s| s.refused)
            || !self.owed_clears.is_empty()
            || self.disc.as_ref().is_some_and(|d| !d.owed.is_empty())
    }

    /// Broker session is gone: inputs only update the latest value.
    pub fn on_disconnect(&mut self) {
        self.connected = false;
    }

    /// Feed one input. On `Lagged` the caller must have fed the latest
    /// `watch<PolicyState>` value as `Policy` first: the planner republishes
    /// the policy it holds, so a stale one would hide the shutdown phase.
    pub fn input(
        &mut self,
        now: BootTime,
        input: OutputInput,
        ts: &str,
        wall: &dyn Fn(BootTime) -> String,
    ) -> Vec<Publish> {
        match input {
            OutputInput::View(v) => {
                let Ok(dt) = self.cfg.topics.device(&v.name) else {
                    return Vec::new();
                };
                let up = matches!(
                    v.lifecycle,
                    LifecycleState::Online | LifecycleState::Degraded
                );
                self.current.insert(v.name.to_string());
                for t in [&dt.availability, &dt.state, &dt.meta] {
                    self.owed_clears.remove(t);
                }
                if let Some(d) = &self.disc
                    && let Ok(t) = discovery::device_topic(&d.cfg, &v.name)
                {
                    self.owed_clears.remove(&t);
                }
                self.set(
                    dt.availability,
                    Content::Plain(if up { "online" } else { "offline" }),
                );
                if let Some(d) = &mut self.disc {
                    // Most views only carry new values: the config is
                    // rebuilt only when what it is made of moved.
                    if d.views
                        .get(&*v.name)
                        .is_none_or(|old| !discovery::same_config_inputs(old, &v))
                    {
                        d.dirty.insert(v.name.to_string());
                    }
                    if !d.announced.contains(&*v.name) {
                        d.holding.entry(v.name.to_string()).or_insert(now);
                    }
                    let names = v.snapshot.iter().flat_map(|s| s.values.keys());
                    let e = d.known.entry(v.name.to_string()).or_default();
                    if e.0 != v.profile {
                        *e = (v.profile.clone(), BTreeSet::new());
                    }
                    e.1.extend(names.map(|n| n.to_string()));
                    d.views.insert(v.name.to_string(), v.clone());
                }
                self.pending_removals.remove(&*v.name);
                let extra = self.extras.get(&*v.name).cloned().unwrap_or_default();
                self.set(dt.meta, Content::meta(&v, extra));
                if let Some(b) = state_body(&v) {
                    self.set(dt.state, Content::Json(b));
                }
            }
            OutputInput::Policy(p) => {
                if let Some(d) = &mut self.disc {
                    d.node_dirty = true;
                    d.policy = Some(p.clone());
                }
                self.set(self.cfg.topics.policy(), Content::Json(policy_body(&p)));
            }
            OutputInput::Lagged(_) => {
                let topic = self.cfg.topics.policy();
                if self.connected
                    && let Some(m) = self.slots.get_mut(&topic)
                    && let Some(p) = m.publish(&topic, now, ts, wall)
                {
                    return vec![p];
                }
                return Vec::new();
            }
            OutputInput::Event(e) => {
                if !self.connected {
                    return Vec::new();
                }
                let topic = match &e.scope {
                    Scope::Host => self.cfg.topics.event(),
                    Scope::Device(ups) => match self.cfg.topics.device(ups) {
                        Ok(d) => d.event,
                        Err(_) => return Vec::new(),
                    },
                };
                return vec![Publish {
                    topic,
                    payload: event_json(&e, &e.at.0),
                    retained: false,
                    qos: Qos::AtLeastOnce,
                }];
            }
        }
        self.tick(now, ts, wall)
    }

    fn set(&mut self, topic: String, c: Content) {
        let s = self.slots.entry(topic).or_default();
        s.fresh = s.published.as_ref() == Some(&c);
        s.latest = Some(c);
    }

    /// Release debounced changes and heartbeats that are due.
    pub fn tick(
        &mut self,
        now: BootTime,
        ts: &str,
        wall: &dyn Fn(BootTime) -> String,
    ) -> Vec<Publish> {
        if !self.connected {
            return Vec::new();
        }
        let cfg = &self.cfg;
        let mut out: Vec<Publish> = std::mem::take(&mut self.owed_clears)
            .into_values()
            .collect();
        out.extend(
            self.slots
                .iter_mut()
                .filter(|(_, s)| s.due(now, cfg))
                .filter_map(|(t, s)| s.publish(t, now, ts, wall)),
        );
        // Closed before the flush so that actions it retires owe the node
        // config in this same tick; its clears still go out last.
        let cleared = self.close_cleanup(now);
        if let Some(d) = &mut self.disc {
            out.extend(d.flush(now));
        }
        out.extend(cleared);
        out
    }

    /// Window over: clear every seen retained topic of devices we no longer
    /// have, and their discovery config; retire the previous run's actions
    /// that are not current (the node config is then owed once more).
    fn close_cleanup(&mut self, now: BootTime) -> Vec<Publish> {
        let Some(stale) = self.cleanup.close(now, &self.current) else {
            return Vec::new();
        };
        let previous = self.cleanup.take_actions();
        if let Some(d) = &mut self.disc {
            let before = d.action_keys.len();
            d.action_keys
                .extend(previous.iter().map(|n| discovery::action_key(n)));
            if d.action_keys.len() != before {
                d.node_dirty = true;
            }
        }
        let mut out = Vec::new();
        for (ups, topics) in stale {
            if let Some(d) = &mut self.disc
                && let Ok(m) = discovery::removal(&d.cfg, &ups)
            {
                d.sent.remove(&m.topic);
                out.push(m);
            }
            out.extend(topics.into_iter().map(|topic| Publish {
                topic,
                payload: String::new(),
                retained: true,
                qos: Qos::AtLeastOnce,
            }));
        }
        out
    }

    /// When `tick` next has work, if ever.
    pub fn next_wake(&self) -> Option<BootTime> {
        if !self.connected {
            return None;
        }
        let slots = self.slots.values().filter_map(|s| s.wake(&self.cfg));
        let birth = self.disc.as_ref().and_then(|d| d.resend_at);
        // Flush keeps the holds untouched until the node config is out, so
        // their deadlines are no wake time before that.
        let held = self.disc.iter().filter(|d| d.node_sent()).flat_map(|d| {
            d.holding
                .values()
                .filter_map(|at| at.checked_add(DISCOVERY_HOLD))
        });
        slots
            .chain(birth)
            .chain(held)
            .chain(self.cleanup.wake())
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_types::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const TS: &str = "2026-12-09T10:15:00Z";

    fn t(ms: u64) -> BootTime {
        BootTime(Duration::from_millis(ms))
    }

    fn wall(b: BootTime) -> String {
        format!("wall-{}", b.0.as_secs())
    }

    fn plan() -> Plan {
        Plan::new(PlanConfig {
            topics: Topics::new("rack1").unwrap(),
            debounce: Duration::from_millis(500),
            heartbeat: Duration::from_secs(30),
            cleanup_window: Duration::from_secs(2),
        })
    }

    fn view(charge: i64, lifecycle: LifecycleState) -> DeviceView {
        let mut values: BTreeMap<Arc<str>, Value> = BTreeMap::new();
        values.insert(
            "battery.charge".into(),
            Value {
                v: Scalar::Int(charge),
                unit: Some(Unit::Percent),
                provenance: Provenance::Measured,
                source: "x".into(),
                inputs: BTreeMap::new(),
                ts: t(1),
            },
        );
        DeviceView {
            name: "server".into(),
            key: DeviceKey("hid:1".into()),
            lifecycle,
            snapshot: Some(Arc::new(CanonicalSnapshot {
                values,
                status: Status {
                    power: Power::OnLine,
                    flags: StatusFlags::default(),
                    unknown: StatusFlags::default(),
                },
                read_at: t(1),
            })),
            last_ok: Some(t(1)),
            profile: None,
        }
    }

    #[test]
    fn dropped_state_is_republished_on_a_later_tick() {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        let out = p.input(
            t(0),
            OutputInput::View(view(90, LifecycleState::Online)),
            TS,
            &wall,
        );
        let state = out
            .iter()
            .find(|m| m.topic.ends_with("/state"))
            .unwrap()
            .clone();
        assert!(p.on_dropped(&state));
        assert!(p.has_backlog());
        let again = p.tick(t(10), TS, &wall);
        assert!(
            again.iter().any(|m| m.topic == state.topic),
            "owed, no debounce"
        );
        assert!(!p.has_backlog());
        let ev = Publish {
            retained: false,
            topic: "rupsd/rack1/event".into(),
            ..state
        };
        assert!(!p.on_dropped(&ev));
    }

    #[test]
    fn refused_cleanup_clears_stay_owed_until_sent() {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        p.on_incoming(t(100), "rupsd/rack1/old/state", b"x", true);
        let out = p.tick(t(2_000), TS, &wall);
        let clear = out
            .iter()
            .find(|m| m.topic == "rupsd/rack1/old/state")
            .expect("cleared");
        assert!(clear.payload.is_empty());
        // The queue was full: nothing went out.
        for m in &out {
            p.on_dropped(m);
        }
        assert!(p.has_backlog());
        let again = p.tick(t(2_100), TS, &wall);
        assert!(again.iter().any(|m| m.topic == "rupsd/rack1/old/state"));
        assert!(!p.has_backlog(), "accepted this time");
        assert!(
            !p.tick(t(2_200), TS, &wall)
                .iter()
                .any(|m| m.topic == "rupsd/rack1/old/state")
        );
    }

    fn policy() -> PolicyState {
        PolicyState {
            sources: vec![],
            min_supplies: 1,
            countdown: None,
            commit: None,
            actions: vec![],
            health: BTreeMap::new(),
            hooks: Vec::new(),
            armed: false,
        }
    }

    fn feed(p: &mut Plan, now: u64, i: OutputInput) -> Vec<Publish> {
        p.input(t(now), i, TS, &wall)
    }

    fn topics_of(v: &[Publish]) -> Vec<&str> {
        v.iter().map(|p| p.topic.as_str()).collect()
    }

    fn find<'a>(v: &'a [Publish], topic: &str) -> &'a Publish {
        v.iter().find(|p| p.topic == topic).unwrap()
    }

    fn online(charge: i64) -> OutputInput {
        OutputInput::View(view(charge, LifecycleState::Online))
    }

    /// A connected plan that has published a first view and policy at t=0.
    fn primed() -> Plan {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        feed(&mut p, 0, online(100));
        feed(&mut p, 0, OutputInput::Policy(policy()));
        p
    }

    #[test]
    fn last_will_is_retained_offline_on_node_topic() {
        let w = plan().last_will();
        assert_eq!(w.topic, "rupsd/rack1/availability");
        assert_eq!(w.payload, "offline");
        assert!(w.retained);
        assert_eq!(w.qos, Qos::AtLeastOnce);
    }

    #[test]
    fn connect_publishes_node_online_retained() {
        let mut p = plan();
        let out = p.on_connect(t(0), TS, &wall);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].topic, "rupsd/rack1/availability");
        assert_eq!(out[0].payload, "online");
        assert!(out[0].retained);
    }

    #[test]
    fn first_view_publishes_availability_state_and_meta_retained() {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        let out = feed(&mut p, 0, online(100));
        assert_eq!(
            topics_of(&out),
            [
                "rupsd/rack1/server/availability",
                "rupsd/rack1/server/meta",
                "rupsd/rack1/server/state"
            ]
        );
        assert!(out.iter().all(|m| m.retained));
        assert_eq!(
            find(&out, "rupsd/rack1/server/availability").payload,
            "online"
        );
        let state: serde_json::Value =
            serde_json::from_str(&find(&out, "rupsd/rack1/server/state").payload).unwrap();
        assert_eq!(state["battery.charge"], 100);
        assert_eq!(state["v"], 1);
    }

    #[test]
    fn change_publishes_once_unchanged_publishes_nothing() {
        let mut p = primed();
        assert!(feed(&mut p, 1_000, online(100)).is_empty());
        let out = feed(&mut p, 2_000, online(99));
        assert_eq!(topics_of(&out), ["rupsd/rack1/server/state"]);
        assert!(feed(&mut p, 3_000, online(99)).is_empty());
        assert!(p.tick(t(4_000), TS, &wall).is_empty());
    }

    #[test]
    fn debounce_keeps_only_the_latest_value() {
        let mut p = primed();
        // leading edge goes out, later changes inside the window are held
        assert_eq!(feed(&mut p, 10_000, online(99)).len(), 1);
        assert!(feed(&mut p, 10_100, online(98)).is_empty());
        assert!(feed(&mut p, 10_200, online(97)).is_empty());
        assert_eq!(p.next_wake(), Some(t(10_500)));
        assert!(p.tick(t(10_400), TS, &wall).is_empty());
        let out = p.tick(t(10_500), TS, &wall);
        assert_eq!(out.len(), 1);
        let v: serde_json::Value = serde_json::from_str(&out[0].payload).unwrap();
        assert_eq!(v["battery.charge"], 97);
        assert!(p.tick(t(10_600), TS, &wall).is_empty());
    }

    #[test]
    fn change_back_inside_debounce_publishes_nothing() {
        let mut p = primed();
        feed(&mut p, 10_000, online(99));
        feed(&mut p, 10_100, online(98));
        feed(&mut p, 10_200, online(99));
        assert!(p.tick(t(10_500), TS, &wall).is_empty());
    }

    #[test]
    fn heartbeat_republishes_retained_state_with_fresh_ts() {
        let mut p = primed();
        assert!(p.tick(t(29_999), TS, &wall).is_empty());
        let out = p.tick(t(30_000), "2026-12-09T10:15:30Z", &wall);
        assert_eq!(
            topics_of(&out),
            [
                "rupsd/rack1/policy",
                "rupsd/rack1/server/meta",
                "rupsd/rack1/server/state"
            ]
        );
        assert!(out.iter().all(|m| m.retained));
        let v: serde_json::Value = serde_json::from_str(&out[2].payload).unwrap();
        assert_eq!(v["ts"], "2026-12-09T10:15:30Z");
        // next heartbeat is a full period later
        assert!(p.tick(t(59_999), TS, &wall).is_empty());
        assert_eq!(p.next_wake(), Some(t(60_000)));
    }

    #[test]
    fn comms_lost_marks_device_offline_at_once() {
        let mut p = primed();
        let out = feed(
            &mut p,
            100,
            OutputInput::View(view(100, LifecycleState::Lost)),
        );
        let a = find(&out, "rupsd/rack1/server/availability");
        assert_eq!(a.payload, "offline");
        assert!(a.retained);
        let out = feed(&mut p, 200, online(100));
        assert_eq!(
            find(&out, "rupsd/rack1/server/availability").payload,
            "online"
        );
    }

    #[test]
    fn lagged_republishes_full_policy_immediately() {
        let mut p = primed();
        let out = feed(&mut p, 100, OutputInput::Lagged(7));
        assert_eq!(topics_of(&out), ["rupsd/rack1/policy"]);
        assert!(out[0].retained);
    }

    #[test]
    fn lagged_without_policy_yet_is_empty() {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        assert!(feed(&mut p, 0, OutputInput::Lagged(1)).is_empty());
    }

    #[test]
    fn policy_change_is_published() {
        let mut p = primed();
        let mut ps = policy();
        ps.min_supplies = 2;
        let out = feed(&mut p, 5_000, OutputInput::Policy(ps));
        assert_eq!(topics_of(&out), ["rupsd/rack1/policy"]);
    }

    #[test]
    fn events_are_not_retained_and_not_deduplicated() {
        let mut p = primed();
        let mk = |scope| Event {
            name: EventName::CommsLost,
            scope,
            at: Rfc3339(TS.into()),
            payload: Default::default(),
        };
        for _ in 0..2 {
            let out = feed(
                &mut p,
                1,
                OutputInput::Event(mk(Scope::Device("server".into()))),
            );
            assert_eq!(topics_of(&out), ["rupsd/rack1/server/event"]);
            assert!(!out[0].retained);
        }
        let out = feed(&mut p, 1, OutputInput::Event(mk(Scope::Host)));
        assert_eq!(topics_of(&out), ["rupsd/rack1/event"]);
    }

    #[test]
    fn disconnected_input_is_held_then_sent_on_connect() {
        let mut p = plan();
        assert!(feed(&mut p, 0, online(100)).is_empty());
        let out = p.on_connect(t(10), TS, &wall);
        assert_eq!(out[0].topic, "rupsd/rack1/availability");
        assert_eq!(out.len(), 4);
        p.on_disconnect();
        assert!(feed(&mut p, 20, online(50)).is_empty());
        assert!(p.tick(t(100_000), TS, &wall).is_empty());
        assert_eq!(p.next_wake(), None);
        let out = p.on_connect(t(200_000), TS, &wall);
        let s: serde_json::Value =
            serde_json::from_str(&find(&out, "rupsd/rack1/server/state").payload).unwrap();
        assert_eq!(s["battery.charge"], 50);
    }

    #[test]
    fn meta_extra_flows_into_meta() {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        p.set_meta_extra(
            "server",
            MetaExtra {
                profile_version: Some(3),
                ..Default::default()
            },
        );
        let out = feed(&mut p, 0, online(100));
        let m: serde_json::Value =
            serde_json::from_str(&find(&out, "rupsd/rack1/server/meta").payload).unwrap();
        assert_eq!(m["profile_version"], 3);
    }

    #[test]
    fn value_timestamp_alone_does_not_republish_meta() {
        let mut p = primed();
        let mut v = view(100, LifecycleState::Online);
        let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
        for val in snap.values.values_mut() {
            val.ts = t(9_000);
        }
        v.snapshot = Some(Arc::new(snap));
        assert!(feed(&mut p, 5_000, OutputInput::View(v)).is_empty());
        assert!(p.tick(t(6_000), TS, &wall).is_empty());
    }

    // ---- heartbeat ----

    #[test]
    fn heartbeat_does_not_republish_availability() {
        let mut p = primed();
        let out = p.tick(t(30_000), TS, &wall);
        assert!(!topics_of(&out).contains(&"rupsd/rack1/server/availability"));
        assert!(!topics_of(&out).contains(&"rupsd/rack1/availability"));
    }

    #[test]
    fn debounced_change_and_heartbeat_do_not_double_publish() {
        let mut p = primed();
        // burst right before the heartbeat is due collapses into one state
        assert_eq!(feed(&mut p, 29_000, online(99)).len(), 1);
        assert!(feed(&mut p, 29_100, online(98)).is_empty());
        let out = p.tick(t(29_500), TS, &wall);
        assert_eq!(topics_of(&out), ["rupsd/rack1/server/state"]);
        // the heartbeat of the others still comes, state waits a full period
        let out = p.tick(t(30_000), TS, &wall);
        assert_eq!(
            topics_of(&out),
            ["rupsd/rack1/policy", "rupsd/rack1/server/meta"]
        );
        assert_eq!(p.next_wake(), Some(t(59_500)));
    }

    #[test]
    fn change_after_heartbeat_is_still_debounced() {
        let mut p = primed();
        p.tick(t(30_000), TS, &wall);
        assert!(feed(&mut p, 30_100, online(99)).is_empty());
        assert!(feed(&mut p, 30_200, online(98)).is_empty());
        let out = p.tick(t(30_500), TS, &wall);
        assert_eq!(topics_of(&out), ["rupsd/rack1/server/state"]);
    }

    // ---- retained cleanup ----

    fn open_cleanup(devices: &[&str]) -> Plan {
        let mut p = plan();
        p.set_devices(devices.iter().copied());
        p.on_connect(t(0), TS, &wall);
        p
    }

    fn incoming(p: &mut Plan, now: u64, topic: &str) {
        p.on_incoming(t(now), topic, b"x", true);
    }

    fn empties(v: &[Publish]) -> Vec<&str> {
        for m in v {
            let discovery = m.topic.starts_with("homeassistant/");
            assert!(m.payload.is_empty(), "{}", m.topic);
            assert_eq!(m.retained, !discovery, "{}", m.topic);
        }
        topics_of(v)
    }

    #[test]
    fn connect_asks_for_the_node_subscription_once() {
        let mut p = open_cleanup(&["server"]);
        assert_eq!(p.take_subscription().as_deref(), Some("rupsd/rack1/#"));
        assert_eq!(p.take_subscription(), None);
        assert_eq!(p.take_unsubscription(), None);
    }

    #[test]
    fn stale_device_is_cleared_when_the_window_closes() {
        let mut p = open_cleanup(&["server"]);
        p.take_subscription();
        incoming(&mut p, 100, "rupsd/rack1/old/state");
        incoming(&mut p, 100, "rupsd/rack1/old/meta");
        incoming(&mut p, 100, "rupsd/rack1/old/availability");
        assert_eq!(p.next_wake(), Some(t(2_000)));
        assert!(p.tick(t(1_999), TS, &wall).is_empty());
        assert_eq!(p.take_unsubscription(), None);
        let out = p.tick(t(2_000), TS, &wall);
        assert_eq!(
            empties(&out),
            [
                "rupsd/rack1/old/availability",
                "rupsd/rack1/old/meta",
                "rupsd/rack1/old/state"
            ]
        );
        assert_eq!(p.take_unsubscription().as_deref(), Some("rupsd/rack1/#"));
        assert_eq!(p.take_unsubscription(), None);
        assert!(p.tick(t(9_000), TS, &wall).is_empty());
    }

    #[test]
    fn current_device_is_kept_even_if_silent() {
        let mut p = open_cleanup(&["server", "quiet"]);
        incoming(&mut p, 10, "rupsd/rack1/server/state");
        incoming(&mut p, 10, "rupsd/rack1/quiet/meta");
        assert!(p.tick(t(2_000), TS, &wall).is_empty());
    }

    #[test]
    fn host_topics_are_never_cleared() {
        let mut p = open_cleanup(&["server"]);
        for t in [
            "rupsd/rack1/availability",
            "rupsd/rack1/policy",
            "rupsd/rack1/event",
            "rupsd/rack1/cmd/x",
            "rupsd/rack1/set/x",
            "rupsd/rack1/result",
        ] {
            incoming(&mut p, 10, t);
        }
        assert!(p.tick(t(2_000), TS, &wall).is_empty());
    }

    #[test]
    fn foreign_and_odd_topics_are_ignored() {
        let mut p = open_cleanup(&["server"]);
        for t in [
            "rupsd/rack2/old/state",
            "rupsd/rack10/old/state",
            "rupsd/rack1",
            "rupsd/rack1/",
            "rupsd/rack1/Bad Name/state",
            "rupsd/rack1/old",
            "other/rack1/old/state",
            "homeassistant/device/rupsd_rack1_old/config",
        ] {
            incoming(&mut p, 10, t);
        }
        assert!(p.tick(t(2_000), TS, &wall).is_empty());
    }

    #[test]
    fn non_retained_messages_are_ignored() {
        let mut p = open_cleanup(&["server"]);
        p.on_incoming(t(10), "rupsd/rack1/old/state", b"x", false);
        assert!(p.tick(t(2_000), TS, &wall).is_empty());
    }

    #[test]
    fn device_added_mid_window_is_kept() {
        let mut p = open_cleanup(&["server"]);
        incoming(&mut p, 10, "rupsd/rack1/late/state");
        incoming(&mut p, 10, "rupsd/rack1/old/state");
        let mut v = view(1, LifecycleState::Online);
        v.name = "late".into();
        feed(&mut p, 500, OutputInput::View(v));
        let out = p.tick(t(2_000), TS, &wall);
        assert_eq!(empties(&out), ["rupsd/rack1/old/state"]);
    }

    #[test]
    fn nothing_before_the_window_and_nothing_after_unsubscribe() {
        let mut p = open_cleanup(&["server"]);
        incoming(&mut p, 10, "rupsd/rack1/old/state");
        let early = p.tick(t(1_000), TS, &wall);
        assert!(early.is_empty());
        assert_eq!(p.take_unsubscription(), None);
        p.tick(t(2_000), TS, &wall);
        // a straggler after the window is not cleared
        incoming(&mut p, 2_100, "rupsd/rack1/old2/state");
        assert!(p.tick(t(5_000), TS, &wall).is_empty());
    }

    #[test]
    fn stale_discovery_config_is_removed_too() {
        let mut p = open_cleanup(&["server"]);
        p.enable_discovery(DiscoveryConfig {
            topics: Topics::new("rack1").unwrap(),
            entity_prefix: None,
            heartbeat: Duration::from_secs(30),
        });
        incoming(&mut p, 10, "rupsd/rack1/old/state");
        let out = p.tick(t(2_000), TS, &wall);
        assert_eq!(
            empties(&out),
            [
                "homeassistant/device/rupsd_rack1_old/config",
                "rupsd/rack1/old/state"
            ]
        );
    }

    #[test]
    fn renamed_device_old_name_cleared_new_published() {
        let mut p = plan();
        p.enable_discovery(DiscoveryConfig {
            topics: Topics::new("rack1").unwrap(),
            entity_prefix: None,
            heartbeat: Duration::from_secs(30),
        });
        p.set_devices(["new"]);
        p.on_connect(t(0), TS, &wall);
        for topic in ["availability", "state", "meta"] {
            incoming(&mut p, 5, &format!("rupsd/rack1/server/{topic}"));
        }
        let mut v = view(100, LifecycleState::Online);
        v.name = "new".into();
        let out = feed(&mut p, 10, OutputInput::View(v));
        assert!(topics_of(&out).contains(&"rupsd/rack1/new/state"));
        let out = p.tick(t(2_000), TS, &wall);
        assert_eq!(
            empties(&out),
            [
                "homeassistant/device/rupsd_rack1_server/config",
                "rupsd/rack1/server/availability",
                "rupsd/rack1/server/meta",
                "rupsd/rack1/server/state"
            ]
        );
    }

    #[test]
    fn known_name_that_never_sends_a_view_is_kept() {
        let mut p = open_cleanup(&["server", "slow"]);
        incoming(&mut p, 10, "rupsd/rack1/slow/state");
        incoming(&mut p, 10, "rupsd/rack1/slow/meta");
        assert!(p.tick(t(2_000), TS, &wall).is_empty());
        assert!(p.tick(t(60_000), TS, &wall).is_empty());
    }

    #[test]
    fn reconnect_mid_window_resubscribes_and_restarts_the_deadline() {
        let mut p = open_cleanup(&["server"]);
        assert!(p.take_subscription().is_some());
        incoming(&mut p, 100, "rupsd/rack1/old/state");
        p.on_disconnect();
        p.on_connect(t(1_500), TS, &wall);
        assert_eq!(p.take_subscription().as_deref(), Some("rupsd/rack1/#"));
        assert_eq!(p.next_wake(), Some(t(3_500)));
        // the first deadline passes without closing the window
        assert!(p.tick(t(2_000), TS, &wall).is_empty());
        assert_eq!(p.take_unsubscription(), None);
        let out = p.tick(t(3_500), TS, &wall);
        assert_eq!(empties(&out), ["rupsd/rack1/old/state"]);
    }

    #[test]
    fn message_at_the_deadline_is_ignored() {
        // Intended: the window is [start, start + window). A retained
        // message at or after the deadline is a straggler even if the tick
        // that closes the window has not run yet; it is not cleared.
        let mut p = open_cleanup(&["server"]);
        incoming(&mut p, 1_999, "rupsd/rack1/old/state");
        incoming(&mut p, 2_000, "rupsd/rack1/late/state");
        incoming(&mut p, 2_001, "rupsd/rack1/late2/state");
        let out = p.tick(t(2_000), TS, &wall);
        assert_eq!(empties(&out), ["rupsd/rack1/old/state"]);
    }

    #[test]
    fn invalid_ups_name_is_ignored() {
        let mut p = plan();
        p.on_connect(t(0), TS, &wall);
        let mut v = view(1, LifecycleState::Online);
        v.name = "Bad Name".into();
        assert!(feed(&mut p, 0, OutputInput::View(v)).is_empty());
    }
}
