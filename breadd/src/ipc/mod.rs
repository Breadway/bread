use std::collections::{HashMap, VecDeque};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use bread_shared::apps::{
    event_domain, is_known_app, is_reserved_domain, validate_app_namespace, validate_command_event,
};
use bread_shared::{now_unix_ms, AdapterSource, BreadEvent, RawEvent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tracing::{debug, error, info, warn};

use crate::adapters::AdapterStatus;
use crate::bugstore;
use crate::core::state_engine::StateHandle;
use crate::lua::RuntimeHandle;
use crate::module_host::ModuleHostRegistry;

use connection_log::{ConnectionFailureLog, FailureLogDecision, PeerId};

mod connection_log;
mod module_host_bridge;

/// The Bread Automation API version (Lua API surface + IPC methods + event
/// vocabulary + runtime-state schema), per `Documentation.md`'s "API
/// Stability & Versioning" section. Bump the minor version when adding
/// something new-but-additive (a binding, an event, an IPC param); bump the
/// major version only for a breaking change, which should not happen inside
/// this daemon's v1 lifetime per that section's stated policy.
///
/// *Since 1.6.0*: Workstream G's `module_host.*` methods (hello handshake
/// plus the RPC bridge a `bread-module-host` child uses in place of direct
/// in-process `bread.*` bindings).
/// *Since 1.7.0*: well-formed `bread.command.<known-app>.<verb>` is an
/// explicit exception to the reserved-domain reject on unsourced emit, and
/// sourced `AdapterSource::App` emit may publish commands to another known
/// app. `command` stays in `RESERVED_DOMAINS` so it cannot be claimed as
/// an app id.
///
/// *Since 1.8.0*: breadbug's `bug.*` IPC methods and `bread.bug.*` events.
///
/// *Since 1.9.0*: observability introspection for breadscope:
/// `subscriptions.list` (live Lua subscription registry with module, pattern,
/// and dispatch counts), `trace.set` / `events.trace` (opt-in handler timing),
/// so a GUI can show which modules a given event reached and how long each
/// handler took without parsing Lua source or changing the hot path when off.
const API_VERSION: &str = "1.9.0";

#[derive(Clone)]
pub struct Server {
    socket_path: PathBuf,
    state_handle: StateHandle,
    event_tx: broadcast::Sender<BreadEvent>,
    lua_runtime: RuntimeHandle,
    emit_tx: mpsc::UnboundedSender<BreadEvent>,
    raw_tx: mpsc::Sender<RawEvent>,
    adapter_status: Arc<RwLock<HashMap<String, AdapterStatus>>>,
    subscription_count: Arc<AtomicU64>,
    event_buffer: Arc<std::sync::Mutex<VecDeque<BreadEvent>>>,
    started_at: Instant,
    pid: u32,
    /// Workstream G: token/identity bookkeeping for out-of-process module
    /// hosts, shared with the Lua engine (which spawns them). See
    /// `crate::module_host` and `module_host_bridge` (this module's
    /// `module_host.*` method handling).
    module_host_registry: ModuleHostRegistry,
    /// In-flight limits and deadline for `module_host.hyprland_*`.
    hyprland: module_host_bridge::HyprlandBridge,
    /// breadbug's on-disk log/event store (`bug.*` methods). `None` when it
    /// could not be opened; the methods then report it as unavailable.
    bug_store: Option<Arc<bread_bug::store::Store>>,
    /// Freeze watchdog fed by `bug.heartbeat`.
    bug_watchdog: Arc<crate::watchdog::Watchdog>,
    /// Per-peer rate limiter for connection-level failures (a client that
    /// connects and drops every couple of seconds must not warn every time).
    connection_failures: Arc<std::sync::Mutex<ConnectionFailureLog>>,
}

/// Whether a client was built in a working copy while this daemon is installed.
/// Such builds crash on purpose in tests, which is no problem of the user's.
fn is_test_build(stream: &UnixStream) -> bool {
    use bread_bug::procid::is_installed_exe;
    let installed = |pid: &str| {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        Some(is_installed_exe(exe.to_str()?))
    };
    let pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
    let client = pid.and_then(|pid| installed(&pid.to_string()));
    client == Some(false) && installed("self") == Some(true)
}

/// Map `SO_PEERCRED` to a rate-limit key. A failure to read credentials is
/// not fatal: the connection still serves normally, just under an unlabelled
/// key.
fn peer_id(cred: std::io::Result<tokio::net::unix::UCred>) -> PeerId {
    match cred {
        Ok(cred) => match cred.pid() {
            Some(pid) => PeerId::Pid(pid),
            None => PeerId::Uid {
                uid: cred.uid(),
                gid: cred.gid(),
            },
        },
        Err(_) => PeerId::Unknown,
    }
}

#[derive(Debug, Deserialize)]
struct IpcRequest {
    id: String,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct IpcResponse {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Outcome of probing an existing socket path before binding.
#[derive(Debug, PartialEq, Eq)]
enum SocketProbe {
    /// Nothing is listening: connect itself failed, so any file at the
    /// path is the stale socket of a dead daemon and is safe to remove.
    Stale,
    /// A live daemon answered the `ping` probe with `{"ok": true}`.
    LiveDaemon,
    /// Something is bound and listening at the path but did not answer
    /// ping `ok` within the timeout: a daemon still in its startup
    /// window (bound, not yet serving), a wedged daemon, or a foreign
    /// binder. Unlinking it would orphan that listener exactly like a
    /// stolen socket, so bind refuses instead (BREAD-89).
    BoundNoAnswer,
}

/// Probe an existing socket with the daemon `ping` method (BREAD-78).
fn probe_existing_socket(socket_path: &std::path::Path) -> SocketProbe {
    use std::io::{BufRead, BufReader, Write};

    let mut stream = match std::os::unix::net::UnixStream::connect(socket_path) {
        Ok(stream) => stream,
        Err(_) => return SocketProbe::Stale,
    };
    let timeout = std::time::Duration::from_millis(500);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if stream
        .write_all(b"{\"id\":\"startup-probe\",\"method\":\"ping\",\"params\":{}}\n")
        .is_err()
    {
        return SocketProbe::BoundNoAnswer;
    }
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    if reader.read_line(&mut line).is_err() {
        return SocketProbe::BoundNoAnswer;
    }
    let answered_ok = serde_json::from_str::<Value>(&line)
        .ok()
        .and_then(|v| {
            v.get("result")
                .and_then(|r| r.get("ok"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    if answered_ok {
        SocketProbe::LiveDaemon
    } else {
        SocketProbe::BoundNoAnswer
    }
}

/// Exclusive singleton lock for the IPC socket, held for process life.
///
/// The ping probe alone cannot close two windows (BREAD-89): a second
/// instance starting while the first is between bind and serve sees a
/// bound socket that does not answer yet, and two instances starting at
/// once can both probe before either binds. An `flock` on
/// `<socket>.lock`, taken before any probe or unlink and held until the
/// process exits, refuses both deterministically. The kernel releases
/// the lock when the holder dies, so a restart after a crash re-acquires
/// it and removes the stale socket. The lock file itself is never
/// unlinked: removing it would let a contender lock a fresh inode and
/// defeat the exclusion. Its content is the holder pid, diagnostic only;
/// the flock is the authority.
#[derive(Debug)]
pub struct SocketLock {
    file: fs::File,
}

impl SocketLock {
    fn acquire(socket_path: &std::path::Path) -> Result<Self> {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::io::AsRawFd;

        let mut lock_os = socket_path.as_os_str().to_owned();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        // truncate(false): the pid record is rewritten only after the
        // flock is held, below, so a contender never erases it at open.
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(anyhow!(
                    "breadd is already running: {} is locked by another instance (lock file {}), refusing to replace its socket",
                    socket_path.display(),
                    lock_path.display()
                ));
            }
            return Err(err).with_context(|| format!("could not lock {}", lock_path.display()));
        }

        // Diagnostic pid record: truncate first so a shorter new pid never
        // leaves trailing digits from the previous holder.
        let _ = file.set_len(0);
        let _ = (&file).seek(SeekFrom::Start(0));
        let _ = (&file).write_all(format!("{}\n", process::id()).as_bytes());
        let _ = file.sync_all();

        Ok(Self { file })
    }
}

impl std::os::unix::io::AsRawFd for SocketLock {
    fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        self.file.as_raw_fd()
    }
}

impl Server {
    // Server::new legitimately requires all 10 fields; a builder pattern here would be
    // over-engineering for a single-call-site constructor.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        socket_path: PathBuf,
        state_handle: StateHandle,
        event_tx: broadcast::Sender<BreadEvent>,
        lua_runtime: RuntimeHandle,
        emit_tx: mpsc::UnboundedSender<BreadEvent>,
        raw_tx: mpsc::Sender<RawEvent>,
        adapter_status: Arc<RwLock<HashMap<String, AdapterStatus>>>,
        subscription_count: Arc<AtomicU64>,
        event_buffer: Arc<std::sync::Mutex<VecDeque<BreadEvent>>>,
        module_host_registry: ModuleHostRegistry,
        bug_store: Option<Arc<bread_bug::store::Store>>,
        bug_watchdog: Arc<crate::watchdog::Watchdog>,
    ) -> Self {
        Self {
            socket_path,
            state_handle,
            event_tx,
            lua_runtime,
            emit_tx,
            raw_tx,
            adapter_status,
            module_host_registry,
            hyprland: module_host_bridge::HyprlandBridge::new(),
            bug_store,
            bug_watchdog,
            connection_failures: Arc::new(std::sync::Mutex::new(ConnectionFailureLog::default())),
            subscription_count,
            event_buffer,
            started_at: Instant::now(),
            pid: process::id(),
        }
    }

    /// Bind before starting the Lua runtime: module hosts connect immediately
    /// during initial module loading and must never race socket creation.
    ///
    /// Returns the listener plus the singleton lock guard. The caller must
    /// keep the guard alive for the life of the process: dropping it
    /// releases the flock and a second instance could then take the
    /// socket path (BREAD-89).
    pub fn bind(socket_path: &std::path::Path) -> Result<(UnixListener, SocketLock)> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Singleton first, before any probe or unlink: this is what makes
        // simultaneous starts and the bind-to-serve startup window refuse
        // deterministically instead of depending on ping timing.
        let lock = SocketLock::acquire(socket_path)?;

        if socket_path.exists() {
            match probe_existing_socket(socket_path) {
                SocketProbe::LiveDaemon => {
                    return Err(anyhow!(
                        "breadd is already running: {} answers ping, refusing to replace its socket",
                        socket_path.display()
                    ));
                }
                SocketProbe::BoundNoAnswer => {
                    return Err(anyhow!(
                        "breadd is already running: {} is bound by a live process that did not answer ping, refusing to replace its socket",
                        socket_path.display()
                    ));
                }
                SocketProbe::Stale => {
                    // Stale socket left by a dead daemon: safe to remove
                    // and bind. A concurrent cleanup may have removed it
                    // first; that is the same end state, not an error.
                    match fs::remove_file(socket_path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }
        }

        let listener = UnixListener::bind(socket_path)?;
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
        Ok((listener, lock))
    }

    pub async fn serve(
        &self,
        listener: UnixListener,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        info!(socket = %self.socket_path.display(), "ipc server listening");

        // Emit the startup event after the socket is bound so that clients
        // connecting immediately after the socket appears can subscribe and receive it.
        let _ = self.emit_tx.send(BreadEvent::new(
            "bread.system.startup",
            AdapterSource::System,
            serde_json::json!({}),
        ));

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept = listener.accept() => {
                    let (stream, _) = accept?;
                    // Cheap peer identity for the failure log: SO_PEERCRED is
                    // already available on the accepted socket.
                    let peer = peer_id(stream.peer_cred());
                    let server = self.clone();
                    tokio::spawn(async move {
                        if let Err(err) = server.handle_connection(stream).await {
                            server.log_connection_failure(peer, &err);
                        }
                    });
                }
            }
        }

        Ok(())
    }

    /// Log a connection-level failure, rate-limited per peer and error.
    ///
    /// The first failure always warns. An identical repeat from the same peer
    /// within the interval goes to DEBUG with a running count, and the next
    /// warning after the interval carries that count. Nothing is suppressed
    /// for a different peer or a different error.
    fn log_connection_failure(&self, peer: PeerId, err: &anyhow::Error) {
        let decision = {
            let mut log = self
                .connection_failures
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            log.record(peer, &err.to_string(), Instant::now())
        };

        match decision {
            FailureLogDecision::Warn { suppressed: 0 } => {
                warn!(peer = %peer, error = %err, "ipc connection failed");
            }
            FailureLogDecision::Warn { suppressed } => {
                warn!(
                    peer = %peer,
                    suppressed,
                    error = %err,
                    "ipc connection failed"
                );
            }
            FailureLogDecision::Suppressed { suppressed } => {
                debug!(
                    peer = %peer,
                    suppressed,
                    error = %err,
                    "ipc connection failed (repeat suppressed)"
                );
            }
        }
    }

    async fn handle_connection(&self, stream: UnixStream) -> Result<()> {
        let from_tests = is_test_build(&stream);
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();

        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }

            let req: IpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    let err_resp = IpcResponse {
                        id: "?".to_string(),
                        result: None,
                        error: Some(format!("parse error: {e}")),
                    };
                    write_half
                        .write_all(format!("{}\n", serde_json::to_string(&err_resp)?).as_bytes())
                        .await?;
                    continue;
                }
            };
            if req.method == "events.subscribe" {
                let filter = req
                    .params
                    .get("filter")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let ok = IpcResponse {
                    id: req.id,
                    result: Some(json!({ "subscribed": true })),
                    error: None,
                };
                write_half
                    .write_all(format!("{}\n", serde_json::to_string(&ok)?).as_bytes())
                    .await?;
                self.stream_events(&mut write_half, filter).await?;
                return Ok(());
            }

            // Workstream G: a `bread-module-host` child's very first message
            // presents its one-time spawn token. From here on this
            // connection is a dedicated, bidirectional module-host bridge
            // (RPC requests interleaved with async event/timer pushes; see
            // `module_host_bridge::handle_module_host_connection`) rather
            // than a one-shot request/response exchange, so it takes
            // over the rest of this connection's lifetime exactly like
            // `events.subscribe` above does for a plain event stream.
            if req.method == "module_host.hello" {
                return self
                    .handle_module_host_connection(req, lines, write_half)
                    .await;
            }

            if from_tests && req.method == "bug.marker" {
                let ignored = IpcResponse {
                    id: req.id,
                    result: Some(json!({ "stored": false })),
                    error: None,
                };
                write_half
                    .write_all(format!("{}\n", serde_json::to_string(&ignored)?).as_bytes())
                    .await?;
                continue;
            }

            let response = match self.handle_request(req).await {
                Ok(res) => IpcResponse {
                    id: res.0,
                    result: Some(res.1),
                    error: None,
                },
                Err((id, err)) => IpcResponse {
                    id,
                    result: None,
                    error: Some(err),
                },
            };

            write_half
                .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                .await?;
        }

        Ok(())
    }

    async fn handle_request(
        &self,
        req: IpcRequest,
    ) -> std::result::Result<(String, Value), (String, String)> {
        let id = req.id.clone();
        let result = match req.method.as_str() {
            "ping" => Ok(json!({ "ok": true })),
            "startup.ready" => {
                self.lua_runtime
                    .wait_for_startup()
                    .await
                    .map_err(|err| (id.clone(), err.to_string()))?;
                Ok(json!({ "ok": true }))
            }
            "state.get" => {
                let key = req.params.get("key").and_then(Value::as_str).unwrap_or("");
                let value = self
                    .state_handle
                    .state_get(key)
                    .await
                    .ok_or_else(|| anyhow!("state path not found"));
                value.map_err(|e| e.to_string())
            }
            "state.dump" => Ok(self.state_handle.state_dump().await),
            "modules.list" => {
                let full = self.state_handle.state_dump().await;
                Ok(full.get("modules").cloned().unwrap_or_else(|| json!([])))
            }
            "subscriptions.list" => {
                let entries = self
                    .lua_runtime
                    .subscriptions()
                    .await
                    .map_err(|err| (id.clone(), err.to_string()))?;
                Ok(serde_json::to_value(entries).unwrap_or_else(|_| json!([])))
            }
            "workflows.list" => {
                let full = self.state_handle.state_dump().await;
                Ok(full.get("workflows").cloned().unwrap_or_else(|| json!([])))
            }
            "widgets.list" => {
                let full = self.state_handle.state_dump().await;
                Ok(full.get("widgets").cloned().unwrap_or_else(|| json!([])))
            }
            "modules.reload" => {
                let started = Instant::now();
                if let Err(err) = self.lua_runtime.reload().await {
                    return Err((id, err.to_string()));
                }
                let duration_ms = started.elapsed().as_millis();
                let modules = self
                    .state_handle
                    .state_dump()
                    .await
                    .get("modules")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                Ok(json!({
                    "ok": true,
                    "duration_ms": duration_ms,
                    "modules": modules,
                }))
            }
            "profile.list" => {
                let full = self.state_handle.state_dump().await;
                let profile = full.get("profile").cloned().unwrap_or_else(|| json!({}));
                Ok(profile)
            }
            "profile.activate" => {
                let Some(name) = req.params.get("name").and_then(Value::as_str) else {
                    return Err((id, "missing profile name".to_string()));
                };

                self.state_handle.set_profile(name.to_string());
                // `set_profile` is fire-and-forget over the state-engine
                // command channel while `state_dump` reads the shared state
                // directly: without a barrier the immediate `state.dump`
                // after this response can still see the previous profile.
                // Flush so the response means the new profile is readable.
                if let Err(e) = self.state_handle.flush().await {
                    return Err((id, e.to_string()));
                }
                if self
                    .emit_tx
                    .send(BreadEvent::new(
                        "bread.profile.activated",
                        AdapterSource::System,
                        json!({ "name": name }),
                    ))
                    .is_err()
                {
                    return Err((id, "emit channel closed".to_string()));
                }
                Ok(json!({ "active": name }))
            }
            "emit" => {
                let data = req.params.get("data").cloned().unwrap_or_else(|| json!({}));

                // Sourced emit: hook-originated events (shell/git/ssh) and
                // sibling bread* app events both go through the same
                // RawEvent -> normalizer pipeline as in-process adapters,
                // instead of being tagged System. `source` is restricted to
                // the fixed hook-fed set plus registered app ids: allowing
                // arbitrary sources here would let any socket client spoof
                // e.g. a power/bluetooth event, or another app's namespace.
                if let Some(source_str) = req.params.get("source").and_then(Value::as_str) {
                    let source = match source_str {
                        "terminal" => AdapterSource::Terminal,
                        "git" => AdapterSource::Git,
                        "remote" => AdapterSource::Remote,
                        other if is_known_app(other) => AdapterSource::App(other.to_string()),
                        other => {
                            return Err((
                                id,
                                format!("source '{other}' is not externally injectable"),
                            ));
                        }
                    };
                    let Some(kind) = req.params.get("kind").and_then(Value::as_str) else {
                        return Err((id, "missing kind for sourced emit".to_string()));
                    };
                    // For a sibling-app source, `kind` is the full dotted event
                    // name (e.g. "bread.clip.copied"), not a bare suffix: it
                    // must live inside that app's own namespace. Well-formed
                    // `bread.command.<known-app>.<verb>` is the one exception:
                    // an app may publish a command addressed to another known
                    // app (see `validate_command_event`). Adapter namespaces
                    // (`bread.power.*`, `bread.hyprland.*`, ...) stay rejected.
                    if let AdapterSource::App(app) = &source {
                        if !validate_app_namespace(app, kind) && !validate_command_event(kind) {
                            return Err((
                                id,
                                format!(
                                    "event '{kind}' is not in the '{app}' namespace (must start with 'bread.{app}.') and is not a well-formed command event"
                                ),
                            ));
                        }
                    }
                    if self
                        .raw_tx
                        .send(RawEvent {
                            source,
                            kind: kind.to_string(),
                            payload: data,
                            timestamp: now_unix_ms(),
                        })
                        .await
                        .is_err()
                    {
                        return Err((id, "raw channel closed".to_string()));
                    }
                    Ok(json!({ "emitted": true }))
                } else {
                    // Unsourced emit: the manual-testing path ("bread emit
                    // <event>", used to poke Lua handlers without unplugging
                    // cables). Tagged `Manual`, never `System`: `System` is
                    // reserved for events the daemon originates itself in
                    // Rust code (e.g. `bread.system.startup` in `serve()`
                    // above), not for anything that arrived over the wire.
                    // A socket client can still name any custom/test event
                    // it likes, but not one whose top-level segment is a
                    // reserved, adapter-owned domain (`bread.power.*`,
                    // `bread.hyprland.*`, ...): otherwise this path would
                    // let any same-UID process impersonate a real adapter
                    // event with nothing downstream able to tell the
                    // difference. Well-formed `bread.command.<known-app>.<verb>`
                    // is the documented exception: the command bus is
                    // supposed to be publishable by any module or
                    // `bread-emit` caller. Other reserved domains, and
                    // `bread.command.<not-an-app>.*`, stay rejected.
                    let Some(event) = req.params.get("event").and_then(Value::as_str) else {
                        return Err((id, "missing event name".to_string()));
                    };
                    self.manual_emit(event, data)
                }
            }
            "health" => {
                let uptime_ms = self.started_at.elapsed().as_millis();
                let state = self.state_handle.state_dump().await;
                let modules = state.get("modules").cloned().unwrap_or_else(|| json!([]));
                let adapters = self.adapter_status.read().await.clone();
                let subscription_count = self
                    .subscription_count
                    .load(std::sync::atomic::Ordering::Relaxed);
                let recent_errors = self.lua_runtime.recent_errors();
                Ok(json!({
                    "ok": true,
                    "pid": self.pid,
                    "version": env!("CARGO_PKG_VERSION"),
                    "api_version": API_VERSION,
                    "uptime_ms": uptime_ms,
                    "socket": self.socket_path.to_string_lossy(),
                    "adapters": adapters,
                    "modules": modules,
                    "subscriptions": subscription_count,
                    "recent_errors": recent_errors,
                    "bugstore": bugstore::ipc_status(self.bug_store.as_deref()),
                }))
            }
            "events.replay" => {
                let since_ms = req
                    .params
                    .get("since_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cutoff = now_unix_ms().saturating_sub(since_ms);
                let replay: Vec<BreadEvent> = self
                    .event_buffer
                    .lock()
                    .map(|buf| {
                        buf.iter()
                            .filter(|e| e.timestamp >= cutoff)
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(serde_json::to_value(replay).unwrap_or_else(|_| json!([])))
            }
            "trace.set" => {
                let enabled = req
                    .params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| (id.clone(), "missing enabled".to_string()))?;
                self.lua_runtime.set_trace(enabled);
                Ok(json!({ "enabled": enabled }))
            }
            "events.trace" => {
                let since_ms = req
                    .params
                    .get("since_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(60_000);
                let event_id = req.params.get("event_id").and_then(Value::as_str);
                let traces = self.lua_runtime.trace_snapshot(since_ms, event_id);
                Ok(serde_json::to_value(traces).unwrap_or_else(|_| json!([])))
            }
            "bug.log" => bugstore::ipc_log(self.bug_store.as_deref(), &req.params),
            "bug.logs" => bugstore::ipc_logs(self.bug_store.as_deref(), &req.params),
            "bug.marker" => bugstore::ipc_marker(self.bug_store.as_deref(), &req.params).map(
                |(app, marker, stored)| {
                    if stored {
                        bugstore::publish_marker(&self.emit_tx, &app, &marker, true);
                    }
                    json!({ "stored": stored })
                },
            ),
            "bug.heartbeat" => bugstore::ipc_heartbeat(
                self.bug_store.as_deref(),
                &self.bug_watchdog,
                &self.emit_tx,
                &req.params,
            ),
            "bug.status" => Ok(bugstore::ipc_status(self.bug_store.as_deref())),
            "bug.wipe" => bugstore::ipc_wipe(self.bug_store.as_deref(), &req.params),
            "bug.reload" => bugstore::ipc_reload(self.bug_store.as_deref(), &self.bug_watchdog),
            _ => Err("unknown method".to_string()),
        };

        match result {
            Ok(v) => Ok((id, v)),
            Err(err) => Err((id, err)),
        }
    }

    /// Unsourced-emit logic, factored out of `handle_request`'s `"emit"`
    /// case so `module_host_bridge`'s `module_host.emit` (Workstream G) can
    /// share the exact same reserved-domain guard rather than re-deriving
    /// it; see the original inline comment (still above the one call site
    /// in `handle_request`) for why the guard exists: a same-UID socket
    /// client (or, now, a module-host child) must not be able to
    /// impersonate a real adapter-owned event namespace.
    fn manual_emit(&self, event: &str, data: Value) -> std::result::Result<Value, String> {
        if let Some(domain) = event_domain(event) {
            if is_reserved_domain(domain) && !validate_command_event(event) {
                return Err(format!(
                    "event '{event}' claims the reserved '{domain}' domain: manual emit cannot impersonate an adapter-owned event; use a custom event name, a well-formed bread.command.<app>.<verb>, or a sourced emit if this should go through the normalizer"
                ));
            }
        }
        if self
            .emit_tx
            .send(BreadEvent::new(event, AdapterSource::Manual, data))
            .is_err()
        {
            return Err("emit channel closed".to_string());
        }
        Ok(json!({ "emitted": true }))
    }

    async fn stream_events(
        &self,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        filter: Option<String>,
    ) -> Result<()> {
        let mut rx = self.event_tx.subscribe();
        loop {
            let evt = rx.recv().await?;
            if let Some(filter) = filter.as_deref() {
                if !bread_shared::glob::matches_pattern(filter, &evt.event) {
                    continue;
                }
            }

            let line = format!("{}\n", serde_json::to_string(&evt)?);
            if let Err(err) = writer.write_all(line.as_bytes()).await {
                error!(error = %err, "failed to write event stream line");
                return Ok(());
            }
        }
    }
}

// The CLI `--filter` glob semantics used to be a second, hand-rolled copy of
// the subscription-table matcher (`matches_filter`/`matches_glob_filter`
// used to live here). That duplication is exactly what let the two paths
// drift out of sync despite the docs claiming parity. Both now delegate to
// the single implementation in `bread_shared::glob::matches_pattern`; see
// that module for the pattern-matching test suite.

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clients_can_connect_before_server_starts_serving() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/breadd.sock");
        let (listener, _socket_lock) = Server::bind(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Initial module hosts must be able to queue their connection even
        // before the daemon begins polling the accept loop.
        let client = UnixStream::connect(&path).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        drop((client, server));
    }

    #[test]
    fn stale_socket_file_probes_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("breadd.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(listener);
        assert!(path.exists());
        assert_eq!(probe_existing_socket(&path), SocketProbe::Stale);
    }

    #[tokio::test]
    async fn bind_refuses_when_a_daemon_answers_ping() {
        use std::io::{BufRead, BufReader, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("breadd.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let responder_path = path.clone();
        let responder = std::thread::spawn(move || {
            // Answer the explicit probe and the probe inside Server::bind.
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let _ =
                        writer.write_all(b"{\"id\":\"startup-probe\",\"result\":{\"ok\":true}}\n");
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            let _ = responder_path;
        });
        assert_eq!(probe_existing_socket(&path), SocketProbe::LiveDaemon);
        let err = Server::bind(&path).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        responder.join().unwrap();
    }

    #[tokio::test]
    async fn bind_refuses_when_socket_bound_but_not_answering() {
        use std::os::unix::fs::MetadataExt;

        // A listener that has bound the path but is not accepting yet is
        // the startup window between Server::bind and serve: the probe
        // connects into the backlog and times out waiting for a ping
        // answer. That must refuse, not steal the path (BREAD-89).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("breadd.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let inode_before = fs::metadata(&path).unwrap().ino();
        let err = Server::bind(&path).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode_before);
    }

    #[tokio::test]
    async fn second_bind_refused_while_first_holds_socket_then_restart_works() {
        // The first holder never serves, so only the process-life lock can
        // refuse the second bind here. After the first holder drops, its
        // stale socket file must not block a restart bind (BREAD-89).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("breadd.sock");
        let (first_listener, first_lock) = Server::bind(&path).unwrap();
        let err = Server::bind(&path).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        drop((first_listener, first_lock));
        let (_restarted_listener, _restarted_lock) = Server::bind(&path).unwrap();
    }
}
