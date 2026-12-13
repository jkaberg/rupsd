//! Events.
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// RFC 3339 timestamp, kept as the string that goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Rfc3339(pub String);

/// Event name, one variant per row of the events table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventName {
    DeviceAdded,
    DeviceRemoved,
    CommsLost,
    CommsRestored,
    NeedsIntervention,
    ConfigInvalid,
    DeviceConfigInvalid,
    DeviceCommand,
    SelfTestStarted,
    SelfTestFinished,
    NoSource,
    NoTrigger,
    ProfileTie,
    OnBattery,
    OutageConfirmed,
    OnLine,
    LowBattery,
    SourceCritical,
    ShutdownPending,
    ShutdownCancelled,
    ShutdownCommitted,
    ActionAttemptFailed,
    ActionCheckFailed,
    ActionCheckPassed,
    ActionDone,
    PreviousBootShutdown,
    StateFileCorrupt,
    StateWriteFailed,
    StateFileNewer,
    HookFinished,
    HostResumed,
}

impl EventName {
    /// Every event name, in table order.
    pub const ALL: [EventName; 31] = [
        EventName::DeviceAdded,
        EventName::DeviceRemoved,
        EventName::CommsLost,
        EventName::CommsRestored,
        EventName::NeedsIntervention,
        EventName::ConfigInvalid,
        EventName::DeviceConfigInvalid,
        EventName::DeviceCommand,
        EventName::SelfTestStarted,
        EventName::SelfTestFinished,
        EventName::NoSource,
        EventName::NoTrigger,
        EventName::ProfileTie,
        EventName::OnBattery,
        EventName::OutageConfirmed,
        EventName::OnLine,
        EventName::LowBattery,
        EventName::SourceCritical,
        EventName::ShutdownPending,
        EventName::ShutdownCancelled,
        EventName::ShutdownCommitted,
        EventName::ActionAttemptFailed,
        EventName::ActionCheckFailed,
        EventName::ActionCheckPassed,
        EventName::ActionDone,
        EventName::PreviousBootShutdown,
        EventName::StateFileCorrupt,
        EventName::StateWriteFailed,
        EventName::StateFileNewer,
        EventName::HookFinished,
        EventName::HostResumed,
    ];

    /// The wire name, exactly as in the table.
    pub fn as_str(self) -> &'static str {
        match self {
            EventName::DeviceAdded => "device_added",
            EventName::DeviceRemoved => "device_removed",
            EventName::CommsLost => "comms_lost",
            EventName::CommsRestored => "comms_restored",
            EventName::NeedsIntervention => "needs_intervention",
            EventName::ConfigInvalid => "config_invalid",
            EventName::DeviceConfigInvalid => "device_config_invalid",
            EventName::DeviceCommand => "device_command",
            EventName::SelfTestStarted => "self_test_started",
            EventName::SelfTestFinished => "self_test_finished",
            EventName::NoSource => "no_source",
            EventName::NoTrigger => "no_trigger",
            EventName::ProfileTie => "profile_tie",
            EventName::OnBattery => "on_battery",
            EventName::OutageConfirmed => "outage_confirmed",
            EventName::OnLine => "on_line",
            EventName::LowBattery => "low_battery",
            EventName::SourceCritical => "source_critical",
            EventName::ShutdownPending => "shutdown_pending",
            EventName::ShutdownCancelled => "shutdown_cancelled",
            EventName::ShutdownCommitted => "shutdown_committed",
            EventName::ActionAttemptFailed => "action_attempt_failed",
            EventName::ActionCheckFailed => "action_check_failed",
            EventName::ActionCheckPassed => "action_check_passed",
            EventName::ActionDone => "action_done",
            EventName::PreviousBootShutdown => "previous_boot_shutdown",
            EventName::StateFileCorrupt => "state_file_corrupt",
            EventName::StateWriteFailed => "state_write_failed",
            EventName::StateFileNewer => "state_file_newer",
            EventName::HookFinished => "hook_finished",
            EventName::HostResumed => "host_resumed",
        }
    }
}

/// Event scope: per device or host-wide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Device(Arc<str>),
    Host,
}

/// A published event.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub name: EventName,
    pub scope: Scope,
    pub at: Rfc3339,
    pub payload: serde_json::Map<String, serde_json::Value>,
}

impl Event {
    /// The flat wire object: `{"v","ts","event","ups"?,
    /// ...payload}`. `ups` is set for device scope only; the envelope and
    /// event keys win over same-named payload fields.
    pub fn to_wire(&self, ts: &str) -> serde_json::Map<String, serde_json::Value> {
        use serde_json::Value;
        let mut m = self.payload.clone();
        m.insert("v".into(), Value::from(1));
        m.insert("ts".into(), Value::from(ts));
        m.insert("event".into(), Value::from(self.name.as_str()));
        match &self.scope {
            Scope::Device(ups) => {
                m.insert("ups".into(), Value::from(&**ups));
            }
            Scope::Host => {
                m.remove("ups");
            }
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn outage() -> Event {
        let payload = serde_json::json!({"on_battery_for_s":5,"charge":98,"runtime":1180});
        Event {
            name: EventName::OutageConfirmed,
            scope: Scope::Device("server".into()),
            at: Rfc3339("2026-12-09T10:20:03Z".into()),
            payload: payload.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn wire_matches_contract_example() {
        let want = serde_json::json!({"v":1,"ts":"2026-12-09T10:20:03Z",
          "event":"outage_confirmed","ups":"server",
          "on_battery_for_s":5,"charge":98,"runtime":1180});
        let got = serde_json::Value::Object(outage().to_wire("2026-12-09T10:20:03Z"));
        assert_eq!(got, want);
    }

    #[test]
    fn host_scope_has_no_ups() {
        let mut e = outage();
        e.scope = Scope::Host;
        e.payload.insert("ups".into(), "x".into());
        let w = e.to_wire("t");
        assert!(!w.contains_key("ups"));
        assert_eq!(w["event"], "outage_confirmed");
        assert_eq!(w["v"], 1);
    }

    #[test]
    fn names_round_trip() {
        for n in EventName::ALL {
            let s = serde_json::to_string(&n).unwrap();
            assert_eq!(s, format!("\"{}\"", n.as_str()));
            assert_eq!(serde_json::from_str::<EventName>(&s).unwrap(), n);
        }
    }

    #[test]
    fn all_matches_events_table() {
        let doc = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/reference.md"
        ))
        .unwrap();
        let sec = doc
            .split("## Events")
            .nth(1)
            .unwrap()
            .split("\n## ")
            .next()
            .unwrap();
        let table: BTreeSet<String> = sec
            .lines()
            .filter_map(|l| {
                l.strip_prefix("| `")?
                    .split("` |")
                    .next()
                    .map(str::to_owned)
            })
            .collect();
        let code: BTreeSet<String> = EventName::ALL
            .iter()
            .map(|n| n.as_str().to_owned())
            .collect();
        assert!(!table.is_empty());
        assert_eq!(table, code);
        assert_eq!(EventName::ALL.len(), code.len());
    }
}
