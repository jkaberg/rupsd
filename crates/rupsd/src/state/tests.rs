use super::*;
use rupsd_types::*;
use std::collections::BTreeMap;
use std::time::Duration;

const GOLDEN: &str = r#"{"v":1,"boot_id":"3f2b...","written_at":"2026-12-09T10:20:03Z",
 "sources":[{"name":"server","key":"hid:06da:ffff@1-5","power_value":1,
   "last_power":"on_battery","on_battery_since":183420.5,"last_ok":183431.0}],
 "commit":{"boot_id":"3f2b...","reason":"charge","mode":"live","committed_at":"2026-12-09T10:21:00Z",
  "actions":{"poweroff":{"stage":"power_off","attempts":1,"done":false,"last_error":null}}}}"#;

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rupsd-state-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn bt(s: f64) -> BootTime {
    BootTime(Duration::from_secs_f64(s))
}

fn live(boot: &str) -> CommitRecord {
    CommitRecord::Live {
        boot_id: boot.into(),
        reason: "charge".into(),
        committed_at: Rfc3339("2026-12-09T10:21:00Z".into()),
        committed_boottime: None,
        hook_budget_ms: None,
        early_starts: 0,
        actions: BTreeMap::new(),
    }
}

fn state(boot: &str, commit: Option<CommitRecord>) -> PersistedState {
    let mut s = PersistedState::new(boot);
    s.sources.push(PersistedSource {
        name: "server".into(),
        key: "hid:06da:ffff@1-5".into(),
        power_value: 1,
        last_power: Power::OnBattery,
        on_battery_since: Some(bt(10.0)),
        last_ok: Some(bt(20.0)),
    });
    s.commit = commit;
    s
}

fn put(d: &Path, s: &PersistedState) {
    std::fs::write(d.join(STATE_FILE), serde_json::to_vec(s).unwrap()).unwrap();
}

fn names(r: &Restored) -> Vec<EventName> {
    r.events.iter().map(|e| e.name).collect()
}

fn has_commit_input(r: &Restored) -> bool {
    r.inputs
        .iter()
        .any(|i| matches!(i, Input::RestoreCommit(_)))
}

#[test]
fn golden_matches_contract_example() {
    let s: PersistedState = serde_json::from_str(GOLDEN).unwrap();
    assert_eq!(s.v, 1);
    assert_eq!(s.sources[0].on_battery_since, Some(bt(183420.5)));
    match s.commit.as_ref().unwrap() {
        CommitRecord::Live { actions, .. } => {
            assert_eq!(actions["poweroff"].stage, Stage::PowerOff);
            assert_eq!(actions["poweroff"].attempts, 1);
        }
        CommitRecord::DryRun { .. } => panic!("live"),
    }
    let back: serde_json::Value = serde_json::to_value(&s).unwrap();
    assert_eq!(
        back,
        serde_json::from_str::<serde_json::Value>(GOLDEN).unwrap()
    );
}

#[test]
fn missing_file_is_new_boot() {
    let d = dir("missing");
    let r = load(&d, "b1", bt(5.0));
    assert!(r.new_boot && r.inputs.is_empty() && r.events.is_empty());
    assert_eq!(r.state.boot_id, "b1");
}

#[test]
fn corrupt_file_is_renamed_and_new_boot() {
    let d = dir("corrupt");
    std::fs::write(d.join(STATE_FILE), b"{not json").unwrap();
    let r = load(&d, "b1", bt(5.0));
    assert!(r.new_boot && r.inputs.is_empty());
    assert_eq!(names(&r), vec![EventName::StateFileCorrupt]);
    assert!(!d.join(STATE_FILE).exists());
    let moved: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("state.json.corrupt-"))
        .collect();
    assert_eq!(moved.len(), 1);
}

#[test]
fn schema_invalid_is_corrupt_and_never_commits() {
    let d = dir("schema");
    std::fs::write(
        d.join(STATE_FILE),
        br#"{"v":1,"boot_id":"b1","sources":"x","commit":{"mode":"live"}}"#,
    )
    .unwrap();
    let r = load(&d, "b1", bt(5.0));
    assert_eq!(names(&r), vec![EventName::StateFileCorrupt]);
    assert!(!has_commit_input(&r));
}

fn newer_doc(boot: &str, commit_boot: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "v": 2, "boot_id": boot, "future": true,
        "commit": serde_json::to_value(live(commit_boot)).unwrap(),
    }))
    .unwrap()
}

fn aside(d: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("state.json.newer-")
        })
        .collect()
}

#[test]
fn newer_version_with_same_boot_commit_is_restored_and_moved_aside() {
    let d = dir("newer");
    let body = newer_doc("b1", "b1");
    std::fs::write(d.join(STATE_FILE), &body).unwrap();
    let r = load(&d, "b1", bt(5.0));
    assert!(r.newer);
    assert_eq!(names(&r), vec![EventName::StateFileNewer]);
    assert!(
        r.inputs
            .iter()
            .any(|i| matches!(i, Input::RestoreCommit(CommitRecord::Live { .. })))
    );
    assert!(r.state.commit.is_some());
    assert!(!d.join(STATE_FILE).exists());
    let moved = aside(&d);
    assert_eq!(moved.len(), 1);
    assert_eq!(std::fs::read(&moved[0]).unwrap(), body);
}

#[test]
fn newer_version_with_other_boot_commit_is_not_restored() {
    let d = dir("newer-other");
    std::fs::write(d.join(STATE_FILE), newer_doc("old", "old")).unwrap();
    let r = load(&d, "b1", bt(5.0));
    assert!(r.newer && r.state.commit.is_none());
    assert!(
        !r.inputs
            .iter()
            .any(|i| matches!(i, Input::RestoreCommit(_)))
    );
    assert_eq!(aside(&d).len(), 1);
}

#[tokio::test]
async fn later_writes_after_newer_create_a_fresh_file() {
    let d = dir("newer-write");
    std::fs::write(d.join(STATE_FILE), newer_doc("b1", "b1")).unwrap();
    let r = load(&d, "b1", bt(5.0));
    let (tx, _c, _e, _t, _h) = start(&d);
    tx.send(r.state).unwrap();
    file_where(&d, "a fresh file", |s| s.v == 1).await;
    assert_eq!(aside(&d).len(), 1);
}

#[test]
fn other_boot_clears_commit_and_drops_times() {
    let d = dir("otherboot");
    put(&d, &state("old", Some(live("old"))));
    let r = load(&d, "b1", bt(5.0));
    assert!(r.new_boot);
    assert!(r.state.commit.is_none());
    assert_eq!(r.state.boot_id, "b1");
    assert_eq!(r.state.sources.len(), 1);
    assert_eq!(r.state.sources[0].power_value, 1);
    assert_eq!(r.state.sources[0].on_battery_since, None);
    assert_eq!(r.state.sources[0].last_ok, None);
    assert!(!r.inputs.iter().any(|i| matches!(i, Input::Restore(_))));
    // The engine sees the old record and turns it into PreviousBootShutdown.
    assert!(r.inputs.iter().any(|i| matches!(i, Input::RestoreCommit(CommitRecord::Live { boot_id, .. }) if boot_id == "old")));
}

#[test]
fn same_boot_restores_sources_and_live_commit() {
    let d = dir("sameboot");
    put(&d, &state("b1", Some(live("b1"))));
    let r = load(&d, "b1", bt(5.0));
    assert!(!r.new_boot);
    assert!(r.inputs.iter().any(|i| matches!(i, Input::Restore(x)
        if &*x.name == "server" && x.last_power == Power::OnBattery
        && x.on_battery_since == Some(bt(10.0)) && x.last_ok == Some(bt(20.0)) && x.since == bt(5.0))));
    assert!(
        r.inputs
            .iter()
            .any(|i| matches!(i, Input::RestoreCommit(CommitRecord::Live { .. })))
    );
    assert!(r.state.commit.is_some());
}

#[test]
fn dry_run_record_is_not_kept_live() {
    let d = dir("dry");
    let rec = CommitRecord::DryRun {
        boot_id: "b1".into(),
        reason: "charge".into(),
        committed_at: Rfc3339("2026-12-09T10:21:00Z".into()),
    };
    put(&d, &state("b1", Some(rec)));
    let r = load(&d, "b1", bt(5.0));
    assert!(r.state.commit.is_none());
}

fn start(
    d: &Path,
) -> (
    watch::Sender<PersistedState>,
    mpsc::Sender<CommitMsg>,
    broadcast::Receiver<Event>,
    Trace,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = watch::channel(PersistedState::new("b1"));
    let (ctx, crx) = mpsc::channel(4);
    let (etx, erx) = broadcast::channel(16);
    let trace: Trace = Default::default();
    let cfg = StoreConfig {
        dir: d.to_path_buf(),
        trace: Some(trace.clone()),
        commit: None,
        blocked: false,
    };
    let h = tokio::spawn(run(cfg, rx, crx, etx));
    (tx, ctx, erx, trace, h)
}

fn read(d: &Path) -> PersistedState {
    serde_json::from_slice(&std::fs::read(d.join(STATE_FILE)).unwrap()).unwrap()
}

/// The file as it is now, if there is one that parses.
fn try_read(d: &Path) -> Option<PersistedState> {
    serde_json::from_slice(&std::fs::read(d.join(STATE_FILE)).ok()?).ok()
}

/// Polls `f` until it gives a value. The write runs on a blocking thread
/// in real time, so the test waits for its result, not for a fixed time:
/// a machine busy with other builds can take seconds.
async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until the file on disk satisfies `ok` and returns it.
async fn file_where(d: &Path, what: &str, ok: impl Fn(&PersistedState) -> bool) -> PersistedState {
    until(what, || try_read(d).filter(|s| ok(s))).await
}

/// The next event, at most 30 s.
async fn next_event(erx: &mut broadcast::Receiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(30), erx.recv())
        .await
        .expect("no event")
        .unwrap()
}

/// `state("b1", None)` with a power value that tells this write apart.
fn marked(power_value: u32) -> PersistedState {
    let mut s = state("b1", None);
    s.sources[0].power_value = power_value;
    s
}

#[tokio::test]
async fn write_is_atomic_and_leaves_no_temp() {
    let d = dir("atomic");
    let (tx, _c, _e, trace, _h) = start(&d);
    tx.send(state("b1", None)).unwrap();
    until("the write to finish", || {
        trace
            .lock()
            .unwrap()
            .contains(&Step::DirSynced)
            .then_some(())
    })
    .await;
    assert_eq!(read(&d).sources.len(), 1);
    assert!(!read(&d).written_at.0.is_empty());
    let files: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(files, vec![std::ffi::OsString::from(STATE_FILE)]);
    assert_eq!(
        *trace.lock().unwrap(),
        vec![Step::FileSynced, Step::Renamed, Step::DirSynced]
    );
}

#[tokio::test]
async fn write_failure_emits_event_then_recovers() {
    let base = dir("fail");
    let d = base.join("missing");
    let (tx, _c, mut erx, _t, h) = start(&d);
    tx.send(state("b1", None)).unwrap();
    let ev = next_event(&mut erx).await;
    assert_eq!(ev.name, EventName::StateWriteFailed);
    assert!(!h.is_finished());
    std::fs::create_dir_all(&d).unwrap();
    tx.send(marked(2)).unwrap();
    file_where(&d, "the retried write", |s| s.sources[0].power_value == 2).await;
}

#[tokio::test]
async fn updates_coalesce_and_last_wins() {
    let d = dir("coalesce");
    let (tx, _c, _e, trace, _h) = start(&d);
    for i in 0..100 {
        tx.send(marked(i)).unwrap();
    }
    file_where(&d, "the last value", |s| s.sources[0].power_value == 99).await;
    let renames = trace
        .lock()
        .unwrap()
        .iter()
        .filter(|s| **s == Step::Renamed)
        .count();
    assert!(renames < 10, "{renames}");
}

#[tokio::test]
async fn commit_ack_comes_after_fsync_and_stamps_time() {
    let d = dir("ack");
    let (_tx, ctx, _e, trace, _h) = start(&d);
    let (ack, rx) = oneshot::channel();
    let mut s = state("b1", Some(live("b1")));
    if let Some(CommitRecord::Live { committed_at, .. }) = s.commit.as_mut() {
        committed_at.0.clear();
    }
    ctx.send(CommitMsg::Set(CommitWrite { state: s, ack }))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(trace.lock().unwrap().last(), Some(&Step::DirSynced));
    match read(&d).commit.unwrap() {
        CommitRecord::Live { committed_at, .. } => {
            assert!(committed_at.0.ends_with('Z') && committed_at.0.len() == 20)
        }
        CommitRecord::DryRun { .. } => panic!(),
    }
}

#[tokio::test]
async fn commit_stamp_is_kept_across_later_writes() {
    let d = dir("stamp");
    let (tx, ctx, _e, _t, _h) = start(&d);
    let (ack, rx) = oneshot::channel();
    let mut s = state("b1", Some(live("b1")));
    if let Some(CommitRecord::Live { committed_at, .. }) = s.commit.as_mut() {
        committed_at.0.clear();
    }
    ctx.send(CommitMsg::Set(CommitWrite {
        state: s.clone(),
        ack,
    }))
    .await
    .unwrap();
    rx.await.unwrap();
    let first = read(&d);
    // Into the next second, so a fresh stamp would differ.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    tx.send(s).unwrap();
    let later = file_where(&d, "the later write", |s| s.written_at != first.written_at).await;
    assert_eq!(later.commit, first.commit);
}

fn cleared(boot: &str, reason: &str) -> CommitRecord {
    CommitRecord::Live {
        boot_id: boot.into(),
        reason: reason.into(),
        committed_at: Rfc3339(String::new()),
        committed_boottime: None,
        hook_budget_ms: None,
        early_starts: 0,
        actions: BTreeMap::new(),
    }
}

async fn set(ctx: &mpsc::Sender<CommitMsg>, rec: CommitRecord) {
    let (ack, rx) = oneshot::channel();
    ctx.send(CommitMsg::Set(CommitWrite {
        state: state("b1", Some(rec)),
        ack,
    }))
    .await
    .unwrap();
    rx.await.unwrap();
}

#[tokio::test]
async fn watch_value_without_commit_never_removes_it() {
    let d = dir("authority");
    let (tx, ctx, _e, _t, _h) = start(&d);
    set(&ctx, live("b1")).await;
    tx.send(marked(2)).unwrap();
    let got = file_where(&d, "the watch write", |s| s.sources[0].power_value == 2).await;
    assert_eq!(got.commit, Some(live("b1")));
}

#[tokio::test]
async fn clear_message_removes_commit() {
    let d = dir("clear");
    let (tx, ctx, _e, _t, _h) = start(&d);
    set(&ctx, dry("b1", "charge")).await;
    ctx.send(CommitMsg::Clear).await.unwrap();
    tx.send(marked(2)).unwrap();
    let got = file_where(&d, "the watch write", |s| s.sources[0].power_value == 2).await;
    assert_eq!(got.commit, None);
}

#[tokio::test]
async fn stamp_is_seeded_and_reset_on_reason_change() {
    let d = dir("seed");
    let (_tx, rx) = watch::channel(PersistedState::new("b1"));
    let (ctx, crx) = mpsc::channel(4);
    let (etx, _erx) = broadcast::channel(16);
    let cfg = StoreConfig {
        dir: d.clone(),
        trace: None,
        commit: Some(dry("b1", "charge")),
        blocked: false,
    };
    tokio::spawn(run(cfg, rx, crx, etx));
    set(&ctx, dry_empty("b1", "charge")).await;
    assert_eq!(
        read(&d).commit,
        Some(dry("b1", "charge")),
        "seeded stamp reused"
    );
    set(&ctx, dry_empty("b1", "runtime")).await;
    match read(&d).commit.unwrap() {
        CommitRecord::DryRun { committed_at, .. } => {
            assert_ne!(committed_at.0, "2026-12-09T10:21:00Z");
            assert_eq!(committed_at.0.len(), 20);
        }
        CommitRecord::Live { .. } => panic!(),
    }
}

#[test]
fn empty_boot_id_never_resumes() {
    let d = dir("emptyboot");
    put(&d, &state("", Some(live(""))));
    let r = load(&d, "", bt(5.0));
    assert!(r.new_boot && !has_commit_input(&r) && r.state.commit.is_none());
    assert!(!r.inputs.iter().any(|i| matches!(i, Input::Restore(_))));
}

#[test]
fn failed_move_aside_blocks_writes() {
    let d = dir("blocked");
    let body = newer_doc("b1", "b1");
    std::fs::write(d.join(STATE_FILE), &body).unwrap();
    let r = load_with(&d, "b1", bt(5.0), &|_, _| {
        Err(std::io::Error::other("nope"))
    });
    assert!(r.newer && r.write_blocked);
    assert_eq!(std::fs::read(d.join(STATE_FILE)).unwrap(), body);
}

#[tokio::test]
async fn blocked_store_never_writes_and_reports() {
    let d = dir("blocked-run");
    let body = newer_doc("b1", "b1");
    std::fs::write(d.join(STATE_FILE), &body).unwrap();
    let (tx, rx) = watch::channel(PersistedState::new("b1"));
    let (_ctx, crx) = mpsc::channel(4);
    let (etx, mut erx) = broadcast::channel(16);
    let cfg = StoreConfig {
        dir: d.clone(),
        trace: None,
        commit: None,
        blocked: true,
    };
    tokio::spawn(run(cfg, rx, crx, etx));
    tx.send(state("b1", None)).unwrap();
    assert_eq!(next_event(&mut erx).await.name, EventName::StateWriteFailed);
    assert_eq!(std::fs::read(d.join(STATE_FILE)).unwrap(), body);
}

#[test]
fn two_corrupt_moves_in_one_second_keep_both() {
    let d = dir("twice");
    for _ in 0..2 {
        std::fs::write(d.join(STATE_FILE), b"{bad").unwrap();
        let _ = load(&d, "b1", bt(1.0));
    }
    let n = std::fs::read_dir(&d)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("state.json.corrupt-")
        })
        .count();
    assert_eq!(n, 2);
}

fn dry(boot: &str, reason: &str) -> CommitRecord {
    CommitRecord::DryRun {
        boot_id: boot.into(),
        reason: reason.into(),
        committed_at: Rfc3339("2026-12-09T10:21:00Z".into()),
    }
}

async fn offer(ctx: &mpsc::Sender<CommitMsg>, rec: CommitRecord) {
    let (ack, _rx) = oneshot::channel();
    ctx.send(CommitMsg::Set(CommitWrite {
        state: state("b1", Some(rec)),
        ack,
    }))
    .await
    .unwrap();
}

#[tokio::test]
async fn held_live_commit_ignores_clear_dry_run_and_other_reason() {
    let d = dir("liveheld");
    let (tx, ctx, _e, _t, _h) = start(&d);
    set(&ctx, live("b1")).await;
    ctx.send(CommitMsg::Clear).await.unwrap();
    offer(&ctx, dry("b1", "charge")).await;
    offer(&ctx, cleared("b1", "runtime")).await;
    offer(&ctx, cleared("other", "charge")).await;
    // Queued commit messages go first, so this write comes after them all.
    tx.send(marked(2)).unwrap();
    let got = file_where(&d, "the watch write", |s| s.sources[0].power_value == 2).await;
    assert_eq!(got.commit, Some(live("b1")));
}

#[tokio::test]
async fn held_live_commit_accepts_progress_for_same_boot_and_reason() {
    let d = dir("liveprogress");
    let (_tx, ctx, _e, _t, _h) = start(&d);
    set(&ctx, live("b1")).await;
    let mut rec = live("b1");
    if let CommitRecord::Live { actions, .. } = &mut rec {
        actions.insert(
            "poweroff".into(),
            ActionProgress {
                stage: Stage::PowerOff,
                attempts: 2,
                done: false,
                last_error: None,
            },
        );
    }
    set(&ctx, rec.clone()).await;
    assert_eq!(read(&d).commit, Some(rec));
}

#[tokio::test]
async fn clear_still_drops_a_dry_run_record() {
    let d = dir("dryclear");
    let (_tx, ctx, _e, _t, _h) = start(&d);
    set(&ctx, dry("b1", "charge")).await;
    ctx.send(CommitMsg::Clear).await.unwrap();
    file_where(&d, "the cleared record", |s| s.commit.is_none()).await;
}

fn dry_empty(boot: &str, reason: &str) -> CommitRecord {
    CommitRecord::DryRun {
        boot_id: boot.into(),
        reason: reason.into(),
        committed_at: Rfc3339(String::new()),
    }
}

// ---- hook timers -------------------------------------------------------

fn timers() -> PersistedHooks {
    PersistedHooks {
        conditions: vec![PersistedCondition {
            device: "server".into(),
            trigger: "on_battery".into(),
            since: bt(10.0),
        }],
        fired: vec![PersistedFired {
            hook: "tell-me".into(),
            device: "server".into(),
            trigger: "on_battery".into(),
        }],
    }
}

#[test]
fn hook_timers_survive_a_restart_in_the_same_boot() {
    let d = dir("hooks-same");
    let mut s = state("b1", None);
    s.hooks = timers();
    put(&d, &s);
    let r = load(&d, "b1", bt(5.0));
    assert!(!r.new_boot);
    assert_eq!(r.state.hooks, timers());
}

#[test]
fn a_new_boot_discards_hook_timers() {
    let d = dir("hooks-boot");
    let mut s = state("b1", None);
    s.hooks = timers();
    put(&d, &s);
    let r = load(&d, "b2", bt(5.0));
    assert!(r.new_boot);
    assert!(r.state.hooks.is_empty(), "{:?}", r.state.hooks);
}

#[test]
fn a_file_from_before_hook_timers_loads() {
    let d = dir("hooks-old");
    std::fs::write(d.join(STATE_FILE), GOLDEN).unwrap();
    let r = load(&d, "3f2b...", bt(5.0));
    assert!(!r.new_boot);
    assert!(r.state.hooks.is_empty());
    assert_eq!(r.state.sources.len(), 1);
    // Nothing new in the file when there is nothing to say.
    let v: serde_json::Value = serde_json::to_value(PersistedState::new("b")).unwrap();
    assert!(v.get("hooks").is_none(), "{v}");
}

#[tokio::test]
async fn the_store_writes_the_hook_timers_into_every_write() {
    let d = dir("hooks-write");
    let (tx, rx) = watch::channel(PersistedState::new("b1"));
    let (htx, hrx) = watch::channel(PersistedHooks::default());
    let (_ctx, crx) = mpsc::channel(4);
    let (etx, _erx) = broadcast::channel(16);
    let cfg = StoreConfig {
        dir: d.clone(),
        trace: None,
        commit: None,
        blocked: false,
    };
    tokio::spawn(run_with_hooks(cfg, rx, crx, etx, hrx));
    htx.send(timers()).unwrap();
    // A change of the timers alone writes them.
    file_where(&d, "the timers", |s| s.hooks == timers()).await;
    tx.send(state("b1", None)).unwrap();
    let got = file_where(&d, "the policy's write", |s| s.sources.len() == 1).await;
    assert_eq!(got.hooks, timers(), "the policy's write keeps them");
    htx.send(PersistedHooks::default()).unwrap();
    file_where(&d, "the cleared timers", |s| s.hooks.is_empty()).await;
}
