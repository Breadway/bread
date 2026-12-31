use super::*;
use crate::config::BugConfig;
use crate::store::Store;

const BID: &str = "3f2a9c1de4b5a6978081726354453423a1b2c3d4";

#[test]
fn reopened_store_markers_and_report_notes_remain_distinct() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
        store
            .append_log("clip", "info", "remote 203.0.113.42", 10)
            .unwrap();
    }
    {
        let store = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
        store
            .append_log("clip", "info", "remote 198.51.100.8", 11)
            .unwrap();
    }
    let mut options = opts(dir.path());
    options.notes =
        Some("remote 192.0.2.9 https://bob:<SECRET>@example.com/x?account=alice".into());
    let prepared = build(&options).unwrap();
    assert_eq!(prepared.report.logs.len(), 2);
    assert_eq!(prepared.report.logs[0].msg, "remote <IP:1>");
    assert_eq!(prepared.report.logs[1].msg, "remote <IP:2>");
    let notes = prepared.report.notes.as_ref().unwrap();
    assert_eq!(notes, "remote <IP:3> https://<CRED>@example.com/x?<QUERY>");
    for secret in ["203.0.113.42", "198.51.100.8", "192.0.2.9", "bob", "alice"] {
        assert!(!String::from_utf8_lossy(&prepared.bytes).contains(secret));
    }
    assert!(prepared.verify());
}

fn ctx() -> ScrubContext {
    ScrubContext {
        home: Some("/home/alicesmith".into()),
        username: Some("alicesmith".into()),
        hostname: Some("thinkbox-9".into()),
        extra_literals: vec!["Alice Smith".into()],
    }
}

fn seeded_store(dir: &Path) -> Store {
    let s = Store::open(dir, &BugConfig::default(), ctx()).unwrap();
    s.append_log(
        "clip",
        "info",
        "copied url https://x.example/p?token=abc from 203.0.113.42",
        10,
    )
    .unwrap();
    s.append_log("clip", "error", "failed for mail@example.org", 11)
        .unwrap();
    s.append_log(DAEMON_APP, "warn", "adapter flapped for alicesmith", 12)
        .unwrap();
    s.append_log(DAEMON_APP, "info", "boring info line", 13)
        .unwrap();
    s.append_event(
        "clip",
        "bread.window.opened",
        &serde_json::json!({"title": "Inbox - Gmail"}),
        14,
    )
    .unwrap();
    let mut m = Marker::new(MarkerKind::Panic, 20);
    m.app_version = Some("0.3.1".into());
    m.build_id = Some(BID.into());
    m.message = Some("boom at /home/alicesmith/p/src/lib.rs:4".into());
    m.frames = vec![Frame {
        module: Some("/home/alicesmith/.local/bin/breadclip".into()),
        offset: Some(4660),
        build_id: Some(BID.into()),
        symbol: None,
    }];
    s.record_marker("clip", m).unwrap();
    s
}

fn opts(dir: &Path) -> BuildOptions {
    let mut o = BuildOptions::new("clip", ReportType::Crash);
    o.store_root = dir.to_path_buf();
    o.socket = dir.join("no.sock");
    o.scrub = ctx();
    o.include_journal = false;
    o.now_unix = 1_000;
    o
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn report_contains_expected_sections_and_no_seeded_pii() {
    let dir = tempfile::tempdir().unwrap();
    let _s = seeded_store(dir.path());
    let mut o = opts(dir.path());
    o.notes = Some("it broke when Alice Smith pasted mail@example.org".into());
    let p = build(&o).unwrap();
    let text = String::from_utf8(p.bytes.clone()).unwrap();
    for seed in [
        "alicesmith",
        "thinkbox-9",
        "Alice Smith",
        "mail@example.org",
        "203.0.113.42",
        "Gmail",
        "token=abc",
    ] {
        assert!(!text.contains(seed), "{seed:?} leaked:\n{text}");
    }
    assert_eq!(p.report.schema, SCHEMA_VERSION);
    assert_eq!(p.report.app.id, "clip");
    assert_eq!(p.report.logs.len(), 2);
    // only WARN/ERROR daemon lines
    assert_eq!(p.report.daemon_logs.len(), 1);
    assert_eq!(p.report.markers[0].frames[0].build_id.as_deref(), Some(BID));
    assert_eq!(p.report.app.build_id.as_deref(), Some(BID));
    assert!(!p.report.runtime.daemon_running);
    assert!(p.report.redactions.values().sum::<usize>() > 0);
    assert!(p.report.notes.as_deref().unwrap().contains("<REDACTED>"));
}

#[test]
fn stopped_markers_are_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    let mut oldest = Marker::new(MarkerKind::Panic, 10);
    oldest.message = Some("old panic".into());
    s.record_marker("clip", oldest).unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Crash, 20))
        .unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Freeze, 30))
        .unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Recovered, 40))
        .unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Panic, 41))
        .unwrap();
    // A second freeze, then the app ends while still frozen: the newest
    // marker is a store-only stop. An unfiltered last-five selection would
    // spend a slot on it and push the crash at t=20 out of the report.
    s.record_marker("clip", Marker::new(MarkerKind::Freeze, 50))
        .unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Stopped, 60))
        .unwrap();

    let p = build(&opts(dir.path())).unwrap();
    let kinds: Vec<_> = p.report.markers.iter().map(|m| m.kind).collect();
    assert_eq!(
        kinds,
        [
            MarkerKind::Crash,
            MarkerKind::Freeze,
            MarkerKind::Recovered,
            MarkerKind::Panic,
            MarkerKind::Freeze,
        ]
    );
    let times: Vec<_> = p.report.markers.iter().map(|m| m.t).collect();
    assert_eq!(times, [20, 30, 40, 41, 50]);
    assert!(p
        .report
        .markers
        .iter()
        .all(|m| m.kind != MarkerKind::Stopped));
    // No other section of the serialized report may carry the kind either.
    let text = String::from_utf8(p.bytes).unwrap();
    assert!(!text.contains("stopped"), "{text}");
}

#[test]
fn bytes_hash_verify_and_save_match() {
    let dir = tempfile::tempdir().unwrap();
    let _s = seeded_store(dir.path());
    let p = build(&opts(dir.path())).unwrap();
    assert!(p.verify());
    let out = dir.path().join("report.json");
    p.save(&out).unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), p.bytes);
    #[cfg(unix)]
    assert_eq!(mode_of(&out), 0o600);
    let parsed: Report = serde_json::from_slice(&p.bytes).unwrap();
    assert_eq!(parsed, p.report);
    let mut tampered = p.clone();
    tampered.bytes.push(b' ');
    assert!(!tampered.verify());
}

#[cfg(unix)]
#[test]
fn save_of_a_fresh_path_is_private() {
    let dir = tempfile::tempdir().unwrap();
    let _s = seeded_store(dir.path());
    let p = build(&opts(dir.path())).unwrap();
    let out = dir.path().join("fresh.json");
    p.save(&out).unwrap();
    assert_eq!(mode_of(&out), 0o600);
    assert_eq!(std::fs::read(&out).unwrap(), p.bytes);
}

#[cfg(unix)]
#[test]
fn save_tightens_an_existing_files_mode_and_leaves_no_temp_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let _s = seeded_store(dir.path());
    let p = build(&opts(dir.path())).unwrap();
    let out = dir.path().join("existing.json");
    std::fs::write(&out, b"stale report\n").unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(mode_of(&out), 0o644);

    p.save(&out).unwrap();

    assert_eq!(mode_of(&out), 0o600);
    assert_eq!(std::fs::read(&out).unwrap(), p.bytes);
    let leftovers: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
}

#[test]
fn two_builds_of_the_same_input_are_identical() {
    let dir = tempfile::tempdir().unwrap();
    let _s = seeded_store(dir.path());
    let a = build(&opts(dir.path())).unwrap();
    let b = build(&opts(dir.path())).unwrap();
    assert_eq!(a.bytes, b.bytes);
    assert_eq!(a.sha256, b.sha256);
}

#[test]
fn long_notes_are_truncated_and_empty_notes_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let _s = seeded_store(dir.path());
    let mut o = opts(dir.path());
    o.notes = Some("é".repeat(MAX_NOTES_BYTES));
    let p = build(&o).unwrap();
    assert!(p.report.notes.unwrap().len() <= MAX_NOTES_BYTES);
    o.notes = Some("   ".into());
    assert!(build(&o).unwrap().report.notes.is_none());
}

#[test]
fn payload_is_trimmed_to_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = BugConfig {
        store: crate::config::StoreLimits {
            max_bytes_per_file: 8 * 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            ..Default::default()
        },
        ..BugConfig::default()
    };
    let s = Store::open(dir.path(), &cfg, ctx()).unwrap();
    for i in 0..3000u64 {
        s.append_log("clip", "info", &format!("{i} {}", "word ".repeat(150)), i)
            .unwrap();
    }
    let mut o = opts(dir.path());
    o.max_logs = 3000;
    let p = build(&o).unwrap();
    assert!(
        p.bytes.len() <= MAX_PAYLOAD_BYTES + 64 * 1024,
        "{}",
        p.bytes.len()
    );
    assert!(!p.report.logs.is_empty());
}

#[test]
fn invalid_app_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(dir.path());
    o.app = "../x".into();
    assert!(build(&o).is_err());
}

#[test]
fn report_type_parsing() {
    assert_eq!("Crash".parse::<ReportType>().unwrap(), ReportType::Crash);
    assert_eq!("wrong".parse::<ReportType>().unwrap(), ReportType::Behavior);
    assert!("nope".parse::<ReportType>().is_err());
}

#[test]
fn picker_orders_problem_apps_first_and_limits_to_installed() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    s.record_marker("pad", Marker::new(MarkerKind::Freeze, 50))
        .unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Panic, 90))
        .unwrap();
    s.record_marker("bar", Marker::new(MarkerKind::Recovered, 99))
        .unwrap();
    s.append_log("search", "info", "x", 1).unwrap();
    let reader = Reader::open(dir.path());
    let installed = [
        InstalledApp {
            id: "bar".into(),
            version: "1".into(),
        },
        InstalledApp {
            id: "clip".into(),
            version: "2".into(),
        },
        InstalledApp {
            id: "pad".into(),
            version: "3".into(),
        },
        InstalledApp {
            id: "lock".into(),
            version: "4".into(),
        },
    ];
    let entries = app_entries(&reader, Some(&installed));
    let order: Vec<_> = entries.iter().map(|e| e.app.as_str()).collect();
    // clip (newest problem), pad, then the rest alphabetically; search is not installed.
    assert_eq!(order, ["clip", "pad", "bar", "lock"]);
    assert_eq!(entries[0].version.as_deref(), Some("2"));
    // Recovered markers are not problems.
    assert!(entries[2].last_problem.is_none());
    // Without bakery state, fall back to apps in the store.
    let fallback: Vec<_> = app_entries(&reader, None)
        .into_iter()
        .map(|e| e.app)
        .collect();
    assert!(fallback.contains(&"search".to_string()));
}

#[test]
fn only_os_id_is_exempt_from_identity_scrubbing() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ScrubContext::default()).unwrap();
    s.append_log("clip", "info", "mybox-7 arch bos kernel v3.14", 1)
        .unwrap();
    let mut o = opts(dir.path());
    o.scrub = ScrubContext {
        hostname: Some("mybox-7".into()),
        username: Some("arch".into()),
        ..ScrubContext::default()
    };
    let p = build(&o).unwrap();
    assert!(
        !p.report.logs[0].msg.contains("mybox-7"),
        "{:?}",
        p.report.logs
    );
    let mut report = p.report.clone();
    report.system.arch = "x86_64".into();
    report.system.os_id = Some("bos".into());
    report.system.kernel = Some("mybox-7 arch".into());
    report.system.os_version = Some("mybox-7".into());
    report
        .runtime
        .adapters
        .insert("adapter".into(), "arch".into());
    super::scrub_report(&mut report, &o.scrub).unwrap();
    assert_eq!(report.system.os_id.as_deref(), Some("bos"));
    assert!(!report.system.kernel.as_deref().unwrap().contains("mybox-7"));
    assert!(!report.system.kernel.as_deref().unwrap().contains("arch"));
    assert!(!report
        .system
        .os_version
        .as_deref()
        .unwrap()
        .contains("mybox-7"));
    let runtime = serde_json::to_string(&report.runtime).unwrap();
    assert!(!runtime.contains("arch"));
}

#[test]
fn os_id_cannot_exempt_a_matching_real_username_or_hostname() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = opts(dir.path());
    opts.scrub = ScrubContext {
        username: Some("arch".into()),
        hostname: Some("bos".into()),
        ..ScrubContext::default()
    };
    let mut report = build(&opts).unwrap().report;
    report.system.os_id = Some("arch".into());
    report.system.arch = "x86_64".into();
    report.notes = Some("arch logged in on bos".into());
    super::scrub_report(&mut report, &opts.scrub).unwrap();
    assert_ne!(report.system.os_id.as_deref(), Some("arch"));
    assert!(!report.notes.as_deref().unwrap().contains("arch"));
    assert!(!report.notes.as_deref().unwrap().contains("bos"));
    assert_eq!(report.system.arch, "x86_64");

    let mut report = build(&opts).unwrap().report;
    report.system.os_id = Some("bos".into());
    report.system.arch = "x86_64".into();
    super::scrub_report(&mut report, &opts.scrub).unwrap();
    assert_ne!(report.system.os_id.as_deref(), Some("bos"));
}

#[test]
fn only_kneads_own_lines_come_from_the_login_log() {
    let log = "\x1b[2m2026-12-30T01:00:00Z\x1b[0m \x1b[33m WARN\x1b[0m \x1b[2mknead::slow\x1b[0m: a frame took 34 ms\n\
        notes.txt opened by some app\n\
        2026-12-30T01:00:01Z  WARN otherapp: private\n\
        thread 'main' panicked at crates/knead/src/state.rs:5:1:\n\
        no such window\n\
        note: run with more\n";
    let lines = knead_lines(log);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].ends_with("knead::slow: a frame took 34 ms"));
    assert_eq!(lines[2], "no such window");
}

#[test]
fn what_sudo_logs_is_left_out() {
    assert!(is_others(
        "u : PWD=/ ; USER=root ; COMMAND=/usr/bin/tailscale up --auth-key=x"
    ));
    assert!(is_others(
        "pam_unix(sudo:session): session opened for user root"
    ));
    assert!(!is_others("connected to home"));
}

#[test]
fn what_sudo_logs_is_left_out_of_both_stored_logs() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    for app in ["clip", DAEMON_APP] {
        for (t, line) in [
            "u : PWD=/ ; USER=root ; COMMAND=/usr/bin/fake-tool login",
            "pam_unix(sudo:auth): conversation failed",
            "its own warning",
        ]
        .into_iter()
        .enumerate()
        {
            s.append_log(app, "warn", line, 10 + t as u64).unwrap();
        }
    }
    let p = build(&opts(dir.path())).unwrap();
    for logs in [&p.report.logs, &p.report.daemon_logs] {
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0].msg, "its own warning");
    }
    let text = String::from_utf8_lossy(&p.bytes);
    assert!(!text.contains("COMMAND=") && !text.contains("pam_unix("));
}

fn worktree_panic(t: u64) -> Marker {
    let bid = "9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b";
    let mut m = Marker::new(MarkerKind::Panic, t);
    m.build_id = Some(bid.into());
    m.frames = vec![
        Frame {
            module: Some(
                "~/.worktrees/breadclip/feature/provider/target/debug/deps/<TOKEN>".into(),
            ),
            offset: Some(4660),
            build_id: Some(bid.into()),
            symbol: None,
        },
        Frame {
            module: Some("/usr/lib/libc.so.6".into()),
            offset: Some(16),
            build_id: Some("772e9a2f0b4c1d3e5f60718293a4b5c6d7e8f901".into()),
            symbol: None,
        },
    ];
    m
}

fn installed_older_panic(t: u64) -> Marker {
    let old = "1111111111111111111111111111111111111111";
    let mut m = Marker::new(MarkerKind::Panic, t);
    m.build_id = Some(old.into());
    m.frames = vec![Frame {
        module: Some("/usr/local/bin/breadclipd".into()),
        offset: Some(4660),
        build_id: Some(old.into()),
        symbol: None,
    }];
    m
}

fn genuine_freeze(t: u64) -> Marker {
    let mut m = Marker::new(MarkerKind::Freeze, t);
    m.process = Some(crate::store::ProcessIdentity {
        start_ticks: 1,
        exe: "/usr/local/bin/breadclipd".into(),
        boot_id: None,
    });
    m
}

#[test]
fn worktree_problem_is_hidden_and_older_genuine_problem_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    s.record_marker("clip", genuine_freeze(10)).unwrap();
    s.record_marker("clip", worktree_panic(20)).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let clip = entries.iter().find(|e| e.app == "clip").unwrap();
    assert_eq!(clip.last_problem, Some((MarkerKind::Freeze, 10)));
}

#[test]
fn worktree_problem_with_no_older_problem_is_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    s.record_marker("clip", worktree_panic(20)).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let clip = entries.iter().find(|e| e.app == "clip").unwrap();
    assert_eq!(clip.last_problem, None);
}

#[test]
fn problem_from_earlier_installed_version_is_still_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    s.record_marker("clip", installed_older_panic(20)).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let clip = entries.iter().find(|e| e.app == "clip").unwrap();
    assert_eq!(clip.last_problem, Some((MarkerKind::Panic, 20)));
}

#[test]
fn problem_without_evidence_or_only_system_frames_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    s.record_marker("clip", Marker::new(MarkerKind::Panic, 20))
        .unwrap();
    let mut system_only = Marker::new(MarkerKind::Panic, 21);
    system_only.build_id = Some("2222222222222222222222222222222222222222".into());
    system_only.frames = vec![Frame {
        module: Some("/usr/lib/libc.so.6".into()),
        offset: Some(16),
        build_id: Some("3333333333333333333333333333333333333333".into()),
        symbol: None,
    }];
    s.record_marker("pad", system_only).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let clip = entries.iter().find(|e| e.app == "clip").unwrap();
    let pad = entries.iter().find(|e| e.app == "pad").unwrap();
    assert_eq!(clip.last_problem, Some((MarkerKind::Panic, 20)));
    assert_eq!(pad.last_problem, Some((MarkerKind::Panic, 21)));
}

#[test]
fn report_keeps_non_installed_marker_but_uses_genuine_one_for_build_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    let mut genuine = Marker::new(MarkerKind::Panic, 20);
    genuine.build_id = Some(BID.into());
    genuine.app_version = Some("0.3.1".into());
    store.record_marker("novel", genuine).unwrap();
    let mut test_marker = worktree_panic(30);
    test_marker.app_version = Some("0.4.0-test".into());
    store.record_marker("novel", test_marker).unwrap();

    let mut o = opts(dir.path());
    o.app = "novel".into();
    let p = build(&o).unwrap();
    assert_eq!(
        p.report.markers.iter().map(|m| m.t).collect::<Vec<_>>(),
        vec![20, 30]
    );
    assert_eq!(p.report.app.build_id.as_deref(), Some(BID));
    assert_eq!(p.report.app.version.as_deref(), Some("0.3.1"));
}

#[test]
fn report_falls_back_to_newest_marker_when_all_are_test_builds() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    let mut older = worktree_panic(20);
    older.app_version = Some("0.4.0-test-old".into());
    store.record_marker("novel", older).unwrap();
    let mut newest = worktree_panic(30);
    newest.app_version = Some("0.4.0-test".into());
    let newest_bid = newest.build_id.clone();
    store.record_marker("novel", newest).unwrap();

    let mut o = opts(dir.path());
    o.app = "novel".into();
    let p = build(&o).unwrap();
    assert_eq!(
        p.report.markers.iter().map(|m| m.t).collect::<Vec<_>>(),
        vec![20, 30]
    );
    assert_eq!(p.report.app.build_id, newest_bid);
    assert_eq!(p.report.app.version.as_deref(), Some("0.4.0-test"));
}

#[test]
fn bare_coredump_program_name_with_matching_build_id_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    let bid = "4444444444444444444444444444444444444444";
    let mut m = Marker::new(MarkerKind::Crash, 20);
    m.build_id = Some(bid.into());
    m.frames = vec![
        Frame {
            module: Some("breadclipd".into()),
            offset: Some(4660),
            build_id: Some(bid.into()),
            symbol: None,
        },
        Frame {
            module: Some("libc.so.6".into()),
            offset: Some(16),
            build_id: None,
            symbol: None,
        },
    ];
    s.record_marker("clip", m).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let clip = entries.iter().find(|e| e.app == "clip").unwrap();
    assert_eq!(clip.last_problem, Some((MarkerKind::Crash, 20)));
}

#[test]
fn bare_coredump_program_name_with_unknown_build_id_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    let mut m = Marker::new(MarkerKind::Crash, 20);
    m.build_id = Some("5555555555555555555555555555555555555555".into());
    m.frames = vec![Frame {
        module: Some("breadclipd".into()),
        offset: Some(4660),
        build_id: None,
        symbol: None,
    }];
    s.record_marker("clip", m).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let clip = entries.iter().find(|e| e.app == "clip").unwrap();
    assert_eq!(clip.last_problem, Some((MarkerKind::Crash, 20)));
}

#[test]
fn bare_coredump_system_libraries_only_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path(), &BugConfig::default(), ctx()).unwrap();
    let mut m = Marker::new(MarkerKind::Crash, 20);
    m.build_id = Some("6666666666666666666666666666666666666666".into());
    m.frames = vec![
        Frame {
            module: Some("libc.so.6".into()),
            offset: Some(16),
            build_id: None,
            symbol: None,
        },
        Frame {
            module: Some("ld-linux-x86-64.so.2".into()),
            offset: Some(16),
            build_id: None,
            symbol: None,
        },
    ];
    s.record_marker("pad", m).unwrap();
    let reader = Reader::open(dir.path());
    let entries = app_entries(&reader, None);
    let pad = entries.iter().find(|e| e.app == "pad").unwrap();
    assert_eq!(pad.last_problem, Some((MarkerKind::Crash, 20)));
}
