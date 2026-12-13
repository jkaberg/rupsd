//! Host sync: after a live commit the
//! power-off waits, inside the budget of the early stage and alongside the
//! `shutdown` hooks, until every NUT client that was logged in at the
//! commit has read `FSD` or left. The output tells the policy loop through
//! the request seam (`OutputRequest::ShutdownSeen`); the loop hands the
//! counts on through a watch, and this is the runner's side of it. No
//! veto: whatever the clients do, the wait ends with the budget.

use std::sync::Arc;
use std::time::Duration;

use rupsd_types::request::PeerSync;
use rupsd_types::{Action, ActionError, BootTime, CheckResult, Rfc3339, Stage};
use tokio::sync::watch;

use super::runner::{HookCall, HookPlan, StagedHooks};

/// The name of the host sync entry, in the log and the policy payload.
pub const NAME: &str = "hostsync";

/// The `shutdown` hooks with host sync joined to them: the budget is the
/// larger of the two, and a live plan gets one more participant.
pub struct HostSync {
    inner: Arc<dyn StagedHooks>,
    wait: Duration,
    seen: watch::Receiver<Option<PeerSync>>,
}

impl HostSync {
    /// `inner` as it is when `wait` is zero (host sync off).
    pub fn wrap(
        inner: Arc<dyn StagedHooks>,
        wait: Duration,
        seen: watch::Receiver<Option<PeerSync>>,
    ) -> Arc<dyn StagedHooks> {
        if wait.is_zero() {
            return inner;
        }
        Arc::new(HostSync { inner, wait, seen })
    }
}

impl StagedHooks for HostSync {
    /// The larger of the hooks' budget and `hostsync`: the runner stores
    /// it in the commit record, so a restart reads it back.
    fn budget(&self) -> Duration {
        self.inner.budget().max(self.wait)
    }

    /// The hooks' plan, and in a live commit the wait for the clients.
    /// A dry-run commit sends no `FSD`, so nothing is waited for.
    fn plan(&self, call: &HookCall) -> HookPlan {
        let mut plan = self.inner.plan(call);
        if !call.dry_run {
            plan.actions.push(Arc::new(Waiter {
                seen: self.seen.clone(),
                // Never longer than hostsync, and after a restart never
                // longer than what is left of the commit's budget.
                cap: self.wait.min(call.remaining),
            }));
        }
        plan
    }
}

/// The participant: done when the last notice says every client is.
struct Waiter {
    seen: watch::Receiver<Option<PeerSync>>,
    cap: Duration,
}

impl Action for Waiter {
    fn name(&self) -> &str {
        NAME
    }
    fn stage(&self) -> Stage {
        Stage::PreShutdown
    }
    async fn check(&self) -> CheckResult {
        CheckResult {
            ok: true,
            detail: "host sync".into(),
            checked_at: Rfc3339(String::new()),
        }
    }
    async fn run(&self, _deadline: BootTime) -> Result<(), ActionError> {
        let mut seen = self.seen.clone();
        let all = async {
            loop {
                if let Some(s) = *seen.borrow_and_update()
                    && s.done()
                {
                    return s;
                }
                if seen.changed().await.is_err() {
                    // Nobody reports any more: the cap ends the wait.
                    std::future::pending::<()>().await;
                }
            }
        };
        match tokio::time::timeout(self.cap, all).await {
            Ok(s) => tracing::info!(
                clients = s.waiting,
                "host sync: every NUT client has read FSD or left"
            ),
            Err(_) => {
                let s = (*self.seen.borrow()).unwrap_or_default();
                tracing::warn!(
                    clients = s.waiting,
                    seen = s.seen,
                    cap = ?self.cap,
                    "host sync: not every NUT client read FSD in time; powering off anyway"
                );
            }
        }
        Ok(())
    }
}

/// The policy payload's entry for host sync while a live commit is held.
pub fn entry(sync: PeerSync, at: Rfc3339) -> rupsd_types::ActionState {
    let detail = if sync.done() {
        format!("all {} NUT clients have read FSD or left", sync.waiting)
    } else {
        format!(
            "waiting for {} NUT clients to read FSD; {} {} read it or left",
            sync.waiting,
            sync.seen,
            if sync.seen == 1 { "has" } else { "have" }
        )
    };
    rupsd_types::ActionState {
        name: Arc::from(NAME),
        stage: Stage::PreShutdown,
        enabled: true,
        check: CheckResult {
            ok: sync.done(),
            detail,
            checked_at: at,
        },
    }
}
