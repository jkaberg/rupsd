//! The listener and the connection tasks. Every wait is bounded: a line
//! has a deadline, a reply has a deadline, and the number of connections
//! is capped in total and per address.
use crate::config::{NutConfig, Users};
use crate::logins::{FsdCounts, Logins};
use crate::proto::{Session, World, err};
use crate::status::Overlay;
use crate::wire::{LineError, read_line};
use rupsd_types::{DeviceView, Health, HealthState, PolicyState};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Bind the listener. A failure is the caller's to report (degraded
/// health), never a reason to stop the daemon.
pub async fn bind(cfg: &NutConfig) -> Result<TcpListener, String> {
    TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", cfg.listen))
}

#[derive(Debug, Default)]
struct Counts {
    total: usize,
    /// Connections that have not logged in (restricted ones included).
    unauth: usize,
    per_addr: BTreeMap<IpAddr, usize>,
}

struct Shared {
    cfg: NutConfig,
    users: Users,
    logins: Arc<Logins>,
    counts: Mutex<Counts>,
    next_id: AtomicU64,
    views: watch::Receiver<Vec<DeviceView>>,
    policy: Option<watch::Receiver<PolicyState>>,
}

impl Shared {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A slot for a connection from `ip`, and whether it is a reserved
    /// one (login only); `None` when a cap is reached.
    fn admit(self: &Arc<Self>, ip: IpAddr) -> Option<(Slot, bool)> {
        let l = &self.cfg.limits;
        let mut c = self.counts();
        if c.total >= l.connections {
            return None;
        }
        let per = c.per_addr.entry(ip).or_default();
        if *per >= l.per_address {
            return None;
        }
        *per += 1;
        let restricted = c.unauth >= l.connections.saturating_sub(l.reserved);
        c.total += 1;
        c.unauth += 1;
        drop(c);
        Some((
            Slot {
                shared: self.clone(),
                ip,
                unauth: true,
            },
            restricted,
        ))
    }
}

/// One connection's place in the counts, returned on drop.
struct Slot {
    shared: Arc<Shared>,
    ip: IpAddr,
    unauth: bool,
}

impl Slot {
    /// The connection logged in: it no longer counts against the
    /// anonymous places.
    fn promote(&mut self) {
        if self.unauth {
            self.unauth = false;
            let mut c = self.shared.counts();
            c.unauth = c.unauth.saturating_sub(1);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut c = self.shared.counts();
        c.total = c.total.saturating_sub(1);
        if self.unauth {
            c.unauth = c.unauth.saturating_sub(1);
        }
        if let Some(n) = c.per_addr.get_mut(&self.ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                c.per_addr.remove(&self.ip);
            }
        }
    }
}

/// The server: its settings, the users and the device views.
#[derive(Debug)]
pub struct NutServer {
    cfg: NutConfig,
    users: Users,
    views: watch::Receiver<Vec<DeviceView>>,
    policy: Option<watch::Receiver<PolicyState>>,
    logins: Arc<Logins>,
}

/// A cheap handle on a server's state, taken before `run` consumes it.
#[derive(Debug, Clone)]
pub struct NutHandle {
    logins: Arc<Logins>,
}

impl NutHandle {
    /// Logged-in clients and how many have read a status with `FSD` since
    /// the live commit. Host sync counts per client instead (`host_sync`).
    pub fn fsd_counts(&self) -> FsdCounts {
        self.logins.fsd_counts()
    }

    pub(crate) fn logins(&self) -> &Logins {
        &self.logins
    }
}

impl NutServer {
    /// Read the password files, then build. A bad file is an error.
    pub fn new(
        cfg: NutConfig,
        views: watch::Receiver<Vec<DeviceView>>,
    ) -> Result<NutServer, String> {
        let users = Users::load(&cfg.users)?;
        Ok(NutServer::with_users(cfg, users, views))
    }

    pub fn with_users(
        cfg: NutConfig,
        users: Users,
        views: watch::Receiver<Vec<DeviceView>>,
    ) -> NutServer {
        NutServer {
            cfg,
            users,
            views,
            policy: None,
            logins: Arc::default(),
        }
    }

    /// Feed the policy state in: `LB` for critical sources and `FSD` after
    /// a live commit. Without it neither word is ever added.
    #[must_use]
    pub fn with_policy(mut self, policy: watch::Receiver<PolicyState>) -> NutServer {
        self.policy = Some(policy);
        self
    }

    /// A handle for reading the per-client `FSD` counts.
    pub fn handle(&self) -> NutHandle {
        NutHandle {
            logins: self.logins.clone(),
        }
    }

    /// Bind, retrying with a doubling delay (`min` up to `max`) while the
    /// port is unavailable, then serve. `health` says `Degraded` with the
    /// reason while unbound and `Ok` once listening. Ends on cancellation.
    pub async fn run_retrying(
        self,
        health: watch::Sender<Health>,
        min: Duration,
        max: Duration,
        cancel: CancellationToken,
    ) {
        let mut delay = min;
        let listener = loop {
            match bind(&self.cfg).await {
                Ok(l) => break l,
                Err(why) => {
                    tracing::error!("nut: {why}; retrying in {delay:?}");
                    health.send_replace(Health {
                        state: HealthState::Degraded,
                        detail: why,
                    });
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(delay) => {}
                    }
                    delay = delay.saturating_mul(2).min(max);
                }
            }
        };
        tracing::info!(listen = %self.cfg.listen, "nut: listening");
        health.send_replace(Health {
            state: HealthState::Ok,
            detail: String::new(),
        });
        self.run(listener, cancel).await;
    }

    /// Serve until cancelled. Never returns an error and never panics on
    /// a client.
    pub async fn run(self, listener: TcpListener, cancel: CancellationToken) {
        let shared = Arc::new(Shared {
            cfg: self.cfg,
            users: self.users,
            logins: self.logins,
            counts: Mutex::default(),
            next_id: AtomicU64::new(1),
            views: self.views,
            policy: self.policy,
        });
        loop {
            let accepted = tokio::select! {
                () = cancel.cancelled() => return,
                a = listener.accept() => a,
            };
            let (stream, peer) = match accepted {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!("nut: accept failed: {e}");
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                    continue;
                }
            };
            let ip = peer.ip().to_canonical();
            if !shared.cfg.allows(ip) {
                tracing::debug!(%ip, "nut: refused, not in the allow list");
                continue;
            }
            let Some((slot, restricted)) = shared.admit(ip) else {
                tracing::debug!(%ip, "nut: refused, connection limit");
                continue;
            };
            let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(serve(
                shared.clone(),
                stream,
                Session::new(id, ip, restricted),
                id,
                slot,
                restricted,
                cancel.child_token(),
            ));
        }
    }
}

async fn serve(
    shared: Arc<Shared>,
    stream: TcpStream,
    mut session: Session,
    id: u64,
    mut slot: Slot,
    restricted: bool,
    cancel: CancellationToken,
) {
    let _ = stream.set_nodelay(true);
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);
    let lim = shared.cfg.limits.clone();
    let mut buf = Vec::new();
    let mut first = true;
    // One deadline from accept to a successful LOGIN on a reserved place,
    // not restarted per line.
    let login_by = tokio::time::Instant::now() + lim.pre_login_timeout;
    loop {
        let wait = if restricted && !session.logged_in() {
            login_by.saturating_duration_since(tokio::time::Instant::now())
        } else if first {
            lim.pre_login_timeout
        } else {
            lim.idle_timeout
        };
        first = false;
        let got = tokio::select! {
            () = cancel.cancelled() => break,
            g = tokio::time::timeout(wait, read_line(&mut rd, &mut buf, lim.max_line)) => g,
        };
        match got {
            Err(_) | Ok(Err(LineError::Closed | LineError::Io)) => break,
            Ok(Err(LineError::TooLong)) => {
                let _ = send(&mut wr, &err("INVALID-ARGUMENT").reply, lim.write_timeout).await;
                break;
            }
            Ok(Ok(())) => {}
        }
        let line = String::from_utf8_lossy(&buf).into_owned();
        // The borrow ends before any await: the policy loop's sender is
        // never held up by a client.
        let devices: Vec<DeviceView> = shared.views.borrow().clone();
        let overlay = shared
            .policy
            .as_ref()
            .map_or_else(Overlay::default, |p| Overlay::from_policy(&p.borrow()));
        let out = session.handle(
            &line,
            &World {
                devices: &devices,
                overlay: &overlay,
                users: &shared.users,
                logins: &shared.logins,
            },
        );
        if session.logged_in() {
            slot.promote();
        }
        if !out.reply.is_empty() && !send(&mut wr, &out.reply, lim.write_timeout).await {
            break;
        }
        // Read only counts once the reply was taken by the socket.
        if out.read_fsd {
            shared.logins.mark_fsd(id);
        }
        if out.close {
            break;
        }
    }
    shared.logins.remove(id);
}

/// Write a reply within `limit`; false when the peer did not take it.
async fn send<W: AsyncWrite + Unpin>(w: &mut W, text: &str, limit: Duration) -> bool {
    matches!(
        tokio::time::timeout(limit, async {
            w.write_all(text.as_bytes()).await?;
            w.flush().await
        })
        .await,
        Ok(Ok(()))
    )
}
