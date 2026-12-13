//! The `ups.status` mapping, in one place. The words come from the
//! model's own function over its computed power state (`Status.power`),
//! never from the raw flags, so there is one mapping and a profile that
//! says "discharging means battery" gives `OB`, not `OL`. What only the
//! policy knows is an [`Overlay`]: `LB` for a source the policy holds
//! critical, and `FSD` once a live commit exists. Both go into the same
//! `Status` and through the same function, so the token order is the
//! model's (`FSD`, `OL`/`OB`, `DISCHRG`, `CHRG`, `LB`, `RB`, ...), the
//! order real upsd emits with `FSD` first.
use rupsd_model::variables::status_text;
use rupsd_types::{CommitRecord, DeviceView, Flag, PolicyState, Power, Status, StatusFlags};
use std::collections::BTreeSet;
use std::sync::Arc;

/// What the policy adds to what the device says.
///
/// - `LB` for a source the policy holds critical, only while armed (live),
///   by any rule (charge,
///   runtime, time on battery, device LB, comms lost, forced). While a
///   source is only counting down for lost comms it is not critical, and
///   its variables are stale, so nothing is invented.
/// - `FSD` for every ups from a live commit until the daemon exits. A
///   dry-run commit adds nothing: a rehearsal must not shut down a NAS.
/// - Before the first policy state arrives there is no overlay at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overlay {
    critical: BTreeSet<Arc<str>>,
    fsd: bool,
}

impl Overlay {
    pub fn from_policy(p: &PolicyState) -> Overlay {
        Overlay {
            // A rehearsal (not armed) keeps the host up, so no client is
            // told to go down: the device's own LB is all that passes.
            critical: if p.armed {
                p.sources
                    .iter()
                    .filter(|s| s.critical)
                    .map(|s| s.name.clone())
                    .collect()
            } else {
                BTreeSet::new()
            },
            fsd: matches!(p.commit, Some(CommitRecord::Live { .. })),
        }
    }

    /// A live commit exists: every status carries `FSD`.
    pub fn fsd(&self) -> bool {
        self.fsd
    }

    fn critical(&self, name: &str) -> bool {
        self.critical.contains(name)
    }
}

/// The status words of a device, space separated. Empty when it has no
/// snapshot or nothing is known.
pub fn ups_status(view: &DeviceView) -> String {
    ups_status_with(view, &Overlay::default())
}

/// [`ups_status`] with the policy's additions. With `FSD` set the answer is
/// never empty: a device without a snapshot says just `FSD`.
pub fn ups_status_with(view: &DeviceView, overlay: &Overlay) -> String {
    let mut status = view.snapshot.as_ref().map_or_else(
        || Status {
            power: Power::Unknown,
            flags: StatusFlags::default(),
            unknown: StatusFlags::default(),
        },
        |s| s.status.clone(),
    );
    if overlay.critical(&view.name) {
        status.flags.insert(Flag::LowBattery);
    }
    if overlay.fsd() {
        status.flags.insert(Flag::ShutdownImminent);
    }
    status_text(&status).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_types::{
        BootTime, CanonicalSnapshot, CommitRecord, Comms, DeviceKey, Flag, LifecycleState, Power,
        Rfc3339, SourceState, Status, StatusFlags,
    };
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn view(power: Power, flags: &[Flag]) -> DeviceView {
        let mut f = StatusFlags::default();
        for x in flags {
            f.insert(*x);
        }
        DeviceView {
            name: "u".into(),
            key: DeviceKey("k".into()),
            lifecycle: LifecycleState::Online,
            snapshot: Some(Arc::new(CanonicalSnapshot {
                values: BTreeMap::new(),
                status: Status {
                    power,
                    flags: f,
                    unknown: StatusFlags::default(),
                },
                read_at: BootTime(Duration::ZERO),
            })),
            last_ok: None,
            profile: None,
        }
    }

    fn source(name: &str, critical: bool, comms: Comms) -> SourceState {
        SourceState {
            name: name.into(),
            power_value: 1,
            critical,
            last_power: Power::OnBattery,
            on_battery_since: None,
            comms,
            inactive_thresholds: vec![],
            hold: None,
        }
    }

    fn live() -> CommitRecord {
        CommitRecord::Live {
            boot_id: "b".into(),
            reason: "r".into(),
            committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
            committed_boottime: None,
            hook_budget_ms: None,
            early_starts: 0,
            actions: BTreeMap::new(),
        }
    }

    fn dry() -> CommitRecord {
        CommitRecord::DryRun {
            boot_id: "b".into(),
            reason: "r".into(),
            committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
        }
    }

    fn policy(sources: Vec<SourceState>, commit: Option<CommitRecord>) -> PolicyState {
        PolicyState {
            sources,
            min_supplies: 1,
            countdown: None,
            commit,
            actions: vec![],
            health: BTreeMap::new(),
            hooks: Vec::new(),
            armed: true,
        }
    }

    #[test]
    fn online_and_battery_come_from_the_power_state_not_the_flags() {
        // on_line known false, on_battery unknown: the model says battery.
        assert_eq!(ups_status(&view(Power::OnBattery, &[])), "OB");
        // A profile that says discharging means battery: never OL DISCHRG.
        assert_eq!(
            ups_status(&view(Power::OnBattery, &[Flag::OnLine, Flag::Discharging])),
            "OB DISCHRG"
        );
        assert_eq!(ups_status(&view(Power::OnLine, &[])), "OL");
        assert_eq!(ups_status(&view(Power::Unknown, &[Flag::OnLine])), "");
    }

    #[test]
    fn the_models_words_and_order_are_used() {
        assert_eq!(
            ups_status(&view(
                Power::OnBattery,
                &[Flag::Discharging, Flag::LowBattery, Flag::ReplaceBattery]
            )),
            "OB DISCHRG LB RB"
        );
        assert_eq!(
            ups_status(&view(Power::OnLine, &[Flag::Bypass, Flag::Calibrating])),
            "OL BYPASS CAL"
        );
        assert_eq!(
            ups_status(&view(
                Power::OnLine,
                &[Flag::Charging, Flag::Overload, Flag::Boost, Flag::Buck]
            )),
            "OL CHRG OVER BOOST TRIM"
        );
    }

    #[test]
    fn nothing_known_says_nothing() {
        assert_eq!(
            ups_status(&view(Power::Unknown, &[Flag::TestInProgress])),
            ""
        );
        let mut v = view(Power::OnLine, &[]);
        v.snapshot = None;
        assert_eq!(ups_status(&v), "");
    }

    /// (device flags, policy critical, expected) for source `u` on battery.
    #[test]
    fn lb_comes_from_the_device_or_the_policy() {
        let cases: &[(&[Flag], bool, &str)] = &[
            (&[Flag::Discharging], false, "OB DISCHRG"),
            (
                &[Flag::Discharging, Flag::LowBattery],
                false,
                "OB DISCHRG LB",
            ),
            (&[Flag::Discharging], true, "OB DISCHRG LB"),
            (
                &[Flag::Discharging, Flag::LowBattery],
                true,
                "OB DISCHRG LB",
            ),
            // Position: after CHRG/DISCHRG, before RB.
            (&[Flag::ReplaceBattery], true, "OB LB RB"),
        ];
        for (flags, crit, want) in cases {
            let o = Overlay::from_policy(&policy(vec![source("u", *crit, Comms::Ok)], None));
            assert_eq!(
                ups_status_with(&view(Power::OnBattery, flags), &o),
                *want,
                "{flags:?} critical={crit}"
            );
        }
    }

    #[test]
    fn lb_is_per_source() {
        let o = Overlay::from_policy(&policy(
            vec![source("a", true, Comms::Ok), source("u", false, Comms::Ok)],
            None,
        ));
        assert_eq!(ups_status_with(&view(Power::OnBattery, &[]), &o), "OB");
        let o = Overlay::from_policy(&policy(vec![source("a", true, Comms::Ok)], None));
        assert_eq!(ups_status_with(&view(Power::OnBattery, &[]), &o), "OB");
    }

    #[test]
    fn a_comms_lost_source_that_is_not_critical_gets_no_lb() {
        let o = Overlay::from_policy(&policy(vec![source("u", false, Comms::Lost)], None));
        assert_eq!(ups_status_with(&view(Power::OnBattery, &[]), &o), "OB");
        assert!(!o.fsd());
    }

    #[test]
    fn a_rehearsal_sends_no_policy_lb_but_the_devices_own_passes() {
        let mut p = policy(vec![source("u", true, Comms::Ok)], None);
        p.armed = false;
        let o = Overlay::from_policy(&p);
        assert_eq!(ups_status_with(&view(Power::OnBattery, &[]), &o), "OB");
        assert_eq!(
            ups_status_with(&view(Power::OnBattery, &[Flag::LowBattery]), &o),
            "OB LB"
        );
        // A forced shutdown in dry-run: critical, a dry commit, not armed.
        let mut p = policy(vec![source("u", true, Comms::Ok)], Some(dry()));
        p.armed = false;
        let o = Overlay::from_policy(&p);
        assert_eq!(ups_status_with(&view(Power::OnBattery, &[]), &o), "OB");
        p.armed = true;
        p.commit = None;
        let o = Overlay::from_policy(&p);
        assert_eq!(ups_status_with(&view(Power::OnBattery, &[]), &o), "OB LB");
    }

    #[test]
    fn fsd_only_on_a_live_commit() {
        let none = Overlay::from_policy(&policy(vec![], None));
        let dry = Overlay::from_policy(&policy(vec![], Some(dry())));
        let live = Overlay::from_policy(&policy(vec![], Some(live())));
        assert_eq!((none.fsd(), dry.fsd(), live.fsd()), (false, false, true));
        let v = view(Power::OnLine, &[Flag::Charging]);
        assert_eq!(ups_status_with(&v, &none), "OL CHRG");
        assert_eq!(ups_status_with(&v, &dry), "OL CHRG");
        assert_eq!(ups_status_with(&v, &live), "FSD OL CHRG");
    }

    #[test]
    fn fsd_goes_first_and_combines_with_lb() {
        let o = Overlay::from_policy(&policy(vec![source("u", true, Comms::Ok)], Some(live())));
        assert_eq!(
            ups_status_with(&view(Power::OnBattery, &[Flag::Discharging]), &o),
            "FSD OB DISCHRG LB"
        );
    }

    #[test]
    fn fsd_covers_a_device_without_a_snapshot() {
        let o = Overlay::from_policy(&policy(vec![], Some(live())));
        let mut v = view(Power::OnLine, &[]);
        v.snapshot = None;
        assert_eq!(ups_status_with(&v, &o), "FSD");
        assert_eq!(ups_status_with(&v, &Overlay::default()), "");
    }
}
