//! Device commands over MQTT: the pure admission
//! gate in front of the request seam. No clock, no I/O: the caller passes
//! the monotonic and the wall time. The nonce is replay protection, not
//! authentication; the broker ACL is the authentication.
use rupsd_types::request::RequestPort;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use tokio::sync::watch;

/// A request is valid for this long around "now" (seconds).
pub const WINDOW_SECS: i64 = 30;
/// Largest `cmd` payload taken (bytes).
pub const MAX_PAYLOAD: usize = 1024;
/// Most commands a device takes from MQTT in [`BURST_WINDOW_SECS`].
pub const BURST: usize = 5;
pub const BURST_WINDOW_SECS: u64 = 60;
/// Longest `id` taken.
const MAX_ID: usize = 64;

/// What the adapter needs to take commands: the seam, the opt-in list and
/// the commands each device's gate accepts (for the buttons).
pub struct CommandIo {
    pub port: Arc<dyn RequestPort>,
    /// `outputs.mqtt.commands`; empty means commands are off.
    pub opt_in: Vec<String>,
    /// Device name to the commands its gate would accept now.
    pub accepted: watch::Receiver<BTreeMap<String, BTreeSet<String>>>,
    /// The MQTT client id, the label of every request.
    pub label: String,
    /// The live wall clock in Unix seconds, read when a message arrives
    /// (a host may start before its clock is set).
    pub wall: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl std::fmt::Debug for CommandIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandIo")
            .field("opt_in", &self.opt_in)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// How long the adapter waits for the daemon's answer to one command.
pub const REPLY_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// The reason code of a refusal, as the wire spells it.
pub fn reason_code(r: rupsd_types::request::RefuseReason) -> &'static str {
    use rupsd_types::request::RefuseReason as R;
    match r {
        R::Unsupported => "unsupported",
        R::NotAuthorised => "not_authorised",
        R::UnknownDevice => "no_such_device",
        R::UnknownCommand => "unknown_command",
        R::Busy => "busy",
        R::NotOffered => "not_offered",
        R::DeviceOffline => "device_offline",
        R::NotSent => "not_sent",
        R::OutcomeUnknown => "outcome_unknown",
        R::OnBattery => "on_battery",
        R::NoRuntime => "no_runtime",
        R::InProgress => "in_progress",
        R::DailyLimit => "daily_limit",
        R::ShutdownInProgress => "shutdown_in_progress",
    }
}

/// What came in.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// The JSON request on `cmd`.
    Cmd(&'a [u8]),
    /// A button press on `press/<command>`: the payload is ignored.
    Press(&'a str),
}

/// A request that passed the gate and may go to the seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub id: String,
    pub command: String,
}

/// A request turned away before it reached the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub id: Option<String>,
    pub command: Option<String>,
    pub reason: &'static str,
    /// False when this device has used its budget of answers: drop it.
    pub answer: bool,
}

#[derive(Debug, Default)]
struct DeviceState {
    /// Ids seen with the monotonic second they were seen.
    ids: VecDeque<(String, u64)>,
    in_flight: bool,
    /// Monotonic seconds of the commands let through lately.
    recent: VecDeque<u64>,
    /// Monotonic seconds of the rejections answered lately.
    answered: VecDeque<u64>,
}

/// Admission state of every device.
#[derive(Debug)]
pub struct CommandGate {
    opt_in: Vec<String>,
    devices: BTreeMap<String, DeviceState>,
    presses: u64,
    suppressed: u64,
    /// The last command's monotonic and wall time.
    last_seen: Option<(u64, i64)>,
    /// Commands wait until this monotonic second after a clock step.
    blocked_until: u64,
    notice: Option<(i64, i64)>,
}

impl CommandGate {
    pub fn new(opt_in: Vec<String>) -> CommandGate {
        CommandGate {
            opt_in,
            devices: BTreeMap::new(),
            presses: 0,
            suppressed: 0,
            last_seen: None,
            blocked_until: 0,
            notice: None,
        }
    }

    pub fn opt_in(&self) -> &[String] {
        &self.opt_in
    }

    /// Check one inbound message. `mono` is monotonic seconds, `wall` the
    /// live Unix time in seconds. The device must be a known one: the
    /// caller drops messages for any other name before this.
    pub fn admit(
        &mut self,
        device: &str,
        src: Source<'_>,
        retained: bool,
        mono: u64,
        wall: i64,
    ) -> Result<Admitted, Rejected> {
        if matches!(src, Source::Cmd(_)) {
            self.observe_clock(mono, wall);
        }
        let mut r = self.admit_inner(device, src, retained, mono, wall);
        if let Err(rej) = &mut r {
            let st = self.devices.entry(device.to_owned()).or_default();
            st.answered
                .retain(|seen| mono.saturating_sub(*seen) < BURST_WINDOW_SECS);
            if st.answered.len() >= BURST {
                rej.answer = false;
                self.suppressed += 1;
            } else {
                st.answered.push_back(mono);
            }
        }
        r
    }

    /// A wall clock that is behind what the monotonic clock says it should
    /// be by more than the window has been stepped back: a captured message
    /// would look fresh again, so commands wait one window.
    fn observe_clock(&mut self, mono: u64, wall: i64) {
        if let Some((m, w)) = self.last_seen {
            let expected = w.saturating_add(i64::try_from(mono.saturating_sub(m)).unwrap_or(0));
            if wall < expected.saturating_sub(WINDOW_SECS) {
                self.blocked_until = mono + WINDOW_SECS.unsigned_abs();
                self.notice = Some((expected, wall));
            }
        }
        self.last_seen = Some((mono, wall));
    }

    fn admit_inner(
        &mut self,
        device: &str,
        src: Source<'_>,
        retained: bool,
        mono: u64,
        wall: i64,
    ) -> Result<Admitted, Rejected> {
        let rej = |id: Option<&str>, command: Option<&str>, reason| Rejected {
            id: id.map(str::to_owned),
            command: command.map(str::to_owned),
            reason,
            answer: true,
        };
        let (id, command, sent_at) = match src {
            Source::Cmd(payload) => {
                if retained {
                    return Err(rej(None, None, "retained"));
                }
                if payload.len() > MAX_PAYLOAD {
                    return Err(rej(None, None, "too_large"));
                }
                let Ok(serde_json::Value::Object(m)) = serde_json::from_slice(payload) else {
                    return Err(rej(None, None, "malformed"));
                };
                let field = |k: &str| m.get(k).and_then(serde_json::Value::as_str);
                let id = field("id").filter(|i| !i.is_empty() && i.len() <= MAX_ID);
                let command = field("command");
                let (Some(id), Some(command), Some(ts)) = (id, command, field("ts")) else {
                    return Err(rej(id, command, "malformed"));
                };
                let Some(sent) = parse_rfc3339(ts) else {
                    return Err(rej(Some(id), Some(command), "malformed"));
                };
                (id.to_owned(), command.to_owned(), Some(sent))
            }
            Source::Press(command) => {
                self.presses += 1;
                let id = format!("press-{}", self.presses);
                if retained {
                    return Err(rej(Some(&id), Some(command), "retained"));
                }
                (id, command.to_owned(), None)
            }
        };
        let (i, c) = (Some(id.as_str()), Some(command.as_str()));
        if !rupsd_types::command::COMMAND_NAMES.contains(&command.as_str()) {
            return Err(rej(i, c, "unknown_command"));
        }
        if !self.opt_in.contains(&command) {
            return Err(rej(i, c, "not_enabled"));
        }
        if sent_at.is_some() && mono < self.blocked_until {
            return Err(rej(i, c, "clock_changed"));
        }
        if let Some(sent) = sent_at
            && sent.abs_diff(wall) > WINDOW_SECS.unsigned_abs()
        {
            return Err(rej(i, c, "expired"));
        }
        let st = self.devices.entry(device.to_owned()).or_default();
        // An id is remembered for twice the window: a message stamped at
        // the far edge stays valid for that long.
        let keep = 2 * WINDOW_SECS.unsigned_abs();
        st.ids
            .retain(|(_, seen)| mono.saturating_sub(*seen) <= keep);
        st.recent
            .retain(|seen| mono.saturating_sub(*seen) < BURST_WINDOW_SECS);
        if sent_at.is_some() && st.ids.iter().any(|(k, _)| *k == id) {
            return Err(rej(i, c, "replayed"));
        }
        if st.in_flight || st.recent.len() >= BURST {
            return Err(rej(i, c, "busy"));
        }
        st.in_flight = true;
        st.recent.push_back(mono);
        if sent_at.is_some() {
            if st.ids.len() >= 64 {
                st.ids.pop_front();
            }
            st.ids.push_back((id.clone(), mono));
        }
        Ok(Admitted { id, command })
    }

    /// Rejections dropped without an answer, for the device budgets.
    pub fn suppressed(&self) -> u64 {
        self.suppressed
    }

    /// Set once when the wall clock was seen to step back: (expected, seen).
    pub fn take_clock_notice(&mut self) -> Option<(i64, i64)> {
        self.notice.take()
    }

    /// The command in flight on `device` has an answer.
    pub fn finish(&mut self, device: &str) {
        if let Some(d) = self.devices.get_mut(device) {
            d.in_flight = false;
        }
    }
}

/// Unix seconds of an RFC 3339 time (`Z` or an offset, optional fraction).
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from + len)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| part.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
    };
    let sep = |at: usize, c: u8| (b.get(at) == Some(&c)).then_some(());
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    sep(4, b'-')?;
    sep(7, b'-')?;
    sep(10, b'T')?;
    let (h, mi, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    sep(13, b':')?;
    sep(16, b':')?;
    let mut at = 19;
    if b.get(at) == Some(&b'.') {
        at += 1;
        let start = at;
        while b.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == start {
            return None;
        }
    }
    let offset = match b.get(at)? {
        b'Z' | b'z' if at + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if at + 6 == b.len() => {
            sep(at + 3, b':')?;
            let (oh, om) = (num(at + 1, 2)?, num(at + 4, 2)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let secs = oh * 3600 + om * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mdays = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=12).contains(&mo) || d < 1 || d > mdays[usize::try_from(mo - 1).ok()?] {
        return None;
    }
    if h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // Days from civil (Hinnant).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + sec - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2027-01-15T08:00:00Z.
    const NOW: i64 = 1_800_000_000;

    fn ts(wall: i64) -> String {
        let d = wall - NOW;
        let (h, m, sec) = (
            d.div_euclid(3600),
            d.rem_euclid(3600) / 60,
            d.rem_euclid(60),
        );
        format!("2027-01-15T{:02}:{m:02}:{sec:02}Z", 8 + h)
    }

    fn body(cmd: &str, id: &str, wall: i64) -> Vec<u8> {
        format!(r#"{{"command":"{cmd}","id":"{id}","ts":"{}"}}"#, ts(wall)).into_bytes()
    }

    fn gate() -> CommandGate {
        CommandGate::new(vec!["beeper.mute".into(), "test.battery.stop".into()])
    }

    fn reason(r: Result<Admitted, Rejected>) -> &'static str {
        r.unwrap_err().reason
    }

    #[test]
    fn rfc3339_parses_z_offsets_and_fractions() {
        assert_eq!(parse_rfc3339("2027-01-15T08:00:00Z"), Some(NOW));
        assert_eq!(parse_rfc3339("2027-01-15T08:00:00.250Z"), Some(NOW));
        assert_eq!(parse_rfc3339("2027-01-15T10:00:00+02:00"), Some(NOW));
        assert_eq!(parse_rfc3339("2027-01-15T07:30:00-00:30"), Some(NOW));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2028-02-29T00:00:00Z"), Some(1_835_395_200));
        for bad in [
            "",
            "yesterday",
            "2027-13-15T08:00:00Z",
            "2027-01-15 08:00:00Z",
            "2027-01-15T08:00:00",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_good_command_is_admitted() {
        let mut g = gate();
        let b = body("beeper.mute", "n1", NOW);
        let got = g.admit("ups", Source::Cmd(&b), false, 0, NOW).unwrap();
        assert_eq!(
            got,
            Admitted {
                id: "n1".into(),
                command: "beeper.mute".into()
            }
        );
    }

    #[test]
    fn each_rejection_has_its_reason() {
        let mut g = gate();
        let mut r = |src: Source<'_>, retained: bool| g.admit("ups", src, retained, 0, NOW);
        let b = body("beeper.mute", "a", NOW);
        assert_eq!(reason(r(Source::Cmd(&b), true)), "retained");
        assert_eq!(reason(r(Source::Cmd(b"{nope"), false)), "malformed");
        let no_id = br#"{"command":"beeper.mute"}"#;
        assert_eq!(reason(r(Source::Cmd(no_id), false)), "malformed");
        let big = vec![b' '; MAX_PAYLOAD + 1];
        assert_eq!(reason(r(Source::Cmd(&big), false)), "too_large");
        let b = body("poweroff", "b", NOW);
        assert_eq!(reason(r(Source::Cmd(&b), false)), "unknown_command");
        let b = body("beeper.enable", "c", NOW);
        assert_eq!(reason(r(Source::Cmd(&b), false)), "not_enabled");
        let b = body("beeper.mute", "d", NOW - 31);
        assert_eq!(reason(r(Source::Cmd(&b), false)), "expired");
        let b = body("beeper.mute", "e", NOW + 31);
        assert_eq!(reason(r(Source::Cmd(&b), false)), "expired");
        let bad_ts = br#"{"command":"beeper.mute","id":"f","ts":"soon"}"#;
        assert_eq!(reason(r(Source::Cmd(bad_ts), false)), "malformed");
    }

    #[test]
    fn a_rejection_carries_the_id_and_command_when_they_parsed() {
        let mut g = gate();
        let b = body("beeper.mute", "zz", NOW - 99);
        let e = g.admit("ups", Source::Cmd(&b), false, 0, NOW).unwrap_err();
        assert_eq!(e.id.as_deref(), Some("zz"));
        assert_eq!(e.command.as_deref(), Some("beeper.mute"));
    }

    #[test]
    fn a_replayed_id_is_refused_inside_the_window_and_forgotten_after() {
        let mut g = gate();
        let b = body("beeper.mute", "same", NOW);
        g.admit("ups", Source::Cmd(&b), false, 0, NOW).unwrap();
        g.finish("ups");
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 10, NOW + 10)),
            "replayed"
        );
        // Another device has its own ring.
        g.admit("other", Source::Cmd(&b), false, 10, NOW + 10)
            .unwrap();
        // After the window the old message is expired anyway, and a fresh
        // message with the same id is a new request.
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 70, NOW + 70)),
            "expired"
        );
        let fresh = body("beeper.mute", "same", NOW + 70);
        g.admit("ups", Source::Cmd(&fresh), false, 70, NOW + 70)
            .unwrap();
    }

    #[test]
    fn the_id_ring_is_bounded() {
        let mut g = CommandGate::new(vec!["beeper.mute".into()]);
        for i in 0..500u64 {
            let b = body("beeper.mute", &format!("id{i}"), NOW);
            let _ = g.admit("ups", Source::Cmd(&b), false, i / 100, NOW);
            g.finish("ups");
        }
        assert!(g.devices["ups"].ids.len() <= 64);
    }

    #[test]
    fn one_in_flight_and_a_burst_cap_per_device() {
        let mut g = gate();
        let b = body("beeper.mute", "a", NOW);
        g.admit("ups", Source::Cmd(&b), false, 0, NOW).unwrap();
        // Still in flight.
        let b = body("beeper.mute", "b", NOW);
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 1, NOW)),
            "busy"
        );
        // Other devices are unaffected.
        let b = body("beeper.mute", "c", NOW);
        g.admit("other", Source::Cmd(&b), false, 1, NOW).unwrap();
        g.finish("ups");
        for i in 0..4 {
            let b = body("beeper.mute", &format!("x{i}"), NOW);
            g.admit("ups", Source::Cmd(&b), false, 2, NOW).unwrap();
            g.finish("ups");
        }
        // Five in the minute: the sixth is over the cap.
        let b = body("beeper.mute", "y", NOW);
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 3, NOW)),
            "busy"
        );
        // A minute later the cap has room again.
        let b = body("beeper.mute", "z", NOW + 61);
        g.admit("ups", Source::Cmd(&b), false, 64, NOW + 61)
            .unwrap();
    }

    #[test]
    fn a_press_needs_only_the_opt_in_and_shares_the_rate_limit() {
        let mut g = gate();
        let a = g
            .admit("ups", Source::Press("beeper.mute"), false, 0, NOW)
            .unwrap();
        assert_eq!(a.command, "beeper.mute");
        assert!(!a.id.is_empty());
        assert_eq!(
            reason(g.admit("ups", Source::Press("beeper.mute"), false, 0, NOW)),
            "busy"
        );
        g.finish("ups");
        assert_eq!(
            reason(g.admit("ups", Source::Press("beeper.enable"), false, 1, NOW)),
            "not_enabled"
        );
        assert_eq!(
            reason(g.admit("ups", Source::Press("nope"), false, 1, NOW)),
            "unknown_command"
        );
        assert_eq!(
            reason(g.admit("ups", Source::Press("beeper.mute"), true, 1, NOW)),
            "retained"
        );
    }

    #[test]
    fn an_empty_opt_in_admits_nothing() {
        let mut g = CommandGate::new(vec![]);
        let b = body("beeper.mute", "a", NOW);
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 0, NOW)),
            "not_enabled"
        );
    }

    #[test]
    fn a_flood_of_rejections_gets_a_bounded_number_of_answers() {
        let mut g = gate();
        let answered = (0..100)
            .filter(|_| {
                g.admit("ups", Source::Cmd(b"{nope"), false, 0, NOW)
                    .unwrap_err()
                    .answer
            })
            .count();
        assert_eq!(answered, BURST);
        assert_eq!(g.suppressed(), 95);
        // Another device has its own budget, and a minute later this one too.
        assert!(
            g.admit("other", Source::Cmd(b"{nope"), false, 0, NOW)
                .unwrap_err()
                .answer
        );
        assert!(
            g.admit("ups", Source::Cmd(b"{nope"), false, 61, NOW + 61)
                .unwrap_err()
                .answer
        );
    }

    #[test]
    fn a_wall_clock_stepped_back_blocks_commands_for_one_window() {
        let mut g = gate();
        let b = body("beeper.mute", "a", NOW);
        g.admit("ups", Source::Cmd(&b), false, 0, NOW).unwrap();
        g.finish("ups");
        assert!(g.take_clock_notice().is_none());
        // The clock jumps back 100 s while 10 s of monotonic time pass.
        let b = body("beeper.mute", "b", NOW - 90);
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 10, NOW - 90)),
            "clock_changed"
        );
        assert!(g.take_clock_notice().is_some());
        assert!(g.take_clock_notice().is_none(), "noted once");
        let b = body("beeper.mute", "c", NOW - 80);
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 20, NOW - 80)),
            "clock_changed"
        );
        assert!(g.take_clock_notice().is_none());
        // One window after the step it is accepted again.
        let b = body("beeper.mute", "d", NOW - 55);
        g.admit("ups", Source::Cmd(&b), false, 45, NOW - 55)
            .unwrap();
    }

    #[test]
    fn a_clock_that_starts_wrong_and_is_synced_forward_is_not_a_step_back() {
        let mut g = gate();
        // Unsynced host: wall time near the epoch, every command expired.
        let b = body("beeper.mute", "a", NOW);
        assert_eq!(
            reason(g.admit("ups", Source::Cmd(&b), false, 0, 100)),
            "expired"
        );
        // Synced forward: the same live clock now accepts.
        g.admit("ups", Source::Cmd(&b), false, 5, NOW).unwrap();
    }
}
