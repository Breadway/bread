//! The `module_host.*` side of the IPC protocol (Workstream G): once a
//! connection presents a valid one-time token via `module_host.hello`, this
//! module takes over its remaining lifetime as a bidirectional RPC bridge
//! (ordinary request/response lines interleaved with unsolicited
//! event/timer pushes) for exactly one `bread-module-host` child.
//!
//! # Wire shape
//!
//! Requests/responses reuse the existing `IpcRequest`/`IpcResponse`
//! envelope unchanged. Pushes are a separate, `"push"`-tagged envelope
//! (`bread_shared::ModuleHostPush`) that never collides with a response:
//! see that type's doc comment. A single `mpsc` channel (`out_tx`/`out_rx`)
//! feeds one writer task so both kinds of outgoing line interleave safely
//! on the one underlying socket without any extra locking.
//!
//! # Where the "belt" is, relative to the "suspenders"
//!
//! Every method here re-checks the module's granted `PermissionKind`s
//! before doing anything: `fs_read`/`fs_write`/`exec`/`exec_capture`
//! additionally check the manifest's `path`/`bin` scoping hint. This is
//! the belt; `module_host::apply_sandbox`'s Landlock ruleset (enforced by
//! the kernel on the child process directly, independent of whether the
//! child even uses this RPC bridge at all) is the suspenders. A module
//! that skips this bridge entirely and calls `os.execute`/`io.open`
//! directly from Lua bypasses every check in this file: that's the
//! scenario the sandbox exists for, not this file.
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bread_shared::{glob, ModuleHostHello, ModuleHostPush, ModulePermission, PermissionKind};
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{broadcast, mpsc, oneshot, Semaphore};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::core::types::ModuleLoadState;
use crate::lua::{compositor, hyprland_compat};
use crate::module_host::ModuleHostOutcome;

use super::{IpcRequest, IpcResponse, Server, API_VERSION};

impl Server {
    /// Authenticate a `module_host.hello` request against the pending-token
    /// registry and, on success, run this connection's dedicated
    /// request/response + push loop until it closes. Mirrors
    /// `handle_connection`'s `events.subscribe` special-case in spirit
    /// (taking over the rest of the connection's lifetime) but is
    /// bidirectional rather than one-directional.
    pub(super) async fn handle_module_host_connection(
        &self,
        hello_req: IpcRequest,
        mut lines: Lines<BufReader<OwnedReadHalf>>,
        write_half: OwnedWriteHalf,
    ) -> anyhow::Result<()> {
        let hello_id = hello_req.id.clone();
        let token = hello_req
            .params
            .get("token")
            .and_then(Value::as_str)
            .map(str::to_string);

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let writer_task = tokio::spawn(async move {
            let mut write_half = write_half;
            while let Some(line) = out_rx.recv().await {
                if write_half.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });

        let send = |resp: IpcResponse| -> anyhow::Result<()> {
            let line = format!("{}\n", serde_json::to_string(&resp)?);
            let _ = out_tx.send(line);
            Ok(())
        };

        let Some(token) = token else {
            send(IpcResponse {
                id: hello_id,
                result: None,
                error: Some("module_host.hello: missing token".to_string()),
            })?;
            drop(out_tx);
            let _ = writer_task.await;
            return Ok(());
        };

        let Some(pending) = self.module_host_registry.take_pending(&token) else {
            send(IpcResponse {
                id: hello_id,
                result: None,
                error: Some("invalid or expired module-host token".to_string()),
            })?;
            drop(out_tx);
            let _ = writer_task.await;
            return Ok(());
        };

        let module_name = pending.module_name.clone();
        let permissions = pending.permissions.clone();
        let mut outcome_tx = Some(pending.outcome_tx);

        let hello_result = ModuleHostHello {
            module: module_name.clone(),
            permissions: permissions.clone(),
            api_version: API_VERSION.to_string(),
        };
        send(IpcResponse {
            id: hello_id,
            result: Some(serde_json::to_value(&hello_result)?),
            error: None,
        })?;

        info!(module = %module_name, permissions = ?permissions, "module-host authenticated");

        let hyprland = HyprlandSession::new();
        let (frame_tx, mut frame_rx) = mpsc::channel::<String>(MODULE_HOST_FRAME_QUEUE);
        let reader_closed = hyprland.closed.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        match frame_tx.try_send(line) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                reader_closed.store(true, Ordering::Relaxed);
                                break;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                    Ok(None) | Err(_) => {
                        reader_closed.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        });
        let mut subs: HashMap<String, JoinHandle<()>> = HashMap::new();
        let mut timers: HashMap<String, JoinHandle<()>> = HashMap::new();

        loop {
            let Some(line) = frame_rx.recv().await else {
                break;
            };
            // The reader observes EOF even while a previous request is in
            // flight. Queued requests from a disconnected host are discarded.
            if hyprland.closed.load(Ordering::Relaxed) {
                break;
            }
            let req: IpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    send(IpcResponse {
                        id: "?".to_string(),
                        result: None,
                        error: Some(format!("parse error: {e}")),
                    })?;
                    continue;
                }
            };
            let req_id = req.id.clone();
            let result = self
                .dispatch_module_host_method(
                    &req,
                    &module_name,
                    &permissions,
                    &out_tx,
                    &mut subs,
                    &mut timers,
                    &mut outcome_tx,
                    &hyprland,
                )
                .await;
            let resp = match result {
                Ok(v) => IpcResponse {
                    id: req_id,
                    result: Some(v),
                    error: None,
                },
                Err(e) => IpcResponse {
                    id: req_id,
                    result: None,
                    error: Some(e),
                },
            };
            send(resp)?;
        }

        drop(hyprland);
        reader_task.abort();
        for (_, h) in subs.drain() {
            h.abort();
        }
        for (_, h) in timers.drain() {
            h.abort();
        }
        drop(out_tx);
        let _ = writer_task.await;

        // The connection dropped before the module ever reported
        // load-success/load-failure (e.g. it crashed mid-`init.lua`, or
        // never got that far): unblock whatever's still waiting in
        // `spawn_module_host` rather than leaving it to time out.
        if let Some(tx) = outcome_tx.take() {
            let _ = tx.send(ModuleHostOutcome::LoadError(format!(
                "module-host connection for '{module_name}' closed before reporting ready"
            )));
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_module_host_method(
        &self,
        req: &IpcRequest,
        module_name: &str,
        permissions: &[ModulePermission],
        out_tx: &mpsc::UnboundedSender<String>,
        subs: &mut HashMap<String, JoinHandle<()>>,
        timers: &mut HashMap<String, JoinHandle<()>>,
        outcome_tx: &mut Option<std::sync::mpsc::Sender<ModuleHostOutcome>>,
        hyprland: &HyprlandSession,
    ) -> std::result::Result<Value, String> {
        match req.method.as_str() {
            "module_host.on" | "module_host.once" => {
                let once = req.method == "module_host.once";
                let pattern = req
                    .params
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or("missing pattern")?
                    .to_string();
                let sub_id = Uuid::new_v4().to_string();
                let mut rx = self.event_tx.subscribe();
                let out_tx2 = out_tx.clone();
                let sid = sub_id.clone();
                let handle = tokio::spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(evt) => {
                                if glob::matches_pattern(&pattern, &evt.event) {
                                    let push = ModuleHostPush::Event {
                                        subscription_id: sid.clone(),
                                        event: evt,
                                    };
                                    let Ok(line) = serde_json::to_string(&push) else {
                                        continue;
                                    };
                                    if out_tx2.send(format!("{line}\n")).is_err() {
                                        break;
                                    }
                                    if once {
                                        break;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
                subs.insert(sub_id.clone(), handle);
                Ok(json!({ "subscription_id": sub_id }))
            }
            "module_host.off" => {
                let id = req
                    .params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or("missing id")?
                    .to_string();
                if let Some(h) = subs.remove(&id) {
                    h.abort();
                }
                Ok(json!({ "ok": true }))
            }
            "module_host.after" | "module_host.every" => {
                let every = req.method == "module_host.every";
                let key = if every { "interval_ms" } else { "delay_ms" };
                let ms = req
                    .params
                    .get(key)
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .max(1);
                let timer_id = Uuid::new_v4().to_string();
                let out_tx2 = out_tx.clone();
                let tid = timer_id.clone();
                let handle = tokio::spawn(async move {
                    if every {
                        let mut iv = tokio::time::interval(Duration::from_millis(ms));
                        iv.tick().await; // first tick fires immediately; consume it so the module's first callback fires after one full interval
                        loop {
                            iv.tick().await;
                            let push = ModuleHostPush::Timer {
                                timer_id: tid.clone(),
                            };
                            let Ok(line) = serde_json::to_string(&push) else {
                                continue;
                            };
                            if out_tx2.send(format!("{line}\n")).is_err() {
                                break;
                            }
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        let push = ModuleHostPush::Timer { timer_id: tid };
                        if let Ok(line) = serde_json::to_string(&push) {
                            let _ = out_tx2.send(format!("{line}\n"));
                        }
                    }
                });
                timers.insert(timer_id.clone(), handle);
                Ok(json!({ "timer_id": timer_id }))
            }
            "module_host.cancel" => {
                let id = req
                    .params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or("missing id")?
                    .to_string();
                if let Some(h) = timers.remove(&id) {
                    h.abort();
                }
                Ok(json!({ "ok": true }))
            }
            "module_host.state_get" => {
                if !permissions
                    .iter()
                    .any(|p| p.kind == PermissionKind::StateRead)
                {
                    return Err("state.read not granted to this module".to_string());
                }
                let key = req
                    .params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match self.state_handle.state_get(&key).await {
                    Some(v) => Ok(json!({ "value": v })),
                    None => Err("state path not found".to_string()),
                }
            }
            "module_host.emit" => {
                let event = req
                    .params
                    .get("event")
                    .and_then(Value::as_str)
                    .ok_or("missing event")?
                    .to_string();
                let data = req.params.get("data").cloned().unwrap_or_else(|| json!({}));
                self.manual_emit(&event, data)
            }
            "module_host.log" | "module_host.warn" | "module_host.error" => {
                let message = req
                    .params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match req.method.as_str() {
                    "module_host.log" => info!(module = %module_name, "{message}"),
                    "module_host.warn" => warn!(module = %module_name, "{message}"),
                    _ => error!(module = %module_name, "{message}"),
                }
                Ok(json!({ "ok": true }))
            }
            "module_host.fs_read" => {
                if !permissions.iter().any(|p| p.kind == PermissionKind::FsRead) {
                    return Err("fs.read not granted to this module".to_string());
                }
                let path = req
                    .params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("missing path")?
                    .to_string();
                if !path_allowed(permissions, PermissionKind::FsRead, &path) {
                    return Err(format!(
                        "path '{path}' is outside this module's granted fs.read scope"
                    ));
                }
                let expanded = bread_shared::expand_path(&path);
                let content = std::fs::read_to_string(&expanded).ok();
                Ok(json!({ "content": content }))
            }
            "module_host.fs_write" => {
                if !permissions
                    .iter()
                    .any(|p| p.kind == PermissionKind::FsWrite)
                {
                    return Err("fs.write not granted to this module".to_string());
                }
                let path = req
                    .params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("missing path")?
                    .to_string();
                if !path_allowed(permissions, PermissionKind::FsWrite, &path) {
                    return Err(format!(
                        "path '{path}' is outside this module's granted fs.write scope"
                    ));
                }
                let content = req
                    .params
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let expanded = bread_shared::expand_path(&path);
                if let Some(parent) = expanded.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&expanded, content).map_err(|e| e.to_string())?;
                Ok(json!({ "ok": true }))
            }
            "module_host.exec" => {
                if !permissions.iter().any(|p| p.kind == PermissionKind::Exec) {
                    return Err("exec not granted to this module".to_string());
                }
                let cmd = req
                    .params
                    .get("cmd")
                    .and_then(Value::as_str)
                    .ok_or("missing cmd")?
                    .to_string();
                let argv = exec_argv(permissions, &cmd)?;
                tokio::task::spawn_blocking(move || {
                    match std::process::Command::new(&argv[0])
                        .args(&argv[1..])
                        .status()
                    {
                        Ok(status) if !status.success() => {
                            warn!(cmd = %argv[0], code = ?status.code(), "module_host.exec exited non-zero");
                        }
                        Err(e) => {
                            error!(cmd = %argv[0], error = %e, "module_host.exec failed to spawn");
                        }
                        _ => {}
                    }
                });
                Ok(json!({ "ok": true }))
            }
            "module_host.exec_capture" => {
                if !permissions.iter().any(|p| p.kind == PermissionKind::Exec) {
                    return Err("exec not granted to this module".to_string());
                }
                let cmd = req
                    .params
                    .get("cmd")
                    .and_then(Value::as_str)
                    .ok_or("missing cmd")?
                    .to_string();
                let argv = exec_argv(permissions, &cmd)?;
                let timeout_ms = req
                    .params
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(2000);
                let handle = tokio::task::spawn_blocking(move || {
                    std::process::Command::new(&argv[0])
                        .args(&argv[1..])
                        .output()
                });
                match tokio::time::timeout(Duration::from_millis(timeout_ms + 500), handle).await {
                    Ok(Ok(Ok(out))) => Ok(json!({
                        "ok": out.status.success(),
                        "stdout": String::from_utf8_lossy(&out.stdout),
                    })),
                    _ => Ok(json!({ "ok": false, "stdout": "" })),
                }
            }
            "module_host.compositor" => {
                compositor_bridge(&self.hyprland, hyprland, &req.params, permissions).await
            }
            method if method.starts_with(HYPRLAND_METHOD_PREFIX) => {
                hyprland_bridge(&self.hyprland, hyprland, method, &req.params, permissions).await
            }
            "module_host.status" => {
                let state = req
                    .params
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("load_error");
                let error = req
                    .params
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let (load_state, outcome) = if state == "loaded" {
                    (ModuleLoadState::Loaded, ModuleHostOutcome::Ready)
                } else {
                    (
                        ModuleLoadState::LoadError,
                        ModuleHostOutcome::LoadError(
                            error
                                .clone()
                                .unwrap_or_else(|| "module load failed".to_string()),
                        ),
                    )
                };
                // Out-of-process modules are never "ungated": they only
                // exist in this branch because they declared a manifest
                // (see lua/mod.rs's load_module), so `ungated=false`
                // unconditionally here is correct, not a placeholder.
                self.state_handle.set_module_status_ex(
                    module_name.to_string(),
                    load_state,
                    error,
                    false,
                    false,
                );
                if let Some(tx) = outcome_tx.take() {
                    let _ = tx.send(outcome);
                }
                Ok(json!({ "ok": true }))
            }
            other => Err(format!("unknown module_host method: {other}")),
        }
    }
}

const HYPRLAND_METHOD_PREFIX: &str = "module_host.hyprland_";

/// One deadline for a whole bridge operation: the first request, any eval
/// fallback and any read-back all draw from it. Below the host's own 10s RPC
/// timeout, so a wedged compositor surfaces as this error rather than as an
/// anonymous "timed out" in the module.
const HYPRLAND_TIMEOUT: Duration = Duration::from_secs(8);

/// Bridge operations running at once across all hosts. A stalled compositor
/// can pin at most this many worker threads, each for at most
/// [`HYPRLAND_TIMEOUT`].
const HYPRLAND_MAX_IN_FLIGHT: usize = 8;

/// Largest single string parameter accepted from a module.
const HYPRLAND_MAX_FIELD_BYTES: usize = 16 * 1024;

/// Bound read-ahead while the handler awaits a slow compositor operation.
const MODULE_HOST_FRAME_QUEUE: usize = 32;

/// Daemon-wide limits and settings for `module_host.hyprland_*`.
#[derive(Clone)]
pub(super) struct HyprlandBridge {
    global: Arc<Semaphore>,
    timeout: Duration,
    /// Fixed socket for tests; `None` selects it from the daemon's own
    /// environment, never from anything a module sent.
    socket: Option<PathBuf>,
}

impl HyprlandBridge {
    pub(super) fn new() -> Self {
        Self::with_limits(HYPRLAND_MAX_IN_FLIGHT, HYPRLAND_TIMEOUT, None)
    }

    fn with_limits(max_in_flight: usize, timeout: Duration, socket: Option<PathBuf>) -> Self {
        Self {
            global: Arc::new(Semaphore::new(max_in_flight)),
            timeout,
            socket,
        }
    }
}

/// Per host connection: at most one bridge operation in flight, and a flag
/// that stops it when the host's connection ends (or the handler is dropped).
pub(super) struct HyprlandSession {
    host: Arc<Semaphore>,
    closed: Arc<AtomicBool>,
}

impl HyprlandSession {
    pub(super) fn new() -> Self {
        Self {
            host: Arc::new(Semaphore::new(1)),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for HyprlandSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

enum HyprlandOp {
    Dispatch { cmd: String, args: String },
    Keyword { key: String, value: String },
    Eval { expr: String },
    Query { request: &'static str },
    Compositor { method: String, args: Value },
}

/// Validate a bridge call without touching the compositor. Parameters must
/// have the documented types and sizes; nothing is coerced.
fn parse_hyprland_op(method: &str, params: &Value) -> std::result::Result<HyprlandOp, String> {
    let text = |key: &str| -> std::result::Result<String, String> {
        let value = params
            .get(key)
            .ok_or_else(|| format!("missing {key}"))?
            .as_str()
            .ok_or_else(|| format!("{key} must be a string"))?;
        if value.len() > HYPRLAND_MAX_FIELD_BYTES {
            return Err(format!(
                "{key} is {} bytes, over the {HYPRLAND_MAX_FIELD_BYTES} byte limit",
                value.len()
            ));
        }
        Ok(value.to_string())
    };

    match &method[HYPRLAND_METHOD_PREFIX.len()..] {
        "dispatch" => {
            let cmd = text("cmd")?;
            let args = if params.get("args").is_some() {
                text("args")?
            } else {
                String::new()
            };
            Ok(HyprlandOp::Dispatch { cmd, args })
        }
        "keyword" => Ok(HyprlandOp::Keyword {
            key: text("key")?,
            value: text("value")?,
        }),
        "eval" => Ok(HyprlandOp::Eval {
            expr: text("expr")?,
        }),
        "query" => {
            let request = match text("kind")?.as_str() {
                "active_window" => "j/activewindow",
                "monitors" => "j/monitors",
                "workspaces" => "j/workspaces",
                "clients" => "j/clients",
                other => return Err(format!("unknown hyprland query: {other}")),
            };
            Ok(HyprlandOp::Query { request })
        }
        _ => Err(format!("unknown module_host method: {method}")),
    }
}

fn run_hyprland_op<F>(op: HyprlandOp, mut send: F) -> std::result::Result<Value, String>
where
    F: FnMut(&str) -> anyhow::Result<String>,
{
    match op {
        HyprlandOp::Compositor { method, args } => compositor::call(&mut send, &method, &args)
            .map(|value| json!({ "value": value }))
            .map_err(|e| e.to_string()),
        HyprlandOp::Dispatch { cmd, args } => hyprland_compat::dispatch(&mut send, &cmd, &args)
            .map(|()| json!({ "ok": true }))
            .map_err(|e| e.to_string()),
        HyprlandOp::Keyword { key, value } => hyprland_compat::keyword(&mut send, &key, &value)
            .map(|()| json!({ "ok": true }))
            .map_err(|e| e.to_string()),
        HyprlandOp::Eval { expr } => send(&format!("eval {expr}"))
            .map(|reply| json!({ "reply": reply }))
            .map_err(|e| e.to_string()),
        HyprlandOp::Query { request } => {
            let reply = send(request).map_err(|e| e.to_string())?;
            serde_json::from_str::<Value>(&reply)
                .map(|value| json!({ "value": value }))
                .map_err(|e| e.to_string())
        }
    }
}

/// Every `module_host.hyprland_*` method. The `hyprland` grant is checked
/// first and unconditionally, so a host that was not granted it gets the same
/// refusal for any method name under the prefix, real or invented. The
/// requests are made here, by the daemon, through the same checked helpers as
/// the in-process `bread.hyprland`: the child never gets a compositor socket.
///
/// The compositor I/O runs on its own thread with explicit socket deadlines
/// derived from one operation deadline. That thread owns the global permit
/// until it has finished, so stalled compositors cannot accumulate more than
/// the permitted number of workers. This function owns the host permit until
/// it returns, so the next request from the same host cannot start before the
/// current response is ready. The worker computes its result before reporting
/// it, so it issues no further compositor request afterwards. The thread is
/// detached, so it never holds up daemon shutdown.
async fn hyprland_bridge(
    bridge: &HyprlandBridge,
    session: &HyprlandSession,
    method: &str,
    params: &Value,
    permissions: &[ModulePermission],
) -> std::result::Result<Value, String> {
    if !permissions
        .iter()
        .any(|p| p.kind == PermissionKind::Hyprland)
    {
        return Err("hyprland not granted to this module".to_string());
    }

    let op = parse_hyprland_op(method, params)?;
    run_on_compositor(bridge, session, op).await
}

/// `bread.compositor` and `bread.knead`, for a module that was granted either
/// `compositor` or `hyprland`.
async fn compositor_bridge(
    bridge: &HyprlandBridge,
    session: &HyprlandSession,
    params: &Value,
    permissions: &[ModulePermission],
) -> std::result::Result<Value, String> {
    let granted = [PermissionKind::Compositor, PermissionKind::Hyprland];
    if !permissions.iter().any(|p| granted.contains(&p.kind)) {
        return Err("compositor not granted to this module".to_string());
    }
    if params.to_string().len() > HYPRLAND_MAX_FIELD_BYTES {
        return Err(format!(
            "the request is over the {HYPRLAND_MAX_FIELD_BYTES} byte limit"
        ));
    }
    let method = params["method"].as_str().ok_or("missing method")?;
    let op = HyprlandOp::Compositor {
        method: method.to_string(),
        args: params["args"].clone(),
    };
    run_on_compositor(bridge, session, op).await
}

async fn run_on_compositor(
    bridge: &HyprlandBridge,
    session: &HyprlandSession,
    op: HyprlandOp,
) -> std::result::Result<Value, String> {
    let _host_permit = session
        .host
        .clone()
        .try_acquire_owned()
        .map_err(|_| "hyprland busy: an earlier request from this module is still running")?;
    let global_permit = bridge
        .global
        .clone()
        .try_acquire_owned()
        .map_err(|_| "hyprland busy: too many requests in flight")?;

    let deadline =
        hyprland_compat::Deadline::after(bridge.timeout).cancelled_by(session.closed.clone());
    let socket = bridge.socket.clone();
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("hypr-bridge".to_string())
        .spawn(move || {
            let _global_permit = global_permit;
            let result = match socket
                .map(Ok)
                .unwrap_or_else(hyprland_compat::request_socket)
            {
                Ok(socket) => run_hyprland_op(op, hyprland_compat::sender_until(socket, deadline)),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(result);
        })
        .map_err(|e| format!("hyprland request could not start: {e}"))?;

    // The worker stops itself at the deadline; this only bounds how long the
    // caller waits for it to notice.
    match tokio::time::timeout(bridge.timeout + Duration::from_secs(1), rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("hyprland request failed".to_string()),
        Err(_) => Err("hyprland request timed out".to_string()),
    }
}

/// Belt-and-suspenders path scoping for `fs_read`/`fs_write`: if the
/// manifest declared a `path` hint for this permission kind, the requested
/// path (after `~`-expansion and canonicalize) must be a real descendant
/// of at least one granted prefix. No hint at all means this RPC-level
/// check stays permissive (matching Workstream D's existing "un-hinted
/// grant = ungated within that namespace" behavior): Landlock's own
/// ruleset (built independently in `module_host::apply_sandbox`) does NOT
/// grant a filesystem rule for an un-hinted permission, so the direct
/// `os`/`io` escape hatch remains kernel-denied for that case regardless
/// of what this function returns.
fn path_allowed(permissions: &[ModulePermission], kind: PermissionKind, path: &str) -> bool {
    let hints: Vec<&String> = permissions
        .iter()
        .filter(|p| p.kind == kind)
        .filter_map(|p| p.path.as_ref())
        .collect();
    if hints.is_empty() {
        return true;
    }
    let Some(requested) = resolve_scoped_path(path) else {
        return false;
    };
    hints.iter().any(|hint| {
        let Some(granted) = resolve_scoped_path(hint) else {
            return false;
        };
        // Path::starts_with is component-wise; str::starts_with would let
        // `/Wallpapers-evil` match a `/Wallpapers` grant.
        requested.starts_with(&granted)
    })
}

/// Canonicalize for containment: existing paths resolve symlinks and `..`;
/// new files canonicalize the parent then re-join the filename. Anything
/// that still contains `..` after lexical normalization is rejected.
fn resolve_scoped_path(path: &str) -> Option<PathBuf> {
    let expanded = bread_shared::expand_path(path);
    if let Ok(canon) = expanded.canonicalize() {
        return Some(canon);
    }
    let parent = expanded.parent().filter(|p| !p.as_os_str().is_empty());
    if let (Some(parent), Some(name)) = (parent, expanded.file_name()) {
        if let Ok(parent_canon) = parent.canonicalize() {
            return Some(parent_canon.join(name));
        }
    }
    lexical_abs(&expanded)
}

fn lexical_abs(path: &Path) -> Option<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::absolute(path).ok()?
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            rest => out.push(rest),
        }
    }
    if out.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    Some(out)
}

/// Split `cmd` into argv without a shell. Metacharacters are rejected so a
/// hinted binary cannot smuggle extra commands (`hyprpaper; curl evil`).
fn parse_exec_argv(cmd: &str) -> Option<Vec<String>> {
    if cmd.chars().any(|c| {
        matches!(
            c,
            '|' | ';' | '&' | '$' | '`' | '\n' | '\r' | '<' | '>' | '(' | ')'
        )
    }) {
        return None;
    }
    let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
    if argv.is_empty() {
        None
    } else {
        Some(argv)
    }
}

/// Parse `cmd` and enforce the exec `bin` hint against argv[0].
fn exec_argv(permissions: &[ModulePermission], cmd: &str) -> Result<Vec<String>, String> {
    let argv = parse_exec_argv(cmd)
        .ok_or_else(|| "command contains shell metacharacters or is empty".to_string())?;
    if !bin_allowed(permissions, &argv[0]) {
        return Err("command is outside this module's granted exec bin scope".to_string());
    }
    Ok(argv)
}

/// Same idea as [`path_allowed`] for `exec`'s `bin` hint: compares argv[0]
/// by file name (so `bin = "hyprpaper"` matches `/usr/bin/hyprpaper` as
/// well as a bare `hyprpaper`) or an exact path match.
fn bin_allowed(permissions: &[ModulePermission], program: &str) -> bool {
    let hints: Vec<&String> = permissions
        .iter()
        .filter(|p| p.kind == PermissionKind::Exec)
        .filter_map(|p| p.bin.as_ref())
        .collect();
    if hints.is_empty() {
        return true;
    }
    let cmd_leaf = Path::new(program)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or(program);
    hints.iter().any(|hint| {
        let hint_leaf = Path::new(hint.as_str())
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or(hint.as_str());
        cmd_leaf == hint_leaf || program == hint.as_str()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs_grant(kind: PermissionKind, path: &str) -> Vec<ModulePermission> {
        vec![ModulePermission {
            kind,
            path: Some(path.to_string()),
            bin: None,
        }]
    }

    fn exec_grant(bin: &str) -> Vec<ModulePermission> {
        vec![ModulePermission {
            kind: PermissionKind::Exec,
            path: None,
            bin: Some(bin.to_string()),
        }]
    }

    fn hypr_grant() -> Vec<ModulePermission> {
        vec![ModulePermission {
            kind: PermissionKind::Hyprland,
            path: None,
            bin: None,
        }]
    }

    fn test_bridge(
        socket: &crate::lua::hyprland_compat::fake::FakeSocket,
        timeout: Duration,
        max_in_flight: usize,
    ) -> HyprlandBridge {
        HyprlandBridge::with_limits(max_in_flight, timeout, Some(socket.path.clone()))
    }

    #[tokio::test]
    async fn hyprland_methods_are_refused_without_the_grant_whatever_the_name() {
        let perms = vec![
            ModulePermission {
                kind: PermissionKind::StateRead,
                path: None,
                bin: None,
            },
            ModulePermission {
                kind: PermissionKind::Exec,
                path: None,
                bin: None,
            },
        ];
        let bridge = HyprlandBridge::new();
        let session = HyprlandSession::new();
        for method in [
            "module_host.hyprland_dispatch",
            "module_host.hyprland_keyword",
            "module_host.hyprland_eval",
            "module_host.hyprland_query",
            "module_host.hyprland_made_up",
            "module_host.hyprland_",
        ] {
            let err = hyprland_bridge(&bridge, &session, method, &json!({}), &perms)
                .await
                .unwrap_err();
            assert_eq!(err, "hyprland not granted to this module", "{method}");
        }
    }

    #[tokio::test]
    async fn hyprland_granted_still_rejects_unknown_methods_and_missing_params() {
        let perms = hypr_grant();
        let bridge = HyprlandBridge::new();
        let session = HyprlandSession::new();
        let call = |method: &'static str, params: Value| {
            let (bridge, session, perms) = (&bridge, &session, &perms);
            async move {
                hyprland_bridge(bridge, session, method, &params, perms)
                    .await
                    .unwrap_err()
            }
        };
        let err = call("module_host.hyprland_made_up", json!({})).await;
        assert!(err.contains("unknown module_host method"), "{err}");
        let err = call("module_host.hyprland_dispatch", json!({})).await;
        assert_eq!(err, "missing cmd");
        let err = call("module_host.hyprland_query", json!({ "kind": "keybinds" })).await;
        assert!(err.contains("unknown hyprland query"), "{err}");
    }

    #[tokio::test]
    async fn hyprland_params_with_the_wrong_type_or_size_are_refused_before_the_compositor() {
        use crate::lua::hyprland_compat::fake::FakeSocket;
        let sock = FakeSocket::start(Arc::new(|_, _, _| {}));
        let bridge = test_bridge(&sock, Duration::from_secs(2), 4);
        let session = HyprlandSession::new();
        let perms = hypr_grant();
        let huge = "x".repeat(HYPRLAND_MAX_FIELD_BYTES + 1);
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "module_host.hyprland_dispatch",
                json!({ "cmd": "workspace", "args": 3 }),
                "args must be a string",
            ),
            (
                "module_host.hyprland_dispatch",
                json!({ "cmd": "workspace", "args": null }),
                "args must be a string",
            ),
            (
                "module_host.hyprland_dispatch",
                json!({ "cmd": ["workspace"] }),
                "cmd must be a string",
            ),
            (
                "module_host.hyprland_keyword",
                json!({ "key": "a:b", "value": 5 }),
                "value must be a string",
            ),
            (
                "module_host.hyprland_eval",
                json!({ "expr": huge }),
                "byte limit",
            ),
            (
                "module_host.hyprland_query",
                json!({ "kind": 7 }),
                "kind must be a string",
            ),
        ];
        for (method, params, want) in cases {
            let err = hyprland_bridge(&bridge, &session, method, &params, &perms)
                .await
                .unwrap_err();
            assert!(err.contains(want), "{method} {params}: {err}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sock.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stalled_dispatch_times_out_and_no_fallback_is_sent_afterwards() {
        use crate::lua::hyprland_compat::fake::FakeSocket;
        // Reject the legacy form only after the operation budget is spent,
        // like the compositor in the BREAD-47 probe. The eval fallback must
        // never arrive, not even later.
        let sock = FakeSocket::start(Arc::new(|_, _, conn| {
            std::thread::sleep(Duration::from_millis(1500));
            let _ = std::io::Write::write_all(conn, b"Invalid dispatcher");
        }));
        let bridge = test_bridge(&sock, Duration::from_millis(500), 4);
        let session = HyprlandSession::new();
        let started = std::time::Instant::now();
        let err = hyprland_bridge(
            &bridge,
            &session,
            "module_host.hyprland_dispatch",
            &json!({ "cmd": "workspace", "args": "9" }),
            &hypr_grant(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );

        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(
            sock.requests(),
            vec!["dispatch workspace 9"],
            "nothing may be sent after the caller was told it failed"
        );
    }

    #[tokio::test]
    async fn late_reply_is_an_error_and_is_not_followed_by_a_fallback() {
        use crate::lua::hyprland_compat::fake::FakeSocket;
        let sock = FakeSocket::start(Arc::new(|_, _, conn| {
            std::thread::sleep(Duration::from_millis(900));
            let _ = std::io::Write::write_all(conn, b"ok");
        }));
        let bridge = test_bridge(&sock, Duration::from_millis(400), 4);
        let session = HyprlandSession::new();
        let err = hyprland_bridge(
            &bridge,
            &session,
            "module_host.hyprland_dispatch",
            &json!({ "cmd": "workspace", "args": "3" }),
            &hypr_grant(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(sock.requests(), vec!["dispatch workspace 3"]);
    }

    #[tokio::test]
    async fn oversized_reply_is_an_error() {
        use crate::lua::hyprland_compat::{fake::FakeSocket, MAX_REPLY_BYTES};
        let sock = FakeSocket::start(Arc::new(|_, _, conn| {
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..(MAX_REPLY_BYTES / chunk.len() + 2) {
                if std::io::Write::write_all(conn, &chunk).is_err() {
                    return;
                }
            }
        }));
        let bridge = test_bridge(&sock, Duration::from_secs(5), 4);
        let session = HyprlandSession::new();
        let err = hyprland_bridge(
            &bridge,
            &session,
            "module_host.hyprland_eval",
            &json!({ "expr": "hl.get_windows()" }),
            &hypr_grant(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("byte limit"), "{err}");
    }

    #[tokio::test]
    async fn compositor_that_never_accepts_times_out_and_releases_its_permits() {
        use crate::lua::hyprland_compat::fake::FullBacklog;
        let sock = FullBacklog::new();
        let bridge =
            HyprlandBridge::with_limits(2, Duration::from_millis(400), Some(sock.path.clone()));
        let session = HyprlandSession::new();
        let started = std::time::Instant::now();
        let err = hyprland_bridge(
            &bridge,
            &session,
            "module_host.hyprland_query",
            &json!({ "kind": "monitors" }),
            &hypr_grant(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        // The worker has stopped, so both limits are free again.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(bridge.global.available_permits(), 2);
        assert_eq!(session.host.available_permits(), 1);
    }

    #[tokio::test]
    async fn in_flight_bridge_operations_are_bounded_per_host_and_globally() {
        use crate::lua::hyprland_compat::fake::FakeSocket;
        let sock = FakeSocket::start(Arc::new(|_, _, conn| {
            std::thread::sleep(Duration::from_millis(800));
            let _ = std::io::Write::write_all(conn, b"[]");
        }));
        let bridge = test_bridge(&sock, Duration::from_secs(5), 2);
        let perms = hypr_grant();
        let (host_a, host_b, host_c) = (
            HyprlandSession::new(),
            HyprlandSession::new(),
            HyprlandSession::new(),
        );
        let query = json!({ "kind": "monitors" });
        async fn call(
            bridge: &HyprlandBridge,
            session: &HyprlandSession,
            query: &Value,
            perms: &[ModulePermission],
        ) -> std::result::Result<Value, String> {
            hyprland_bridge(bridge, session, "module_host.hyprland_query", query, perms).await
        }

        let first = call(&bridge, &host_a, &query, &perms);
        let second = call(&bridge, &host_b, &query, &perms);
        let (a, b, again, over) = tokio::join!(
            first,
            second,
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                call(&bridge, &host_a, &query, &perms).await
            },
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                call(&bridge, &host_c, &query, &perms).await
            },
        );
        a.unwrap();
        b.unwrap();
        assert!(again.unwrap_err().contains("busy"), "per-host bound");
        assert!(over.unwrap_err().contains("too many"), "global bound");
        assert_eq!(
            sock.requests().len(),
            2,
            "refused calls never reach the compositor"
        );
    }

    #[tokio::test]
    async fn dropping_the_host_session_stops_an_in_flight_operation() {
        use crate::lua::hyprland_compat::fake::FakeSocket;
        let sock = FakeSocket::start(Arc::new(|_, _, conn| {
            std::thread::sleep(Duration::from_secs(3));
            let _ = std::io::Write::write_all(conn, b"Invalid dispatcher");
        }));
        let bridge = test_bridge(&sock, Duration::from_secs(20), 2);
        let session = HyprlandSession::new();
        let host = session.host.clone();
        let perms = hypr_grant();
        let params = json!({ "cmd": "workspace", "args": "9" });
        let op = hyprland_bridge(
            &bridge,
            &session,
            "module_host.hyprland_dispatch",
            &params,
            &perms,
        );
        // The host connection goes away (daemon shutdown or module exit)
        // while the compositor is stalled.
        let result = tokio::select! {
            r = op => Some(r),
            _ = tokio::time::sleep(Duration::from_millis(300)) => None,
        };
        assert!(result.is_none());
        drop(session);
        let waited = std::time::Instant::now();
        while host.available_permits() == 0 && waited.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            host.available_permits(),
            1,
            "worker must stop, not run to the 20s deadline"
        );
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(
            sock.requests(),
            vec!["dispatch workspace 9"],
            "no fallback after close"
        );
    }

    #[test]
    fn path_allowed_denies_dotdot_escape_from_granted_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wallpapers = tmp.path().join("Wallpapers");
        std::fs::create_dir(&wallpapers).unwrap();
        let granted = wallpapers.to_str().unwrap();
        let perms = fs_grant(PermissionKind::FsRead, granted);

        let escape = wallpapers.join("../../.ssh/id_rsa");
        assert!(
            !path_allowed(&perms, PermissionKind::FsRead, escape.to_str().unwrap()),
            "Wallpapers/../../.ssh/id_rsa must not match a Wallpapers grant"
        );
    }

    #[test]
    fn path_allowed_denies_string_prefix_sibling() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wallpapers = tmp.path().join("Wallpapers");
        let evil = tmp.path().join("Wallpapers-evil");
        std::fs::create_dir(&wallpapers).unwrap();
        std::fs::create_dir(&evil).unwrap();
        let secret = evil.join("secret");
        std::fs::write(&secret, "x").unwrap();
        let perms = fs_grant(PermissionKind::FsRead, wallpapers.to_str().unwrap());
        assert!(!path_allowed(
            &perms,
            PermissionKind::FsRead,
            secret.to_str().unwrap()
        ));
    }

    #[test]
    fn path_allowed_accepts_real_descendant_and_new_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wallpapers = tmp.path().join("Wallpapers");
        std::fs::create_dir(&wallpapers).unwrap();
        let existing = wallpapers.join("bg.png");
        std::fs::write(&existing, "x").unwrap();
        let perms = fs_grant(PermissionKind::FsWrite, wallpapers.to_str().unwrap());
        assert!(path_allowed(
            &perms,
            PermissionKind::FsWrite,
            existing.to_str().unwrap()
        ));
        let new_file = wallpapers.join("new.png");
        assert!(path_allowed(
            &perms,
            PermissionKind::FsWrite,
            new_file.to_str().unwrap()
        ));
    }

    #[test]
    fn exec_argv_denies_shell_chaining_when_bin_hinted() {
        let perms = exec_grant("hyprpaper");
        assert!(exec_argv(&perms, "hyprpaper; curl evil").is_err());
        assert!(exec_argv(&perms, "hyprpaper").is_ok());
        assert!(exec_argv(&perms, "/usr/bin/hyprpaper --config x").is_ok());
        assert!(exec_argv(&perms, "curl evil").is_err());
    }

    #[test]
    fn parse_exec_argv_rejects_metacharacters() {
        assert!(parse_exec_argv("hyprpaper; curl evil").is_none());
        assert!(parse_exec_argv("hyprpaper | curl evil").is_none());
        assert!(parse_exec_argv("hyprpaper && curl evil").is_none());
        assert_eq!(
            parse_exec_argv("hyprpaper --config x"),
            Some(vec!["hyprpaper".into(), "--config".into(), "x".into()])
        );
    }
}
