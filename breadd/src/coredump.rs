//! Crashes of bread apps, from what systemd-coredump writes to the journal.
//!
//! This covers every installed bread program, whether or not it has breadbug's
//! client in it, and also those that breadd could not be told about, such as a
//! crash of the compositor. Only the program, the signal and the stack of the
//! thread that crashed are used. The core file itself is never opened.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bread_bug::procid::{app_for_exe, is_installed_exe, normalize_exe};
use bread_bug::store::{Frame, Marker, MarkerKind, Reader, Store};
use bread_shared::{now_unix_ms, BreadEvent};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::{mpsc, watch};

/// systemd's id for "a process dumped core".
const MESSAGE_ID: &str = "MESSAGE_ID=fc2e22bc6ee647b6b90729ab34a250b1";
const FIELDS: &str =
    "MESSAGE,COREDUMP_EXE,COREDUMP_UID,COREDUMP_SIGNAL_NAME,COREDUMP_CODE,COREDUMP_TIMESTAMP,_UID";
const MAX_LINE: u64 = 4 * 1024 * 1024;
const MAX_FRAMES: usize = 64;
/// An app that told breadd itself did so this close to the core dump.
const SAME_CRASH_MS: u64 = 15_000;
/// Where the time of the last crash that was seen is kept.
const SEEN_FILE: &str = "coredump-seen";

struct Crash {
    exe: String,
    /// Milliseconds since 1970.
    at: u64,
    signal: Option<String>,
    /// Module name and offset in it, the innermost first.
    frames: Vec<(String, u64)>,
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        // journalctl writes bytes as numbers if any of them is not printable.
        Value::Array(bytes) => {
            let bytes: Option<Vec<u8>> = bytes
                .iter()
                .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
                .collect();
            Some(String::from_utf8_lossy(&bytes?).into_owned())
        }
        _ => None,
    }
}

/// The frames of the first thread, which is the one that crashed.
fn frames(message: &str) -> Vec<(String, u64)> {
    message
        .lines()
        .skip_while(|l| !l.starts_with("Stack trace of thread"))
        .skip(1)
        .take_while(|l| l.starts_with('#'))
        .filter_map(|l| {
            let (_, place) = l.strip_suffix(')')?.rsplit_once(" (")?;
            let (module, offset) = place.rsplit_once(" + 0x")?;
            Some((module.to_string(), u64::from_str_radix(offset, 16).ok()?))
        })
        .take(MAX_FRAMES)
        .collect()
}

/// `None` for anything that is not a core dump of this user.
fn parse(line: &[u8], uid: u32) -> Option<Crash> {
    let entry: Value = serde_json::from_slice(line).ok()?;
    let is = |field: &str, id: u32| entry[field].as_str() == Some(id.to_string().as_str());
    // systemd-coredump never runs as the user, so this would be made up.
    if !is("COREDUMP_UID", uid) || is("_UID", uid) {
        return None;
    }
    // Zero is SI_USER: somebody ended it with `kill`, so it did not crash.
    if is("COREDUMP_CODE", 0) {
        return None;
    }
    let at = entry["COREDUMP_TIMESTAMP"].as_str()?.parse::<u64>().ok()? / 1000;
    Some(Crash {
        exe: text(&entry["COREDUMP_EXE"])?,
        at,
        signal: text(&entry["COREDUMP_SIGNAL_NAME"]),
        frames: text(&entry["MESSAGE"]).map_or_else(Vec::new, |m| frames(&m)),
    })
}

/// The build-id of the program, if the file is still the one that crashed. An
/// update in between would put the wrong names on every frame.
fn build_id(exe: &str, crashed_ms: u64) -> Option<String> {
    let changed = std::fs::metadata(exe).ok()?;
    let changed = std::os::unix::fs::MetadataExt::ctime(&changed);
    if u64::try_from(changed).ok()? * 1000 > crashed_ms {
        return None;
    }
    bread_bug::elf::build_id(Path::new(exe))
}

fn marker(crash: Crash) -> Marker {
    let deleted = crash.exe.ends_with(" (deleted)");
    let exe = normalize_exe(&crash.exe).to_string();
    let name = exe.rsplit('/').next().unwrap_or_default().to_string();
    let id = (!deleted).then(|| build_id(&exe, crash.at)).flatten();
    let mut marker = Marker::new(MarkerKind::Crash, crash.at);
    marker.signal = crash.signal;
    marker.build_id = id.clone();
    marker.frames = crash
        .frames
        .into_iter()
        .enumerate()
        .map(|(n, (module, offset))| Frame {
            build_id: id.clone().filter(|_| module == name),
            // All but the innermost point behind a call, which may already be
            // the next line.
            offset: Some(offset.saturating_sub(u64::from(n > 0))),
            module: Some(module),
            symbol: None,
        })
        .collect();
    marker
}

/// Store the crash and tell the bus, unless the app did so itself.
fn record(store: &Store, emit_tx: &mpsc::UnboundedSender<BreadEvent>, crash: Crash) {
    let Some(app) = app_for_exe(&crash.exe).filter(|_| is_installed_exe(&crash.exe)) else {
        return;
    };
    let told = Reader::open(store.root())
        .last_marker(app)
        .filter(|m| matches!(m.kind, MarkerKind::Panic | MarkerKind::Crash));
    if told.is_some_and(|m| m.t.abs_diff(crash.at) < SAME_CRASH_MS) {
        return;
    }
    let marker = marker(crash);
    match store.record_marker(app, marker.clone()) {
        Ok(true) => crate::bugstore::publish_marker(emit_tx, app, &marker, true),
        Ok(false) => {}
        Err(err) => tracing::warn!(app, error = %err, "a crash could not be stored"),
    }
}

fn seen(file: &Path) -> Option<u64> {
    std::fs::read_to_string(file).ok()?.trim().parse().ok()
}

pub fn spawn(
    store: Arc<Store>,
    emit_tx: mpsc::UnboundedSender<BreadEvent>,
    shutdown: watch::Receiver<bool>,
) {
    follow(store, emit_tx, shutdown, "journalctl".into());
}

fn follow(
    store: Arc<Store>,
    emit_tx: mpsc::UnboundedSender<BreadEvent>,
    mut shutdown: watch::Receiver<bool>,
    executable: PathBuf,
) -> tokio::task::JoinHandle<()> {
    // SAFETY: getuid cannot fail and touches no memory.
    let uid = unsafe { libc::getuid() };
    let file = store.root().join(SEEN_FILE);
    tokio::spawn(async move {
        // What crashed while breadd was away counts, but not all of history.
        let mut last = seen(&file).unwrap_or_else(now_unix_ms);
        while !*shutdown.borrow() {
            let child = tokio::process::Command::new(&executable)
                .args([
                    "--follow",
                    "--no-tail",
                    "--all",
                    "--output=json",
                    "--no-pager",
                ])
                .arg(format!("--since=@{}", last / 1000))
                .arg(format!("--output-fields={FIELDS}"))
                .arg(MESSAGE_ID)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn();
            if let Ok(mut child) = child {
                let mut out = BufReader::new(child.stdout.take().expect("it is piped"));
                loop {
                    let mut line = Vec::new();
                    let mut limited = (&mut out).take(MAX_LINE);
                    let read = tokio::select! {
                        _ = shutdown.changed() => break,
                        read = limited.read_until(b'\n', &mut line) => read,
                    };
                    if !read.is_ok_and(|n| n > 0) {
                        break;
                    }
                    let Some(crash) = parse(&line, uid).filter(|c| c.at > last) else {
                        continue;
                    };
                    last = crash.at;
                    let _ = std::fs::write(&file, last.to_string());
                    record(&store, &emit_tx, crash);
                }
                let _ = child.kill().await;
            }
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(10)) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bread_bug::config::BugConfig;
    use bread_scrub::ScrubContext;
    use serde_json::json;

    const MESSAGE: &str = "Process 5 (knead) of user 1000 dumped core.\n\n\
        Stack trace of thread 5:\n\
        #0  0x0000558cb098403c n/a (knead + 0x9d403c)\n\
        #1  0x0000558cb0379872 draw (knead + 0x3c9872)\n\
        #2  0x00007f00298278b9 __libc_start_main (libc.so.6 + 0x278b9)\n\n\
        Stack trace of thread 6:\n\
        #0  0x00007f00298a0ac2 n/a (libc.so.6 + 0xa0ac2)\n";

    fn entry(exe: &str, at_ms: u64) -> Vec<u8> {
        let entry = json!({ "COREDUMP_EXE": exe, "COREDUMP_UID": "1000", "_UID": "979",
            "COREDUMP_SIGNAL_NAME": "SIGSEGV", "MESSAGE": MESSAGE,
            "COREDUMP_TIMESTAMP": (at_ms * 1000).to_string() });
        entry.to_string().into_bytes()
    }

    fn store(dir: &Path) -> Arc<Store> {
        let store = Store::open(dir, &BugConfig::default(), ScrubContext::default());
        Arc::new(store.unwrap())
    }

    #[test]
    fn only_the_thread_that_crashed_is_kept() {
        let crash = parse(&entry("/usr/local/bin/knead", 7), 1000).unwrap();
        assert_eq!((crash.at, crash.signal.as_deref()), (7, Some("SIGSEGV")));
        let marker = marker(crash);
        let offsets: Vec<_> = marker.frames.iter().map(|f| f.offset.unwrap()).collect();
        assert_eq!(offsets, [0x9d403c, 0x3c9871, 0x278b8]);
        assert_eq!(marker.frames[2].module.as_deref(), Some("libc.so.6"));
    }

    #[test]
    fn a_message_with_odd_bytes_is_read_too() {
        let mut value: Value = serde_json::from_slice(&entry("/usr/bin/knead", 7)).unwrap();
        value["MESSAGE"] = json!(MESSAGE.as_bytes());
        let crash = parse(value.to_string().as_bytes(), 1000).unwrap();
        assert_eq!(crash.frames.len(), 3);
    }

    #[test]
    fn others_and_made_up_entries_are_left_out() {
        assert!(parse(&entry("/usr/bin/knead", 7), 1001).is_none());
        // Written by the user, not by systemd.
        assert!(parse(&entry("/usr/bin/knead", 7), 979).is_none());
        assert!(parse(b"{}", 1000).is_none());
        let mut killed: Value = serde_json::from_slice(&entry("/usr/bin/knead", 7)).unwrap();
        killed["COREDUMP_CODE"] = json!("0");
        assert!(parse(killed.to_string().as_bytes(), 1000).is_none());
    }

    #[test]
    fn a_crash_is_stored_once_and_only_for_installed_bread_apps() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut crash = |exe: &str, at: u64| {
            record(&store, &tx, parse(&entry(exe, at), 1000).unwrap());
            rx.try_recv().ok().map(|e| (e.event, e.data["app"].clone()))
        };
        let knead = Some(("bread.bug.crash".to_string(), json!("knead")));
        assert_eq!(crash("/usr/local/bin/knead", 100_000), knead);
        // The same one again, as if the app had told breadd first.
        assert_eq!(crash("/usr/local/bin/knead", 101_000), None);
        assert_eq!(crash("/usr/local/bin/knead", 200_000), knead);
        assert_eq!(
            crash("/home/a/.worktrees/x/target/release/knead", 300_000),
            None
        );
        assert_eq!(crash("/usr/bin/epiphany", 300_000), None);
        let shell = Some(("bread.bug.crash".to_string(), json!("shell")));
        assert_eq!(crash("/usr/local/bin/bread-shell", 300_000), shell);
    }

    #[tokio::test]
    async fn what_was_seen_before_is_not_told_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir.path().join("store"));
        // SAFETY: as above.
        let uid = unsafe { libc::getuid() };
        let mut lines = String::new();
        for at in [1000_u64, 900_000] {
            let mut value: Value = serde_json::from_slice(&entry("/usr/bin/knead", at)).unwrap();
            value["COREDUMP_UID"] = json!(uid.to_string());
            value["_UID"] = json!((uid + 1).to_string());
            lines += &format!("{value}\n");
        }
        std::fs::write(dir.path().join("lines"), lines).unwrap();
        let script = dir.path().join("journalctl");
        let text = format!(
            "#!/bin/sh\ncat '{}'\nexec sleep 30\n",
            dir.path().join("lines").display()
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = store.root().join(SEEN_FILE);
        std::fs::write(&file, "1000").unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (stop, stopped) = watch::channel(false);
        let task = follow(store.clone(), tx, stopped, script);
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert_eq!(event.unwrap().unwrap().data["t"], 900_000);
        assert_eq!(seen(&file), Some(900_000));
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(rx.try_recv().is_err());
    }
}
