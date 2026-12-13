//! The control socket server: NDJSON over a Unix socket.

use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rupsd_types::policy::PolicyState;
use rupsd_types::snapshot::DeviceView;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use super::{ErrorCode, H8Request, Reply, VERSION, err_response, ok_response};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    device: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShutdownArgs {
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgetArgs {
    name: String,
}

/// Longest accepted request line, newline excluded.
pub const MAX_LINE: usize = 64 * 1024;
/// How long a request waits for the handler.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// A connection with no complete line for this long is closed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Open connections at most; more are refused with `bad_request`.
pub const MAX_CONNECTIONS: usize = 16;
/// A reply the peer does not take within this time drops the connection.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Answers `explain`: `device?` and `key?` in, the report or a refusal out.
pub type ExplainFn =
    Arc<dyn Fn(Option<&str>, Option<&str>) -> Result<Value, (ErrorCode, String)> + Send + Sync>;

/// Answers `dump`: the device name in, the result or a refusal out. The
/// future is dropped when the server gives up on it.
pub type DumpFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Value, (ErrorCode, String)>> + Send>>
        + Send
        + Sync,
>;

/// Answers `reload`: the result, or a refusal (`config_invalid`, `busy`).
/// The daemon's function runs the work in a task of its own, so a server
/// that stops waiting never leaves a reload half done.
pub type ReloadFn = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Value, (ErrorCode, String)>> + Send>>
        + Send
        + Sync,
>;

/// Answers `hook_test`: the hook's name in, its run out. The future is
/// dropped when the server gives up on it.
pub type HookTestFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Value, (ErrorCode, String)>> + Send>>
        + Send
        + Sync,
>;

/// What `device_command` and `device_commands` ask of the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandCall {
    /// Run `command` on `device`; `uid` is the caller's, for the log and
    /// the event's origin.
    Run {
        device: String,
        command: String,
        uid: Option<u32>,
    },
    /// The compiled-in commands with their state on `device`.
    List { device: String },
}

/// Answers `device_command` and `device_commands`. A refusal of the gate
/// comes back as its reason code in place of a generic error code. The
/// future is dropped when the server gives up on it.
pub type CommandFn = Arc<
    dyn Fn(CommandCall) -> Pin<Box<dyn Future<Output = Result<Value, (ErrorCode, String)>> + Send>>
        + Send
        + Sync,
>;

/// How long a device command waits for the device worker: its write goes
/// out between two status reads, behind at most a few others.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Tells whether a hook is a staged one: it runs inside the shutdown
/// path, and `hook_test` really runs it (it may stop real VMs).
pub type HookStagedFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// How long `hook_test` waits: the longest hook timeout plus the kill grace
/// and some slack.
pub const HOOK_TEST_TIMEOUT: Duration = Duration::from_secs(70);

/// How long `reload` waits for the daemon.
pub const RELOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `dump` waits for the device worker.
pub const DUMP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpArgs {
    device: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandArgs {
    device: String,
    command: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandsArgs {
    device: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookTestArgs {
    name: String,
    /// The caller knows a staged hook really runs.
    #[serde(default)]
    yes: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExplainArgs {
    device: Option<String>,
    key: Option<String>,
}

/// What the server reads and sends to.
pub struct Shared {
    pub devices: watch::Receiver<Vec<DeviceView>>,
    pub policy: watch::Receiver<PolicyState>,
    pub requests: mpsc::Sender<H8Request>,
    explain: Option<ExplainFn>,
    dump: Option<DumpFn>,
    reload: Option<ReloadFn>,
    hook_test: Option<HookTestFn>,
    command: Option<CommandFn>,
    hook_staged: Option<HookStagedFn>,
    /// Names forgotten through `source_forget`: hidden from `status`
    /// until the feed shows them as a source again.
    forgotten: Mutex<HashSet<String>>,
}

impl Shared {
    pub fn new(
        devices: watch::Receiver<Vec<DeviceView>>,
        policy: watch::Receiver<PolicyState>,
        requests: mpsc::Sender<H8Request>,
    ) -> Self {
        Self {
            devices,
            policy,
            requests,
            explain: None,
            dump: None,
            reload: None,
            hook_test: None,
            command: None,
            hook_staged: None,
            forgotten: Mutex::new(HashSet::new()),
        }
    }

    /// Serve `explain` from `f` (the daemon's live settings).
    #[must_use]
    pub fn with_explain(mut self, f: ExplainFn) -> Self {
        self.explain = Some(f);
        self
    }

    /// Serve `dump` from `f` (the device workers).
    #[must_use]
    pub fn with_dump(mut self, f: DumpFn) -> Self {
        self.dump = Some(f);
        self
    }

    /// Serve `device_command` and `device_commands` from `f`.
    #[cfg(test)]
    #[must_use]
    pub fn with_command(mut self, f: CommandFn) -> Self {
        self.command = Some(f);
        self
    }

    /// Serve `reload` from `f` (the daemon's config swap).
    #[must_use]
    pub fn with_reload(mut self, f: ReloadFn) -> Self {
        self.reload = Some(f);
        self
    }

    /// Answer one request line. Never fails: errors become responses.
    pub async fn handle_line(&self, line: &[u8], uid: Option<u32>) -> Value {
        let Ok(req) = serde_json::from_slice::<Value>(line) else {
            return err_response(&Value::Null, ErrorCode::BadRequest, "not valid JSON");
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        if !req.is_object() {
            return err_response(&id, ErrorCode::BadRequest, "a request is a JSON object");
        }
        match req.get("v").and_then(Value::as_u64) {
            Some(VERSION) => {}
            Some(v) => {
                let msg = format!("protocol version {v} is not supported; use {VERSION}");
                return err_response(&id, ErrorCode::UnsupportedVersion, &msg);
            }
            None => return err_response(&id, ErrorCode::BadRequest, "missing numeric v"),
        }
        let Some(op) = req.get("op").and_then(Value::as_str) else {
            return err_response(&id, ErrorCode::BadRequest, "missing op");
        };
        let args = match req.get("args") {
            None | Some(Value::Null) => json!({}),
            Some(a) => a.clone(),
        };
        match op {
            "status" => match serde_json::from_value::<StatusArgs>(args) {
                Ok(a) => self.status(&id, a.device.as_deref()),
                Err(e) => bad_args(&id, &e),
            },
            "shutdown" => match serde_json::from_value::<ShutdownArgs>(args) {
                Ok(a) => {
                    tracing::info!(?uid, op, "control request");
                    self.h8(&id, |reply| H8Request::Shutdown {
                        reason: a.reason,
                        uid,
                        reply,
                    })
                    .await
                }
                Err(e) => bad_args(&id, &e),
            },
            "source_forget" => match serde_json::from_value::<ForgetArgs>(args) {
                Ok(a) => {
                    tracing::info!(?uid, op, name = %a.name, "control request");
                    let name = a.name.clone();
                    let r = self
                        .h8(&id, |reply| H8Request::SourceForget {
                            name: a.name,
                            uid,
                            reply,
                        })
                        .await;
                    if r["ok"] == json!(true) {
                        self.forgotten.lock().unwrap().insert(name);
                    }
                    r
                }
                Err(e) => bad_args(&id, &e),
            },
            "explain" if self.explain.is_some() => {
                match serde_json::from_value::<ExplainArgs>(args) {
                    Ok(a) => self.explain(&id, &a),
                    Err(e) => bad_args(&id, &e),
                }
            }
            "dump" if self.dump.is_some() => match serde_json::from_value::<DumpArgs>(args) {
                Ok(a) => {
                    tracing::info!(?uid, op, device = %a.device, "control request");
                    self.dump(&id, a.device).await
                }
                Err(e) => bad_args(&id, &e),
            },
            "reload" if self.reload.is_some() => {
                tracing::info!(?uid, op, "control request");
                self.reload(&id).await
            }
            "hook_test" if self.hook_test.is_some() => {
                match serde_json::from_value::<HookTestArgs>(args) {
                    Ok(a) => {
                        tracing::info!(?uid, op, hook = %a.name, "control request");
                        if !a.yes && self.hook_staged.as_ref().is_none_or(|f| f(&a.name)) {
                            return err_response(
                                &id,
                                ErrorCode::BadRequest,
                                &format!(
                                    "hook {} is a staged hook: testing it really runs it, \
                                     and it may stop real VMs or services; confirm with --yes",
                                    a.name
                                ),
                            );
                        }
                        self.hook_test(&id, a.name).await
                    }
                    Err(e) => bad_args(&id, &e),
                }
            }
            "explain" | "dump" | "reload" | "hook_test" => {
                err_response(&id, ErrorCode::Internal, "not available in this build yet")
            }
            "device_command" if self.command.is_some() => {
                match serde_json::from_value::<CommandArgs>(args) {
                    Ok(a) => {
                        tracing::info!(?uid, op, device = %a.device, command = %a.command, "control request");
                        self.device_command(
                            &id,
                            CommandCall::Run {
                                device: a.device,
                                command: a.command,
                                uid,
                            },
                        )
                        .await
                    }
                    Err(e) => bad_args(&id, &e),
                }
            }
            "device_commands" if self.command.is_some() => {
                match serde_json::from_value::<CommandsArgs>(args) {
                    Ok(a) => {
                        self.device_command(&id, CommandCall::List { device: a.device })
                            .await
                    }
                    Err(e) => bad_args(&id, &e),
                }
            }
            "device_command" | "device_commands" => {
                err_response(&id, ErrorCode::Internal, "not available in this build yet")
            }
            other => err_response(&id, ErrorCode::BadRequest, &format!("unknown op {other}")),
        }
    }

    /// Ask the device worker; past [`DUMP_TIMEOUT`] the work is dropped
    /// and the answer is `busy` (nothing was applied).
    async fn dump(&self, id: &Value, device: String) -> Value {
        let Some(f) = &self.dump else {
            return err_response(id, ErrorCode::Internal, "not available in this build yet");
        };
        if self.forgotten.lock().unwrap().contains(&device) {
            return err_response(
                id,
                ErrorCode::NoSuchDevice,
                &format!("no device named {device}"),
            );
        }
        // Runs to its end or its timeout: a half-closed client is still
        // waiting, and a reply nobody reads is only a failed write.
        match tokio::time::timeout(DUMP_TIMEOUT, f(device)).await {
            Err(_) => err_response(id, ErrorCode::Busy, "the dump did not finish in time"),
            Ok(Ok(v)) => ok_response(id, v),
            Ok(Err((code, msg))) => err_response(id, code, &msg),
        }
    }

    /// Ask the daemon; past [`COMMAND_TIMEOUT`] the work is dropped and the
    /// answer is `busy`.
    async fn device_command(&self, id: &Value, call: CommandCall) -> Value {
        let Some(f) = &self.command else {
            return err_response(id, ErrorCode::Internal, "not available in this build yet");
        };
        match tokio::time::timeout(COMMAND_TIMEOUT, f(call)).await {
            // The command runs on in the daemon; its outcome is in the
            // `device_command` event, so say so rather than `busy`.
            Err(_) => err_response(
                id,
                ErrorCode::Refused("timeout"),
                "no answer in time: the outcome is unknown, see the device_command event",
            ),
            Ok(Ok(v)) => ok_response(id, v),
            Ok(Err((code, msg))) => err_response(id, code, &msg),
        }
    }

    async fn hook_test(&self, id: &Value, name: String) -> Value {
        let Some(f) = &self.hook_test else {
            return err_response(id, ErrorCode::Internal, "not available in this build yet");
        };
        match tokio::time::timeout(HOOK_TEST_TIMEOUT, f(name)).await {
            Err(_) => err_response(id, ErrorCode::Busy, "the hook did not finish in time"),
            Ok(Ok(v)) => ok_response(id, v),
            Ok(Err((code, msg))) => err_response(id, code, &msg),
        }
    }

    async fn reload(&self, id: &Value) -> Value {
        let Some(f) = &self.reload else {
            return err_response(id, ErrorCode::Internal, "not available in this build yet");
        };
        match tokio::time::timeout(RELOAD_TIMEOUT, f()).await {
            Err(_) => err_response(id, ErrorCode::Busy, "the reload did not finish in time"),
            Ok(Ok(v)) => ok_response(id, v),
            Ok(Err((code, msg))) => err_response(id, code, &msg),
        }
    }

    fn explain(&self, id: &Value, a: &ExplainArgs) -> Value {
        let Some(f) = &self.explain else {
            return err_response(id, ErrorCode::Internal, "not available in this build yet");
        };
        match f(a.device.as_deref(), a.key.as_deref()) {
            Ok(v) => ok_response(id, v),
            Err((code, msg)) => err_response(id, code, &msg),
        }
    }

    fn status(&self, id: &Value, device: Option<&str>) -> Value {
        let mut devices = self.devices.borrow().clone();
        {
            let gone = self.forgotten.lock().unwrap();
            devices.retain(|v| !gone.contains(&*v.name));
        }
        if let Some(d) = device {
            devices.retain(|v| &*v.name == d);
            if devices.is_empty() {
                return err_response(id, ErrorCode::NoSuchDevice, &format!("no device named {d}"));
            }
        }
        let policy = self.policy.borrow().clone();
        match (
            serde_json::to_value(&devices),
            serde_json::to_value(&policy),
        ) {
            (Ok(devices), Ok(policy)) => {
                ok_response(id, json!({"devices": devices, "policy": policy}))
            }
            _ => err_response(id, ErrorCode::Internal, "cannot encode status"),
        }
    }

    /// Send a daemon request and wait for the handler, at most 2 s.
    async fn h8(&self, id: &Value, make: impl FnOnce(Reply) -> H8Request) -> Value {
        let (tx, rx) = oneshot::channel();
        let req = make(tx);
        let wait = async {
            self.requests.send(req).await.ok()?;
            rx.await.ok()
        };
        match tokio::time::timeout(REPLY_TIMEOUT, wait).await {
            Err(_) => err_response(id, ErrorCode::Busy, "the daemon did not answer in time"),
            Ok(None) => err_response(
                id,
                ErrorCode::Internal,
                "the daemon is not handling requests",
            ),
            Ok(Some(Ok(()))) => ok_response(id, json!({})),
            Ok(Some(Err(r))) => err_response(id, r.code, &r.msg),
        }
    }
}

fn bad_args(id: &Value, e: &serde_json::Error) -> Value {
    err_response(id, ErrorCode::BadRequest, &format!("bad args: {e}"))
}

const BIND_DIR_PREFIX: &str = ".rupsd-bind-";

/// Make `path` free: a stale socket is removed, a live one or any other
/// file is an error.
fn claim(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{} is in use by another daemon", path.display()),
            )),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path),
            Err(e) => Err(e),
        },
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// After a crash: remove `.rupsd-bind-*` directories of ours (same uid,
/// real directories, not symlinks). Nothing else is ever deleted.
fn remove_leftovers(parent: &Path, keep: &Path, uid: u32) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let is_ours = e.file_name().to_string_lossy().starts_with(BIND_DIR_PREFIX)
            && p != keep
            && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir() && m.uid() == uid);
        if is_ours {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

pub struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
    shared: Arc<Shared>,
    /// Set by `bind_output`: where the `Output` seam writes.
    feed: Option<Feed>,
}

type Feed = (watch::Sender<Vec<DeviceView>>, watch::Sender<PolicyState>);

impl ControlSocket {
    /// Bind `path`. A stale socket file is replaced; a live one or a
    /// non-socket file is an error.
    pub fn bind(path: &Path, shared: Shared) -> io::Result<Self> {
        Self::bind_with(path, shared, &|_| ())
    }

    /// `bind`, with `before_rename` called on the private socket path
    /// just before it is moved to `path` (tests look at it there).
    pub(crate) fn bind_with(
        path: &Path,
        shared: Shared,
        before_rename: &dyn Fn(&Path),
    ) -> io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        claim(path)?;
        // Bind inside a private 0700 directory: nobody else can connect
        // while the socket still has the umask's mode, the process umask
        // is left alone, and the final path only ever appears with 0660.
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let private = parent.join(format!("{BIND_DIR_PREFIX}{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&private)?;
        if let Ok(me) = std::fs::metadata(&private) {
            remove_leftovers(parent, &private, me.uid());
        }
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "socket path has no file name")
        })?;
        let inner = private.join(name);
        let placed = (|| -> io::Result<UnixListener> {
            let listener = UnixListener::bind(&inner)?;
            std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o660))?;
            before_rename(&inner);
            // Another daemon may have started meanwhile: never clobber it.
            claim(path)?;
            std::fs::rename(&inner, path)?;
            Ok(listener)
        })();
        let _ = std::fs::remove_dir_all(&private);
        Ok(Self {
            listener: placed?,
            path: path.to_owned(),
            shared: Arc::new(shared),
            feed: None,
        })
    }

    /// Serve until dropped. Never returns on its own and never takes the
    /// process down: a failing connection closes only itself.
    pub async fn serve(self) {
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    let uid = match stream.peer_cred() {
                        Ok(c) => Some(c.uid()),
                        Err(e) => {
                            tracing::warn!(error = %e, "cannot read the peer credentials");
                            None
                        }
                    };
                    let shared = Arc::clone(&self.shared);
                    let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
                        tokio::spawn(async move {
                            let mut stream = stream;
                            let r = err_response(
                                &Value::Null,
                                ErrorCode::BadRequest,
                                "too many connections",
                            );
                            let _ = write_line(&mut stream, &r).await;
                        });
                        continue;
                    };
                    tokio::spawn(async move {
                        if let Err(e) = connection(stream, uid, &shared).await {
                            tracing::debug!(error = %e, "control connection closed");
                        }
                        drop(permit);
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "control accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}

impl ControlSocket {
    /// Serve `device_command` and `device_commands` from `f`. Before the
    /// socket is shared.
    #[must_use]
    pub fn with_command(mut self, f: CommandFn) -> Self {
        if let Some(sh) = Arc::get_mut(&mut self.shared) {
            sh.command = Some(f);
        }
        self
    }

    /// Serve `hook_test` from `f`. Before the socket is shared.
    #[must_use]
    pub fn with_hook_test(mut self, f: HookTestFn) -> Self {
        if let Some(sh) = Arc::get_mut(&mut self.shared) {
            sh.hook_test = Some(f);
        }
        self
    }

    /// Tell `hook_test` which hooks are staged. Before the socket is shared.
    #[must_use]
    pub fn with_hook_staged(mut self, f: HookStagedFn) -> Self {
        if let Some(sh) = Arc::get_mut(&mut self.shared) {
            sh.hook_staged = Some(f);
        }
        self
    }

    /// Like [`bind`](Self::bind), but fed through the `Output` seam: the
    /// server keeps its own latest device and policy values.
    #[cfg(test)]
    pub fn bind_output(path: &Path, requests: mpsc::Sender<H8Request>) -> io::Result<Self> {
        Self::bind_output_with(path, requests, None, None, None)
    }

    /// `bind_output`, with `explain`, `dump` and `reload` answerers.
    pub fn bind_output_with(
        path: &Path,
        requests: mpsc::Sender<H8Request>,
        explain: Option<ExplainFn>,
        dump: Option<DumpFn>,
        reload: Option<ReloadFn>,
    ) -> io::Result<Self> {
        let (dtx, devices) = watch::channel(Vec::new());
        let (ptx, policy) = watch::channel(PolicyState {
            sources: Vec::new(),
            min_supplies: 0,
            countdown: None,
            commit: None,
            actions: Vec::new(),
            health: Default::default(),
            hooks: Vec::new(),
            armed: false,
        });
        let mut shared = Shared::new(devices, policy, requests);
        if let Some(f) = explain {
            shared = shared.with_explain(f);
        }
        if let Some(f) = dump {
            shared = shared.with_dump(f);
        }
        if let Some(f) = reload {
            shared = shared.with_reload(f);
        }
        let mut sock = Self::bind(path, shared)?;
        sock.feed = Some((dtx, ptx));
        Ok(sock)
    }
}

impl rupsd_types::seam::Output for ControlSocket {
    fn run(
        mut self,
        input: impl futures_core::Stream<Item = rupsd_types::seam::OutputInput> + Send,
        stop: impl std::future::Future<Output = ()> + Send,
    ) -> impl std::future::Future<Output = ()> + Send {
        use rupsd_types::seam::OutputInput;
        async move {
            let feed = self.feed.take();
            let shared = Arc::clone(&self.shared);
            let serving = self.serve();
            tokio::pin!(serving, stop, input);
            loop {
                let item = tokio::select! {
                    () = &mut serving => return,
                    () = &mut stop => return,
                    item = std::future::poll_fn(|cx| input.as_mut().poll_next(cx)) => item,
                };
                match (item, &feed) {
                    (Some(OutputInput::View(v)), Some((dtx, _))) => {
                        // A forgotten name shows again once the policy
                        // lists it as a source (it re-joined).
                        let listed = shared
                            .policy
                            .borrow()
                            .sources
                            .iter()
                            .any(|s| *s.name == *v.name);
                        if listed {
                            shared.forgotten.lock().unwrap().remove(&*v.name);
                        }
                        dtx.send_modify(|all| match all.iter_mut().find(|d| d.name == v.name) {
                            Some(slot) => *slot = v,
                            None => all.push(v),
                        });
                    }
                    (Some(OutputInput::Policy(p)), Some((dtx, ptx))) => {
                        // Views of devices the policy no longer lists
                        // (forgotten) leave status. A view that races
                        // ahead of its policy comes back with its next
                        // update.
                        dtx.send_modify(|all| {
                            all.retain(|d| p.sources.iter().any(|s| *s.name == *d.name));
                        });
                        ptx.send_replace(p);
                    }
                    (Some(_), _) => {}
                    // The feed ended: keep serving the last values.
                    (None, _) => {
                        tokio::select! {
                            () = &mut serving => {}
                            () = &mut stop => {}
                        }
                        return;
                    }
                }
            }
        }
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn connection(stream: UnixStream, uid: Option<u32>, shared: &Shared) -> io::Result<()> {
    let (r, mut w) = stream.into_split();
    let mut r = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let mut limited = (&mut r).take(MAX_LINE as u64 + 1);
        let read = limited.read_until(b'\n', &mut buf);
        // Idle: no complete line in time closes the connection.
        let Ok(n) = tokio::time::timeout(IDLE_TIMEOUT, read).await else {
            return Ok(());
        };
        let n = n?;
        if n == 0 {
            return Ok(());
        }
        let complete = buf.last() == Some(&b'\n');
        if complete {
            buf.pop();
        }
        if buf.len() > MAX_LINE {
            let msg = format!("request line over {MAX_LINE} bytes");
            write_line(
                &mut w,
                &err_response(&Value::Null, ErrorCode::BadRequest, &msg),
            )
            .await?;
            return Ok(());
        }
        if buf.is_empty() {
            continue;
        }
        let resp = shared.handle_line(&buf, uid).await;
        write_line(&mut w, &resp).await?;
        if !complete {
            return Ok(());
        }
    }
}

async fn write_line<W: tokio::io::AsyncWrite + Unpin>(w: &mut W, v: &Value) -> io::Result<()> {
    let mut b = serde_json::to_vec(v).map_err(io::Error::other)?;
    b.push(b'\n');
    match tokio::time::timeout(WRITE_TIMEOUT, w.write_all(&b)).await {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the peer does not read its replies",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::Dir;
    use super::super::{ErrorCode, Refusal};
    use super::*;
    use rupsd_policy::{Engine, PolicyConfig};
    use rupsd_types::device::{DeviceKey, LifecycleState};
    use serde_json::json;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    fn view(name: &str) -> DeviceView {
        DeviceView {
            name: name.into(),
            key: DeviceKey(format!("key-{name}")),
            lifecycle: LifecycleState::Online,
            snapshot: None,
            last_ok: None,
            profile: None,
        }
    }

    struct Rig {
        dir: Dir,
        rx: mpsc::Receiver<H8Request>,
        task: tokio::task::JoinHandle<()>,
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn shared() -> (Shared, mpsc::Receiver<H8Request>) {
        let (_dtx, devices) = watch::channel(vec![view("a"), view("b")]);
        let (_ptx, policy) = watch::channel(Engine::new(PolicyConfig::default()).policy_state());
        let (tx, rx) = mpsc::channel(4);
        // Keep the watch senders alive for the test's duration.
        std::mem::forget((_dtx, _ptx));
        (Shared::new(devices, policy, tx), rx)
    }

    fn start(tag: &str) -> Rig {
        let dir = Dir::new(tag);
        let (sh, rx) = shared();
        let sock = ControlSocket::bind(&dir.sock(), sh).unwrap();
        let task = tokio::spawn(sock.serve());
        Rig { dir, rx, task }
    }

    struct Conn(BufReader<UnixStream>);
    impl Conn {
        async fn open(rig: &Rig) -> Self {
            Self(BufReader::new(
                UnixStream::connect(rig.dir.sock()).await.unwrap(),
            ))
        }
        async fn send(&mut self, raw: &str) {
            self.0.get_mut().write_all(raw.as_bytes()).await.unwrap();
        }
        async fn recv(&mut self) -> Option<Value> {
            let mut l = String::new();
            let n = self.0.read_line(&mut l).await.unwrap();
            (n > 0).then(|| serde_json::from_str(&l).unwrap())
        }
        async fn ask(&mut self, raw: &str) -> Value {
            self.send(&format!("{raw}\n")).await;
            self.recv().await.unwrap()
        }
        /// One request and its answer; any I/O error, closed connection or
        /// unparsable line is `None`, for callers that retry.
        async fn try_ask(&mut self, raw: &str) -> Option<Value> {
            self.0
                .get_mut()
                .write_all(format!("{raw}\n").as_bytes())
                .await
                .ok()?;
            let mut l = String::new();
            let n = self.0.read_line(&mut l).await.ok()?;
            if n == 0 {
                return None;
            }
            serde_json::from_str(&l).ok()
        }
    }

    fn code(v: &Value) -> &str {
        assert_eq!(v["ok"], json!(false), "{v}");
        v["error"]["code"].as_str().unwrap()
    }

    #[tokio::test]
    async fn status_lists_devices_and_policy() {
        let rig = start("status");
        let mut c = Conn::open(&rig).await;
        let r = c.ask(r#"{"v":1,"id":"7","op":"status","args":{}}"#).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["id"], json!("7"));
        assert_eq!(r["v"], json!(1));
        assert_eq!(r["result"]["devices"].as_array().unwrap().len(), 2);
        assert!(r["result"]["policy"]["health"].is_object());
    }

    #[tokio::test]
    async fn status_filters_by_device() {
        let rig = start("filter");
        let mut c = Conn::open(&rig).await;
        let r = c
            .ask(r#"{"v":1,"id":1,"op":"status","args":{"device":"b"}}"#)
            .await;
        let d = r["result"]["devices"].as_array().unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0]["name"], json!("b"));
    }

    #[tokio::test]
    async fn status_unknown_device() {
        let rig = start("nodev");
        let mut c = Conn::open(&rig).await;
        let r = c
            .ask(r#"{"v":1,"id":1,"op":"status","args":{"device":"zz"}}"#)
            .await;
        assert_eq!(code(&r), "no_such_device");
    }

    #[tokio::test]
    async fn bad_json_version_op_and_args() {
        let rig = start("bad");
        let mut c = Conn::open(&rig).await;
        assert_eq!(code(&c.ask("not json").await), "bad_request");
        assert_eq!(
            code(&c.ask(r#"{"v":2,"id":"x","op":"status"}"#).await),
            "unsupported_version"
        );
        assert_eq!(
            code(&c.ask(r#"{"v":1,"id":"x","op":"frobnicate"}"#).await),
            "bad_request"
        );
        assert_eq!(
            code(
                &c.ask(r#"{"v":1,"id":"x","op":"status","args":{"bogus":1}}"#)
                    .await
            ),
            "bad_request"
        );
        assert_eq!(
            code(
                &c.ask(r#"{"v":1,"id":"x","op":"source_forget","args":{}}"#)
                    .await
            ),
            "bad_request"
        );
        // The connection is still usable.
        let r = c.ask(r#"{"v":1,"id":"y","op":"status"}"#).await;
        assert_eq!(r["ok"], json!(true));
    }

    #[tokio::test]
    async fn explain_answers_from_the_hook_with_its_args() {
        let (sh, _rx) = shared();
        let sh = sh.with_explain(Arc::new(|device, key| match device {
            Some("nope") => Err((ErrorCode::NoSuchDevice, "no device nope".into())),
            _ => Ok(json!({"device": device, "key": key})),
        }));
        let line = br#"{"v":1,"id":"1","op":"explain","args":{"device":"a","key":"k.x"}}"#;
        let r = sh.handle_line(line, None).await;
        assert_eq!(r["ok"], json!(true));
        assert_eq!(r["result"], json!({"device": "a", "key": "k.x"}));
        let line = br#"{"v":1,"id":"2","op":"explain","args":{"device":"nope"}}"#;
        let r = sh.handle_line(line, None).await;
        assert_eq!(code(&r), "no_such_device");
        let bad = br#"{"v":1,"id":"3","op":"explain","args":{"bogus":1}}"#;
        assert_eq!(code(&sh.handle_line(bad, None).await), "bad_request");
    }

    #[tokio::test]
    async fn unavailable_ops_are_internal() {
        let rig = start("todo");
        let mut c = Conn::open(&rig).await;
        for op in ["explain", "dump", "reload"] {
            let r = c
                .ask(&format!(r#"{{"v":1,"id":"x","op":"{op}","args":{{}}}}"#))
                .await;
            assert_eq!(code(&r), "internal");
            assert_eq!(r["error"]["msg"], json!("not available in this build yet"));
        }
    }

    fn command_hook(
        f: impl Fn(CommandCall) -> Result<Value, (ErrorCode, String)> + Send + Sync + 'static,
    ) -> CommandFn {
        Arc::new(move |c| {
            let r = f(c);
            Box::pin(async move { r })
        })
    }

    #[tokio::test]
    async fn device_command_hands_the_call_and_the_uid_to_the_hook() {
        let (sh, _rx) = shared();
        let sh = sh.with_command(command_hook(|c| Ok(json!(format!("{c:?}")))));
        let line = br#"{"v":1,"id":"c","op":"device_command","args":{"device":"a","command":"beeper.mute"}}"#;
        let r = sh.handle_line(line, Some(1000)).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        let got = r["result"].as_str().unwrap();
        assert!(got.contains("Run") && got.contains("1000"), "{got}");
        assert!(
            got.contains("beeper.mute") && got.contains("\"a\""),
            "{got}"
        );
        let line = br#"{"v":1,"id":"c","op":"device_commands","args":{"device":"a"}}"#;
        let r = sh.handle_line(line, Some(1000)).await;
        assert!(r["result"].as_str().unwrap().contains("List"), "{r}");
    }

    #[tokio::test]
    async fn device_command_args_are_exact() {
        let (sh, _rx) = shared();
        let sh = sh.with_command(command_hook(|_| Ok(json!({}))));
        for args in [
            "{}",
            r#"{"device":"a"}"#,
            r#"{"command":"beeper.mute"}"#,
            r#"{"device":"a","command":"c","x":1}"#,
        ] {
            let line = format!(r#"{{"v":1,"id":"d","op":"device_command","args":{args}}}"#);
            assert_eq!(code(&ask_shared(&sh, &line).await), "bad_request", "{args}");
        }
        for args in ["{}", r#"{"device":"a","command":"c"}"#] {
            let line = format!(r#"{{"v":1,"id":"d","op":"device_commands","args":{args}}}"#);
            assert_eq!(code(&ask_shared(&sh, &line).await), "bad_request", "{args}");
        }
    }

    #[tokio::test]
    async fn a_command_refusal_keeps_its_reason_code() {
        let (sh, _rx) = shared();
        let sh = sh.with_command(command_hook(|_| {
            Err((ErrorCode::Refused("not_offered"), "not offered".into()))
        }));
        let line = r#"{"v":1,"id":"d","op":"device_command","args":{"device":"a","command":"beeper.mute"}}"#;
        let r = ask_shared(&sh, line).await;
        assert_eq!(code(&r), "not_offered");
        assert_eq!(r["error"]["msg"], json!("not offered"));
    }

    #[tokio::test]
    async fn the_command_ops_are_internal_until_served() {
        let (sh, _rx) = shared();
        for op in ["device_command", "device_commands"] {
            let line =
                format!(r#"{{"v":1,"id":"d","op":"{op}","args":{{"device":"a","command":"c"}}}}"#);
            let line = if op == "device_commands" {
                r#"{"v":1,"id":"d","op":"device_commands","args":{"device":"a"}}"#.to_owned()
            } else {
                line
            };
            assert_eq!(code(&ask_shared(&sh, &line).await), "internal", "{op}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_that_takes_over_30_s_is_timeout_not_busy() {
        let (sh, _rx) = shared();
        let hook: CommandFn = Arc::new(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(json!({}))
            })
        });
        let sh = sh.with_command(hook);
        let line = r#"{"v":1,"id":"d","op":"device_command","args":{"device":"a","command":"beeper.mute"}}"#;
        let r = ask_shared(&sh, line).await;
        assert_eq!(code(&r), "timeout");
        assert!(
            r["error"]["msg"].as_str().unwrap().contains("event"),
            "the outcome is in the event: {r}"
        );
    }

    fn dump_hook(
        f: impl Fn(String) -> Result<Value, (ErrorCode, String)> + Send + Sync + 'static,
    ) -> DumpFn {
        Arc::new(move |d| {
            let r = f(d);
            Box::pin(async move { r })
        })
    }

    #[tokio::test]
    async fn dump_answers_from_the_hook_with_the_device() {
        let (sh, _rx) = shared();
        let sh = sh.with_dump(dump_hook(|d| Ok(json!({"fixture": format!("for {d}")}))));
        let r = ask_shared(&sh, r#"{"v":1,"id":"d","op":"dump","args":{"device":"a"}}"#).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["result"]["fixture"], json!("for a"));
    }

    #[tokio::test]
    async fn dump_needs_a_device_and_nothing_else() {
        let (sh, _rx) = shared();
        let sh = sh.with_dump(dump_hook(|_| Ok(json!({}))));
        for args in ["{}", r#"{"device":"a","x":1}"#, r#"{"device":1}"#] {
            let line = format!(r#"{{"v":1,"id":"d","op":"dump","args":{args}}}"#);
            assert_eq!(code(&ask_shared(&sh, &line).await), "bad_request", "{args}");
        }
    }

    #[tokio::test]
    async fn dump_refusals_keep_their_code() {
        let (sh, _rx) = shared();
        let sh = sh.with_dump(dump_hook(|d| {
            Err((ErrorCode::NoSuchDevice, format!("no {d}")))
        }));
        let r = ask_shared(
            &sh,
            r#"{"v":1,"id":"d","op":"dump","args":{"device":"zz"}}"#,
        )
        .await;
        assert_eq!(code(&r), "no_such_device");
        assert_eq!(r["error"]["msg"], json!("no zz"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_dump_that_takes_over_30_s_is_busy_and_dropped() {
        struct Flag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d2 = dropped.clone();
        let hook: DumpFn = Arc::new(move |_| {
            let flag = Flag(d2.clone());
            Box::pin(async move {
                let _flag = flag;
                std::future::pending().await
            })
        });
        let (sh, _rx) = shared();
        let sh = sh.with_dump(hook);
        let t0 = tokio::time::Instant::now();
        let r = ask_shared(&sh, r#"{"v":1,"id":"d","op":"dump","args":{"device":"a"}}"#).await;
        assert_eq!(code(&r), "busy");
        assert!(
            t0.elapsed() >= DUMP_TIMEOUT && t0.elapsed() < DUMP_TIMEOUT + Duration::from_secs(1)
        );
        // Busy means not applied: the work is dropped, not left running.
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    fn with_test(mut sh: Shared, f: HookTestFn, staged: Option<HookStagedFn>) -> Shared {
        sh.hook_test = Some(f);
        sh.hook_staged = staged;
        sh
    }

    #[tokio::test]
    async fn hook_test_without_yes_is_refused_unless_the_hook_is_known_not_staged() {
        let ran = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n = ran.clone();
        let hook: HookTestFn = Arc::new(move |_| {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(json!({"result": "ok"})) })
        });
        let line = r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"h"}}"#;
        // Nothing says whether it is staged: it is treated as staged.
        let (sh, _rx) = shared();
        let r = ask_shared(&with_test(sh, hook.clone(), None), line).await;
        assert_eq!(code(&r), "bad_request", "{r}");
        assert!(r["error"]["msg"].as_str().unwrap().contains("--yes"));
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Known not staged: runs. Known staged: refused.
        let (sh, _rx) = shared();
        let not: HookStagedFn = Arc::new(|_| false);
        let r = ask_shared(&with_test(sh, hook.clone(), Some(not)), line).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        let (sh, _rx) = shared();
        let yes: HookStagedFn = Arc::new(|_| true);
        let r = ask_shared(&with_test(sh, hook.clone(), Some(yes)), line).await;
        assert_eq!(code(&r), "bad_request", "{r}");
        // With the confirmation it runs either way.
        let (sh, _rx) = shared();
        let r = ask_shared(
            &with_test(sh, hook, None),
            r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"h","yes":true}}"#,
        )
        .await;
        assert_eq!(r["ok"], json!(true), "{r}");
    }

    #[tokio::test]
    async fn reload_answers_from_its_hook() {
        let hook: ReloadFn = Arc::new(|| {
            Box::pin(async { Err((ErrorCode::ConfigInvalid, "line 3: bad".to_owned())) })
        });
        let (sh, _rx) = shared();
        let r = ask_shared(&sh.with_reload(hook), r#"{"v":1,"id":"r","op":"reload"}"#).await;
        assert_eq!(code(&r), "config_invalid");
        assert_eq!(r["error"]["msg"], json!("line 3: bad"));
        let hook: ReloadFn = Arc::new(|| Box::pin(async { Ok(json!({"applied": []})) }));
        let (sh, _rx) = shared();
        let r = ask_shared(
            &sh.with_reload(hook),
            r#"{"v":1,"id":"r","op":"reload","args":{}}"#,
        )
        .await;
        assert_eq!(r["result"], json!({"applied": []}));
    }

    #[tokio::test]
    async fn a_client_that_half_closes_still_gets_its_dump() {
        let hook: DumpFn = Arc::new(|d| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(json!({"fixture": format!("for {d}")}))
            })
        });
        let dir = Dir::new("dump-half");
        let (sh, _rx) = shared();
        let task = tokio::spawn(
            ControlSocket::bind(&dir.sock(), sh.with_dump(hook))
                .unwrap()
                .serve(),
        );
        let line = r#"{"v":1,"id":"d","op":"dump","args":{"device":"a"}}"#;
        // `nc -N` style: with and without the final newline.
        for raw in [format!("{line}\n"), line.to_owned()] {
            let mut s = UnixStream::connect(dir.sock()).await.unwrap();
            s.write_all(raw.as_bytes()).await.unwrap();
            s.shutdown().await.unwrap();
            let mut reply = String::new();
            BufReader::new(s).read_line(&mut reply).await.unwrap();
            let r: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(r["ok"], json!(true), "{raw:?}: {r}");
            assert_eq!(r["result"]["fixture"], json!("for a"));
        }
        task.abort();
    }

    #[tokio::test]
    async fn a_forgotten_device_cannot_be_dumped() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        let calls = Arc::new(AtomicU32::new(0));
        let c2 = calls.clone();
        let hook = dump_hook(move |_| {
            c2.fetch_add(1, SeqCst);
            Ok(json!({"fixture": "x"}))
        });
        let (sh, mut rx) = shared();
        let sh = sh.with_dump(hook);
        let forget = ask_shared(
            &sh,
            r#"{"v":1,"id":"f","op":"source_forget","args":{"name":"a"}}"#,
        );
        let answer = async {
            let Some(H8Request::SourceForget { reply, .. }) = rx.recv().await else {
                panic!("expected SourceForget");
            };
            reply.send(Ok(())).unwrap();
        };
        let (r, ()) = tokio::join!(forget, answer);
        assert_eq!(r["ok"], json!(true), "{r}");
        let r = ask_shared(&sh, r#"{"v":1,"id":"d","op":"dump","args":{"device":"a"}}"#).await;
        assert_eq!(code(&r), "no_such_device");
        assert_eq!(calls.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn oversize_line_is_bad_request_and_closes() {
        let rig = start("big");
        let mut c = Conn::open(&rig).await;
        c.send(&"x".repeat(MAX_LINE + 10)).await;
        let r = c.recv().await.unwrap();
        assert_eq!(code(&r), "bad_request");
        assert!(c.recv().await.is_none());
        // A line of exactly the cap is accepted (and is bad JSON).
        let mut c = Conn::open(&rig).await;
        let r = c.ask(&"x".repeat(MAX_LINE)).await;
        assert_eq!(code(&r), "bad_request");
        let r = c.ask(r#"{"v":1,"id":"y","op":"status"}"#).await;
        assert_eq!(r["ok"], json!(true));
    }

    #[tokio::test]
    async fn many_requests_on_one_connection() {
        let rig = start("many");
        let mut c = Conn::open(&rig).await;
        let batch: String = (0..3)
            .map(|i| format!("{{\"v\":1,\"id\":\"{i}\",\"op\":\"status\"}}\n"))
            .collect();
        c.send(&batch).await;
        for i in 0..3 {
            assert_eq!(c.recv().await.unwrap()["id"], json!(i.to_string()));
        }
    }

    #[tokio::test]
    async fn socket_mode_is_0660() {
        let rig = start("mode");
        let m = std::fs::metadata(rig.dir.sock()).unwrap();
        assert!(m.file_type().is_socket());
        assert_eq!(m.permissions().mode() & 0o777, 0o660);
    }

    #[tokio::test]
    async fn stale_socket_is_replaced_live_one_is_not() {
        let dir = Dir::new("stale");
        // A socket file nobody listens on.
        drop(std::os::unix::net::UnixListener::bind(dir.sock()).unwrap());
        assert!(dir.sock().exists());
        let (sh, _rx) = shared();
        let first = ControlSocket::bind(&dir.sock(), sh).unwrap();
        let live = tokio::spawn(first.serve());
        let (sh2, _rx2) = shared();
        let e = ControlSocket::bind(&dir.sock(), sh2).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        // The live one still answers.
        let mut s = BufReader::new(UnixStream::connect(dir.sock()).await.unwrap());
        s.get_mut()
            .write_all(b"{\"v\":1,\"id\":1,\"op\":\"status\"}\n")
            .await
            .unwrap();
        let mut l = String::new();
        s.read_line(&mut l).await.unwrap();
        assert!(l.contains("\"ok\":true"));
        live.abort();
    }

    #[tokio::test]
    async fn a_regular_file_is_never_removed() {
        let dir = Dir::new("file");
        std::fs::write(dir.sock(), b"keep").unwrap();
        let (sh, _rx) = shared();
        assert!(ControlSocket::bind(&dir.sock(), sh).is_err());
        assert_eq!(std::fs::read(dir.sock()).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn shutdown_goes_through_h8_with_reason() {
        let mut rig = start("shutdown");
        let mut c = Conn::open(&rig).await;
        c.send("{\"v\":1,\"id\":\"s\",\"op\":\"shutdown\",\"args\":{\"reason\":\"test\"}}\n")
            .await;
        let Some(H8Request::Shutdown { reason, reply, .. }) = rig.rx.recv().await else {
            panic!("expected Shutdown");
        };
        assert_eq!(reason.as_deref(), Some("test"));
        reply.send(Ok(())).unwrap();
        let r = c.recv().await.unwrap();
        assert_eq!(r["ok"], json!(true), "{r}");
        assert!(rig.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn forget_maps_refusals_to_errors() {
        let mut rig = start("forget");
        let mut c = Conn::open(&rig).await;
        c.send("{\"v\":1,\"id\":\"f\",\"op\":\"source_forget\",\"args\":{\"name\":\"x\"}}\n")
            .await;
        let Some(H8Request::SourceForget { name, reply, .. }) = rig.rx.recv().await else {
            panic!("expected SourceForget");
        };
        assert_eq!(name, "x");
        reply
            .send(Err(Refusal {
                code: ErrorCode::NotPermitted,
                msg: "configured".into(),
            }))
            .unwrap();
        let r = c.recv().await.unwrap();
        assert_eq!(code(&r), "not_permitted");
        assert_eq!(r["error"]["msg"], json!("configured"));
    }

    #[tokio::test(start_paused = true)]
    async fn silent_handler_gives_busy_after_two_seconds() {
        let (sh, mut rx) = shared();
        let t0 = tokio::time::Instant::now();
        let line = br#"{"v":1,"id":"b","op":"shutdown","args":{}}"#;
        let r = sh.handle_line(line, Some(0)).await;
        assert_eq!(code(&r), "busy");
        assert!(t0.elapsed() >= REPLY_TIMEOUT);
        // Delivered once, never answered; busy means not applied, so the
        // caller's end is gone and the handler must skip it.
        let Ok(H8Request::Shutdown { reply, .. }) = rx.try_recv() else {
            panic!("expected the shutdown request");
        };
        assert!(reply.is_closed());
    }

    #[tokio::test]
    async fn the_peer_uid_reaches_the_handler() {
        use std::os::unix::fs::MetadataExt;
        let mut rig = start("uid");
        let me = std::fs::metadata(rig.dir.path()).unwrap().uid();
        let mut c = Conn::open(&rig).await;
        c.send("{\"v\":1,\"id\":1,\"op\":\"shutdown\"}\n").await;
        let Some(H8Request::Shutdown { uid, reply, .. }) = rig.rx.recv().await else {
            panic!("expected Shutdown");
        };
        assert_eq!(uid, Some(me));
        reply.send(Ok(())).unwrap();
        c.recv().await.unwrap();
        c.send("{\"v\":1,\"id\":2,\"op\":\"source_forget\",\"args\":{\"name\":\"x\"}}\n")
            .await;
        let Some(H8Request::SourceForget { uid, reply, .. }) = rig.rx.recv().await else {
            panic!("expected SourceForget");
        };
        assert_eq!(uid, Some(me));
        reply.send(Ok(())).unwrap();
    }

    #[tokio::test]
    async fn no_temp_socket_is_left_behind_and_mode_holds() {
        let rig = start("tmpname");
        let names: Vec<_> = std::fs::read_dir(rig.dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("rupsd.sock")]);
        let m = std::fs::metadata(rig.dir.sock()).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o660);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_is_closed_after_30_seconds() {
        let rig = start("idle");
        let mut idle = Conn::open(&rig).await;
        let mut active = Conn::open(&rig).await;
        tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(5)).await;
        // A complete line restarts the clock.
        let r = active.ask(r#"{"v":1,"id":1,"op":"status"}"#).await;
        assert_eq!(r["ok"], json!(true));
        tokio::time::sleep(Duration::from_secs(10)).await;
        let closed = tokio::time::timeout(Duration::from_secs(60), idle.recv()).await;
        assert!(matches!(closed, Ok(None)), "idle one is closed");
        let r = active.ask(r#"{"v":1,"id":2,"op":"status"}"#).await;
        assert_eq!(r["ok"], json!(true));
    }

    #[tokio::test]
    async fn the_seventeenth_connection_is_refused() {
        let rig = start("cap");
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            let mut c = Conn::open(&rig).await;
            let r = c.ask(r#"{"v":1,"id":1,"op":"status"}"#).await;
            assert_eq!(r["ok"], json!(true));
            held.push(c);
        }
        let mut extra = Conn::open(&rig).await;
        let r = tokio::time::timeout(Duration::from_secs(30), extra.recv())
            .await
            .expect("refusal arrives")
            .unwrap();
        assert_eq!(code(&r), "bad_request");
        assert_eq!(r["error"]["msg"], json!("too many connections"));
        assert!(extra.recv().await.is_none());
        // A freed slot is reusable.
        held.pop();
        // The server task frees the slot on its own time, so a try may meet
        // the refusal; a reset or a broken pipe is the same: retry.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let r = loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the freed slot was never reusable"
            );
            if let Ok(sock) = UnixStream::connect(rig.dir.sock()).await
                && let Some(r) = Conn(BufReader::new(sock))
                    .try_ask(r#"{"v":1,"id":2,"op":"status"}"#)
                    .await
                && r["ok"] == json!(true)
            {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(r["ok"], json!(true));
    }

    struct Feed(mpsc::Receiver<rupsd_types::seam::OutputInput>);
    impl futures_core::Stream for Feed {
        type Item = rupsd_types::seam::OutputInput;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }

    #[tokio::test]
    async fn as_an_output_it_serves_what_it_is_fed() {
        use rupsd_types::seam::{Output, OutputInput};
        let dir = Dir::new("output");
        let (rtx, _rrx) = mpsc::channel(1);
        let sock = ControlSocket::bind_output(&dir.sock(), rtx).unwrap();
        let (ftx, frx) = mpsc::channel(4);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(sock.run(Feed(frx), async {
            let _ = stop_rx.await;
        }));
        ftx.send(OutputInput::View(view("fed"))).await.unwrap();
        let mut c = BufReader::new(UnixStream::connect(dir.sock()).await.unwrap());
        let mut seen = false;
        for _ in 0..50 {
            c.get_mut()
                .write_all(b"{\"v\":1,\"id\":1,\"op\":\"status\",\"args\":{\"device\":\"fed\"}}\n")
                .await
                .unwrap();
            let mut l = String::new();
            c.read_line(&mut l).await.unwrap();
            if l.contains("\"ok\":true") {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen, "the fed view shows up in status");
        stop_tx.send(()).unwrap();
        task.await.unwrap();
        assert!(!dir.sock().exists(), "stop removes the socket");
    }

    #[tokio::test]
    async fn the_socket_is_private_and_0660_when_it_is_moved_into_place() {
        use std::cell::Cell;
        let dir = Dir::new("bindwin");
        let (sh, _rx) = shared();
        let hit = Cell::new(false);
        let final_path = dir.sock();
        let sock = ControlSocket::bind_with(&dir.sock(), sh, &|tmp| {
            hit.set(true);
            assert_ne!(tmp, final_path);
            let sm = std::fs::metadata(tmp).unwrap();
            assert!(sm.file_type().is_socket());
            assert_eq!(sm.permissions().mode() & 0o777, 0o660);
            let parent = tmp.parent().unwrap();
            assert_ne!(parent, dir.path(), "bound in a private dir");
            let pm = std::fs::metadata(parent).unwrap();
            assert_eq!(pm.permissions().mode() & 0o777, 0o700);
            assert!(!final_path.exists(), "final path not there yet");
        })
        .unwrap();
        assert!(hit.get(), "hook ran");
        drop(sock);
    }

    #[tokio::test]
    async fn leftover_private_dirs_are_cleaned_and_other_files_are_not() {
        let dir = Dir::new("leftover");
        let old = dir.path().join(".rupsd-bind-1-2");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("rupsd.sock"), b"x").unwrap();
        let file = dir.path().join(".rupsd-bind-file");
        std::fs::write(&file, b"keep").unwrap();
        let tmpfile = dir.path().join("rupsd.sock.123.tmp");
        std::fs::write(&tmpfile, b"keep").unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let (sh, _rx) = shared();
        let _s = ControlSocket::bind(&dir.sock(), sh).unwrap();
        assert!(!old.exists(), "leftover dir removed");
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
        assert_eq!(std::fs::read(&tmpfile).unwrap(), b"keep");
        assert!(other.exists());
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                ".rupsd-bind-file",
                "other",
                "rupsd.sock",
                "rupsd.sock.123.tmp"
            ]
        );
    }

    #[tokio::test]
    async fn a_daemon_that_appears_before_the_rename_is_not_clobbered() {
        let dir = Dir::new("race");
        let (sh, _rx) = shared();
        let final_path = dir.sock();
        let rival = std::cell::RefCell::new(None);
        let e = ControlSocket::bind_with(&dir.sock(), sh, &|_| {
            *rival.borrow_mut() =
                Some(std::os::unix::net::UnixListener::bind(&final_path).unwrap());
        })
        .err()
        .expect("bind must fail");
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        // The rival is still the one bound there.
        assert!(std::os::unix::net::UnixStream::connect(&final_path).is_ok());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "no private dir left behind");
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_never_reads_times_out_on_write() {
        // An 8-byte pipe nobody reads from.
        let (mut w, _r) = tokio::io::duplex(8);
        let big = json!({"pad": "x".repeat(1000)});
        let res = tokio::time::timeout(Duration::from_secs(60), write_line(&mut w, &big)).await;
        let Ok(Err(e)) = res else {
            panic!("expected a write error, got {res:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }

    async fn ask_shared(sh: &Shared, line: &str) -> Value {
        sh.handle_line(line.as_bytes(), None).await
    }

    #[tokio::test]
    async fn a_forgotten_device_leaves_status() {
        let (sh, mut rx) = shared();
        let forget = ask_shared(
            &sh,
            r#"{"v":1,"id":1,"op":"source_forget","args":{"name":"a"}}"#,
        );
        let answer = async {
            let Some(H8Request::SourceForget { reply, .. }) = rx.recv().await else {
                panic!("expected SourceForget");
            };
            reply.send(Ok(())).unwrap();
        };
        let (r, ()) = tokio::join!(forget, answer);
        assert_eq!(r["ok"], json!(true), "{r}");
        let r = ask_shared(&sh, r#"{"v":1,"id":2,"op":"status"}"#).await;
        let names: Vec<_> = r["result"]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["b"]);
        let r = ask_shared(&sh, r#"{"v":1,"id":3,"op":"status","args":{"device":"a"}}"#).await;
        assert_eq!(code(&r), "no_such_device");
    }

    #[tokio::test]
    async fn a_refused_forget_keeps_the_view() {
        let (sh, mut rx) = shared();
        let forget = ask_shared(
            &sh,
            r#"{"v":1,"id":1,"op":"source_forget","args":{"name":"a"}}"#,
        );
        let answer = async {
            let Some(H8Request::SourceForget { reply, .. }) = rx.recv().await else {
                panic!("expected SourceForget");
            };
            let _ = reply.send(Err(Refusal {
                code: ErrorCode::NotPermitted,
                msg: "no".into(),
            }));
        };
        let (r, ()) = tokio::join!(forget, answer);
        assert_eq!(code(&r), "not_permitted");
        let r = ask_shared(&sh, r#"{"v":1,"id":3,"op":"status","args":{"device":"a"}}"#).await;
        assert_eq!(r["ok"], json!(true));
    }

    #[tokio::test]
    async fn the_feed_drops_views_the_policy_no_longer_lists() {
        use rupsd_types::policy::{Comms, SourceState};
        use rupsd_types::seam::{Output, OutputInput};
        use rupsd_types::snapshot::Power;
        let dir = Dir::new("feed-drop");
        let (rtx, _rrx) = mpsc::channel(1);
        let sock = ControlSocket::bind_output(&dir.sock(), rtx).unwrap();
        let (ftx, frx) = mpsc::channel(8);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(sock.run(Feed(frx), async {
            let _ = stop_rx.await;
        }));
        let src = |n: &str| SourceState {
            name: n.into(),
            power_value: 1,
            critical: false,
            last_power: Power::OnLine,
            on_battery_since: None,
            comms: Comms::Ok,
            inactive_thresholds: Vec::new(),
            hold: None,
        };
        let mut pol = Engine::new(PolicyConfig::default()).policy_state();
        pol.sources = vec![src("keep"), src("gone")];
        ftx.send(OutputInput::Policy(pol.clone())).await.unwrap();
        ftx.send(OutputInput::View(view("keep"))).await.unwrap();
        ftx.send(OutputInput::View(view("gone"))).await.unwrap();
        pol.sources = vec![src("keep")];
        ftx.send(OutputInput::Policy(pol)).await.unwrap();
        let mut c = BufReader::new(UnixStream::connect(dir.sock()).await.unwrap());
        let mut names = Vec::new();
        for _ in 0..50 {
            c.get_mut()
                .write_all(b"{\"v\":1,\"id\":1,\"op\":\"status\"}\n")
                .await
                .unwrap();
            let mut l = String::new();
            c.read_line(&mut l).await.unwrap();
            let v: Value = serde_json::from_str(&l).unwrap();
            names = v["result"]["devices"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["name"].as_str().unwrap().to_owned())
                .collect();
            if names == ["keep"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(names, ["keep"]);
        stop_tx.send(()).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_handler_is_internal() {
        let (sh, rx) = shared();
        drop(rx);
        let r = sh
            .handle_line(br#"{"v":1,"id":"b","op":"shutdown"}"#, None)
            .await;
        assert_eq!(code(&r), "internal");
    }
}
