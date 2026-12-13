//! StateStore, persisted state, boot ID, commit record. Persistence never exits the daemon.
use rupsd_policy::{Input, Restored as PolicyRestored};
use rupsd_types::{
    BootTime, CommitRecord, Event, PersistedHooks, PersistedSource, PersistedStaged,
    PersistedState, Power, Rfc3339, STATE_VERSION,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

pub const STATE_FILE: &str = "state.json";

/// A step of the atomic write, for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    FileSynced,
    Renamed,
    DirSynced,
}

pub type Trace = std::sync::Arc<std::sync::Mutex<Vec<Step>>>;

#[derive(Debug)]
pub struct Restored {
    pub inputs: Vec<Input>,
    pub events: Vec<Event>,
    pub state: PersistedState,
    pub new_boot: bool,
    pub newer: bool,
    /// A newer file could not be moved aside: writing would overwrite it.
    pub write_blocked: bool,
}

/// Messages on the commit channel. The store keeps the last commit record
/// as the authority and puts it on every write; only `Clear` removes it.
#[derive(Debug)]
pub enum CommitMsg {
    Set(CommitWrite),
    /// Like `Set`, but a dry-run record of the held live record's own
    /// boot replaces it: the operator disabled the action, so the resumed
    /// record must not stay live.
    Supersede(CommitWrite),
    Clear,
}

#[derive(Debug)]
pub struct CommitWrite {
    pub state: PersistedState,
    pub ack: oneshot::Sender<()>,
}

#[derive(Debug)]
pub struct StoreConfig {
    pub dir: PathBuf,
    pub trace: Option<Trace>,
    /// The restored live commit record (seeds the authority and its stamp).
    pub commit: Option<CommitRecord>,
    /// Never write (see `Restored::write_blocked`).
    pub blocked: bool,
}

type Rename<'a> = &'a dyn Fn(&Path, &Path) -> std::io::Result<()>;

static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unique_suffix() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{ms}-{n}", file_stamp())
}

fn file_stamp() -> String {
    now_rfc3339()
        .0
        .chars()
        .filter(char::is_ascii_digit)
        .collect()
}

fn now_rfc3339() -> Rfc3339 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    Rfc3339(crate::events::rfc3339(secs))
}

fn blank(boot_id: &str) -> PersistedState {
    PersistedState::new(boot_id)
}

/// Read `state.json` and decide what the engine gets.
/// Never executes anything and never fails: every problem is an event.
pub fn load(dir: &Path, boot_id: &str, since: BootTime) -> Restored {
    load_with(dir, boot_id, since, &|a, b| std::fs::rename(a, b))
}

fn load_with(dir: &Path, boot_id: &str, since: BootTime, rename: Rename) -> Restored {
    let path = dir.join(STATE_FILE);
    let new_boot = |events: Vec<Event>, state, inputs, newer| Restored {
        inputs,
        events,
        state,
        new_boot: true,
        newer,
        write_blocked: false,
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return new_boot(vec![], blank(boot_id), vec![], false);
        }
        Err(e) => return corrupt(dir, &path, boot_id, &e.to_string(), rename),
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return corrupt(dir, &path, boot_id, &e.to_string(), rename),
    };
    if let Some(found) = value.get("v").and_then(serde_json::Value::as_u64)
        && found > u64::from(STATE_VERSION)
    {
        tracing::error!(found, "state.json has a newer version; kept, no restore");
        let ev = crate::events::state_file_newer(&now_rfc3339(), found, u64::from(STATE_VERSION));
        // Best effort: a same-boot live commit of a newer file is never
        // dropped; the file itself is moved aside, never overwritten.
        let mut state = blank(boot_id);
        let mut inputs = Vec::new();
        let same_boot = !boot_id.is_empty()
            && value.get("boot_id").and_then(serde_json::Value::as_str) == Some(boot_id);
        if same_boot
            && let Some(rec) = value
                .get("commit")
                .and_then(|c| serde_json::from_value::<CommitRecord>(c.clone()).ok())
            && let CommitRecord::Live { boot_id: b, .. } = &rec
            && b == boot_id
        {
            inputs.push(Input::RestoreCommit(rec.clone()));
            state.commit = Some(rec);
        }
        let moved = dir.join(format!("{STATE_FILE}.newer-{}", unique_suffix()));
        let blocked = rename(&path, &moved).is_err();
        if blocked {
            tracing::error!("cannot move the newer state file aside; writes blocked");
        }
        let mut r = new_boot(vec![ev], state, inputs, true);
        r.write_blocked = blocked;
        return r;
    }
    let old: PersistedState = match serde_json::from_value::<PersistedState>(value) {
        Ok(s) if s.v == STATE_VERSION => s,
        Ok(s) => {
            return corrupt(
                dir,
                &path,
                boot_id,
                &format!("unsupported v {}", s.v),
                rename,
            );
        }
        Err(e) => return corrupt(dir, &path, boot_id, &e.to_string(), rename),
    };
    let mut state = blank(boot_id);
    let mut inputs = Vec::new();
    if !boot_id.is_empty() && old.boot_id == boot_id {
        for s in &old.sources {
            inputs.push(Input::Restore(PolicyRestored {
                name: s.name.clone(),
                last_power: s.last_power,
                on_battery_since: s.on_battery_since,
                last_ok: s.last_ok,
                since,
            }));
        }
        state.sources = old.sources;
        state.hooks = old.hooks;
        state.staged = old.staged;
        state.self_test = old.self_test;
        if let Some(rec) = old.commit {
            inputs.push(Input::RestoreCommit(rec.clone()));
            if matches!(rec, CommitRecord::Live { .. }) {
                state.commit = Some(rec);
            }
        }
        Restored {
            inputs,
            events: vec![],
            state,
            new_boot: false,
            newer: false,
            write_blocked: false,
        }
    } else {
        // Another boot: times mean nothing, the commit is logged and cleared.
        state.sources = old
            .sources
            .into_iter()
            .map(|s| PersistedSource {
                last_power: Power::Unknown,
                on_battery_since: None,
                last_ok: None,
                ..s
            })
            .collect();
        // A hold is of the old boot; the day of the last test start is
        // kept, measured by the wall clock from now on.
        state.self_test.starts = old
            .self_test
            .starts
            .into_iter()
            .map(|s| rupsd_types::PersistedTestStart { at: None, ..s })
            .collect();
        if let Some(rec) = old.commit
            && !boot_id.is_empty()
        {
            inputs.push(Input::RestoreCommit(rec));
        }
        new_boot(vec![], state, inputs, false)
    }
}

fn corrupt(dir: &Path, path: &Path, boot_id: &str, error: &str, rename: Rename) -> Restored {
    let moved = dir.join(format!("{STATE_FILE}.corrupt-{}", unique_suffix()));
    if let Err(e) = rename(path, &moved) {
        tracing::error!(error = %e, "cannot move the corrupt state file aside");
    }
    tracing::error!(error, moved_to = %moved.display(), "state.json is corrupt; new boot");
    let ev = crate::events::state_file_corrupt(&now_rfc3339(), &moved.display().to_string(), error);
    // A commit that cannot be tied to this boot is dropped, never resumed.
    Restored {
        inputs: vec![],
        events: vec![ev],
        state: blank(boot_id),
        new_boot: true,
        newer: false,
        write_blocked: false,
    }
}

/// Temp in the same dir, fsync, rename, fsync dir.
fn write_atomic(dir: &Path, bytes: &[u8], trace: Option<&Trace>) -> std::io::Result<()> {
    let note = |s| {
        if let Some(t) = trace {
            t.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(s);
        }
    };
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("{STATE_FILE}.tmp-{}-{n}", std::process::id()));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        note(Step::FileSynced);
        std::fs::rename(&tmp, dir.join(STATE_FILE))?;
        note(Step::Renamed);
        std::fs::File::open(dir)?.sync_all()?;
        note(Step::DirSynced);
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

struct Store {
    cfg: StoreConfig,
    events: broadcast::Sender<Event>,
    /// The authority for the commit record: the last one set, stamped.
    commit: Option<CommitRecord>,
    /// The hook scheduler's timers; they go on every write.
    hooks: watch::Receiver<PersistedHooks>,
    /// The staged hooks' record; it goes on every write too, and its
    /// own changes never wait for or fail a commit record.
    staged: watch::Receiver<PersistedStaged>,
}

fn same_commit(a: &CommitRecord, b: &CommitRecord) -> bool {
    match (a, b) {
        (
            CommitRecord::Live {
                boot_id: x,
                reason: r,
                ..
            },
            CommitRecord::Live {
                boot_id: y,
                reason: q,
                ..
            },
        )
        | (
            CommitRecord::DryRun {
                boot_id: x,
                reason: r,
                ..
            },
            CommitRecord::DryRun {
                boot_id: y,
                reason: q,
                ..
            },
        ) => x == y && r == q,
        _ => false,
    }
}

fn stamp_of(rec: &mut CommitRecord) -> &mut Rfc3339 {
    match rec {
        CommitRecord::Live { committed_at, .. } | CommitRecord::DryRun { committed_at, .. } => {
            committed_at
        }
    }
}

impl Store {
    /// `committed_at` is stamped when the record is first written and
    /// reused while mode and reason stay the same.
    /// A held live record is never dropped or replaced: only progress for
    /// the same boot and reason is accepted. Returns whether it was taken.
    fn set_commit(&mut self, mut rec: CommitRecord) -> bool {
        if let Some(held @ CommitRecord::Live { .. }) = &self.commit
            && !(matches!(rec, CommitRecord::Live { .. }) && same_commit(held, &rec))
        {
            tracing::error!("ignoring a commit record that would replace the live one");
            return false;
        }
        if stamp_of(&mut rec).0.is_empty() {
            let prev = self
                .commit
                .as_mut()
                .filter(|p| same_commit(p, &rec))
                .map(|p| stamp_of(p).clone())
                .filter(|t| !t.0.is_empty());
            *stamp_of(&mut rec) = prev.unwrap_or_else(now_rfc3339);
        }
        self.commit = Some(rec);
        true
    }

    async fn write(&mut self, mut st: PersistedState) -> bool {
        st.commit = self.commit.clone();
        st.hooks = self.hooks.borrow().clone();
        st.staged = self.staged.borrow().clone();
        st.written_at = now_rfc3339();
        let path = self.cfg.dir.join(STATE_FILE);
        let res = if self.cfg.blocked {
            Err(std::io::Error::other(
                "a newer state.json could not be moved aside; not overwriting it",
            ))
        } else {
            let dir = self.cfg.dir.clone();
            let trace = self.cfg.trace.clone();
            tokio::task::spawn_blocking(move || {
                let bytes = serde_json::to_vec(&st).map_err(std::io::Error::other)?;
                write_atomic(&dir, &bytes, trace.as_ref())
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        };
        match res {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(error = %e, path = %path.display(), "state write failed");
                let _ = self.events.send(crate::events::state_write_failed(
                    &now_rfc3339(),
                    &path.display().to_string(),
                    &e.to_string(),
                ));
                false
            }
        }
    }
}

/// The StateStore task: coalesces the watch, writes commit records on
/// request and acks after fsync. A failed write is reported and retried on
/// the next change; the task only ends when both inputs are closed.
#[cfg(test)]
pub async fn run(
    cfg: StoreConfig,
    rx: watch::Receiver<PersistedState>,
    commits: mpsc::Receiver<CommitMsg>,
    events: broadcast::Sender<Event>,
) {
    let (_keep, hooks) = watch::channel(PersistedHooks::default());
    run_with_hooks(cfg, rx, commits, events, hooks).await;
}

/// [`run`], with the hook scheduler's timers merged into every write.
#[cfg(test)]
pub async fn run_with_hooks(
    cfg: StoreConfig,
    rx: watch::Receiver<PersistedState>,
    commits: mpsc::Receiver<CommitMsg>,
    events: broadcast::Sender<Event>,
    hooks: watch::Receiver<PersistedHooks>,
) {
    let (_keep, staged) = watch::channel(PersistedStaged::default());
    run_with_staged(cfg, rx, commits, events, hooks, staged).await;
}

/// [`run_with_hooks`], with the staged hooks' record merged in too.
pub async fn run_with_staged(
    cfg: StoreConfig,
    mut rx: watch::Receiver<PersistedState>,
    mut commits: mpsc::Receiver<CommitMsg>,
    events: broadcast::Sender<Event>,
    hooks: watch::Receiver<PersistedHooks>,
    staged: watch::Receiver<PersistedStaged>,
) {
    let seed = cfg.commit.clone();
    let mut store = Store {
        cfg,
        events,
        commit: None,
        hooks: hooks.clone(),
        staged: staged.clone(),
    };
    if let Some(rec) = seed {
        store.set_commit(rec);
    }
    let mut hooks = hooks;
    let mut staged = staged;
    let (mut watch_open, mut commits_open, mut hooks_open, mut staged_open) =
        (true, true, true, true);
    while watch_open || commits_open {
        tokio::select! {
            biased;
            c = commits.recv(), if commits_open => match c {
                Some(m @ (CommitMsg::Set(_) | CommitMsg::Supersede(_))) => {
                    let supersede = matches!(m, CommitMsg::Supersede(_));
                    let (CommitMsg::Set(CommitWrite { state, ack })
                    | CommitMsg::Supersede(CommitWrite { state, ack })) = m
                    else {
                        continue;
                    };
                    if supersede
                        && let (Some(CommitRecord::Live { boot_id: a, .. }), Some(CommitRecord::DryRun { boot_id: b, .. })) =
                            (&store.commit, &state.commit)
                        && a == b
                    {
                        tracing::warn!("the live commit record is replaced by a dry-run one: the action is disabled");
                        store.commit = None;
                    }
                    let taken = state.commit.clone().is_none_or(|rec| store.set_commit(rec));
                    if store.write(state).await && taken {
                        let _ = ack.send(());
                    }
                }
                Some(CommitMsg::Clear) => {
                    if matches!(store.commit, Some(CommitRecord::Live { .. })) {
                        tracing::error!("ignoring a clear of the live commit record");
                    } else {
                        store.commit = None;
                        let st = rx.borrow().clone();
                        store.write(st).await;
                    }
                }
                None => commits_open = false,
            },
            r = rx.changed(), if watch_open => match r {
                Ok(()) => {
                    let st = rx.borrow_and_update().clone();
                    store.write(st).await;
                }
                Err(_) => watch_open = false,
            },
            r = hooks.changed(), if hooks_open => match r {
                Ok(()) => {
                    let st = rx.borrow().clone();
                    store.write(st).await;
                }
                Err(_) => hooks_open = false,
            },
            r = staged.changed(), if staged_open => match r {
                Ok(()) => {
                    let st = rx.borrow().clone();
                    store.write(st).await;
                }
                Err(_) => staged_open = false,
            },
        }
    }
}

#[cfg(test)]
mod tests;
