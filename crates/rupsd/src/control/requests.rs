//! The receiving side: maps `shutdown` and `source_forget` to engine
//! inputs and the name store.

use std::sync::{Arc, Mutex};

use rupsd_policy::{Decision, Engine, Input, Warning};
use rupsd_types::request::{
    CommandReply, OutputRequest, PeerSync, RefuseReason, RequestPort, SubmitError,
};
use rupsd_types::time::BootTime;
use tokio::sync::{mpsc, watch};

use super::{ErrorCode, H8Request, Refusal, Reply};
use crate::manager::DeviceManager;

/// Where inputs go. The daemon wiring feeds the engine; the
/// returned decisions are the engine's immediate answer.
pub trait Sink {
    fn apply(&mut self, input: Input) -> Vec<Decision>;
}

/// A sink that steps an [`Engine`] directly.
pub struct EngineSink<C> {
    engine: Option<Engine>,
    clock: C,
}

impl<C: FnMut() -> BootTime> EngineSink<C> {
    pub fn new(engine: Engine, clock: C) -> Self {
        Self {
            engine: Some(engine),
            clock,
        }
    }

    /// The engine between steps.
    pub fn engine(&self) -> Option<&Engine> {
        self.engine.as_ref()
    }
}

impl<C: FnMut() -> BootTime> Sink for EngineSink<C> {
    fn apply(&mut self, input: Input) -> Vec<Decision> {
        let Some(engine) = self.engine.take() else {
            return Vec::new();
        };
        let (engine, decisions) = engine.step(input, (self.clock)());
        self.engine = Some(engine);
        decisions
    }
}

/// Depth of the output request queue.
pub const OUTPUT_QUEUE: usize = 16;

/// The most peers kept from shutdown acknowledgements.
const PEER_ACK_CAP: usize = 64;

/// The daemon's end of the output request port: a bounded queue that
/// never blocks the sender.
#[derive(Clone)]
pub struct OutputPort(mpsc::Sender<OutputRequest>);

impl OutputPort {
    pub fn channel() -> (Self, mpsc::Receiver<OutputRequest>) {
        let (tx, rx) = mpsc::channel(OUTPUT_QUEUE);
        (Self(tx), rx)
    }
}

impl RequestPort for OutputPort {
    fn submit(&self, req: OutputRequest) -> Result<(), SubmitError> {
        self.0.try_send(req).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => SubmitError::Full,
            mpsc::error::TrySendError::Closed(_) => SubmitError::Closed,
        })
    }
}

/// Runs a device command for an output: device, command and who asked,
/// to the reply the output gets.
pub type CommandRunner = Arc<
    dyn Fn(
            String,
            String,
            rupsd_types::request::Origin,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CommandReply> + Send>>
        + Send
        + Sync,
>;

pub struct Requests<S> {
    commands: Option<CommandRunner>,
    sink: S,
    manager: Arc<Mutex<DeviceManager>>,
    /// The live commit the acks belong to, and the peers that acked it.
    acks: Option<(String, Vec<String>)>,
    /// Notices that arrived with no live commit held.
    stray_acks: u64,
    /// Host sync of the live commit held, as the output last told; the
    /// runner reads it through the watch.
    host_sync: watch::Sender<Option<PeerSync>>,
}

impl<S: Sink> Requests<S> {
    #[cfg(test)]
    pub fn new(sink: S, manager: DeviceManager) -> Self {
        Self::shared(sink, Arc::new(Mutex::new(manager)))
    }

    /// The daemon shares the manager with the device supervisor.
    pub fn shared(sink: S, manager: Arc<Mutex<DeviceManager>>) -> Self {
        Self {
            commands: None,
            sink,
            manager,
            acks: None,
            stray_acks: 0,
            host_sync: watch::channel(None).0,
        }
    }

    /// Host sync notices go to `tx` (the runner's host sync reads it).
    #[must_use]
    pub fn with_host_sync(mut self, tx: watch::Sender<Option<PeerSync>>) -> Self {
        self.host_sync = tx;
        self
    }

    /// Host sync of the live commit held, as last told.
    pub fn host_sync(&self) -> Option<PeerSync> {
        *self.host_sync.borrow()
    }

    /// Serve `DeviceCommand` requests from outputs through `run` (the
    /// same gate and worker path as the control socket). Without it they
    /// are refused as unsupported.
    #[must_use]
    pub fn with_commands(mut self, run: CommandRunner) -> Self {
        self.commands = Some(run);
        self
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    fn manager(&self) -> std::sync::MutexGuard<'_, DeviceManager> {
        self.manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Peers that acknowledged the held live commit, in arrival order.
    /// Recorded only; nothing acts on them yet.
    #[cfg(test)]
    pub fn peer_acks(&self) -> &[String] {
        self.acks.as_ref().map_or(&[], |(_, v)| v)
    }

    /// Notices that arrived while no live commit was held.
    #[cfg(test)]
    pub fn stray_acks(&self) -> u64 {
        self.stray_acks
    }

    /// The commit ended: its acknowledgements go with it.
    pub fn clear_acks(&mut self) {
        self.acks = None;
        self.host_sync.send_if_modified(|s| s.take().is_some());
    }

    /// One request from an output. Authorisation and policy for these
    /// live here, next to the control socket's. `live_commit` keys the
    /// live commit the daemon holds, if any; acks go with their commit.
    pub fn handle_output(&mut self, req: OutputRequest, live_commit: Option<&str>) {
        match req {
            OutputRequest::DeviceCommand {
                device,
                command,
                request_id,
                origin,
                reply,
            } => {
                let Some(run) = self.commands.clone() else {
                    tracing::info!(?origin, %device, %command, %request_id, "device command from an output: unsupported");
                    // The send is the commit point; nothing is applied yet.
                    let _ = reply.send(CommandReply::Refused(RefuseReason::Unsupported));
                    return;
                };
                tracing::info!(?origin, %device, %command, %request_id, "device command from an output");
                // The command waits for the device worker; the policy
                // loop does not.
                tokio::spawn(async move {
                    // A requester that gave up gets nothing applied.
                    if reply.is_closed() {
                        return;
                    }
                    let answer = run(device, command, origin).await;
                    let _ = reply.send(answer);
                });
            }
            OutputRequest::ShutdownAcked { peer, origin } => {
                let Some(key) = live_commit else {
                    self.acks = None;
                    self.stray_acks += 1;
                    tracing::info!(?origin, %peer, strays = self.stray_acks, "shutdown ack with no live commit: not recorded");
                    return;
                };
                tracing::info!(?origin, %peer, "shutdown acknowledged by a peer");
                if self.acks.as_ref().is_none_or(|(k, _)| k != key) {
                    self.acks = Some((key.to_owned(), Vec::new()));
                }
                if let Some((_, peers)) = &mut self.acks
                    && peers.len() < PEER_ACK_CAP
                    && !peers.contains(&peer)
                {
                    peers.push(peer);
                }
            }
            OutputRequest::ShutdownSeen { sync, origin } => {
                if live_commit.is_none() {
                    tracing::info!(?origin, ?sync, "host sync with no live commit: ignored");
                    return;
                }
                tracing::info!(
                    ?origin,
                    waiting = sync.waiting,
                    seen = sync.seen,
                    "host sync"
                );
                self.host_sync.send_replace(Some(sync));
            }
        }
    }

    /// Apply one request and return the engine's decisions for the
    /// caller to route (the daemon sends them down the decision path).
    /// A request whose caller already gave up (busy) is not applied.
    pub fn handle(&mut self, req: H8Request) -> Vec<Decision> {
        match req {
            H8Request::Shutdown { reason, uid, reply } => {
                // The send is the commit point: a caller that gave up
                // (busy) is not applied, one that gets `Ok` has it applied.
                if reply.send(Ok(())).is_err() {
                    return Vec::new();
                }
                tracing::warn!(?uid, ?reason, "forced shutdown requested");
                self.sink.apply(Input::ForceShutdown)
            }
            H8Request::SourceForget { name, uid, reply } => {
                tracing::warn!(?uid, %name, "source forget requested");
                self.forget(&name, reply)
            }
        }
    }

    /// Order: refuse configured names, persist `names.json`, then tell
    /// the engine. A failed write changes nothing.
    // The persisted source list drops the name through
    // the engine's next persisted state.
    fn forget(&mut self, name: &str, reply: Reply) -> Vec<Decision> {
        let refuse = |reply: Reply, code, msg: String| {
            let _ = reply.send(Err(Refusal { code, msg }));
            Vec::new()
        };
        if self.manager().is_configured(name) {
            return refuse(
                reply,
                ErrorCode::NotPermitted,
                format!("{name} is named in the config; removing it needs a config change"),
            );
        }
        if !self.manager().knows(name) {
            return refuse(
                reply,
                ErrorCode::NoSuchDevice,
                format!("no source named {name}"),
            );
        }
        let before = self.manager().names_snapshot();
        let forgotten = self.manager().forget(name);
        if let Err(msg) = forgotten {
            return refuse(reply, ErrorCode::Internal, msg);
        }
        // The send is the commit point: a caller that gave up (busy) gets
        // nothing applied, so the file goes back.
        if reply.send(Ok(())).is_err() {
            self.manager().restore_names(before);
            return Vec::new();
        }
        // The daemon builds the manager's configured set and the engine's
        // sources from the same `devices.<name>` entries, so the engine
        // never refuses a name the manager let through.
        let decisions = self.sink.apply(Input::SourceForgotten(name.into()));
        let refused = decisions
            .iter()
            .any(|d| matches!(d, Decision::Warning(Warning::ForgetRefused { .. })));
        debug_assert!(!refused, "engine refused after names.json was written");
        if refused {
            tracing::error!(%name, "engine refused a forget after names.json was written");
        }
        decisions
    }

    /// Serve output requests until every sender is gone.
    #[cfg(test)]
    pub async fn run_outputs(
        mut self,
        mut rx: mpsc::Receiver<OutputRequest>,
        commit: Option<&str>,
    ) -> Self {
        while let Some(r) = rx.recv().await {
            self.handle_output(r, commit);
        }
        self
    }

    /// Serve requests until every sender is gone.
    #[cfg(test)]
    pub async fn run(
        mut self,
        mut rx: mpsc::Receiver<H8Request>,
        decisions: mpsc::UnboundedSender<Decision>,
    ) {
        while let Some(r) = rx.recv().await {
            for d in self.handle(r) {
                let _ = decisions.send(d);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::Dir;
    use super::super::{ErrorCode, Refusal};
    use super::*;
    use crate::manager::NameStore;
    use rupsd_policy::PolicyConfig;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::oneshot;

    #[derive(Clone, Default)]
    struct Rec(Arc<Mutex<Vec<Input>>>);
    impl Sink for Rec {
        fn apply(&mut self, input: Input) -> Vec<Decision> {
            self.0.lock().unwrap().push(input);
            Vec::new()
        }
    }

    fn names_file(dir: &Dir, names: &[(&str, &str)]) -> PathBuf {
        let p = dir.path().join("names.json");
        let map: BTreeMap<_, _> = names.iter().copied().collect();
        std::fs::write(&p, serde_json::json!({"v": 1, "names": map}).to_string()).unwrap();
        p
    }

    fn manager(p: &Path) -> DeviceManager {
        DeviceManager::new(NameStore::load(p).0, BTreeMap::new())
    }

    fn ask(
        r: &mut Requests<impl Sink>,
        make: impl FnOnce(crate::control::Reply) -> H8Request,
    ) -> Result<(), Refusal> {
        let (tx, mut rx) = oneshot::channel();
        r.handle(make(tx));
        rx.try_recv().expect("handler replied")
    }

    type ReplyRx = oneshot::Receiver<Result<(), Refusal>>;

    /// A sink whose apply closes the caller's reply receiver, as a caller
    /// that times out in the middle of the request would.
    #[derive(Clone, Default)]
    struct Closer {
        seen: Arc<Mutex<Vec<Input>>>,
        rx: Arc<Mutex<Option<ReplyRx>>>,
    }
    impl Sink for Closer {
        fn apply(&mut self, input: Input) -> Vec<Decision> {
            self.seen.lock().unwrap().push(input);
            if let Some(rx) = self.rx.lock().unwrap().as_mut() {
                rx.close();
            }
            Vec::new()
        }
    }

    fn closer_asks(
        dir: &Dir,
        names: &[(&str, &str)],
        make: impl FnOnce(crate::control::Reply) -> H8Request,
    ) -> (Closer, Result<(), Refusal>) {
        let closer = Closer::default();
        let mut r = Requests::new(closer.clone(), manager(&names_file(dir, names)));
        let (tx, rx) = oneshot::channel();
        *closer.rx.lock().unwrap() = Some(rx);
        r.handle(make(tx));
        let got = closer.rx.lock().unwrap().as_mut().unwrap().try_recv();
        (closer, got.expect("the reply was sent before the apply"))
    }

    #[test]
    fn a_shutdown_reply_is_sent_before_the_engine_is_told() {
        let dir = Dir::new("req-shut-first");
        let (c, res) = closer_asks(&dir, &[], |reply| H8Request::Shutdown {
            reason: None,
            uid: None,
            reply,
        });
        assert_eq!(res, Ok(()));
        assert_eq!(*c.seen.lock().unwrap(), vec![Input::ForceShutdown]);
    }

    #[test]
    fn a_forget_reply_is_sent_before_the_engine_is_told() {
        let dir = Dir::new("req-forget-first");
        let (c, res) = closer_asks(&dir, &[("k", "old")], |reply| H8Request::SourceForget {
            name: "old".into(),
            uid: None,
            reply,
        });
        assert_eq!(res, Ok(()));
        assert_eq!(c.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_forget_whose_caller_is_gone_is_rolled_back() {
        let dir = Dir::new("req-forget-gone");
        let p = names_file(&dir, &[("k", "old")]);
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), manager(&p));
        let (tx, rx) = oneshot::channel();
        drop(rx);
        let ds = r.handle(H8Request::SourceForget {
            name: "old".into(),
            uid: None,
            reply: tx,
        });
        assert!(ds.is_empty() && rec.0.lock().unwrap().is_empty());
        assert_eq!(NameStore::load(&p).0.get("k"), Some("old"));
    }

    #[test]
    fn shutdown_sends_exactly_one_force_shutdown() {
        let dir = Dir::new("req-shut");
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), manager(&names_file(&dir, &[])));
        let res = ask(&mut r, |reply| H8Request::Shutdown {
            reason: Some("x".into()),
            uid: Some(0),
            reply,
        });
        assert_eq!(res, Ok(()));
        assert_eq!(*rec.0.lock().unwrap(), vec![Input::ForceShutdown]);
    }

    #[test]
    fn forget_known_unconfigured_removes_it_and_tells_the_engine() {
        let dir = Dir::new("req-forget");
        let p = names_file(&dir, &[("k1", "old"), ("k2", "keep")]);
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), manager(&p));
        let res = ask(&mut r, |reply| H8Request::SourceForget {
            name: "old".into(),
            uid: None,
            reply,
        });
        assert_eq!(res, Ok(()));
        assert_eq!(
            *rec.0.lock().unwrap(),
            vec![Input::SourceForgotten("old".into())]
        );
        let (store, err) = NameStore::load(&p);
        assert!(err.is_none());
        assert_eq!(store.get("k1"), None);
        assert_eq!(store.get("k2"), Some("keep"));
    }

    #[test]
    fn forget_unknown_name_is_no_such_device() {
        let dir = Dir::new("req-unknown");
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), manager(&names_file(&dir, &[("k", "a")])));
        let res = ask(&mut r, |reply| H8Request::SourceForget {
            name: "nope".into(),
            uid: None,
            reply,
        });
        assert_eq!(res.unwrap_err().code, ErrorCode::NoSuchDevice);
        assert!(rec.0.lock().unwrap().is_empty());
    }

    #[test]
    fn forget_of_a_configured_source_is_not_permitted_and_keeps_the_name() {
        let dir = Dir::new("req-conf");
        let p = names_file(&dir, &[("k", "srv")]);
        let cfg = PolicyConfig {
            sources: BTreeMap::from([("srv".into(), Some(1))]),
            ..PolicyConfig::default()
        };
        let sink = EngineSink::new(Engine::new(cfg), || BootTime(Duration::from_secs(1)));
        let configured = BTreeMap::from([("srv".to_owned(), BTreeMap::new())]);
        let m = DeviceManager::new(NameStore::load(&p).0, configured);
        let mut r = Requests::new(sink, m);
        let res = ask(&mut r, |reply| H8Request::SourceForget {
            name: "srv".into(),
            uid: None,
            reply,
        });
        let e = res.unwrap_err();
        assert_eq!(e.code, ErrorCode::NotPermitted);
        assert!(e.msg.contains("srv"), "{}", e.msg);
        assert_eq!(NameStore::load(&p).0.get("k"), Some("srv"));
    }

    #[test]
    fn a_request_whose_caller_gave_up_is_not_applied() {
        let dir = Dir::new("req-closed");
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), manager(&names_file(&dir, &[("k", "a")])));
        let (tx, rx) = oneshot::channel();
        drop(rx); // the server answered busy and dropped its end
        r.handle(H8Request::Shutdown {
            reason: None,
            uid: None,
            reply: tx,
        });
        let (tx, rx) = oneshot::channel();
        drop(rx);
        r.handle(H8Request::SourceForget {
            name: "a".into(),
            uid: None,
            reply: tx,
        });
        assert!(rec.0.lock().unwrap().is_empty());
        assert_eq!(
            NameStore::load(&dir.path().join("names.json")).0.get("k"),
            Some("a")
        );
    }

    #[test]
    fn forget_of_a_configured_name_missing_from_names_is_not_permitted() {
        let dir = Dir::new("req-conf-missing");
        let p = names_file(&dir, &[]);
        let configured = BTreeMap::from([("srv".to_owned(), BTreeMap::new())]);
        let m = DeviceManager::new(NameStore::load(&p).0, configured);
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), m);
        let res = ask(&mut r, |reply| H8Request::SourceForget {
            name: "srv".into(),
            uid: None,
            reply,
        });
        assert_eq!(res.unwrap_err().code, ErrorCode::NotPermitted);
        assert!(rec.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_names_write_changes_nothing() {
        let dir = Dir::new("req-writefail");
        let p = names_file(&dir, &[("k", "old")]);
        // The temp file cannot be created: a directory sits in its place.
        std::fs::create_dir(dir.path().join("names.json.tmp")).unwrap();
        let before = std::fs::read(&p).unwrap();
        let rec = Rec::default();
        let mut r = Requests::new(rec.clone(), manager(&p));
        let res = ask(&mut r, |reply| H8Request::SourceForget {
            name: "old".into(),
            uid: None,
            reply,
        });
        assert_eq!(res.unwrap_err().code, ErrorCode::Internal);
        assert!(rec.0.lock().unwrap().is_empty(), "engine untouched");
        assert!(r.manager().knows("old"), "memory untouched");
        assert_eq!(std::fs::read(&p).unwrap(), before, "disk untouched");
    }

    /// A sink that answers every input with a scripted decision.
    struct Scripted;
    impl Sink for Scripted {
        fn apply(&mut self, _input: Input) -> Vec<Decision> {
            vec![Decision::Critical]
        }
    }

    #[test]
    fn decisions_from_the_sink_are_returned() {
        let dir = Dir::new("req-dec");
        let mut r = Requests::new(Scripted, manager(&names_file(&dir, &[("k", "a")])));
        let (tx, _rx) = oneshot::channel();
        let d = r.handle(H8Request::SourceForget {
            name: "a".into(),
            uid: None,
            reply: tx,
        });
        assert_eq!(d, vec![Decision::Critical]);
        let (tx, _rx) = oneshot::channel();
        let d = r.handle(H8Request::Shutdown {
            reason: None,
            uid: None,
            reply: tx,
        });
        assert_eq!(d, vec![Decision::Critical]);
    }

    #[tokio::test]
    async fn run_forwards_decisions() {
        let dir = Dir::new("req-run-dec");
        let r = Requests::new(Scripted, manager(&names_file(&dir, &[])));
        let (tx, rx) = mpsc::channel(1);
        let (dtx, mut drx) = mpsc::unbounded_channel();
        let task = tokio::spawn(r.run(rx, dtx));
        let (rtx, rrx) = oneshot::channel();
        tx.send(H8Request::Shutdown {
            reason: None,
            uid: None,
            reply: rtx,
        })
        .await
        .unwrap();
        rrx.await.unwrap().unwrap();
        drop(tx);
        task.await.unwrap();
        assert_eq!(drx.try_recv().unwrap(), Decision::Critical);
    }

    #[tokio::test]
    async fn run_serves_until_the_senders_are_gone() {
        let dir = Dir::new("req-run");
        let rec = Rec::default();
        let r = Requests::new(rec.clone(), manager(&names_file(&dir, &[])));
        let (tx, rx) = mpsc::channel(1);
        let (dtx, mut drx) = mpsc::unbounded_channel();
        let task = tokio::spawn(r.run(rx, dtx));
        let (rtx, rrx) = oneshot::channel();
        tx.send(H8Request::Shutdown {
            reason: None,
            uid: None,
            reply: rtx,
        })
        .await
        .unwrap();
        assert_eq!(rrx.await.unwrap(), Ok(()));
        drop(tx);
        task.await.unwrap();
        assert!(drx.try_recv().is_err());
    }

    mod output {
        use super::*;
        use rupsd_types::request::{Origin, reply_channel};

        fn origin() -> Origin {
            Origin {
                output: "fake".into(),
                label: Some("client-1".into()),
            }
        }

        fn requests(tag: &str) -> (Requests<Rec>, Dir) {
            let dir = Dir::new(tag);
            let p = names_file(&dir, &[]);
            (Requests::new(Rec::default(), manager(&p)), dir)
        }

        fn command(port: &OutputPort) -> rupsd_types::request::ReplyReceiver {
            let (reply, rx) = reply_channel();
            port.submit(OutputRequest::DeviceCommand {
                device: "ups1".into(),
                command: "beeper.mute".into(),
                request_id: "r1".into(),
                origin: origin(),
                reply,
            })
            .unwrap();
            rx
        }

        fn runner(
            f: impl Fn(&str, &str, &Origin) -> CommandReply + Send + Sync + 'static,
        ) -> CommandRunner {
            Arc::new(move |d, c, o| {
                let r = f(&d, &c, &o);
                Box::pin(async move { r })
            })
        }

        #[tokio::test]
        async fn a_command_goes_to_the_runner_and_its_answer_comes_back() {
            let (r, _dir) = requests("out-runner");
            let r = r.with_commands(runner(|d, c, o| {
                CommandReply::Result(format!("{d}/{c}/{}/{:?}", o.output, o.label))
            }));
            let (port, rx) = OutputPort::channel();
            let server = tokio::spawn(r.run_outputs(rx, None));
            let got = command(&port).await;
            assert_eq!(
                got,
                Some(CommandReply::Result(
                    "ups1/beeper.mute/fake/Some(\"client-1\")".into()
                ))
            );
            drop(port);
            server.await.unwrap();
        }

        #[tokio::test]
        async fn a_runner_refusal_reaches_the_output() {
            let (r, _dir) = requests("out-runner-refuse");
            let r = r.with_commands(runner(|_, _, _| {
                CommandReply::Refused(RefuseReason::NotOffered)
            }));
            let (port, rx) = OutputPort::channel();
            let server = tokio::spawn(r.run_outputs(rx, None));
            assert_eq!(
                command(&port).await,
                Some(CommandReply::Refused(RefuseReason::NotOffered))
            );
            drop(port);
            server.await.unwrap();
        }

        #[tokio::test]
        async fn a_requester_that_gave_up_is_not_served() {
            let (r, _dir) = requests("out-runner-gone");
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = ran.clone();
            let r = r.with_commands(runner(move |_, _, _| {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                CommandReply::Accepted
            }));
            let (port, rx) = OutputPort::channel();
            let server = tokio::spawn(r.run_outputs(rx, None));
            drop(command(&port));
            drop(port);
            server.await.unwrap();
            tokio::task::yield_now().await;
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        }

        #[tokio::test]
        async fn command_is_unsupported() {
            let (r, _dir) = requests("out-command_is_unsupported");
            let (port, rx) = OutputPort::channel();
            let server = tokio::spawn(r.run_outputs(rx, None));
            let got = command(&port).await;
            assert_eq!(got, Some(CommandReply::Refused(RefuseReason::Unsupported)));
            drop(port);
            server.await.unwrap();
        }

        #[tokio::test]
        async fn full_queue_errors_without_blocking() {
            let (port, _rx) = OutputPort::channel();
            for _ in 0..OUTPUT_QUEUE {
                drop(command(&port));
            }
            let (reply, _r) = reply_channel();
            let err = port.submit(OutputRequest::DeviceCommand {
                device: "d".into(),
                command: "c".into(),
                request_id: "x".into(),
                origin: origin(),
                reply,
            });
            assert_eq!(err, Err(SubmitError::Full));
        }

        #[tokio::test]
        async fn dropped_daemon_side_is_an_error_not_a_panic() {
            let (port, rx) = OutputPort::channel();
            drop(rx);
            let err = port.submit(OutputRequest::ShutdownAcked {
                peer: "p".into(),
                origin: origin(),
            });
            assert_eq!(err, Err(SubmitError::Closed));
        }

        #[tokio::test]
        async fn dropped_request_resolves_to_none() {
            let (port, rx) = OutputPort::channel();
            let pending = command(&port);
            drop(rx);
            assert_eq!(pending.await, None);
        }

        #[tokio::test]
        async fn notice_reaches_the_daemon() {
            let (r, _dir) = requests("out-notice_reaches_the_daemon");
            let (port, rx) = OutputPort::channel();
            port.submit(OutputRequest::ShutdownAcked {
                peer: "node-b".into(),
                origin: origin(),
            })
            .unwrap();
            drop(port);
            let r = r.run_outputs(rx, Some("b/1")).await;
            assert_eq!(r.peer_acks(), ["node-b".to_owned()]);
            assert_eq!(r.stray_acks(), 0);
        }

        #[tokio::test]
        async fn notice_without_a_live_commit_is_counted_not_stored() {
            let (r, _dir) = requests("out-notice_without_a_live_commit_is_counted_not_stored");
            let (port, rx) = OutputPort::channel();
            for _ in 0..3 {
                port.submit(OutputRequest::ShutdownAcked {
                    peer: "node-b".into(),
                    origin: origin(),
                })
                .unwrap();
            }
            drop(port);
            let r = r.run_outputs(rx, None).await;
            assert!(r.peer_acks().is_empty());
            assert_eq!(r.stray_acks(), 3);
        }

        #[tokio::test]
        async fn acks_belong_to_one_commit_and_clear_with_it() {
            let (mut r, _dir) = requests("out-acks_belong_to_one_commit_and_clear_with_it");
            let ack = |peer: &str| OutputRequest::ShutdownAcked {
                peer: peer.into(),
                origin: origin(),
            };
            r.handle_output(ack("a"), Some("c1"));
            assert_eq!(r.peer_acks(), ["a".to_owned()]);
            r.handle_output(ack("b"), Some("c2"));
            assert_eq!(r.peer_acks(), ["b".to_owned()]);
            r.clear_acks();
            assert!(r.peer_acks().is_empty());
        }

        #[tokio::test]
        async fn host_sync_reaches_the_runner_only_under_a_live_commit() {
            let (r, _dir) = requests("out-host_sync_reaches_the_runner");
            let (tx, rx) = watch::channel(None);
            let mut r = r.with_host_sync(tx);
            let seen = |waiting, seen| OutputRequest::ShutdownSeen {
                sync: PeerSync { waiting, seen },
                origin: origin(),
            };
            r.handle_output(seen(2, 0), None);
            assert_eq!(*rx.borrow(), None, "no live commit: not passed on");
            assert_eq!(r.host_sync(), None);
            r.handle_output(seen(2, 1), Some("c1"));
            let want = Some(PeerSync {
                waiting: 2,
                seen: 1,
            });
            assert_eq!(*rx.borrow(), want);
            assert_eq!(r.host_sync(), want);
            // The commit ended: its host sync goes with it.
            r.clear_acks();
            assert_eq!(r.host_sync(), None);
            assert_eq!(*rx.borrow(), None);
        }

        #[tokio::test]
        async fn a_gone_requester_fails_the_send() {
            let (reply, rx) = reply_channel();
            drop(rx);
            assert_eq!(
                reply.send(CommandReply::Accepted),
                Err(CommandReply::Accepted)
            );
            let (reply, _rx) = reply_channel();
            assert_eq!(reply.send(CommandReply::Accepted), Ok(()));
        }
    }
}
