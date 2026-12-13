//! Staged hooks: the three triggers
//! that run inside the shutdown path. `shutdown_pending` and
//! `shutdown_cancelled` run from the scheduler; `shutdown` runs from the
//! action runner, as its earlier stage, under a budget.
//!
//! What is kept here is what a restart in the same boot needs: the
//! countdown's identity and which staged hooks ran for it or for the
//! commit. It is written beside the commit record, never ahead of it and
//! never as part of it, so no write of this kind can fail or delay it.

use std::sync::Arc;
use std::time::Duration;

use rupsd_action_host::KILL_GRACE;
use rupsd_types::{
    Action, ActionError, CheckResult, HookEvent, HookResult, HookTrigger, PersistedCommitHooks,
    PersistedCountdown, PersistedStaged, PersistedStagedRun, Stage,
};
use tokio::sync::watch;

use super::{HookDef, Live, Units, check_backend, log_finished, run_checked, shutdown_budget};
use crate::daemon::runner::{DynAction, HookCall, HookPlan, StagedHooks};
use crate::daemon::{ClockSource, Events};
use crate::events;

/// What the staged hooks keep in `state.json`, shared by the scheduler
/// (countdown hooks) and the runner's hooks (commit hooks).
#[derive(Clone)]
pub struct StagedLog {
    tx: Arc<watch::Sender<PersistedStaged>>,
}

impl StagedLog {
    /// The log, started from what a restart in the same boot kept, and
    /// the receiver the state store merges into every write.
    pub fn new(restored: PersistedStaged) -> (StagedLog, watch::Receiver<PersistedStaged>) {
        let (tx, rx) = watch::channel(restored);
        (StagedLog { tx: Arc::new(tx) }, rx)
    }

    pub fn snapshot(&self) -> PersistedStaged {
        self.tx.borrow().clone()
    }

    pub fn run(&self, hook: &str, key: &str) -> Option<PersistedStagedRun> {
        self.tx
            .borrow()
            .runs
            .iter()
            .find(|r| r.hook == hook && r.key == key)
            .cloned()
    }

    fn upsert(&self, hook: &str, key: &str, trigger: HookTrigger, result: Option<HookResult>) {
        let result = result.map(|r| r.as_str().to_owned());
        self.tx.send_if_modified(|st| {
            match st.runs.iter_mut().find(|r| r.hook == hook && r.key == key) {
                Some(r) if r.result == result => false,
                Some(r) => {
                    r.result = result;
                    true
                }
                None => {
                    st.runs.push(PersistedStagedRun {
                        hook: hook.to_owned(),
                        key: key.to_owned(),
                        trigger: trigger.as_str().to_owned(),
                        started: true,
                        result,
                    });
                    true
                }
            }
        });
    }

    /// A run begins (or begins again after a restart).
    pub fn started(&self, hook: &str, key: &str, trigger: HookTrigger) {
        self.upsert(hook, key, trigger, None);
    }

    pub fn finished(&self, hook: &str, key: &str, trigger: HookTrigger, result: HookResult) {
        self.upsert(hook, key, trigger, Some(result));
    }

    pub fn set_countdown(&self, c: Option<PersistedCountdown>) {
        self.tx.send_if_modified(|st| {
            if st.countdown == c {
                false
            } else {
                st.countdown = c;
                true
            }
        });
    }

    /// The runs of countdowns other than `keep` are forgotten.
    pub fn prune(&self, keep: &[&str]) {
        self.tx.send_if_modified(|st| {
            let before = st.runs.len();
            st.runs
                .retain(|r| !r.key.starts_with("countdown:") || keep.contains(&r.key.as_str()));
            st.runs.len() != before
        });
    }

    pub fn commit(&self) -> Option<PersistedCommitHooks> {
        self.tx.borrow().commit.clone()
    }

    /// The commit the `shutdown` hooks belong to; the runs of an earlier
    /// commit are forgotten.
    pub fn set_commit(&self, key: &str, no_wait: bool) {
        self.tx.send_if_modified(|st| {
            let next = Some(PersistedCommitHooks {
                key: key.to_owned(),
                no_wait,
            });
            let before = st.runs.len();
            st.runs
                .retain(|r| !r.key.starts_with("commit:") || r.key == key);
            if st.commit == next && st.runs.len() == before {
                false
            } else {
                st.commit = next;
                true
            }
        });
    }
}

/// What a hook would do, for the log line of a dry-run: the command, or
/// the host of the URL (the rest of it may be a secret).
pub(super) fn what(def: &HookDef) -> String {
    match (&def.http, &def.unit) {
        (_, Some(u)) => format!("start {u}"),
        (Some(h), None) => format!("{h:?}"),
        (None, None) => def.argv.join(" "),
    }
}

/// One `shutdown` hook of one commit, as an action of the runner's
/// earlier stage.
struct HookAction {
    def: HookDef,
    node: String,
    ev: HookEvent,
    grace: Duration,
    key: String,
    /// `None` in dry-run: a rehearsal leaves no record.
    log: Option<StagedLog>,
    out: Events,
    units: Units,
}

impl Action for HookAction {
    fn name(&self) -> &str {
        &self.def.name
    }

    fn stage(&self) -> Stage {
        Stage::PreShutdown
    }

    async fn check(&self) -> CheckResult {
        let r = check_backend(&self.def, &self.units).await;
        CheckResult {
            ok: r.is_ok(),
            detail: r.err().unwrap_or_else(|| "ok".to_owned()),
            checked_at: self.out.at(),
        }
    }

    async fn run(&self, _deadline: rupsd_types::BootTime) -> Result<(), ActionError> {
        let name = &self.def.name;
        let trigger = self.def.trigger;
        if let Some(log) = &self.log {
            log.started(name, &self.key, trigger);
        }
        // The runner drops this future when the budget ends: the command
        // is killed with it, and the run stays "started" in the record.
        let (report, _) =
            run_checked(&self.def, &self.node, &self.ev, self.grace, &self.units).await;
        log_finished(name, trigger, &report);
        self.out.emit(events::hook_finished_report(
            &self.out.at(),
            name,
            trigger,
            &report,
        ));
        if let Some(log) = &self.log {
            log.finished(name, &self.key, trigger, report.result);
        }
        match report.result {
            HookResult::Ok => Ok(()),
            r => Err(ActionError {
                detail: format!(
                    "hook {name} {}{}",
                    r.as_str(),
                    report.note.map(|n| format!(": {n}")).unwrap_or_default()
                ),
            }),
        }
    }
}

/// The `shutdown` hooks of the running config, for the runner.
pub struct HookStaged {
    live: watch::Receiver<Arc<Live>>,
    log: StagedLog,
    out: Events,
    clock: Arc<dyn ClockSource>,
    /// SIGTERM to SIGKILL; tests shorten it.
    pub grace: Duration,
    units: Units,
}

impl HookStaged {
    /// Where the `unit` hooks start their units and write their context.
    #[must_use]
    pub fn with_units(mut self, units: Units) -> Self {
        self.units = units;
        self
    }

    pub fn new(
        live: watch::Receiver<Arc<Live>>,
        log: StagedLog,
        out: Events,
        clock: Arc<dyn ClockSource>,
    ) -> Self {
        Self {
            live,
            log,
            out,
            clock,
            grace: KILL_GRACE,
            units: Units::none(),
        }
    }

    fn event(&self, call: &HookCall) -> HookEvent {
        let secs = |d: Duration| i64::try_from(d.as_secs()).ok();
        HookEvent {
            trigger: HookTrigger::Shutdown,
            device: None,
            timestamp: events::rfc3339(self.clock.wall_secs()),
            reason: call.reason.clone(),
            dry_run: call.dry_run,
            deadline_secs: Some(call.remaining.as_secs()),
            power: call.ctx.power,
            charge: call.ctx.charge,
            runtime: call.ctx.runtime.and_then(secs),
            on_battery_secs: None,
            after_s: None,
            test: false,
        }
    }
}

impl StagedHooks for HookStaged {
    /// The largest `timeout` of the enabled `shutdown` hooks. The NUT
    /// output's host sync joins the maximum here when it is built.
    fn budget(&self) -> Duration {
        shutdown_budget(&self.live.borrow().hooks).0
    }

    fn plan(&self, call: &HookCall) -> HookPlan {
        let live = self.live.borrow().clone();
        // The first run of this commit may have decided not to wait: a
        // restart keeps that decision.
        let no_wait = call.no_wait
            || self
                .log
                .commit()
                .is_some_and(|c| c.key == call.key && c.no_wait);
        if !call.dry_run {
            self.log.set_commit(&call.key, no_wait);
        }
        let mut actions: Vec<Arc<dyn DynAction>> = Vec::new();
        for def in live
            .hooks
            .iter()
            .filter(|d| d.enabled && d.trigger == HookTrigger::Shutdown)
        {
            if call.dry_run && !def.rehearse {
                tracing::warn!(
                    hook = %def.name,
                    "dry-run: the shutdown hook would run now ({}); it does not rehearse, so it is not run",
                    what(def)
                );
                continue;
            }
            if !call.dry_run
                && self
                    .log
                    .run(&def.name, &call.key)
                    .is_some_and(|r| r.result.is_some())
            {
                tracing::info!(hook = %def.name, "the shutdown hook already finished for this commit");
                continue;
            }
            actions.push(Arc::new(HookAction {
                def: def.clone(),
                node: live.node.clone(),
                ev: self.event(call),
                grace: self.grace,
                key: call.key.clone(),
                log: (!call.dry_run).then(|| self.log.clone()),
                out: self.out.clone(),
                units: self.units.clone(),
            }));
        }
        HookPlan { actions, no_wait }
    }
}

#[cfg(test)]
mod scheduler_tests;
#[cfg(test)]
mod tests;
