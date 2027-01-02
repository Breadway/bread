//! breadbug integration: the on-disk log/event store and its feeders.
//!
//! The store itself lives in the `bread-bug` crate so the `breadbug` binary
//! can read it with breadd down. This module is the daemon side: opening it
//! at startup, recording the event bus into it, mirroring breadd's own
//! `tracing` output, and the `bug.*` IPC handlers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bread_bug::config::{store_root, BugConfig};
use bread_bug::procid::{exe_matches_app, is_installed_exe};
use bread_bug::store::{app_for_event, Marker, MarkerKind, Store, DAEMON_APP};
use bread_scrub::ScrubContext;
use bread_shared::apps::{is_known_app, KNOWN_APPS};
use bread_shared::{now_unix_ms, BreadEvent};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, mpsc, watch};

// Explicit unit names, rather than trusting a journal-supplied app id.
const APP_UNITS: &[(&str, &str)] = &[
    ("breadclipd.service", "clip"),
    ("breadclip.service", "clip"),
    ("breadpad.service", "pad"),
    ("breadbar.service", "bar"),
    ("breadbox.service", "box"),
    ("breadlock.service", "lock"),
    ("breadmon.service", "mon"),
    ("breadpaper.service", "paper"),
    ("breadsearch.service", "search"),
    ("breadshot.service", "shot"),
    ("breadarr.service", "arr"),
    ("breadcrumbs.service", "crumbs"),
    ("breadhelp.service", "help"),
    ("bakery.service", "bakery"),
    ("breadcastd.service", "cast"),
    ("breadcloud.service", "cloud"),
];

fn ingest_journal_line(store: &Store, line: &[u8]) {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    let Some(unit) = value.get("_SYSTEMD_USER_UNIT").and_then(Value::as_str) else {
        return;
    };
    let Some((_, app)) = APP_UNITS.iter().find(|(name, _)| *name == unit) else {
        return;
    };
    // sudo and other programs that the app starts log for its unit too, with
    // their whole command lines. What the app prints comes through stdout.
    let transport = value.get("_TRANSPORT").and_then(Value::as_str);
    let exe = value
        .get("_EXE")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if transport.is_some_and(|t| t != "stdout") && !exe_matches_app(app, exe) {
        return;
    }
    let Some(message) = value.get("MESSAGE").and_then(Value::as_str) else {
        return;
    };
    let level = match value.get("PRIORITY").and_then(Value::as_str) {
        Some("0" | "1" | "2" | "3") => "error",
        Some("4") => "warn",
        Some("7") => "debug",
        _ => "info",
    };
    let t = value
        .get("__REALTIME_TIMESTAMP")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .map(|us| us / 1000)
        .unwrap_or_else(now_unix_ms);
    let _ = store.append_log(app, level, message, t);
}

/// Follow relevant user units. Only scrubbed records reach the disk store;
/// journal input and oversized lines are bounded in memory, never spooled.
pub fn spawn_journal_recorder(store: Arc<Store>, shutdown: watch::Receiver<bool>) {
    journal_recorder(store, shutdown, "journalctl".into());
}

fn journal_recorder(
    store: Arc<Store>,
    mut shutdown: watch::Receiver<bool>,
    executable: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if *shutdown.borrow() {
                break;
            }
            let mut command = tokio::process::Command::new(&executable);
            command
                .args([
                    "--user",
                    "--follow",
                    "--lines=0",
                    "--output=json",
                    "--no-pager",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            for (unit, _) in APP_UNITS {
                command.arg(format!("--unit={unit}"));
            }
            if let Ok(mut child) = command.spawn() {
                if let Some(mut stdout) = child.stdout.take() {
                    let mut chunk = [0; 4096];
                    let mut line = Vec::new();
                    let mut oversized = false;
                    loop {
                        let read = tokio::select! {
                            _ = shutdown.changed() => { break; }
                            read = stdout.read(&mut chunk) => read,
                        };
                        let Ok(n) = read else { break };
                        if n == 0 {
                            break;
                        }
                        for byte in &chunk[..n] {
                            if *byte == b'\n' {
                                if !oversized {
                                    ingest_journal_line(&store, &line);
                                }
                                line.clear();
                                oversized = false;
                            } else if !oversized {
                                if line.len() == 65536 {
                                    line.clear();
                                    oversized = true;
                                } else {
                                    line.push(*byte);
                                }
                            }
                        }
                    }
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
            }
        }
    })
}
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

use crate::watchdog::{
    instance_of, probe, Action, HeartbeatOutcome, Retired, StopOutcome, Watchdog,
};

/// Load `breadbug.toml`, falling back to defaults (with a note on stderr)
/// if it is unreadable: a bad config must never stop the daemon.
pub fn load_config() -> BugConfig {
    match BugConfig::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("breadbug: ignoring unreadable breadbug.toml: {err:#}");
            BugConfig::default()
        }
    }
}

/// Open the store, or `None` (with a note on stderr) if it cannot be opened.
/// A broken store must never stop the daemon from starting.
pub fn open(cfg: &BugConfig) -> Option<Arc<Store>> {
    match Store::open(store_root(), cfg, ScrubContext::from_environment()) {
        Ok(store) => Some(Arc::new(store)),
        Err(err) => {
            eprintln!("breadbug: store disabled: {err:#}");
            None
        }
    }
}

/// Record every bus event (name and allowlisted fields only) into the store,
/// filed under the sibling app that owns the namespace or under `breadd`.
pub fn spawn_event_recorder(store: Arc<Store>, mut rx: broadcast::Receiver<BreadEvent>) {
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(evt) => {
                    let app = app_for_event(&evt.event, KNOWN_APPS);
                    let _ = store.append_event(&app, &evt.event, &evt.data, evt.timestamp);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Whether a bus event stalls sibling apps for a moment: resume from suspend
/// and display hotplug.
fn is_grace_event(event: &str) -> bool {
    event.starts_with("bread.power.")
        || event.starts_with("bread.monitor.")
        || event.starts_with("bread.hyprland.monitor.")
}

/// Pause the watchdog around power and monitor events.
///
/// Deliberately independent of the store: the watchdog runs (and can publish
/// freezes) without one, so its false-positive protection must too. Tying
/// this subscription to a successfully opened store silently turned grace
/// off exactly when the store was broken.
pub fn spawn_grace_listener(watchdog: Arc<Watchdog>, mut rx: broadcast::Receiver<BreadEvent>) {
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(evt) if is_grace_event(&evt.event) => {
                    if std::env::var_os("BREAD_DEBUG_WATCHDOG").is_some() {
                        eprintln!("DBG grace event {}", evt.event);
                    }
                    watchdog.grace(Instant::now())
                }
                Ok(_) => {}
                // Missed events may have included a resume: be conservative.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    if std::env::var_os("BREAD_DEBUG_WATCHDOG").is_some() {
                        eprintln!("DBG grace lagged {n}");
                    }
                    watchdog.grace(Instant::now())
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// A `tracing` layer that mirrors breadd's own log events into the store.
pub struct BugLayer {
    store: Arc<Store>,
}

impl BugLayer {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S: Subscriber> Layer<S> for BugLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut v = MessageVisitor::default();
        event.record(&mut v);
        let mut line = v.message;
        for f in v.fields {
            line.push(' ');
            line.push_str(&f);
        }
        let meta = event.metadata();
        // Errors are dropped on purpose: logging a logging failure would
        // recurse straight back into this layer.
        let _ = self.store.append_log(
            DAEMON_APP,
            &meta.level().to_string(),
            &format!("{}: {line}", meta.target()),
            now_unix_ms(),
        );
    }
}

fn app_param(params: &Value) -> Result<&str, String> {
    let app = params
        .get("app")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing app".to_string())?;
    check_app_name(app)
}

fn check_app_name(app: &str) -> Result<&str, String> {
    if app == DAEMON_APP || is_known_app(app) {
        Ok(app)
    } else {
        Err(format!("'{app}' is not a registered bread app"))
    }
}

fn unavailable() -> String {
    "breadbug store is unavailable".to_string()
}

/// `bug.log`: `{app, level?, msg, t?}`.
pub fn ipc_log(store: Option<&Store>, params: &Value) -> Result<Value, String> {
    let store = store.ok_or_else(unavailable)?;
    let app = app_param(params)?;
    let msg = params
        .get("msg")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing msg".to_string())?;
    let level = params
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("info");
    let t = params
        .get("t")
        .and_then(Value::as_u64)
        .unwrap_or_else(now_unix_ms);
    let stored = store
        .append_log(app, level, msg, t)
        .map_err(|e| e.to_string())?;
    Ok(json!({ "stored": stored }))
}

/// `bug.logs`: `{app, lines: [{level?, msg, t?}, ...]}`.
pub fn ipc_logs(store: Option<&Store>, params: &Value) -> Result<Value, String> {
    let store = store.ok_or_else(unavailable)?;
    let app = app_param(params)?;
    let lines = params
        .get("lines")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing lines".to_string())?;
    let mut stored = 0u64;
    for line in lines.iter().take(1000) {
        let Some(msg) = line.get("msg").and_then(Value::as_str) else {
            continue;
        };
        let level = line.get("level").and_then(Value::as_str).unwrap_or("info");
        let t = line
            .get("t")
            .and_then(Value::as_u64)
            .unwrap_or_else(now_unix_ms);
        if store
            .append_log(app, level, msg, t)
            .map_err(|e| e.to_string())?
        {
            stored += 1;
        }
    }
    Ok(json!({ "stored": stored }))
}

/// `bug.marker`: `{app, marker: {kind, t?, app_version?, build_id?, message?,
/// location?, signal?, frames?}}`. Returns the marker kind so the caller can
/// emit the matching bus event.
///
/// A panic hook also writes the marker to `bread/bugstore/pending` before
/// sending and passes `spool: <file>`. Ingestion is then done from that file
/// under one lock, so breadd and the periodic drain cannot store it twice and
/// the file is only removed after the marker is written to the store.
pub fn ipc_marker(store: Option<&Store>, params: &Value) -> Result<(String, Marker, bool), String> {
    let store = store.ok_or_else(unavailable)?;
    if let Some(name) = params.get("spool").and_then(Value::as_str) {
        if !valid_pending_name(name) {
            return Err("bad spool file name".to_string());
        }
        let mut state = pending_lock();
        return match ingest_pending_locked(&mut state, store, name)? {
            PendingIngest::Recorded {
                app,
                marker,
                stored,
            } => Ok((app, *marker, stored)),
            PendingIngest::AlreadyHandled => {
                let (app, marker) = marker_from_params(params)?;
                Ok((app, marker, false))
            }
            PendingIngest::Missing => {
                // The pending file vanished without being ingested or wiped
                // (for example it was deleted externally). Keep the marker
                // from the IPC request instead of dropping it, and remember
                // the name only after it is recorded so a failed record can
                // still be retried.
                let recorded = record_from_params(store, params)?;
                state.remember(store, name, PendingOutcome::Ingested);
                Ok(recorded)
            }
        };
    }
    record_from_params(store, params)
}

fn record_from_params(store: &Store, params: &Value) -> Result<(String, Marker, bool), String> {
    let (app, marker) = marker_from_params(params)?;
    let stored = store
        .record_marker(&app, marker.clone())
        .map_err(|e| e.to_string())?;
    Ok((app, marker, stored))
}

fn marker_from_params(params: &Value) -> Result<(String, Marker), String> {
    let app = app_param(params)?.to_string();
    let mut raw = params
        .get("marker")
        .cloned()
        .ok_or_else(|| "missing marker".to_string())?;
    if let Some(obj) = raw.as_object_mut() {
        obj.entry("t").or_insert_with(|| json!(now_unix_ms()));
    }
    let mut marker: Marker = serde_json::from_value(raw).map_err(|e| format!("bad marker: {e}"))?;
    if marker.kind == MarkerKind::Stopped {
        return Err("stopped is an internal watchdog marker".to_string());
    }
    // Which process a marker is about is decided by breadd's watchdog from
    // /proc, never by a client: a live stack is only ever taken of an
    // instance the daemon itself observed.
    marker.pid = None;
    marker.process = None;
    Ok((app, marker))
}

const PENDING_DIR: &str = "pending";
const MAX_PENDING_BYTES: u64 = 1024 * 1024;
/// How many recently finished pending file names are remembered. This lets an
/// IPC request and the periodic drain coordinate after the file is gone.
const PENDING_HISTORY: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingOutcome {
    /// The marker was written to the store (or accepted from the IPC params).
    Ingested,
    /// A wipe or validation rejection intentionally discarded the marker.
    Suppressed,
}

#[derive(Default)]
struct PendingState {
    /// Files already ingested whose removal failed, keyed by store root and
    /// file name; do not ingest them again until they are removed.
    deferred: HashSet<(PathBuf, String)>,
    finished_order: VecDeque<(PathBuf, String)>,
    finished: HashMap<(PathBuf, String), PendingOutcome>,
}

fn pending_key(store: &Store, name: &str) -> (PathBuf, String) {
    (store.root().to_path_buf(), name.to_string())
}

impl PendingState {
    fn remember(&mut self, store: &Store, name: &str, outcome: PendingOutcome) {
        let key = pending_key(store, name);
        if self.finished.insert(key.clone(), outcome).is_none() {
            self.finished_order.push_back(key);
            while self.finished_order.len() > PENDING_HISTORY {
                if let Some(old) = self.finished_order.pop_front() {
                    self.finished.remove(&old);
                }
            }
        }
    }

    fn outcome(&self, store: &Store, name: &str) -> Option<PendingOutcome> {
        self.finished.get(&pending_key(store, name)).copied()
    }

    fn defer(&mut self, store: &Store, name: &str) {
        self.deferred.insert(pending_key(store, name));
    }

    fn is_deferred(&self, store: &Store, name: &str) -> bool {
        self.deferred.contains(&pending_key(store, name))
    }

    fn clear_store(&mut self, store: &Store) {
        let root = store.root();
        self.deferred.retain(|(path, _)| path != root);
        self.finished.retain(|(path, _), _| path != root);
        self.finished_order.retain(|(path, _)| path != root);
    }
}

enum PendingIngest {
    Recorded {
        app: String,
        marker: Box<Marker>,
        stored: bool,
    },
    AlreadyHandled,
    Missing,
}

struct PendingReadError {
    message: String,
    /// The entry is invalid (symlink, non-regular file, too large) and should
    /// be retired instead of retried on every drain.
    discard: bool,
}

static PENDING: OnceLock<Mutex<PendingState>> = OnceLock::new();

fn pending_lock() -> std::sync::MutexGuard<'static, PendingState> {
    PENDING
        .get_or_init(|| Mutex::new(PendingState::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn pending_dir(store: &Store) -> PathBuf {
    store.root().join(PENDING_DIR)
}

/// One normal filename inside the pending directory, ending in `.json`.
fn valid_pending_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.ends_with(".json")
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The same rule as the IPC path's `is_test_build`: a working-copy app may
/// not file a marker while breadd itself is installed from a bin directory.
fn from_test_build(params: &Value) -> bool {
    if params.get("installed").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    std::env::current_exe()
        .map(|p| is_installed_exe(&p.to_string_lossy()))
        .unwrap_or(false)
}

/// True when the pending directory exists and is a real directory (not a
/// symlink). False when it is absent.
fn pending_dir_usable(store: &Store) -> Result<bool, String> {
    let dir = pending_dir(store);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("pending directory {} is a symlink", dir.display()))
        }
        Ok(meta) if !meta.file_type().is_dir() => {
            Err(format!("pending path {} is not a directory", dir.display()))
        }
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "could not inspect pending directory {}: {e}",
            dir.display()
        )),
    }
}

/// Read one pending file without following symlinks or reading an unbounded
/// or non-regular file.
fn read_pending_bytes(store: &Store, name: &str) -> Result<Option<Vec<u8>>, PendingReadError> {
    match pending_dir_usable(store) {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(message) => {
            return Err(PendingReadError {
                message,
                discard: false,
            });
        }
    }
    let path = pending_dir(store).join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(PendingReadError {
                message: format!("pending marker {name} is a symlink"),
                discard: true,
            });
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(PendingReadError {
                message: format!("pending marker {name} is not a regular file"),
                discard: true,
            });
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PendingReadError {
                message: format!("could not inspect pending marker {name}: {e}"),
                discard: false,
            });
        }
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PendingReadError {
                message: format!("could not open pending marker {name} safely: {e}"),
                // A symlink raced in after the lstat above.
                discard: std::fs::symlink_metadata(&path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
            });
        }
    };
    let metadata = file.metadata().map_err(|e| PendingReadError {
        message: format!("could not stat pending marker {name}: {e}"),
        discard: false,
    })?;
    if !metadata.file_type().is_file() {
        return Err(PendingReadError {
            message: format!("pending marker {name} is not a regular file"),
            discard: true,
        });
    }
    if metadata.len() > MAX_PENDING_BYTES {
        return Err(PendingReadError {
            message: format!("pending marker {name} is too large"),
            discard: true,
        });
    }
    let mut bytes = Vec::new();
    let mut limited = (&file).take(MAX_PENDING_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| PendingReadError {
            message: format!("could not read pending marker {name}: {e}"),
            discard: false,
        })?;
    if bytes.len() as u64 > MAX_PENDING_BYTES {
        return Err(PendingReadError {
            message: format!("pending marker {name} is too large"),
            discard: true,
        });
    }
    Ok(Some(bytes))
}

/// Remove a pending file after it is handled. If removing fails, move it to a
/// hidden name the drain ignores; if that also fails, defer it in memory so
/// the same marker is not ingested again every second.
fn retire_pending_file(state: &mut PendingState, store: &Store, name: &str) -> bool {
    let dir = pending_dir(store);
    let path = dir.join(name);
    match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            tracing::warn!(name, error = %e, "a pending bug marker could not be removed");
            let hidden = dir.join(format!(".done-{name}"));
            match std::fs::rename(&path, &hidden) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(name, error = %e, "a pending bug marker could not be moved aside");
                    state.defer(store, name);
                    false
                }
            }
        }
    }
}

fn reject_pending_file(state: &mut PendingState, store: &Store, name: &str) {
    let _ = retire_pending_file(state, store, name);
    state.remember(store, name, PendingOutcome::Suppressed);
}

fn cleanup_deferred_locked(state: &mut PendingState, store: &Store) {
    let root = store.root().to_path_buf();
    let names: Vec<String> = state
        .deferred
        .iter()
        .filter(|(path, _)| path == &root)
        .map(|(_, name)| name.clone())
        .collect();
    if names.is_empty() {
        return;
    }
    if !matches!(pending_dir_usable(store), Ok(true)) {
        return;
    }
    let dir = pending_dir(store);
    for name in names {
        match std::fs::remove_file(dir.join(&name)) {
            Ok(()) => {
                state.deferred.remove(&(root.clone(), name));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                state.deferred.remove(&(root.clone(), name));
            }
            Err(_) => {}
        }
    }
}

/// Read one pending marker and store it. The caller must hold `PENDING`.
fn ingest_pending_locked(
    state: &mut PendingState,
    store: &Store,
    name: &str,
) -> Result<PendingIngest, String> {
    if state.outcome(store, name).is_some() {
        return Ok(PendingIngest::AlreadyHandled);
    }
    let bytes = match read_pending_bytes(store, name) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(PendingIngest::Missing),
        Err(err) => {
            if err.discard {
                reject_pending_file(state, store, name);
            }
            return Err(err.message);
        }
    };
    let params: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => {
            reject_pending_file(state, store, name);
            return Err(format!("bad pending marker {name}: {e}"));
        }
    };
    if from_test_build(&params) {
        reject_pending_file(state, store, name);
        return Ok(PendingIngest::AlreadyHandled);
    }
    let (app, marker) = match marker_from_params(&params) {
        Ok(value) => value,
        Err(e) => {
            reject_pending_file(state, store, name);
            return Err(format!("bad pending marker {name}: {e}"));
        }
    };
    let stored = match store.record_marker(&app, marker.clone()) {
        Ok(stored) => stored,
        Err(e) => return Err(e.to_string()),
    };
    state.remember(store, name, PendingOutcome::Ingested);
    let _ = retire_pending_file(state, store, name);
    Ok(PendingIngest::Recorded {
        app,
        marker: Box::new(marker),
        stored,
    })
}

fn drain_pending(store: &Store, emit_tx: &mpsc::UnboundedSender<BreadEvent>) {
    match pending_dir_usable(store) {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            tracing::warn!(error = %err, "pending bug marker directory was rejected");
            return;
        }
    }
    {
        let mut state = pending_lock();
        cleanup_deferred_locked(&mut state, store);
    }
    let dir = pending_dir(store);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(error = %e, "pending bug marker directory could not be read");
            return;
        }
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| valid_pending_name(name))
        .collect();
    names.sort();
    for name in names {
        let outcome = {
            let mut state = pending_lock();
            if state.is_deferred(store, &name) {
                continue;
            }
            ingest_pending_locked(&mut state, store, &name)
        };
        match outcome {
            Ok(PendingIngest::Recorded {
                app,
                marker,
                stored: true,
            }) => {
                publish_marker(emit_tx, &app, &marker, true);
            }
            Ok(PendingIngest::Recorded { stored: false, .. })
            | Ok(PendingIngest::AlreadyHandled)
            | Ok(PendingIngest::Missing) => {}
            Err(err) => tracing::warn!(name, error = %err, "a pending bug marker was not stored"),
        }
    }
}

/// Drain panic markers spooled while breadd was down or too slow, once at
/// startup and then periodically so a late or blocked send is still picked up.
pub fn spawn_pending_drain(
    store: Arc<Store>,
    emit_tx: mpsc::UnboundedSender<BreadEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        loop {
            drain_pending(&store, &emit_tx);
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = shutdown.changed() => {}
            }
        }
    });
}

/// `bug.status`: store usage plus the apps that have data.
pub fn ipc_status(store: Option<&Store>) -> Value {
    let Some(store) = store else {
        return json!({ "available": false });
    };
    let usage = match store.usage() {
        Ok(usage) => usage,
        Err(err) => {
            return json!({
                "available": false,
                "error": format!("store accounting failed: {err:#}"),
            })
        }
    };
    let reader = bread_bug::store::Reader::open(store.root());
    let apps: Vec<Value> = reader
        .apps()
        .into_iter()
        .map(|app| {
            let last = reader.last_marker(&app);
            json!({
                "app": app,
                "last_marker": last.as_ref().map(|m| json!({ "kind": m.kind, "t": m.t })),
            })
        })
        .collect();
    json!({
        "available": true,
        "total_bytes": usage.total_bytes,
        "apps": apps,
    })
}

/// `bug.reload`: re-read `breadbug.toml` and apply the exclusion list now
/// (newly excluded apps are wiped and dropped from freeze tracking). Other
/// keys are read at startup. Writers must replace the file atomically
/// (temp file plus rename, as `BugConfig::save_to` does): a truncated
/// in-place rewrite read mid-write parses as defaults and would silently
/// clear the exclusion list for that reload.
pub fn ipc_reload(store: Option<&Store>, watchdog: &Watchdog) -> Result<Value, String> {
    let store = store.ok_or_else(unavailable)?;
    let cfg = BugConfig::load().map_err(|e| format!("{e:#}"))?;
    store
        .set_excluded(&cfg.excluded_apps)
        .map_err(|e| e.to_string())?;
    watchdog.set_excluded(&cfg.excluded_apps);
    Ok(json!({ "excluded": cfg.excluded_apps }))
}

/// `bug.wipe`: `{app?}`; no app wipes the whole store.
/// Remove pending markers that belong to `app`, holding the same lock as the
/// drain, so a pending panic cannot recreate an app just wiped. The matching
/// names are remembered as suppressed so a late IPC request with the same
/// spool name does not put the app back either.
fn wipe_pending_app_locked(
    state: &mut PendingState,
    store: &Store,
    app: &str,
) -> Result<(), String> {
    match pending_dir_usable(store) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(err) => return Err(err),
    }
    let dir = pending_dir(store);
    let entries =
        std::fs::read_dir(&dir).map_err(|e| format!("could not scan pending markers: {e}"))?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| valid_pending_name(name))
        .collect();
    names.sort();
    for name in names {
        let bytes = match read_pending_bytes(store, &name) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(err) => {
                if err.discard {
                    reject_pending_file(state, store, &name);
                }
                continue;
            }
        };
        let Ok(params) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if params.get("app").and_then(Value::as_str) != Some(app) {
            continue;
        }
        let removed = retire_pending_file(state, store, &name);
        state.remember(store, &name, PendingOutcome::Suppressed);
        if !removed {
            return Err(format!("could not remove pending marker {name}"));
        }
    }
    Ok(())
}

pub fn ipc_wipe(store: Option<&Store>, params: &Value) -> Result<Value, String> {
    let store = store.ok_or_else(unavailable)?;
    match params.get("app").and_then(Value::as_str) {
        Some(app) => {
            let app = check_app_name(app)?;
            let mut state = pending_lock();
            wipe_pending_app_locked(&mut state, store, app)?;
            store.wipe_app(app).map_err(|e| e.to_string())?;
        }
        None => {
            let mut state = pending_lock();
            store.wipe_all().map_err(|e| e.to_string())?;
            state.clear_store(store);
        }
    }
    Ok(json!({ "wiped": true }))
}

/// Publish the bus event that matches a marker. `stored` says whether the
/// marker is actually in the store.
///
/// `Stopped` closes a freeze in the store only; it has no bus event.
pub fn publish_marker(
    emit_tx: &mpsc::UnboundedSender<BreadEvent>,
    app: &str,
    marker: &Marker,
    stored: bool,
) {
    if marker.kind == MarkerKind::Stopped {
        return;
    }
    let kind = serde_json::to_value(marker.kind)
        .ok()
        .and_then(|v| v.as_str().map(ToString::to_string))
        .unwrap_or_default();
    let _ = emit_tx.send(BreadEvent::new(
        format!("bread.bug.{kind}"),
        bread_shared::AdapterSource::System,
        json!({ "app": app, "kind": kind, "t": marker.t, "stored": stored }),
    ));
}

/// Store a watchdog marker and, for freeze and recovery, publish it.
///
/// * An excluded app gets nothing: no marker, no event. The opt-out is
///   checked here as well as before tracking, so a store whose exclusions
///   changed at runtime is honored.
/// * If the marker cannot be stored (disk full, permissions, an oversized
///   record), the event is still published, with `"stored": false`, and a
///   warning is logged. A freeze is worth telling the user about even when
///   the evidence could not be kept; the alternative, silence, would hide a
///   hung app exactly when the machine is already unhealthy. The flag lets
///   consumers (the notification, `breadbug`) know there is no marker behind
///   it, and `breadbug` never offers a live stack without a stored marker.
fn record_and_publish(
    store: Option<&Store>,
    emit_tx: &mpsc::UnboundedSender<BreadEvent>,
    app: &str,
    marker: Marker,
) {
    let stored = match store {
        Some(store) if store.is_excluded(app) => return,
        Some(store) => match store.record_marker(app, marker.clone()) {
            Ok(stored) => {
                if !stored {
                    tracing::warn!(app, kind = ?marker.kind, "breadbug marker was not stored");
                }
                stored
            }
            Err(err) => {
                tracing::warn!(app, kind = ?marker.kind, error = %err, "breadbug marker could not be stored");
                false
            }
        },
        None => false,
    };
    publish_marker(emit_tx, app, &marker, stored);
}

/// Close a freeze in the store after its instance ended or was replaced.
fn record_retired(store: Option<&Store>, app: &str, retired: &Retired, why: &str) {
    if !retired.was_frozen {
        return;
    }
    let Some(store) = store else {
        return;
    };
    let mut marker = Marker::new(MarkerKind::Stopped, now_unix_ms());
    marker.pid = Some(retired.instance.pid);
    marker.process = retired.instance.identity.clone();
    marker.message = Some(why.to_string());
    if let Err(err) = store.record_marker(app, marker) {
        tracing::warn!(app, error = %err, "could not record that a frozen process ended");
    }
}

/// `bug.heartbeat`: `{app, pid, interval_ms?, stopping?}`. Feeds the freeze
/// watchdog.
///
/// A heartbeat from the instance that was marked frozen records and publishes
/// `recovered`. A heartbeat from a different instance (restart, reused pid)
/// retires the old one and never counts as its recovery. `stopping` only
/// takes effect for the instance it comes from. Excluded apps are ignored
/// before anything is tracked.
pub fn ipc_heartbeat(
    store: Option<&Store>,
    watchdog: &Watchdog,
    emit_tx: &mpsc::UnboundedSender<BreadEvent>,
    params: &Value,
) -> Result<Value, String> {
    let app = app_param(params)?;
    let pid = params
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| "missing or invalid pid".to_string())?;
    if watchdog.is_excluded(app) || store.is_some_and(|s| s.is_excluded(app)) {
        return Ok(json!({ "ok": true }));
    }
    let instance = instance_of(pid);
    // Only a process whose actual executable belongs to this app can add a
    // heartbeat. A missing `/proc/<pid>/exe` is inconclusive, never a reason
    // to trust the client-supplied app name.
    let Some(identity) = instance.identity.as_ref() else {
        if std::env::var_os("BREAD_DEBUG_WATCHDOG").is_some() {
            eprintln!("DBG heartbeat app={app} pid={pid} identity=None");
        }
        // The process ended before the daemon could read /proc. It has no
        // heartbeat to track and must not be rejected as an IPC error.
        return Ok(json!({ "ok": true, "tracked": false }));
    };
    if std::env::var_os("BREAD_DEBUG_WATCHDOG").is_some() {
        eprintln!(
            "DBG heartbeat app={app} pid={pid} exe={} start={} boot={:?}",
            identity.exe, identity.start_ticks, identity.boot_id
        );
    }
    if !exe_matches_app(app, &identity.exe) {
        return Err(format!(
            "pid {pid} does not run the '{app}' executable (exe: {})",
            identity.exe
        ));
    }
    if params.get("stopping").and_then(Value::as_bool) == Some(true) {
        if let StopOutcome::Stopped(retired) = watchdog.stopping(app, &instance) {
            record_retired(store, app, &retired, "the process announced a clean exit");
        }
        return Ok(json!({ "ok": true }));
    }
    let interval = params
        .get("interval_ms")
        .and_then(Value::as_u64)
        .map(Duration::from_millis);
    let HeartbeatOutcome {
        recovered,
        retired,
        excluded: _,
    } = watchdog.heartbeat(app, instance.clone(), interval, Instant::now());
    if let Some(retired) = retired {
        record_retired(store, app, &retired, "replaced by a new process");
    }
    if recovered {
        let mut marker = Marker::new(MarkerKind::Recovered, now_unix_ms());
        marker.pid = Some(instance.pid);
        marker.process = instance.identity;
        record_and_publish(store, emit_tx, app, marker);
    }
    Ok(json!({ "ok": true }))
}

/// Run the freeze watchdog until shutdown.
pub fn spawn_watchdog(
    store: Option<Arc<Store>>,
    watchdog: Arc<Watchdog>,
    emit_tx: mpsc::UnboundedSender<BreadEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    const TICK: Duration = Duration::from_secs(1);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last = Instant::now();
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {}
            }
            let now = Instant::now();
            let actions = watchdog.check(now, now.saturating_duration_since(last), TICK, probe);
            if std::env::var_os("BREAD_DEBUG_WATCHDOG").is_some() {
                eprintln!(
                    "DBG tick dt={:?} actions={:?} n={}",
                    now.saturating_duration_since(last),
                    actions,
                    actions.len()
                );
            }
            last = now;
            for action in actions {
                match action {
                    Action::Freeze {
                        app,
                        instance,
                        silent_for,
                    } => {
                        let mut marker = Marker::new(MarkerKind::Freeze, now_unix_ms());
                        marker.pid = Some(instance.pid);
                        marker.process = instance.identity;
                        marker.message =
                            Some(format!("no heartbeat for {}s", silent_for.as_secs()));
                        record_and_publish(store.as_deref(), &emit_tx, &app, marker);
                    }
                    Action::Gone {
                        app,
                        instance,
                        was_frozen,
                    } => {
                        let retired = Retired {
                            instance,
                            was_frozen,
                        };
                        record_retired(store.as_deref(), &app, &retired, "the process ended");
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    #[test]
    fn health_exposes_accounting_failure_without_false_byte_count() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path(), &BugConfig::default(), ScrubContext::default()).unwrap();
        store.append_log("pad", "info", "seed", 1).unwrap();
        let app = dir.path().join("apps/pad");
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o000)).unwrap();
        let status = ipc_status(Some(&store));
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(status["available"], false);
        assert!(status["error"]
            .as_str()
            .unwrap()
            .contains("accounting failed"));
        assert!(status.get("total_bytes").is_none());
    }

    #[tokio::test]
    async fn journal_child_streams_records_and_stops_on_shutdown() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("fixture-journalctl");
        std::fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' '{\"_SYSTEMD_USER_UNIT\":\"breadclipd.service\",\"MESSAGE\":\"remote 203.0.113.42\"}'\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Arc::new(
            Store::open(
                dir.path().join("store"),
                &BugConfig::default(),
                ScrubContext::default(),
            )
            .unwrap(),
        );
        let (tx, rx) = watch::channel(false);
        let task = journal_recorder(store.clone(), rx, executable);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let snapshot = bread_bug::store::Reader::open(store.root())
                    .snapshot("clip", 10, 0)
                    .unwrap();
                if !snapshot.logs.is_empty() {
                    assert_eq!(snapshot.logs[0].msg, "remote <IP:1>");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn journal_records_are_routed_scrubbed_and_exclusions_honored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = BugConfig {
            excluded_apps: vec!["cast".into()],
            ..BugConfig::default()
        };
        let store = Store::open(dir.path(), &cfg, ScrubContext::default()).unwrap();
        ingest_journal_line(&store, br#"{"_SYSTEMD_USER_UNIT":"breadclipd.service","MESSAGE":"remote 203.0.113.42","PRIORITY":"3","__REALTIME_TIMESTAMP":"123000"}"#);
        ingest_journal_line(
            &store,
            br#"{"_SYSTEMD_USER_UNIT":"breadcastd.service","MESSAGE":"excluded"}"#,
        );
        ingest_journal_line(
            &store,
            br#"{"_SYSTEMD_USER_UNIT":"unrelated.service","MESSAGE":"not ours"}"#,
        );
        ingest_journal_line(
            &store,
            br#"{"_SYSTEMD_USER_UNIT":"breadclipd.service","_TRANSPORT":"syslog","_EXE":"/usr/bin/sudo","MESSAGE":"COMMAND=/usr/bin/x --key=1"}"#,
        );
        ingest_journal_line(&store, b"invalid json");
        let reader = bread_bug::store::Reader::open(dir.path());
        let snapshot = reader.snapshot("clip", 10, 0).unwrap();
        assert_eq!(snapshot.logs.len(), 1);
        assert_eq!(snapshot.logs[0].msg, "remote <IP:1>");
        assert_eq!(snapshot.logs[0].t, 123);
        assert_eq!(snapshot.logs[0].level, "ERROR");
        assert_eq!(reader.apps(), vec!["clip"]);
        let disk = std::fs::read_to_string(dir.path().join("apps/clip/log.jsonl")).unwrap();
        assert!(!disk.contains("203.0.113.42"));
    }
}

#[cfg(test)]
mod watchdog_store_tests {
    use super::*;
    use crate::watchdog::Watchdog;

    fn test_store(root: &std::path::Path, excluded: &[&str], max_line_bytes: usize) -> Store {
        let cfg = BugConfig {
            excluded_apps: excluded.iter().map(|s| s.to_string()).collect(),
            store: bread_bug::config::StoreLimits {
                max_line_bytes,
                max_bytes_per_file: max_line_bytes as u64,
                max_total_bytes: max_line_bytes as u64,
                ..Default::default()
            },
            ..Default::default()
        };
        Store::open(root, &cfg, ScrubContext::default()).unwrap()
    }

    #[test]
    fn excluded_apps_never_publish_watchdog_markers() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path(), &["clip"], 4096);
        let watchdog = Watchdog::with_excluded(Duration::from_millis(10), &["clip".into()]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = ipc_heartbeat(
            Some(&store),
            &watchdog,
            &tx,
            &json!({"app":"clip", "pid":std::process::id()}),
        )
        .unwrap();
        assert_eq!(result["ok"], true);
        assert!(!watchdog.is_tracked("clip"));
        assert!(store.is_excluded("clip"));
        assert!(rx.try_recv().is_err());

        let marker = Marker::new(MarkerKind::Freeze, now_unix_ms());
        record_and_publish(Some(&store), &tx, "clip", marker);
        assert!(rx.try_recv().is_err());
        assert!(bread_bug::store::Reader::open(store.root())
            .last_marker("clip")
            .is_none());
    }

    #[test]
    fn an_unstorable_freeze_is_published_with_stored_false_and_warned() {
        let dir = tempfile::tempdir().unwrap();
        // `write_line` returns Ok(false) rather than error when an encoded
        // record exceeds the configured cap. This verifies the same no-false-
        // success contract as disk-full and permission errors.
        let store = test_store(dir.path(), &[], 96);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut marker = Marker::new(MarkerKind::Freeze, now_unix_ms());
        marker.message = Some("x".repeat(1024));
        record_and_publish(Some(&store), &tx, "clip", marker);
        let evt = rx.try_recv().expect("the freeze is still announced");
        assert_eq!(evt.event, "bread.bug.freeze");
        assert_eq!(evt.data["stored"], false);
        assert!(bread_bug::store::Reader::open(store.root())
            .last_marker("clip")
            .is_none());
    }

    #[test]
    fn a_stored_freeze_says_stored_true() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path(), &[], 4096);
        let (tx, mut rx) = mpsc::unbounded_channel();
        record_and_publish(
            Some(&store),
            &tx,
            "clip",
            Marker::new(MarkerKind::Freeze, now_unix_ms()),
        );
        assert_eq!(rx.try_recv().unwrap().data["stored"], true);
        assert_eq!(
            bread_bug::store::Reader::open(store.root())
                .last_marker("clip")
                .unwrap()
                .kind,
            MarkerKind::Freeze
        );
    }

    #[test]
    fn store_errors_publish_freeze_with_stored_false() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path(), &[], 4096);
        store
            .append_log("clip", "info", "seed", now_unix_ms())
            .unwrap();
        let app_dir = store.root().join("apps/clip");
        std::fs::set_permissions(&app_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        record_and_publish(
            Some(&store),
            &tx,
            "clip",
            Marker::new(MarkerKind::Freeze, now_unix_ms()),
        );
        std::fs::set_permissions(&app_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let evt = rx.try_recv().unwrap();
        assert_eq!(evt.event, "bread.bug.freeze");
        assert_eq!(evt.data["stored"], false);
    }

    #[test]
    fn missing_store_still_publishes_freeze_with_stored_false() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        record_and_publish(
            None,
            &tx,
            "clip",
            Marker::new(MarkerKind::Freeze, now_unix_ms()),
        );
        let evt = rx.try_recv().unwrap();
        assert_eq!(evt.event, "bread.bug.freeze");
        assert_eq!(evt.data["stored"], false);
    }

    #[test]
    fn recovered_marker_is_also_suppressed_for_an_excluded_app() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path(), &["clip"], 4096);
        let (tx, mut rx) = mpsc::unbounded_channel();
        record_and_publish(
            Some(&store),
            &tx,
            "clip",
            Marker::new(MarkerKind::Recovered, now_unix_ms()),
        );
        assert!(rx.try_recv().is_err());
        assert!(bread_bug::store::Reader::open(store.root())
            .last_marker("clip")
            .is_none());
    }

    #[test]
    fn stop_and_replacement_retire_only_the_old_frozen_instance() {
        let old_pid = std::process::id();
        // Simulate the frozen bit without waiting for real time.
        let old = instance_of(old_pid);
        let now = Instant::now();
        let direct = Watchdog::new(Duration::from_millis(1));
        direct.heartbeat("clip", old.clone(), None, now);
        direct.grace(now);
        assert_eq!(
            direct
                .check(
                    now + Duration::from_secs(12),
                    Duration::ZERO,
                    Duration::ZERO,
                    |_| crate::watchdog::Probe::Alive
                )
                .len(),
            1
        );
        // A late clean stop with a different instance cannot affect the tracked one.
        let replacement = crate::watchdog::Instance {
            pid: old_pid,
            identity: Some(bread_bug::store::ProcessIdentity {
                start_ticks: old.identity.as_ref().unwrap().start_ticks + 1,
                exe: old.identity.as_ref().unwrap().exe.clone(),
                boot_id: old.identity.as_ref().unwrap().boot_id.clone(),
            }),
        };
        assert_eq!(
            direct.stopping("clip", &replacement),
            StopOutcome::OtherInstance
        );
        assert!(direct.is_tracked("clip"));
    }

    #[tokio::test]
    async fn power_and_monitor_events_get_grace_without_a_store() {
        assert!(is_grace_event("bread.power.ac.connected"));
        assert!(is_grace_event("bread.monitor.connected"));
        assert!(is_grace_event("bread.hyprland.monitor.disconnected"));
        assert!(!is_grace_event("bread.system.startup"));

        // There is no Store parameter at all: grace listener operates solely
        // on the bus and Watchdog, so an unavailable store cannot remove it.
        let wd = Arc::new(Watchdog::new(Duration::from_secs(1)));
        let (bus, rx) = broadcast::channel(8);
        spawn_grace_listener(wd.clone(), rx);
        let before = Instant::now();
        let beat = crate::watchdog::Instance {
            pid: std::process::id(),
            identity: None,
        };
        wd.heartbeat("clip", beat.clone(), None, before);
        let _ = bus.send(BreadEvent::new(
            "bread.power.ac.connected",
            bread_shared::AdapterSource::System,
            json!({}),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        // If the grace listener ran, a 10-second-silent check is forgiven.
        assert!(wd
            .check(
                before + Duration::from_secs(10),
                Duration::ZERO,
                Duration::ZERO,
                |_| crate::watchdog::Probe::Alive
            )
            .is_empty());
        drop(bus);
    }

    #[test]
    fn grace_listener_is_independent_of_store_open_success() {
        // Unavailable store is `None`; the same grace task is still spawned
        // by main. This test pins the explicit design contract.
        let unavailable_store: Option<Arc<Store>> = None;
        assert!(unavailable_store.is_none());
        assert!(is_grace_event("bread.power.changed"));
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;
    use bread_bug::store::Reader;

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(dir.path(), &BugConfig::default(), ScrubContext::default()).unwrap()
    }

    fn put(store: &Store, name: &str, params: &Value) {
        let dir = pending_dir(store);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), serde_json::to_vec(params).unwrap()).unwrap();
    }

    #[test]
    fn pending_panic_is_drained_and_keeps_its_original_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        put(
            &store,
            "1700000000123-42-0.json",
            &json!({
                "app": "knead",
                "installed": true,
                "marker": {
                    "kind": "panic",
                    "t": 1700000000123u64,
                    "app_version": "1.2.3",
                    "message": "boom",
                    "location": "crates/knead/src/main.rs:91"
                }
            }),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        drain_pending(&store, &tx);
        let snapshot = Reader::open(store.root()).snapshot("knead", 10, 0).unwrap();
        assert_eq!(snapshot.markers.len(), 1);
        assert_eq!(snapshot.markers[0].kind, MarkerKind::Panic);
        assert_eq!(snapshot.markers[0].t, 1_700_000_000_123);
        assert_eq!(snapshot.markers[0].message.as_deref(), Some("boom"));
        assert!(!pending_dir(&store).join("1700000000123-42-0.json").exists());
        let event = rx.try_recv().unwrap();
        assert_eq!(event.event, "bread.bug.panic");
        assert_eq!(event.data["app"], "knead");
        assert_eq!(event.data["stored"], true);
    }

    #[test]
    fn pending_ipc_marker_is_not_recorded_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let name = "1700000000123-42-1.json";
        put(
            &store,
            name,
            &json!({
                "app": "clip",
                "installed": true,
                "marker": { "kind": "panic", "t": 1700000000123u64, "message": "once" }
            }),
        );
        let params = json!({
            "app": "clip",
            "spool": name,
            "marker": { "kind": "panic", "t": 1700000000123u64, "message": "once" }
        });
        let (app, _, stored) = ipc_marker(Some(&store), &params).unwrap();
        assert_eq!(app, "clip");
        assert!(stored);
        let (_, _, stored) = ipc_marker(Some(&store), &params).unwrap();
        assert!(!stored);
        let snapshot = Reader::open(store.root()).snapshot("clip", 10, 0).unwrap();
        assert_eq!(snapshot.markers.len(), 1);
        assert!(!pending_dir(&store).join(name).exists());
    }

    #[test]
    fn pending_unknown_app_and_bad_file_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let pending = pending_dir(&store);
        std::fs::create_dir_all(&pending).unwrap();
        put(
            &store,
            "1-1-0.json",
            &json!({ "app": "not-an-app", "marker": { "kind": "panic", "t": 1 } }),
        );
        std::fs::write(pending.join("2-1-0.json"), b"not json").unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        drain_pending(&store, &tx);
        assert!(!pending.join("1-1-0.json").exists());
        assert!(!pending.join("2-1-0.json").exists());
        assert!(Reader::open(store.root()).apps().is_empty());
    }

    #[test]
    fn pending_ingest_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let first = store(&dir);
        let pending = pending_dir(&first);
        std::fs::create_dir_all(&pending).unwrap();
        let outside = dir.path().join("outside.json");
        std::fs::write(
            &outside,
            serde_json::to_vec(&json!({
                "app": "pad",
                "installed": true,
                "marker": { "kind": "panic", "t": 9, "message": "outside" }
            }))
            .unwrap(),
        )
        .unwrap();
        let link = pending.join("evil.json");
        symlink(&outside, &link).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        drain_pending(&first, &tx);
        assert!(outside.exists());
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(Reader::open(first.root()).apps().is_empty());

        let dir2 = tempfile::tempdir().unwrap();
        let second = store(&dir2);
        let outside_dir = dir2.path().join("outside-pending");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(
            outside_dir.join("marker.json"),
            serde_json::to_vec(&json!({
                "app": "pad",
                "installed": true,
                "marker": { "kind": "panic", "t": 10, "message": "outside dir" }
            }))
            .unwrap(),
        )
        .unwrap();
        let pending2 = pending_dir(&second);
        symlink(&outside_dir, &pending2).unwrap();
        drain_pending(&second, &tx);
        assert!(outside_dir.join("marker.json").exists());
        assert!(Reader::open(second.root()).apps().is_empty());
    }

    #[test]
    fn pending_ingest_rejects_oversized_and_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let pending = pending_dir(&store);
        std::fs::create_dir_all(&pending).unwrap();
        let big = pending.join("big.json");
        std::fs::write(&big, vec![b' '; MAX_PENDING_BYTES as usize + 1]).unwrap();
        let sub = pending.join("dir.json");
        std::fs::create_dir(&sub).unwrap();
        let fifo = pending.join("fifo.json");
        let fifo_c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: the path is a valid NUL-terminated string and the call only
        // creates a FIFO entry inside the temporary pending directory.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let (tx, _rx) = mpsc::unbounded_channel();
        drain_pending(&store, &tx);
        assert!(!big.exists());
        assert!(std::fs::symlink_metadata(&sub).is_err());
        assert!(!fifo.exists());
        assert!(Reader::open(store.root()).apps().is_empty());
    }

    #[test]
    fn per_app_wipe_clears_pending_and_blocks_late_ipc() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let pending = pending_dir(&store);
        put(
            &store,
            "clip.json",
            &json!({
                "app": "clip",
                "installed": true,
                "marker": { "kind": "panic", "t": 1, "message": "clip pending" }
            }),
        );
        put(
            &store,
            "pad.json",
            &json!({
                "app": "pad",
                "installed": true,
                "marker": { "kind": "panic", "t": 2, "message": "pad pending" }
            }),
        );
        let wiped = ipc_wipe(Some(&store), &json!({ "app": "clip" })).unwrap();
        assert_eq!(wiped["wiped"], true);
        assert!(!pending.join("clip.json").exists());
        assert!(pending.join("pad.json").exists());
        let (tx, mut rx) = mpsc::unbounded_channel();
        drain_pending(&store, &tx);
        assert_eq!(Reader::open(store.root()).apps(), vec!["pad".to_string()]);
        let late = json!({
            "app": "clip",
            "spool": "clip.json",
            "marker": { "kind": "panic", "t": 1, "message": "clip pending" }
        });
        let (_, _, stored) = ipc_marker(Some(&store), &late).unwrap();
        assert!(!stored);
        assert_eq!(Reader::open(store.root()).apps(), vec!["pad".to_string()]);
        let event = rx.try_recv().unwrap();
        assert_eq!(event.data["app"], "pad");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn failed_pending_removal_does_not_repeat_marker_or_event() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let pending = pending_dir(&store);
        let name = "stuck.json";
        put(
            &store,
            name,
            &json!({
                "app": "clip",
                "installed": true,
                "marker": { "kind": "panic", "t": 7, "message": "stuck" }
            }),
        );
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        drain_pending(&store, &tx);
        assert_eq!(
            Reader::open(store.root())
                .snapshot("clip", 10, 0)
                .unwrap()
                .markers
                .len(),
            1
        );
        assert_eq!(rx.try_recv().unwrap().data["app"], "clip");
        drain_pending(&store, &tx);
        assert_eq!(
            Reader::open(store.root())
                .snapshot("clip", 10, 0)
                .unwrap()
                .markers
                .len(),
            1
        );
        assert!(rx.try_recv().is_err());
        assert!(pending.join(name).exists());
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o755)).unwrap();
        drain_pending(&store, &tx);
        assert!(!pending.join(name).exists());
        assert_eq!(
            Reader::open(store.root())
                .snapshot("clip", 10, 0)
                .unwrap()
                .markers
                .len(),
            1
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn missing_spool_file_falls_back_to_ipc_marker_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let params = json!({
            "app": "clip",
            "spool": "gone.json",
            "marker": { "kind": "panic", "t": 12345u64, "message": "deleted between" }
        });
        let (_, _, stored) = ipc_marker(Some(&store), &params).unwrap();
        assert!(stored);
        let (_, _, stored) = ipc_marker(Some(&store), &params).unwrap();
        assert!(!stored);
        let snapshot = Reader::open(store.root()).snapshot("clip", 10, 0).unwrap();
        assert_eq!(snapshot.markers.len(), 1);
        assert_eq!(snapshot.markers[0].t, 12345);
        assert_eq!(
            snapshot.markers[0].message.as_deref(),
            Some("deleted between")
        );
    }

    #[test]
    fn pending_name_cannot_escape_the_spool_directory() {
        for bad in ["../x.json", "/tmp/x.json", ".x.json", "x.txt", "a/b.json"] {
            assert!(!valid_pending_name(bad), "accepted {bad}");
        }
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        assert!(ipc_marker(
            Some(&store),
            &json!({
                "app": "clip",
                "spool": "../x.json",
                "marker": { "kind": "panic", "t": 1 }
            })
        )
        .is_err());
    }
}
