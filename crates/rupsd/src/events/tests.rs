use super::*;
use rupsd_policy::Rule;
use rupsd_types::{HookResult, HookTrigger};
use std::collections::BTreeSet;
use std::sync::Arc;

fn at() -> Rfc3339 {
    Rfc3339("2026-12-09T10:20:03Z".into())
}

fn clock() -> Clock {
    Clock {
        boot_now: BootTime(Duration::from_secs(1000)),
        wall_now_secs: 1_796_811_603, // 2026-12-09T10:20:03Z
    }
}

fn s(e: &Event, k: &str) -> serde_json::Value {
    e.payload[k].clone()
}

#[test]
fn rfc3339_formats_epoch_and_now() {
    assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
    assert_eq!(rfc3339(1_796_811_603), "2026-12-09T10:20:03Z");
}

#[test]
fn pending_commit_at_is_rfc3339_and_grace_whole_seconds() {
    let d = Decision::ShutdownPending {
        reason: "battery".into(),
        sources: vec![Arc::from("a"), Arc::from("b")],
        grace: Duration::from_millis(30_900),
        commit_at: BootTime(Duration::from_secs(1030)),
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.name, EventName::ShutdownPending);
    assert_eq!(e.scope, Scope::Host);
    assert_eq!(s(&e, "grace_s"), 30);
    assert_eq!(s(&e, "commit_at"), "2026-12-09T10:20:33Z");
    assert_eq!(s(&e, "sources"), serde_json::json!(["a", "b"]));
    assert_eq!(s(&e, "reason"), "battery");
}

#[test]
fn cancelled_after_s_whole_seconds() {
    let d = Decision::Cancelled {
        reason: "mains".into(),
        after: Duration::from_millis(7_999),
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(s(&e, "after_s"), 7);
}

#[test]
fn commit_mode_strings() {
    let mk = |mode| Decision::Commit {
        boot_id: "b1".into(),
        mode,
        reason: "r".into(),
        at: BootTime(Duration::ZERO),
    };
    let dry = event_of(&mk(CommitMode::DryRun), &clock()).unwrap();
    let live = event_of(&mk(CommitMode::Live), &clock()).unwrap();
    assert_eq!(s(&dry, "mode"), "dry_run");
    assert_eq!(s(&live, "mode"), "live");
    assert_eq!(s(&live, "boot_id"), "b1");
}

#[test]
fn source_critical_rule_value_limit() {
    let d = Decision::SourceCritical {
        source: Arc::from("server"),
        rule: Rule::Charge,
        value: Some(9),
        limit: None,
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.scope, Scope::Device("server".into()));
    assert_eq!(s(&e, "rule"), "charge");
    assert_eq!(s(&e, "value"), 9);
    assert_eq!(s(&e, "limit"), serde_json::Value::Null);
}

fn event_of(d: &Decision, c: &Clock) -> Option<Event> {
    match from_decision(d, c) {
        FromDecision::Event(e) => Some(e),
        _ => None,
    }
}

#[test]
fn every_decision_variant_maps_to_its_class() {
    let src: Arc<str> = Arc::from("u");
    let t = BootTime(Duration::ZERO);
    let events = [
        Decision::ShutdownPending {
            reason: "r".into(),
            sources: vec![],
            grace: Duration::ZERO,
            commit_at: t,
        },
        Decision::Cancelled {
            reason: "r".into(),
            after: Duration::ZERO,
        },
        Decision::Commit {
            boot_id: "b".into(),
            mode: CommitMode::Live,
            reason: "r".into(),
            at: t,
        },
        Decision::PreviousBootShutdown {
            reason: "r".into(),
            committed_at: at(),
            prev_boot_id: "b".into(),
        },
        Decision::SourceCritical {
            source: src.clone(),
            rule: Rule::Forced,
            value: None,
            limit: None,
        },
        Decision::OnBattery {
            source: src.clone(),
            charge: None,
            runtime: None,
        },
        Decision::OutageConfirmed {
            source: src.clone(),
            on_battery_for: Duration::ZERO,
            charge: None,
            runtime: None,
        },
        Decision::OnLine {
            source: src.clone(),
            confirmed: true,
            on_battery_for: Duration::ZERO,
        },
        Decision::LowBattery {
            source: src.clone(),
            ignored: false,
            charge: None,
        },
        Decision::CommsLost {
            source: src.clone(),
            lifecycle: LifecycleState::Lost,
            last_ok_age: None,
            last_power: Power::Unknown,
        },
        Decision::NoSource,
        Decision::NoTrigger {
            source: src.clone(),
            detail: "d".into(),
        },
        Decision::CommsRestored {
            source: src.clone(),
            down_for_s: 1,
        },
    ];
    let none = [
        Decision::Critical,
        Decision::Recovered,
        Decision::DryRunRecordCleared {
            reason: "r".into(),
            committed_at: at(),
        },
        Decision::Warning(rupsd_policy::Warning::NoSupplyingSource),
    ];
    for d in &events {
        assert!(
            matches!(from_decision(d, &clock()), FromDecision::Event(_)),
            "{d:?}"
        );
    }
    for d in &none {
        assert_eq!(
            from_decision(d, &clock()),
            FromDecision::NotAnEvent,
            "{d:?}"
        );
    }
}

#[test]
fn comms_lost_units_and_nulls() {
    let e = comms_lost(
        "ups",
        &at(),
        &LifecycleState::Lost,
        None,
        Some(Duration::from_millis(12_500)),
        Power::OnBattery,
    );
    assert_eq!(s(&e, "state"), "lost");
    assert_eq!(s(&e, "cause"), serde_json::Value::Null);
    assert_eq!(s(&e, "last_ok_age_s"), 12);
    assert_eq!(s(&e, "last_power"), "on_battery");
    let e = comms_lost(
        "ups",
        &at(),
        &LifecycleState::Lost,
        Some(ErrorClass::BadData),
        None,
        Power::Unknown,
    );
    assert_eq!(s(&e, "cause"), "bad_data");
}

#[test]
fn on_battery_omits_unknown_fields() {
    assert!(on_battery("u", &at(), None, None).payload.is_empty());
    let e = on_battery("u", &at(), Some(98), Some(1180));
    assert_eq!(
        (s(&e, "charge"), s(&e, "runtime")),
        (98.into(), 1180.into())
    );
}

#[test]
fn lifecycle_events() {
    let e = device_added("u", &at(), "usb:1-2", None);
    assert_eq!(s(&e, "profile"), serde_json::Value::Null);
    let e = device_removed("u", &at(), "usb:1-2", &LifecycleState::Online);
    assert_eq!(s(&e, "last_state"), "online");
    let e = comms_restored("u", &at(), Duration::from_secs(61));
    assert_eq!(s(&e, "down_for_s"), 61);
    let e = needs_intervention("u", &at(), "usb:1-2", "replug");
    assert_eq!(s(&e, "hint"), "replug");
    let e = profile_tie("u", &at(), "p1", "p2");
    assert_eq!(s(&e, "profiles"), serde_json::json!(["p1", "p2"]));
}

#[test]
fn action_events() {
    let e = action_attempt_failed(
        &at(),
        "poweroff",
        Stage::PowerOff,
        2,
        "timeout",
        Next::Fallback,
    );
    assert_eq!(s(&e, "stage"), "power_off");
    assert_eq!(s(&e, "next"), "fallback");
    assert_eq!(s(&e, "attempt"), 2);
    let ok = rupsd_types::CheckResult {
        ok: true,
        detail: "yes".into(),
        checked_at: at(),
    };
    let bad = rupsd_types::CheckResult {
        ok: false,
        ..ok.clone()
    };
    assert_eq!(
        action_check(&at(), "poweroff", &ok).name,
        EventName::ActionCheckPassed
    );
    assert_eq!(
        action_check(&at(), "poweroff", &bad).name,
        EventName::ActionCheckFailed
    );
    assert_eq!(
        s(&action_done(&at(), "poweroff", Stage::PowerOff), "action"),
        "poweroff"
    );
}

/// One row of the events table.
struct Row {
    scope: String,
    fields: Vec<String>,
    /// Fields marked "(when known)": omitted when unknown, never null.
    optional: BTreeSet<String>,
    /// Backticked enum values in a field's parenthesis, e.g. `dry_run`/`live`.
    values: std::collections::BTreeMap<String, BTreeSet<String>>,
}

type Table = std::collections::BTreeMap<String, Row>;

fn table_of(doc: &str) -> Table {
    let sec = doc
        .split("## Events")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    let mut out = Table::new();
    for line in sec.lines().filter(|l| l.starts_with("| `")) {
        let cols: Vec<&str> = line.split(" | ").collect();
        assert_eq!(cols.len(), 4, "row: {line}");
        let name = cols[0]
            .trim_start_matches("| `")
            .trim_end_matches('`')
            .to_owned();
        let last = cols[3].trim_end_matches(" |").trim();
        let mut row = Row {
            scope: cols[1].trim_matches('`').to_owned(),
            fields: vec![],
            optional: BTreeSet::new(),
            values: Default::default(),
        };
        if last != "none" {
            // Split on commas outside parentheses.
            let (mut depth, mut cur, mut items) = (0, String::new(), Vec::new());
            for c in last.chars() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    ',' if depth == 0 => {
                        items.push(std::mem::take(&mut cur));
                        continue;
                    }
                    _ => {}
                }
                cur.push(c);
            }
            items.push(cur);
            for it in items {
                let it = it.trim();
                let f = it
                    .trim_start_matches('`')
                    .split('`')
                    .next()
                    .unwrap()
                    .to_owned();
                if it.contains("when known") {
                    row.optional.insert(f.clone());
                }
                if let Some((_, paren)) = it.split_once('(') {
                    let toks: Vec<&str> = paren.trim_end_matches(')').split('`').collect();
                    // An enum list is only backticked values joined by `/`.
                    let is_enum = toks.len() > 2
                        && toks
                            .iter()
                            .step_by(2)
                            .all(|s| s.chars().all(|c| c == '/' || c == '('));
                    let vals: BTreeSet<String> = if is_enum {
                        toks.iter()
                            .skip(1)
                            .step_by(2)
                            .map(|s| (*s).to_owned())
                            .collect()
                    } else {
                        BTreeSet::new()
                    };
                    if !vals.is_empty() {
                        row.values.insert(f.clone(), vals);
                    }
                }
                row.fields.push(f);
            }
        }
        out.insert(name, row);
    }
    out
}

fn table() -> Table {
    table_of(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/reference.md"
        ))
        .unwrap(),
    )
}

/// A representative event per mapping, plus the variants that matter:
/// optional fields present and absent, every enum value.
fn samples() -> Vec<Event> {
    let ok = rupsd_types::CheckResult {
        ok: true,
        detail: "d".into(),
        checked_at: at(),
    };
    let bad = rupsd_types::CheckResult {
        ok: false,
        ..ok.clone()
    };
    let st = LifecycleState::Lost;
    let mut v = vec![
        device_added("u", &at(), "k", Some("p")),
        device_added("u", &at(), "k", None),
        device_removed("u", &at(), "k", &st),
        comms_lost("u", &at(), &st, None, None, Power::Unknown),
        comms_restored("u", &at(), Duration::ZERO),
        needs_intervention("u", &at(), "k", "h"),
        device_config_invalid("u", &at(), "e"),
        device_command("u", &at(), "beeper.mute", "control:uid=0", None),
        device_command("u", &at(), "beeper.mute", "mqtt:c1", Some("not_offered")),
        self_test_started("u", &at(), "device"),
        self_test_finished(
            "u",
            &at(),
            &TestFinished {
                result: Some("passed"),
                duration_s: 12,
                ended: "flag_cleared",
                power: Power::OnLine,
                low_battery: false,
            },
        ),
        self_test_finished(
            "u",
            &at(),
            &TestFinished {
                result: None,
                duration_s: 3,
                ended: "input_lost",
                power: Power::OnBattery,
                low_battery: true,
            },
        ),
        self_test_finished(
            "u",
            &at(),
            &TestFinished {
                result: Some("in_progress"),
                duration_s: 60,
                ended: "cap",
                power: Power::OnBattery,
                low_battery: false,
            },
        ),
        no_source(&at()),
        no_trigger("u", &at(), "u", "d"),
        profile_tie("u", &at(), "a", "b"),
        on_battery("u", &at(), Some(1), Some(2)),
        on_battery("u", &at(), None, None),
        outage_confirmed("u", &at(), Duration::ZERO, Some(1), Some(2)),
        outage_confirmed("u", &at(), Duration::ZERO, None, None),
        on_line("u", &at(), Duration::ZERO, true),
        low_battery("u", &at(), None, false),
        shutdown_pending(&at(), "r", &["u"], Duration::ZERO, &at()),
        shutdown_cancelled(&at(), "r", Duration::ZERO),
        shutdown_committed(&at(), "r", "b", CommitMode::Live),
        shutdown_committed(&at(), "r", "b", CommitMode::DryRun),
        action_check(&at(), "a", &bad),
        action_check(&at(), "a", &ok),
        action_done(&at(), "a", Stage::PowerOff),
        previous_boot_shutdown(&at(), "r", &at(), "b"),
        state_file_corrupt(&at(), "m", "e"),
        state_write_failed(&at(), "p", "e"),
        state_file_newer(&at(), 2, 1),
        host_resumed(&at(), Duration::ZERO),
        config_invalid(&at(), "e", Some(3), Some("t")),
        config_invalid(&at(), "e", None, None),
        hook_finished(
            &at(),
            "h",
            HookTrigger::OnLine,
            HookResult::Ok,
            Some(0),
            None,
            Duration::ZERO,
        ),
        hook_finished(
            &at(),
            "h",
            HookTrigger::Overload,
            HookResult::Failed,
            None,
            None,
            Duration::ZERO,
        ),
        hook_finished(
            &at(),
            "h",
            HookTrigger::CommsLost,
            HookResult::Timeout,
            None,
            None,
            Duration::ZERO,
        ),
    ];
    for next in [Next::Retry, Next::Fallback, Next::None] {
        v.push(action_attempt_failed(
            &at(),
            "a",
            Stage::PowerOff,
            1,
            "e",
            next,
        ));
    }
    for rule in [
        Rule::DeviceLb,
        Rule::Charge,
        Rule::Runtime,
        Rule::MaxOnBattery,
        Rule::CommsLost,
        Rule::Forced,
    ] {
        v.push(source_critical("u", &at(), rule, None, None));
    }
    v
}

/// Events with no trigger in code yet, so no mapping.
const UNMAPPED: &[EventName] = &[];

/// Every disagreement between the samples and the table.
fn disagreements(table: &Table, samples: &[Event]) -> Vec<String> {
    let mut errs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut omitted: BTreeSet<(String, String)> = BTreeSet::new();
    let mut produced: BTreeSet<(String, String, String)> = BTreeSet::new();
    for e in samples {
        let name = e.name.as_str();
        let Some(row) = table.get(name) else {
            errs.push(format!("{name}: not in table"));
            continue;
        };
        seen.insert(e.name);
        let scope = if matches!(e.scope, Scope::Host) {
            "host"
        } else {
            "device"
        };
        if scope != row.scope {
            errs.push(format!("{name}: scope {scope} vs {}", row.scope));
        }
        for f in &row.fields {
            match e.payload.get(f) {
                None if row.optional.contains(f) => {
                    omitted.insert((name.to_owned(), f.clone()));
                }
                None => errs.push(format!("{name}: required field {f} missing")),
                Some(serde_json::Value::Null) if row.optional.contains(f) => {
                    errs.push(format!(
                        "{name}: optional field {f} is null, must be omitted"
                    ));
                }
                Some(v) => {
                    if let (Some(vals), Some(s)) = (row.values.get(f), v.as_str()) {
                        if !vals.contains(s) {
                            errs.push(format!("{name}.{f}: {s:?} not in {vals:?}"));
                        }
                        produced.insert((name.to_owned(), f.clone(), s.to_owned()));
                    }
                }
            }
        }
        for k in e.payload.keys().filter(|k| !row.fields.contains(k)) {
            errs.push(format!("{name}: extra field {k}"));
        }
    }
    for (name, row) in table {
        for f in &row.optional {
            if !omitted.contains(&(name.clone(), f.clone()))
                && seen.iter().any(|n| n.as_str() == name)
            {
                errs.push(format!("{name}.{f}: optional but no sample omits it"));
            }
        }
        for (f, vals) in &row.values {
            for v in vals {
                if seen.iter().any(|n| n.as_str() == name)
                    && !produced.contains(&(name.clone(), f.clone(), v.clone()))
                {
                    errs.push(format!("{name}.{f}: no sample produces {v:?}"));
                }
            }
        }
    }
    for n in EventName::ALL {
        if seen.contains(&n) == UNMAPPED.contains(&n) {
            errs.push(format!(
                "{}: must be mapped xor listed in UNMAPPED",
                n.as_str()
            ));
        }
    }
    errs
}

#[test]
fn every_mapping_matches_its_table_row() {
    let errs = disagreements(&table(), &samples());
    assert!(errs.is_empty(), "{errs:#?}");
}

#[test]
fn table_parser_finds_markers_and_enum_values() {
    let t = table();
    assert_eq!(
        t["on_battery"].optional,
        ["charge", "runtime"].map(String::from).into()
    );
    assert_eq!(
        t["outage_confirmed"].optional,
        ["charge", "runtime"].map(String::from).into()
    );
    assert!(t["shutdown_committed"].values["mode"].contains("dry_run"));
    assert_eq!(t["source_critical"].values["rule"].len(), 6);
    assert_eq!(t["action_attempt_failed"].values["next"].len(), 3);
}

fn doc() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/reference.md"
    ))
    .unwrap()
}

#[test]
fn a_misspelled_enum_value_in_the_table_is_caught() {
    let t = table_of(&doc().replace("`dry_run`/`live`", "`dryrun`/`live`"));
    assert!(!disagreements(&t, &samples()).is_empty());
}

#[test]
fn a_dropped_when_known_marker_is_caught() {
    let t = table_of(&doc().replace(
        "`charge` (when known), `runtime` (when known) |\n| `outage",
        "`charge`, `runtime` |\n| `outage",
    ));
    assert!(!disagreements(&t, &samples()).is_empty());
}

#[test]
fn an_added_when_known_marker_is_caught() {
    let t = table_of(&doc().replace(
        "| `on_battery_for_s`, `confirmed` (bool) |",
        "| `on_battery_for_s` (when known), `confirmed` (bool) |",
    ));
    assert!(!disagreements(&t, &samples()).is_empty());
}

fn keys(e: &Event) -> Vec<String> {
    let mut k: Vec<String> = e.payload.keys().cloned().collect();
    k.sort();
    k
}

#[test]
fn on_battery_decision_maps_and_omits_unknown() {
    let d = Decision::OnBattery {
        source: Arc::from("u"),
        charge: Some(79.6),
        runtime: Some(Duration::from_secs(600)),
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.name, EventName::OnBattery);
    assert_eq!(e.scope, Scope::Device("u".into()));
    assert_eq!(s(&e, "charge"), 80);
    assert_eq!(s(&e, "runtime"), 600);
    let d = Decision::OnBattery {
        source: Arc::from("u"),
        charge: None,
        runtime: None,
    };
    assert!(keys(&event_of(&d, &clock()).unwrap()).is_empty());
}

#[test]
fn outage_confirmed_decision_maps_and_omits_unknown() {
    let d = Decision::OutageConfirmed {
        source: Arc::from("u"),
        on_battery_for: Duration::from_millis(6_900),
        charge: Some(70.0),
        runtime: None,
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.name, EventName::OutageConfirmed);
    assert_eq!(s(&e, "on_battery_for_s"), 6);
    assert_eq!(s(&e, "charge"), 70);
    assert_eq!(keys(&e), ["charge", "on_battery_for_s"]);
}

#[test]
fn runtime_seconds_are_rounded_not_truncated() {
    let d = Decision::OnBattery {
        source: Arc::from("u"),
        charge: None,
        runtime: Some(Duration::from_millis(599_700)),
    };
    assert_eq!(s(&event_of(&d, &clock()).unwrap(), "runtime"), 600);
}

#[test]
fn on_line_decision_maps() {
    let d = Decision::OnLine {
        source: Arc::from("u"),
        confirmed: true,
        on_battery_for: Duration::from_secs(7),
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.name, EventName::OnLine);
    assert_eq!(s(&e, "on_battery_for_s"), 7);
    assert_eq!(s(&e, "confirmed"), true);
    assert_eq!(keys(&e), ["confirmed", "on_battery_for_s"]);
}

#[test]
fn low_battery_decision_maps_and_omits_unknown_charge() {
    let d = Decision::LowBattery {
        source: Arc::from("u"),
        ignored: true,
        charge: Some(44.0),
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.name, EventName::LowBattery);
    assert_eq!(s(&e, "charge"), 44);
    assert_eq!(s(&e, "ignored"), true);
    let d = Decision::LowBattery {
        source: Arc::from("u"),
        ignored: false,
        charge: None,
    };
    assert_eq!(keys(&event_of(&d, &clock()).unwrap()), ["ignored"]);
}

#[test]
fn comms_lost_decision_maps_state_cause_age_power() {
    let d = Decision::CommsLost {
        source: Arc::from("u"),
        lifecycle: LifecycleState::Recovering {
            cause: ErrorClass::Timeout,
        },
        last_ok_age: Some(Duration::from_millis(12_500)),
        last_power: Power::OnBattery,
    };
    let e = event_of(&d, &clock()).unwrap();
    assert_eq!(e.name, EventName::CommsLost);
    assert_eq!(s(&e, "state"), "recovering");
    assert_eq!(s(&e, "cause"), "timeout");
    assert_eq!(s(&e, "last_ok_age_s"), 12);
    assert_eq!(s(&e, "last_power"), "on_battery");
}
