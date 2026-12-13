//! Host sync: from a live commit on, tell the
//! daemon how many of the clients that were logged in at the commit have
//! read a status with `FSD` or left. The daemon decides what to do with
//! it; this side only counts and reports, through the request seam.
use crate::server::NutHandle;
use crate::status::Overlay;
use rupsd_types::PolicyState;
use rupsd_types::request::{Origin, OutputRequest, PeerSync, RequestPort, SubmitError};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn fsd(p: &watch::Receiver<PolicyState>) -> bool {
    Overlay::from_policy(&p.borrow()).fsd()
}

/// Wait until `fsd(policy) == want`; false when cancelled or gone.
async fn until_fsd(
    policy: &mut watch::Receiver<PolicyState>,
    want: bool,
    cancel: &CancellationToken,
) -> bool {
    while fsd(policy) != want {
        tokio::select! {
            () = cancel.cancelled() => return false,
            r = policy.changed() => if r.is_err() { return false },
        }
    }
    true
}

/// Report host sync through `port` until cancelled. At each live commit
/// (`FSD` turning on) the clients logged in then are the ones counted; a
/// notice goes out at once and on every change until all are done.
/// Clients that log in later are never counted.
pub async fn host_sync(
    handle: NutHandle,
    mut policy: watch::Receiver<PolicyState>,
    port: Arc<dyn RequestPort>,
    cancel: CancellationToken,
) {
    let logins = handle.logins();
    loop {
        if !until_fsd(&mut policy, true, &cancel).await {
            return;
        }
        let mut changes = logins.watch();
        let at_commit = logins.logged_in();
        let waiting = u32::try_from(at_commit.len()).unwrap_or(u32::MAX);
        let mut last = None;
        loop {
            changes.borrow_and_update();
            let seen = u32::try_from(logins.seen(&at_commit)).unwrap_or(u32::MAX);
            let sync = PeerSync { waiting, seen };
            if last != Some(sync) {
                if !submit(&*port, sync, &cancel).await {
                    return;
                }
                last = Some(sync);
            }
            if sync.done() || !fsd(&policy) {
                break;
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                r = changes.changed() => if r.is_err() { return },
                r = policy.changed() => if r.is_err() { return },
            }
        }
        // A commit lasts until the daemon exits; only a fixture takes it
        // back, and then the next one is counted afresh.
        if !until_fsd(&mut policy, false, &cancel).await {
            return;
        }
    }
}

/// Hand one notice over. A full queue is retried shortly, so the last
/// word (all done) is not lost. False when the daemon side is gone.
async fn submit(port: &dyn RequestPort, sync: PeerSync, cancel: &CancellationToken) -> bool {
    loop {
        let req = OutputRequest::ShutdownSeen {
            sync,
            origin: Origin {
                output: "nut".into(),
                label: None,
            },
        };
        match port.submit(req) {
            Ok(()) => return true,
            Err(SubmitError::Closed) => return false,
            Err(SubmitError::Full) => {
                tokio::select! {
                    () = cancel.cancelled() => return false,
                    () = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        }
    }
}
