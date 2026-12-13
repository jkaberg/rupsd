//! Requests an output sends back to the daemon.
//! Protocol-neutral: an output maps its own wire
//! words onto these kinds. The channel itself is the daemon's; the
//! output sees only a [`RequestPort`].
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::sync::{Arc, Mutex};

/// Why a device command was not carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefuseReason {
    /// The daemon has no handler for this kind of request.
    Unsupported,
    /// The requester may not do this.
    NotAuthorised,
    UnknownDevice,
    UnknownCommand,
    /// The device or the daemon cannot take it right now.
    Busy,
    /// The device's profile does not offer the command.
    NotOffered,
    /// The device is not readable now.
    DeviceOffline,
    /// Refused or failed before the write went out: safe to retry.
    NotSent,
    /// The write went out and may have been applied: do not retry blindly.
    OutcomeUnknown,
    /// A self-test is refused while the device is on battery.
    OnBattery,
    /// A self-test is refused on a device that reports no runtime.
    NoRuntime,
    /// A self-test is already running on the device.
    InProgress,
    /// A self-test was already started on the device in the last 24 h.
    DailyLimit,
    /// A shutdown countdown or commit is in progress.
    ShutdownInProgress,
}

/// The daemon's answer to a device command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandReply {
    Accepted,
    Refused(RefuseReason),
    /// Finished, with a short result text.
    Result(String),
}

/// Who sent a request: the output, and an opaque label the output
/// supplies for the peer or client behind it (never interpreted by the
/// daemon, only logged and handed to authorisation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub output: String,
    pub label: Option<String>,
}

/// What an output asks of the daemon.
#[derive(Debug)]
pub enum OutputRequest {
    /// Run a named command on a named device.
    DeviceCommand {
        device: String,
        command: String,
        /// The requester's id, echoed in logs and by the output.
        request_id: String,
        origin: Origin,
        reply: ReplySender,
    },
    /// A peer has acknowledged the announced shutdown.
    ShutdownAcked { peer: String, origin: Origin },
    /// Host sync: how far the peers that were connected when the live
    /// commit was announced have got. Sent again on every change; the
    /// last one is the one that counts.
    ShutdownSeen { sync: PeerSync, origin: Origin },
}

/// Of the peers connected when a live commit was announced, how many
/// there were and how many have since seen it or gone away. Peers that
/// connect later are in neither count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PeerSync {
    pub waiting: u32,
    pub seen: u32,
}

impl PeerSync {
    /// Every peer has seen the shutdown (or left): nothing to wait for.
    pub fn done(&self) -> bool {
        self.seen >= self.waiting
    }
}

/// Why a request was not queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// The bounded queue is full. The request was not queued.
    Full,
    /// The daemon side is gone.
    Closed,
}

/// Where an output hands requests to the daemon. Never blocks.
pub trait RequestPort: Send + Sync + 'static {
    fn submit(&self, req: OutputRequest) -> Result<(), SubmitError>;
}

#[derive(Debug, Default)]
struct Slot {
    value: Option<CommandReply>,
    closed: bool,
    waker: Option<Waker>,
}

fn lock(slot: &Mutex<Slot>) -> std::sync::MutexGuard<'_, Slot> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The daemon's half of a one-shot reply. As on the control socket,
/// the send is the commit point: when [`send`](Self::send) fails the
/// requester gave up, and the daemon must not apply the request.
#[derive(Debug)]
pub struct ReplySender(Arc<Mutex<Slot>>);

/// The output's half: resolves to the reply, or `None` when the daemon
/// dropped the request without answering.
#[derive(Debug)]
pub struct ReplyReceiver(Arc<Mutex<Slot>>);

pub fn reply_channel() -> (ReplySender, ReplyReceiver) {
    let slot = Arc::new(Mutex::new(Slot::default()));
    (ReplySender(slot.clone()), ReplyReceiver(slot))
}

fn finish(slot: &Mutex<Slot>, value: Option<CommandReply>) {
    let mut s = lock(slot);
    if s.closed {
        return;
    }
    s.value = value;
    s.closed = true;
    if let Some(w) = s.waker.take() {
        w.wake();
    }
}

impl ReplySender {
    /// The receiver is already gone: the requester gave up.
    pub fn is_closed(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    /// `Err(reply)` when the receiver is already gone.
    pub fn send(self, reply: CommandReply) -> Result<(), CommandReply> {
        if Arc::strong_count(&self.0) == 1 {
            return Err(reply);
        }
        finish(&self.0, Some(reply));
        Ok(())
    }
}

impl Drop for ReplySender {
    fn drop(&mut self) {
        finish(&self.0, None);
    }
}

impl Future for ReplyReceiver {
    type Output = Option<CommandReply>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut s = lock(&self.0);
        if s.closed {
            return Poll::Ready(s.value.take());
        }
        s.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}
