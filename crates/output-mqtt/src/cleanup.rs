//! Startup retained cleanup: a pure collector. It sees
//! the retained messages under `rupsd/<node>/#` for a window, then names the
//! topics of devices that are no longer current, and the actions the
//! retained policy names. No clock, no I/O.
use crate::topics::Topics;
use rupsd_types::BootTime;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// First path segments that are host scope, never a device name.
const HOST_SEGMENTS: [&str; 6] = ["availability", "policy", "event", "cmd", "set", "result"];

#[derive(Debug)]
pub(crate) struct Cleanup {
    topics: Topics,
    window: Duration,
    /// Window end; `None` before the first connect.
    ends: Option<BootTime>,
    done: bool,
    subscribe: bool,
    unsubscribe: bool,
    /// Retained topics seen per device name.
    seen: BTreeMap<String, BTreeSet<String>>,
    /// Action names in the retained policy payload.
    actions: BTreeSet<String>,
}

impl Cleanup {
    pub(crate) fn new(topics: Topics, window: Duration) -> Cleanup {
        Cleanup {
            topics,
            window,
            ends: None,
            done: false,
            subscribe: false,
            unsubscribe: false,
            seen: BTreeMap::new(),
            actions: BTreeSet::new(),
        }
    }

    pub(crate) fn filter(&self) -> String {
        format!("rupsd/{}/#", self.topics.node())
    }

    /// (Re)start the window; a no-op once the cleanup has finished.
    pub(crate) fn start(&mut self, now: BootTime) {
        if self.done {
            return;
        }
        self.ends = Some(now.checked_add(self.window).unwrap_or(now));
        self.subscribe = true;
    }

    pub(crate) fn take_subscribe(&mut self) -> Option<String> {
        std::mem::take(&mut self.subscribe).then(|| self.filter())
    }

    pub(crate) fn take_unsubscribe(&mut self) -> Option<String> {
        std::mem::take(&mut self.unsubscribe).then(|| self.filter())
    }

    /// When the window closes, while it is open.
    pub(crate) fn wake(&self) -> Option<BootTime> {
        self.ends.filter(|_| !self.done)
    }

    /// Messages at or after the deadline are stragglers and are ignored,
    /// even if the closing tick has not run yet.
    pub(crate) fn incoming(&mut self, now: BootTime, topic: &str, payload: &[u8], retained: bool) {
        if !retained || self.done || self.ends.is_none_or(|end| now >= end) {
            return;
        }
        let Some(rest) = topic.strip_prefix(&format!("rupsd/{}/", self.topics.node())) else {
            return;
        };
        if rest == "policy" {
            self.actions.extend(action_names(payload));
            return;
        }
        let Some((ups, tail)) = rest.split_once('/') else {
            return;
        };
        if tail.is_empty() || HOST_SEGMENTS.contains(&ups) || self.topics.device(ups).is_err() {
            return;
        }
        self.seen
            .entry(ups.to_owned())
            .or_default()
            .insert(topic.to_owned());
    }

    /// At the window end: the stale devices with their seen topics, once.
    pub(crate) fn close(
        &mut self,
        now: BootTime,
        current: &BTreeSet<String>,
    ) -> Option<BTreeMap<String, BTreeSet<String>>> {
        if self.done || self.ends.is_none_or(|end| now < end) {
            return None;
        }
        self.done = true;
        self.unsubscribe = true;
        let mut seen = std::mem::take(&mut self.seen);
        seen.retain(|ups, _| !current.contains(ups));
        Some(seen)
    }

    /// Action names of the retained policy seen in the window (the previous
    /// run's actions), once.
    pub(crate) fn take_actions(&mut self) -> BTreeSet<String> {
        std::mem::take(&mut self.actions)
    }
}

/// `actions[].name` of a policy payload; anything that does not parse
/// yields nothing.
fn action_names(payload: &[u8]) -> Vec<String> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return Vec::new();
    };
    v.get("actions")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("name")?.as_str().map(str::to_owned))
        .collect()
}
