//! Device commands over the control socket and the request seam.
//! Routes a device name to its worker, runs the gate (in the worker, with
//! the device's own offered list) and raises the `device_command` event for
//! every attempt that reached the gate.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use rupsd_types::request::{CommandReply, RefuseReason};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use super::Events;
use crate::commands::{CommandRefusal, CommandState, SelfTestCtx};
use crate::control::ErrorCode;
use crate::control::requests::CommandRunner;
use crate::control::server::{CommandCall, CommandFn};
use crate::worker::CommandMsg;

/// Why a command did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// No device of that name (raises no event).
    NoSuchDevice(String),
    Refused(CommandRefusal),
}

/// The workers' command channels by device name.
pub struct CommandHub {
    entries: Mutex<BTreeMap<String, mpsc::Sender<CommandMsg>>>,
    events: Events,
    /// What the self-test rules read: the views and the shared record.
    tests: Option<SelfTestInputs>,
}

/// The device views and the self-test record the hub's gate reads.
pub struct SelfTestInputs {
    pub views: tokio::sync::watch::Receiver<Vec<rupsd_types::DeviceView>>,
    pub shared: super::selftest::SharedTests,
}

/// Which devices' gates accept which commands, by device name.
pub type Accepted = BTreeMap<String, std::collections::BTreeSet<String>>;

/// How often the accepted sets are asked for again whatever the views say
/// (a missed view change heals within this).
const ACCEPTED_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

/// Keep `out` at the commands each online device's gate accepts and that
/// are in `opt_in`: what the MQTT output builds its buttons from. The
/// worker answers; this only asks when a device's identity or state
/// changed, or on the refresh tick.
pub async fn accepted_watch(
    hub: Arc<CommandHub>,
    mut views: tokio::sync::watch::Receiver<Vec<rupsd_types::DeviceView>>,
    opt_in: Vec<String>,
    out: tokio::sync::watch::Sender<Accepted>,
    cancel: tokio_util::sync::CancellationToken,
) {
    use rupsd_types::LifecycleState;
    use rupsd_types::command::COMMAND_NAMES;
    let mut cache: BTreeMap<String, (String, std::collections::BTreeSet<String>)> = BTreeMap::new();
    let mut refresh = tokio::time::interval(ACCEPTED_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    refresh.tick().await;
    loop {
        let snap = views.borrow_and_update().clone();
        let mut next = Accepted::new();
        let mut keep = BTreeMap::new();
        for v in &snap {
            if !matches!(
                v.lifecycle,
                LifecycleState::Online | LifecycleState::Degraded
            ) {
                // Offline: keep what was last known, availability already
                // greys the buttons out; only a vanished device loses them.
                if let Some((key, set)) = cache.remove(&*v.name) {
                    if !set.is_empty() {
                        next.insert(v.name.to_string(), set.clone());
                    }
                    keep.insert(v.name.to_string(), (key, set));
                }
                continue;
            }
            let key = format!("{:?}/{}", v.profile, v.lifecycle.as_str());
            let set = match cache.remove(&*v.name) {
                Some((k, set)) if k == key => set,
                _ => {
                    let asked =
                        tokio::time::timeout(std::time::Duration::from_secs(5), hub.list(&v.name))
                            .await;
                    let Ok(Ok(list)) = asked else {
                        // Not answered now: no buttons, asked again later.
                        continue;
                    };
                    list.into_iter()
                        .filter(|(n, s)| {
                            *s == CommandState::Allowed
                                && COMMAND_NAMES.contains(&n.as_str())
                                && opt_in.contains(n)
                        })
                        .map(|(n, _)| n)
                        .collect()
                }
            };
            keep.insert(v.name.to_string(), (key, set.clone()));
            if !set.is_empty() {
                next.insert(v.name.to_string(), set);
            }
        }
        cache = keep;
        out.send_if_modified(|o| {
            if *o == next {
                false
            } else {
                *o = next;
                true
            }
        });
        tokio::select! {
            () = cancel.cancelled() => return,
            r = views.changed() => if r.is_err() { return },
            // Ask online devices again; offline ones keep their last set.
            _ = refresh.tick() => cache.values_mut().for_each(|(k, _)| k.clear()),
        }
    }
}

/// `device_command` and `device_commands` on the control socket.
pub fn command_fn(hub: Arc<CommandHub>) -> CommandFn {
    Arc::new(move |call| {
        let hub = hub.clone();
        Box::pin(async move {
            match call {
                CommandCall::Run {
                    device,
                    command,
                    uid,
                } => {
                    let origin =
                        uid.map_or_else(|| "control".to_owned(), |u| format!("control:uid={u}"));
                    // The command runs on its own: a client that stops
                    // waiting (or a timeout) never cancels it, so the event
                    // and the log always carry the real result.
                    let (h, d, c) = (hub.clone(), device.clone(), command.clone());
                    let task = tokio::spawn(async move { h.run(&d, &c, &origin).await });
                    let done = task.await.unwrap_or(Err(CommandError::Refused(
                        CommandRefusal::OutcomeUnknown {
                            class: rupsd_types::ErrorClass::Config,
                            detail: "the command task failed".into(),
                        },
                    )));
                    match done {
                        Ok(()) => Ok(json!({"device": device, "command": command, "result": "ok"})),
                        Err(e) => Err(refusal_of(&e, &command)),
                    }
                }
                CommandCall::List { device } => match hub.list(&device).await {
                    Ok(l) => Ok(json!({
                        "device": device,
                        "commands": l
                            .iter()
                            .map(|(n, s)| json!({"name": n, "state": s.as_str()}))
                            .collect::<Vec<_>>(),
                    })),
                    Err(e) => Err(refusal_of(&e, "")),
                },
            }
        })
    })
}

fn refusal_of(e: &CommandError, command: &str) -> (ErrorCode, String) {
    match e {
        CommandError::NoSuchDevice(d) => (ErrorCode::NoSuchDevice, format!("no device named {d}")),
        CommandError::Refused(r) => (ErrorCode::Refused(r.code()), r.text(command)),
    }
}

/// `DeviceCommand` requests from outputs, through the same hub.
pub fn runner(hub: Arc<CommandHub>) -> CommandRunner {
    Arc::new(move |device, command, origin| {
        let hub = hub.clone();
        Box::pin(async move {
            let from = origin.label.as_deref().map_or_else(
                || origin.output.clone(),
                |l| format!("{}:{l}", origin.output),
            );
            match hub.run(&device, &command, &from).await {
                Ok(()) => CommandReply::Result("ok".into()),
                Err(e) => CommandReply::Refused(reason_of(&e)),
            }
        })
    })
}

fn reason_of(e: &CommandError) -> RefuseReason {
    match e {
        CommandError::NoSuchDevice(_) => RefuseReason::UnknownDevice,
        CommandError::Refused(r) => match r {
            CommandRefusal::UnknownCommand => RefuseReason::UnknownCommand,
            CommandRefusal::NotOffered => RefuseReason::NotOffered,
            CommandRefusal::DeviceOffline => RefuseReason::DeviceOffline,
            CommandRefusal::Busy => RefuseReason::Busy,
            CommandRefusal::NotSent { .. } => RefuseReason::NotSent,
            CommandRefusal::OutcomeUnknown { .. } => RefuseReason::OutcomeUnknown,
            CommandRefusal::OnBattery => RefuseReason::OnBattery,
            CommandRefusal::NoRuntime => RefuseReason::NoRuntime,
            CommandRefusal::InProgress => RefuseReason::InProgress,
            CommandRefusal::DailyLimit => RefuseReason::DailyLimit,
            CommandRefusal::ShutdownInProgress => RefuseReason::ShutdownInProgress,
        },
    }
}

impl CommandHub {
    /// `tests`: what the self-test rules read (none: no extra rule).
    pub fn with_tests(events: Events, tests: Option<SelfTestInputs>) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::default(),
            events,
            tests,
        })
    }

    /// What the daemon knows for the self-test rules, and whether this
    /// call took the device's start of the day (to settle afterwards).
    fn self_test_ctx(&self, device: &str, command: &str) -> (SelfTestCtx, bool) {
        let Some(t) = self
            .tests
            .as_ref()
            .filter(|_| command == crate::commands::SELF_TEST_START)
        else {
            return (SelfTestCtx::default(), false);
        };
        let snap = t
            .views
            .borrow()
            .iter()
            .find(|v| &*v.name == device)
            .and_then(|v| v.snapshot.clone());
        let clock = self.events.clock();
        let mut shared = super::selftest::lock(&t.shared);
        let reserved = shared.reserve(device, clock.boot_now, clock.wall_now_secs);
        let ctx = SelfTestCtx {
            on_battery: false,
            no_runtime: !snap.as_deref().is_some_and(super::selftest::has_runtime),
            in_progress: snap.as_deref().is_some_and(super::selftest::testing),
            daily_limit: !reserved,
            shutdown_in_progress: shared.shutdown,
        };
        (ctx, reserved)
    }

    /// A worker named `name` takes commands on `tx`; a new worker of the
    /// same name replaces the old one.
    pub fn register(&self, name: &str, tx: mpsc::Sender<CommandMsg>) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), tx);
    }

    /// The device is gone: its commands are `no_such_device`.
    pub fn remove(&self, name: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }

    fn sender(&self, device: &str) -> Result<mpsc::Sender<CommandMsg>, CommandError> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(device)
            .cloned()
            .ok_or_else(|| CommandError::NoSuchDevice(device.to_owned()))
    }

    /// Run `command` on `device` for `origin` (`control:uid=1000`,
    /// `mqtt:client-1`).
    pub async fn run(&self, device: &str, command: &str, origin: &str) -> Result<(), CommandError> {
        let tx = self.sender(device)?;
        let (ctx, reserved) = self.self_test_ctx(device, command);
        let result = self.dispatch(&tx, command, ctx).await;
        if reserved && let Some(t) = &self.tests {
            // A start that may have gone out counts against the day.
            let sent = matches!(result, Ok(()) | Err(CommandRefusal::OutcomeUnknown { .. }));
            let clock = self.events.clock();
            super::selftest::lock(&t.shared).settle(
                device,
                sent.then_some(origin),
                clock.boot_now,
                clock.wall_now_secs,
            );
        }
        let reason = result.as_ref().err().map(CommandRefusal::code);
        tracing::info!(%device, %command, %origin, ?reason, "device command");
        self.events.emit(crate::events::device_command(
            device,
            &self.events.at(),
            command,
            origin,
            reason,
        ));
        result.map_err(CommandError::Refused)
    }

    async fn dispatch(
        &self,
        tx: &mpsc::Sender<CommandMsg>,
        command: &str,
        self_test: SelfTestCtx,
    ) -> Result<(), CommandRefusal> {
        crate::commands::known(command)?;
        let (reply, answer) = oneshot::channel();
        let msg = CommandMsg::Run {
            name: command.to_owned(),
            self_test,
            reply,
        };
        match tx.try_send(msg) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => return Err(CommandRefusal::Busy),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(CommandRefusal::DeviceOffline),
        }
        answer.await.unwrap_or(Err(CommandRefusal::DeviceOffline))
    }

    /// The compiled-in commands with their state on `device`.
    pub async fn list(&self, device: &str) -> Result<Vec<(String, CommandState)>, CommandError> {
        let tx = self.sender(device)?;
        let (reply, answer) = oneshot::channel();
        let msg = CommandMsg::List { reply };
        match tx.try_send(msg) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(CommandError::Refused(CommandRefusal::Busy));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(CommandError::Refused(CommandRefusal::DeviceOffline));
            }
        }
        answer
            .await
            .unwrap_or(Err(CommandRefusal::DeviceOffline))
            .map_err(CommandError::Refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_types::{ErrorClass, Event, EventName};
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::broadcast;

    fn events() -> (Events, broadcast::Receiver<Event>) {
        let (tx, rx) = broadcast::channel(16);
        let clock = Arc::new(super::super::TokioClock::new(1_796_811_603));
        (Events { tx, clock }, rx)
    }

    fn hub() -> (Arc<CommandHub>, broadcast::Receiver<Event>) {
        let (ev, rx) = events();
        let hub = CommandHub::with_tests(ev, None);
        (hub, rx)
    }

    type Asked = Arc<Mutex<Vec<String>>>;

    /// A worker that answers every run with `answer` and records what it
    /// was asked.
    fn worker(hub: &CommandHub, name: &str, answer: Result<(), CommandRefusal>) -> Asked {
        let (tx, mut rx) = mpsc::channel(crate::worker::COMMAND_QUEUE);
        hub.register(name, tx);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                match m {
                    CommandMsg::Run { name, reply, .. } => {
                        s2.lock().unwrap().push(name);
                        let _ = reply.send(answer.clone());
                    }
                    CommandMsg::List { reply, .. } => {
                        let _ = reply.send(Ok(vec![("beeper.mute".into(), CommandState::Allowed)]));
                    }
                    CommandMsg::Mappings(_) | CommandMsg::DriverData(_) => {}
                }
            }
        });
        seen
    }

    fn event(rx: &mut broadcast::Receiver<Event>) -> Event {
        let e = rx.try_recv().expect("an event");
        assert_eq!(e.name, EventName::DeviceCommand);
        e
    }

    #[tokio::test]
    async fn a_run_reaches_the_worker_and_raises_the_event() {
        let (hub, mut rx) = hub();
        let seen = worker(&hub, "ups", Ok(()));
        hub.run("ups", "beeper.mute", "control:uid=1000")
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["beeper.mute".to_owned()]);
        let e = event(&mut rx);
        assert_eq!(e.payload["command"], json!("beeper.mute"));
        assert_eq!(e.payload["origin"], json!("control:uid=1000"));
        assert_eq!(e.payload["result"], json!("ok"));
        assert!(e.payload.get("reason").is_none());
    }

    #[tokio::test]
    async fn a_refusal_from_the_gate_is_passed_on_with_its_event() {
        let (hub, mut rx) = hub();
        worker(&hub, "ups", Err(CommandRefusal::NotOffered));
        let r = hub.run("ups", "beeper.mute", "mqtt:c1").await;
        assert_eq!(r, Err(CommandError::Refused(CommandRefusal::NotOffered)));
        let e = event(&mut rx);
        assert_eq!(e.payload["result"], json!("refused"));
        assert_eq!(e.payload["reason"], json!("not_offered"));
        assert_eq!(e.payload["origin"], json!("mqtt:c1"));
    }

    #[tokio::test]
    async fn a_failed_write_keeps_its_class_and_is_an_event_too() {
        let (hub, mut rx) = hub();
        let why = CommandRefusal::NotSent {
            class: ErrorClass::Timeout,
            detail: "x".into(),
        };
        worker(&hub, "ups", Err(why.clone()));
        assert_eq!(
            hub.run("ups", "beeper.mute", "o").await,
            Err(CommandError::Refused(why))
        );
        assert_eq!(event(&mut rx).payload["reason"], json!("not_sent"));
    }

    #[tokio::test]
    async fn an_unknown_name_is_refused_without_reaching_the_worker() {
        let (hub, mut rx) = hub();
        let seen = worker(&hub, "ups", Ok(()));
        let r = hub.run("ups", "shutdown.now", "o").await;
        assert_eq!(
            r,
            Err(CommandError::Refused(CommandRefusal::UnknownCommand))
        );
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(event(&mut rx).payload["reason"], json!("unknown_command"));
    }

    #[tokio::test]
    async fn an_unknown_device_is_no_such_device_and_raises_nothing() {
        let (hub, mut rx) = hub();
        let r = hub.run("zz", "beeper.mute", "o").await;
        assert_eq!(r, Err(CommandError::NoSuchDevice("zz".into())));
        assert!(rx.try_recv().is_err());
        let r = hub.list("zz").await;
        assert_eq!(r, Err(CommandError::NoSuchDevice("zz".into())));
    }

    #[tokio::test]
    async fn a_full_queue_is_busy_and_a_gone_worker_is_device_offline() {
        let (hub, mut rx) = hub();
        // Nobody reads: the queue fills.
        let (tx, _keep) = mpsc::channel(crate::worker::COMMAND_QUEUE);
        hub.register("ups", tx);
        let mut held = Vec::new();
        for _ in 0..crate::worker::COMMAND_QUEUE {
            let h = hub.clone();
            held.push(tokio::spawn(async move {
                h.run("ups", "beeper.mute", "o").await
            }));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let r = hub.run("ups", "beeper.mute", "o").await;
        assert_eq!(r, Err(CommandError::Refused(CommandRefusal::Busy)));
        assert_eq!(event(&mut rx).payload["reason"], json!("busy"));
        for h in held {
            h.abort();
        }
        // The worker is gone.
        let (tx, rxw) = mpsc::channel(crate::worker::COMMAND_QUEUE);
        hub.register("ups2", tx);
        drop(rxw);
        let r = hub.run("ups2", "beeper.mute", "o").await;
        assert_eq!(r, Err(CommandError::Refused(CommandRefusal::DeviceOffline)));
        // A worker that drops the request unanswered is offline as well.
        let (tx, mut rxw) = mpsc::channel(crate::worker::COMMAND_QUEUE);
        hub.register("ups3", tx);
        tokio::spawn(async move { while rxw.recv().await.is_some() {} });
        let r = hub.run("ups3", "beeper.mute", "o").await;
        assert_eq!(r, Err(CommandError::Refused(CommandRefusal::DeviceOffline)));
    }

    #[tokio::test]
    async fn the_socket_hook_maps_results_and_refusals() {
        let (hub, _rx) = hub();
        worker(&hub, "ups", Err(CommandRefusal::NotOffered));
        worker(&hub, "ok", Ok(()));
        let f = command_fn(hub.clone());
        let run = |d: &str| CommandCall::Run {
            device: d.into(),
            command: "beeper.mute".into(),
            uid: Some(7),
        };
        let r = f(run("ok")).await.unwrap();
        assert_eq!(r["result"], json!("ok"));
        let (code, msg) = f(run("ups")).await.unwrap_err();
        assert_eq!(code.as_str(), "not_offered");
        assert!(msg.contains("beeper.mute"), "{msg}");
        let (code, _) = f(run("zz")).await.unwrap_err();
        assert_eq!(code, ErrorCode::NoSuchDevice);
        let l = f(CommandCall::List {
            device: "ok".into(),
        })
        .await
        .unwrap();
        assert_eq!(
            l["commands"],
            json!([{"name": "beeper.mute", "state": "allowed"}])
        );
    }

    #[tokio::test]
    async fn the_seam_runner_maps_results_and_every_refusal_reason() {
        use rupsd_types::request::Origin;
        let (hub, mut ev) = hub();
        worker(&hub, "ok", Ok(()));
        let run = runner(hub.clone());
        let o = Origin {
            output: "mqtt".into(),
            label: Some("c1".into()),
        };
        let r = run("ok".into(), "beeper.mute".into(), o.clone()).await;
        assert_eq!(r, CommandReply::Result("ok".into()));
        assert_eq!(event(&mut ev).payload["origin"], json!("mqtt:c1"));
        let r = run("zz".into(), "beeper.mute".into(), o.clone()).await;
        assert_eq!(r, CommandReply::Refused(RefuseReason::UnknownDevice));
        let cases = [
            (CommandRefusal::NotOffered, RefuseReason::NotOffered),
            (CommandRefusal::DeviceOffline, RefuseReason::DeviceOffline),
            (CommandRefusal::Busy, RefuseReason::Busy),
            (
                CommandRefusal::NotSent {
                    class: ErrorClass::Timeout,
                    detail: String::new(),
                },
                RefuseReason::NotSent,
            ),
            (
                CommandRefusal::OutcomeUnknown {
                    class: ErrorClass::Timeout,
                    detail: String::new(),
                },
                RefuseReason::OutcomeUnknown,
            ),
            (CommandRefusal::OnBattery, RefuseReason::OnBattery),
            (CommandRefusal::NoRuntime, RefuseReason::NoRuntime),
            (CommandRefusal::InProgress, RefuseReason::InProgress),
            (CommandRefusal::DailyLimit, RefuseReason::DailyLimit),
            (
                CommandRefusal::ShutdownInProgress,
                RefuseReason::ShutdownInProgress,
            ),
        ];
        for (i, (why, want)) in cases.into_iter().enumerate() {
            let name = format!("d{i}");
            worker(&hub, &name, Err(why));
            let r = run(name, "beeper.mute".into(), o.clone()).await;
            assert_eq!(r, CommandReply::Refused(want));
        }
        let r = run("ok".into(), "nope".into(), o).await;
        assert_eq!(r, CommandReply::Refused(RefuseReason::UnknownCommand));
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_the_client_stopped_waiting_for_still_reports_its_outcome() {
        let (hub, mut rx) = hub();
        let (tx, mut wrx) = mpsc::channel(crate::worker::COMMAND_QUEUE);
        hub.register("ups", tx);
        // A slow device: the answer comes long after the client left.
        tokio::spawn(async move {
            while let Some(m) = wrx.recv().await {
                if let CommandMsg::Run { reply, .. } = m {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let _ = reply.send(Ok(()));
                }
            }
        });
        let f = command_fn(hub.clone());
        let call = CommandCall::Run {
            device: "ups".into(),
            command: "beeper.mute".into(),
            uid: Some(1000),
        };
        let waited = tokio::time::timeout(Duration::from_secs(30), f(call)).await;
        assert!(waited.is_err(), "the client gave up");
        assert!(rx.try_recv().is_err(), "nothing is known yet");
        tokio::time::sleep(Duration::from_secs(40)).await;
        let e = event(&mut rx);
        assert_eq!(e.payload["result"], json!("ok"));
        assert_eq!(e.payload["origin"], json!("control:uid=1000"));
    }

    #[tokio::test]
    async fn the_listing_comes_from_the_worker() {
        let (hub, _rx) = hub();
        worker(&hub, "ups", Ok(()));
        let l = hub.list("ups").await.unwrap();
        assert_eq!(l, [("beeper.mute".to_owned(), CommandState::Allowed)]);
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_sets_follow_the_gate_and_the_opt_in_list() {
        use rupsd_types::{DeviceKey, DeviceView, LifecycleState};
        let (ev, _rx) = events();
        let hub = CommandHub::with_tests(ev, None);
        let _seen = worker(&hub, "server", Ok(()));
        let view = |life| DeviceView {
            name: "server".into(),
            key: DeviceKey("hid:1".into()),
            lifecycle: life,
            snapshot: None,
            last_ok: None,
            profile: None,
        };
        let (vtx, vrx) = tokio::sync::watch::channel(vec![view(LifecycleState::Connecting)]);
        let (otx, mut orx) = tokio::sync::watch::channel(Accepted::new());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(accepted_watch(
            hub,
            vrx,
            vec!["beeper.mute".into(), "beeper.enable".into()],
            otx,
            cancel.clone(),
        ));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        // Not online: nothing is accepted.
        assert!(orx.borrow().is_empty());
        vtx.send(vec![view(LifecycleState::Online)]).unwrap();
        orx.changed().await.unwrap();
        // The fake worker lists only beeper.mute as allowed.
        let got = orx.borrow().clone();
        assert_eq!(
            got["server"].iter().map(String::as_str).collect::<Vec<_>>(),
            ["beeper.mute"]
        );
        // The device goes offline: the buttons stay (availability greys
        // them out) so discovery is not republished on every disconnect.
        vtx.send(vec![view(LifecycleState::Lost)]).unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!orx.has_changed().unwrap());
        assert_eq!(orx.borrow()["server"].len(), 1);
        // Back online: still the same set, nothing to publish.
        vtx.send(vec![view(LifecycleState::Online)]).unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!orx.has_changed().unwrap());
        // Gone from the views: its entry goes.
        vtx.send(vec![]).unwrap();
        orx.changed().await.unwrap();
        assert!(orx.borrow().is_empty());
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn commands_outside_the_opt_in_list_are_not_accepted() {
        use rupsd_types::{DeviceKey, DeviceView, LifecycleState};
        let (ev, _rx) = events();
        let hub = CommandHub::with_tests(ev, None);
        let _seen = worker(&hub, "server", Ok(()));
        let v = DeviceView {
            name: "server".into(),
            key: DeviceKey("hid:1".into()),
            lifecycle: LifecycleState::Online,
            snapshot: None,
            last_ok: None,
            profile: None,
        };
        let (_vtx, vrx) = tokio::sync::watch::channel(vec![v]);
        let (otx, orx) = tokio::sync::watch::channel(Accepted::new());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(accepted_watch(
            hub,
            vrx,
            vec!["beeper.enable".into()],
            otx,
            cancel.clone(),
        ));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(orx.borrow().is_empty());
        cancel.cancel();
        task.await.unwrap();
    }
}
