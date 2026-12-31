//! The report schema and builder.
//!
//! A report is built once, scrubbed, serialized to bytes and hashed. Those
//! exact bytes are what the user previews, what "save to file" writes and
//! what the upload sends; nothing is regenerated after the preview.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use bread_scrub::{ScrubContext, Scrubber};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::runcmd;
use crate::store::{
    valid_app_id, EventRecord, Frame, LogRecord, Marker, MarkerKind, Reader, DAEMON_APP,
};
use crate::system::{installed_apps, InstalledApp, SystemInfo};
use crate::{ipc, store};

/// Bumped when the shape changes in a way the server must know about.
pub const SCHEMA_VERSION: u32 = 1;
/// Longest user note kept, in bytes.
pub const MAX_NOTES_BYTES: usize = 8 * 1024;
/// Hard cap on the serialized payload; the builder trims to fit.
pub const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
const MAX_JOURNAL_LINE: usize = 2048;
const MAX_MARKERS: usize = 5;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReportType {
    Crash,
    Freeze,
    Behavior,
}

impl std::str::FromStr for ReportType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "crash" => Ok(Self::Crash),
            "freeze" => Ok(Self::Freeze),
            "behavior" | "behaviour" | "wrong" => Ok(Self::Behavior),
            other => Err(format!(
                "unknown report type '{other}': crash, freeze or behavior"
            )),
        }
    }
}

impl ReportType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Freeze => "freeze",
            Self::Behavior => "behavior",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppInfo {
    pub id: String,
    pub version: Option<String>,
    pub build_id: Option<String>,
}

/// A coarse, non-personal view of the daemon's state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeSummary {
    pub daemon_running: bool,
    pub uptime_s: Option<u64>,
    pub adapters: BTreeMap<String, String>,
    pub modules_total: Option<u32>,
    pub modules_with_errors: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub schema: u32,
    pub report_type: ReportType,
    pub created_unix: u64,
    pub app: AppInfo,
    pub system: SystemInfo,
    pub installed_apps: Vec<InstalledApp>,
    pub runtime: RuntimeSummary,
    pub markers: Vec<Marker>,
    pub logs: Vec<LogRecord>,
    pub daemon_logs: Vec<LogRecord>,
    pub events: Vec<EventRecord>,
    pub journal: Vec<String>,
    /// Frames of the live process, only when the user agreed to capture it.
    pub live_stack: Vec<Frame>,
    pub notes: Option<String>,
    /// How many values of each kind the scrubber replaced.
    pub redactions: BTreeMap<String, usize>,
}

/// A finished report: the struct, its exact bytes and their SHA-256.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub report: Report,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

impl Prepared {
    pub fn from_report(report: Report) -> Result<Self> {
        let mut bytes = serde_json::to_vec_pretty(&report)?;
        bytes.push(b'\n');
        let sha256 = hex::encode(Sha256::digest(&bytes));
        Ok(Self {
            report,
            bytes,
            sha256,
        })
    }

    /// Whether `bytes` still hash to the value the user was shown.
    pub fn verify(&self) -> bool {
        hex::encode(Sha256::digest(&self.bytes)) == self.sha256
    }

    /// Write the exact bytes to `path` (mode 0600).
    ///
    /// The report is written to a fresh temporary file in the same directory
    /// and renamed over `path`. That keeps the mode at 0600 even when the
    /// destination already existed with a wider one, since the old inode is
    /// replaced rather than reopened, and a failed write never leaves a
    /// half-written report behind.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;

        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let name = path
            .file_name()
            .with_context(|| format!("create {}", path.display()))?;
        let (tmp, mut file) =
            create_private_temp(dir, name).with_context(|| format!("create {}", path.display()))?;
        let written = file.write_all(&self.bytes);
        drop(file);
        let result = written.map_err(anyhow::Error::from).and_then(|()| {
            std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

/// Open a brand-new temporary file next to `name` with mode 0600.
///
/// `create_new` guarantees a fresh inode, so the mode actually applies and a
/// stale temporary file can never be reused. The caller renames the file into
/// place and removes it if the write fails.
fn create_private_temp(
    dir: &Path,
    name: &std::ffi::OsStr,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    let pid = std::process::id();
    for attempt in 0..1000u32 {
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".{pid}.{attempt}.tmp"));
        let tmp = dir.join(tmp_name);
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                        drop(file);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e);
                    }
                }
                return Ok((tmp, file));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique temporary file",
    ))
}

/// Everything the builder needs.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub app: String,
    pub report_type: ReportType,
    pub notes: Option<String>,
    pub live_stack: Vec<Frame>,
    pub socket: PathBuf,
    pub store_root: PathBuf,
    pub scrub: ScrubContext,
    pub include_journal: bool,
    pub max_logs: usize,
    pub max_events: usize,
    pub now_unix: u64,
}

impl BuildOptions {
    pub fn new(app: &str, report_type: ReportType) -> Self {
        Self {
            app: app.to_string(),
            report_type,
            notes: None,
            live_stack: Vec::new(),
            socket: ipc::default_socket_path(),
            store_root: crate::config::store_root(),
            scrub: ScrubContext::from_environment(),
            include_journal: true,
            max_logs: 300,
            max_events: 150,
            now_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }
}

fn runtime_summary(health: Option<&Value>) -> RuntimeSummary {
    let Some(h) = health else {
        return RuntimeSummary::default();
    };
    let adapters = h
        .get("adapters")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let status = v
                        .get("status")
                        .and_then(Value::as_str)
                        .map_or_else(|| v.to_string(), ToString::to_string);
                    (k.clone(), status)
                })
                .collect()
        })
        .unwrap_or_default();
    let modules = h.get("modules").and_then(Value::as_array);
    RuntimeSummary {
        daemon_running: true,
        uptime_s: h
            .get("uptime_ms")
            .and_then(Value::as_u64)
            .map(|ms| ms / 1000),
        adapters,
        modules_total: modules.map(|m| m.len() as u32),
        modules_with_errors: modules.map(|m| {
            m.iter()
                .filter(|x| x.get("last_error").is_some_and(|e| !e.is_null()))
                .count() as u32
        }),
    }
}

/// What the login's log says about Knead, which does not write to the journal.
/// Every program started from the desktop writes there too, so only Knead's
/// own lines are taken.
fn knead_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut said = false;
    for line in text.lines() {
        let mut plain = String::with_capacity(line.len());
        let mut parts = line.split('\x1b');
        plain.push_str(parts.next().unwrap_or_default());
        for part in parts {
            plain.push_str(part.split_once('m').map_or("", |(_, rest)| rest));
        }
        let mut words = plain.split_whitespace().skip(1);
        let level = matches!(words.next(), Some("ERROR" | "WARN" | "INFO"));
        let ours = level && words.next().is_some_and(|w| w.starts_with("knead"));
        let panicked = plain.contains("panicked at crates/knead");
        // The message of a panic is on the line after it.
        if ours || panicked || said {
            lines.push(plain);
        }
        said = panicked;
    }
    let old = lines.len().saturating_sub(150);
    lines.split_off(old)
}

fn own_log(app: &str) -> Vec<String> {
    if app != "knead" {
        return Vec::new();
    }
    let folder = dirs::state_dir().unwrap_or_default().join("knead");
    let read = |name| std::fs::read(folder.join(name)).unwrap_or_default();
    let mut all = read("session.old.log");
    all.extend(read("session.log"));
    knead_lines(&String::from_utf8_lossy(&all))
}

/// sudo and PAM log for the unit that called them, with whole command lines.
/// The store may still have some from before breadd left them out.
fn is_others(line: &str) -> bool {
    line.contains("COMMAND=") || line.contains("pam_unix(")
}

fn journal_lines(app: &str) -> Vec<String> {
    let comms: Vec<String> = crate::procid::programs(app)
        .iter()
        .map(|p| format!("_COMM={p}"))
        .collect();
    let mut args = vec!["--user", "--no-pager", "-n", "150", "-o", "cat"];
    for (n, comm) in comms.iter().enumerate() {
        if n > 0 {
            args.push("+");
        }
        args.push(comm);
    }
    let out = runcmd::run("journalctl", &args, Duration::from_secs(3)).unwrap_or_default();
    out.lines()
        .map(ToString::to_string)
        .chain(own_log(app))
        .filter(|l| !is_others(l))
        .map(|mut l| {
            if l.len() > MAX_JOURNAL_LINE {
                let mut cut = MAX_JOURNAL_LINE;
                while !l.is_char_boundary(cut) {
                    cut -= 1;
                }
                l.truncate(cut);
            }
            l
        })
        .collect()
}

fn truncate_notes(notes: &str) -> String {
    let mut n = notes.trim().to_string();
    if n.len() > MAX_NOTES_BYTES {
        let mut cut = MAX_NOTES_BYTES;
        while !n.is_char_boundary(cut) {
            cut -= 1;
        }
        n.truncate(cut);
    }
    n
}

/// Build, scrub, serialize and hash a report.
pub fn build(opts: &BuildOptions) -> Result<Prepared> {
    if !valid_app_id(&opts.app) {
        bail!("invalid app id {:?}", opts.app);
    }
    let reader = Reader::open(&opts.store_root);
    let snap = reader.snapshot(&opts.app, opts.max_logs, opts.max_events)?;
    let daemon = if opts.app == DAEMON_APP {
        store::AppSnapshot::default()
    } else {
        reader.snapshot(DAEMON_APP, opts.max_logs, opts.max_events)?
    };
    let health = ipc::request(
        &opts.socket,
        "health",
        serde_json::json!({}),
        Duration::from_secs(2),
    )
    .ok();

    let (track_apps, version) = match installed_apps() {
        Some((_, apps)) => {
            let v = apps
                .iter()
                // The panel comes with Knead.
                .find(|a| a.id == opts.app || opts.app == "shell" && a.id == "knead")
                .map(|a| a.version.clone());
            (apps, v)
        }
        None => (Vec::new(), None),
    };
    // `Stopped` is store-only: it closes a freeze so the live stack is not
    // offered. breadbug-server's v1 schema has no such kind and answers 400
    // for the whole report when it sees one, which the client treats as a
    // permanent rejection. Drop stops before the last-N selection so one
    // cannot consume a slot and push a real panic/crash/freeze marker out.
    let mut markers: Vec<Marker> = snap
        .markers
        .into_iter()
        .filter(|m| m.kind != MarkerKind::Stopped)
        .collect();
    let start = markers.len().saturating_sub(MAX_MARKERS);
    markers.drain(..start);
    let trusted: Vec<&Marker> = markers
        .iter()
        .rev()
        .filter(|m| marker_from_installed_or_unknown(&opts.app, m))
        .collect();
    let metadata: Vec<&Marker> = if trusted.is_empty() {
        markers.iter().rev().collect()
    } else {
        trusted
    };
    let marker_version = metadata.iter().find_map(|m| m.app_version.clone());
    let build_id = metadata.iter().find_map(|m| m.build_id.clone());

    let mut events: Vec<EventRecord> = snap.events.into_iter().chain(daemon.events).collect();
    events.sort_by_key(|e| e.t);
    let skip = events.len().saturating_sub(opts.max_events);
    events.drain(..skip);

    // Only the daemon's warnings and errors are worth including for an app.
    let daemon_logs: Vec<LogRecord> = daemon
        .logs
        .into_iter()
        .filter(|l| (l.level == "WARN" || l.level == "ERROR") && !is_others(&l.msg))
        .collect();

    let mut report = Report {
        schema: SCHEMA_VERSION,
        report_type: opts.report_type,
        created_unix: opts.now_unix,
        app: AppInfo {
            id: opts.app.clone(),
            version: version.or(marker_version),
            build_id,
        },
        system: SystemInfo::gather(health.as_ref()),
        installed_apps: track_apps,
        runtime: runtime_summary(health.as_ref()),
        markers,
        logs: snap
            .logs
            .into_iter()
            .filter(|l| !is_others(&l.msg))
            .collect(),
        daemon_logs,
        events,
        journal: if opts.include_journal {
            journal_lines(&opts.app)
        } else {
            Vec::new()
        },
        live_stack: opts.live_stack.clone(),
        notes: opts
            .notes
            .as_deref()
            .map(truncate_notes)
            .filter(|n| !n.is_empty()),
        redactions: BTreeMap::new(),
    };

    scrub_report(&mut report, &opts.scrub)?;
    trim_to_fit(&mut report)?;
    Prepared::from_report(report)
}

/// Run the whole report through fresh scrubbers. Build-ids are exempt from
/// the long-hex rules because the server needs them for symbolication. A
/// recognized `system.os_id` may be kept only when it does not equal any
/// configured identity; if a user or hostname is literally `bos` or `arch`,
/// the configured identity wins and is redacted even in that field. All
/// versions, kernels, runtime fields, app fields and free text are always
/// scrubbed.
fn scrub_report(report: &mut Report, ctx: &ScrubContext) -> Result<()> {
    let mut full = Scrubber::new(ctx.clone());
    let os_id = report.system.os_id.clone();
    let os_id_is_identity = os_id.as_ref().is_some_and(|os_id| {
        ctx.username
            .iter()
            .chain(ctx.hostname.iter())
            .chain(ctx.extra_literals.iter())
            .any(|identity| identity.trim().eq_ignore_ascii_case(os_id))
    });
    let ids: Vec<String> = report
        .markers
        .iter()
        .flat_map(|m| {
            m.build_id
                .iter()
                .chain(m.frames.iter().filter_map(|f| f.build_id.as_ref()))
        })
        .chain(report.app.build_id.iter())
        .chain(report.live_stack.iter().filter_map(|f| f.build_id.as_ref()))
        .cloned()
        .collect();
    for id in &ids {
        full.keep_build_id(id);
    }
    // Process identity is stored locally only to guard live capture; it is
    // never part of ECO-66's report schema. Pids are also unnecessary in the
    // report, so omit both before the final whole-report scrub.
    for marker in &mut report.markers {
        marker.pid = None;
        marker.process = None;
    }
    let value = serde_json::to_value(&*report)?;
    let scrubbed = full.scrub_value_preserving_keys(&value);
    *report = serde_json::from_value(scrubbed).context("scrubbed report no longer parses")?;
    if !os_id_is_identity {
        report.system.os_id = os_id;
    }
    report.redactions = full
        .stats()
        .iter()
        .map(|(k, v)| ((*k).to_string(), *v))
        .collect();
    Ok(())
}

/// Drop the least valuable data until the payload fits the cap: journal
/// first, then the oldest events and logs.
fn trim_to_fit(report: &mut Report) -> Result<()> {
    loop {
        let size = serde_json::to_vec_pretty(&*report)?.len();
        if size <= MAX_PAYLOAD_BYTES {
            return Ok(());
        }
        if !report.journal.is_empty() {
            let half = report.journal.len() / 2;
            report.journal.drain(..half.max(1));
        } else if report.events.len() > 10 {
            let half = report.events.len() / 2;
            report.events.drain(..half);
        } else if report.logs.len() > 10 {
            let half = report.logs.len() / 2;
            report.logs.drain(..half);
        } else if report.daemon_logs.len() > 10 {
            let half = report.daemon_logs.len() / 2;
            report.daemon_logs.drain(..half);
        } else {
            bail!("report cannot be trimmed below {MAX_PAYLOAD_BYTES} bytes");
        }
    }
}

/// One row of the app picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    pub app: String,
    pub version: Option<String>,
    /// Kind and time of the newest crash/freeze marker, if any.
    pub last_problem: Option<(MarkerKind, u64)>,
}

/// Whether a marker can be attributed to the installed app. Markers record
/// where the program ran: `process.exe` when present, otherwise the app's own
/// stack frames. A working-copy or test binary is not installed; a marker
/// with no usable path evidence is kept.
fn marker_from_installed_or_unknown(app: &str, marker: &Marker) -> bool {
    if let Some(process) = &marker.process {
        if !process.exe.trim().is_empty() && has_directory(&process.exe) {
            return crate::procid::is_installed_exe(&process.exe);
        }
    }
    for frame in &marker.frames {
        if !frame_is_program_frame(app, marker, frame) {
            continue;
        }
        let Some(module) = frame.module.as_deref().filter(|m| !m.is_empty()) else {
            continue;
        };
        if !has_directory(module) {
            continue;
        }
        if !crate::procid::is_installed_exe(module) {
            return false;
        }
    }
    true
}

/// A bare name such as a systemd-coredump module (`breadclipd`, `libc.so.6`)
/// says nothing about where the program ran. Only a real path is evidence.
fn has_directory(path: &str) -> bool {
    Path::new(crate::procid::normalize_exe(path))
        .parent()
        .is_some_and(|p| !p.as_os_str().is_empty())
}

fn frame_is_program_frame(app: &str, marker: &Marker, frame: &Frame) -> bool {
    let Some(module) = frame.module.as_deref().filter(|m| !m.is_empty()) else {
        return false;
    };
    if is_system_library(module) || is_shared_library(module) {
        return false;
    }
    if let (Some(marker_id), Some(frame_id)) = (&marker.build_id, &frame.build_id) {
        if marker_id == frame_id {
            return true;
        }
    }
    if crate::procid::exe_matches_app(app, module)
        || is_app_test_binary(app, module)
        || module.ends_with("/<TOKEN>")
        || module.contains("/target/")
    {
        return true;
    }
    marker.build_id.is_none() || frame.build_id.is_none()
}

fn is_app_test_binary(app: &str, module: &str) -> bool {
    let name = Path::new(crate::procid::normalize_exe(module))
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    crate::procid::programs(app).iter().any(|program| {
        name.strip_prefix(program)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|tag| {
                tag == "<TOKEN>" || (!tag.is_empty() && tag.chars().all(|c| c.is_ascii_hexdigit()))
            })
    })
}

fn is_system_library(module: &str) -> bool {
    let module = crate::procid::normalize_exe(module);
    module.starts_with("/lib/")
        || module.starts_with("/lib64/")
        || module.starts_with("/usr/lib/")
        || module.starts_with("/usr/lib64/")
        || module.starts_with("/usr/local/lib/")
        || module.starts_with('[')
        || module.starts_with("linux-vdso")
        || (!module.contains('/') && (module.ends_with(".so") || module.contains(".so.")))
}

fn is_shared_library(module: &str) -> bool {
    let name = Path::new(crate::procid::normalize_exe(module))
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    name.ends_with(".so") || name.contains(".so.")
}

/// Apps the user can report on: installed bread apps, with ones that
/// recently crashed or froze first. Without bakery state, apps that have
/// data in the store.
pub fn app_entries(reader: &Reader, installed: Option<&[InstalledApp]>) -> Vec<AppEntry> {
    let candidates: Vec<(String, Option<String>)> = match installed {
        Some(apps) => apps
            .iter()
            .map(|a| (a.id.clone(), Some(a.version.clone())))
            .collect(),
        None => reader.apps().into_iter().map(|a| (a, None)).collect(),
    };
    let mut entries: Vec<AppEntry> = candidates
        .into_iter()
        .map(|(app, version)| {
            let last_problem = reader
                .snapshot(&app, 0, 0)
                .ok()
                .and_then(|s| {
                    s.markers
                        .into_iter()
                        .rev()
                        .find(|m| m.kind.is_problem() && marker_from_installed_or_unknown(&app, m))
                })
                .map(|m| (m.kind, m.t));
            AppEntry {
                app,
                version,
                last_problem,
            }
        })
        .collect();
    entries.sort_by(|a, b| match (&a.last_problem, &b.last_problem) {
        (Some((_, ta)), Some((_, tb))) => tb.cmp(ta).then_with(|| a.app.cmp(&b.app)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.app.cmp(&b.app),
    });
    entries
}

#[cfg(test)]
mod tests;
