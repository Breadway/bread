mod common;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

/// Rewrite a config file the daemon re-reads on `bug.reload` atomically
/// (temp file in the same directory, then rename). A plain `fs::write`
/// truncates in place, so a daemon read landing between truncate and write
/// sees an empty file, which parses as defaults (`excluded_apps = []`) and
/// silently un-excludes the app under test. Same convention as
/// `BugConfig::save_to`.
fn write_config_atomically(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[tokio::test]
async fn ping_and_state_dump_work() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let ping = harness.send_request("ping", json!({})).await?;
    assert_eq!(ping.get("ok").and_then(Value::as_bool), Some(true));

    let health = harness.send_request("health", json!({})).await?;
    assert_eq!(health.get("ok").and_then(Value::as_bool), Some(true));
    assert!(health.get("version").and_then(Value::as_str).is_some());
    assert!(health.get("uptime_ms").and_then(Value::as_u64).is_some());

    let dump = harness.send_request("state.dump", json!({})).await?;
    assert!(dump.get("devices").is_some());
    assert!(dump.get("profile").is_some());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn second_instance_refuses_without_stealing_socket_and_restart_recovers() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    // A second breadd against the same scratch runtime must fail fast with
    // an already running refusal, leave the first daemon bound to the
    // same socket inode and answering ping, and a fresh instance must
    // take over after the first is killed with its stale socket and lock
    // files still in place (BREAD-89).
    let mut harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    let ping = harness.send_request("ping", json!({})).await?;
    assert_eq!(ping.get("ok").and_then(Value::as_bool), Some(true));

    let socket_path = harness.socket_path().to_path_buf();
    let inode_before = fs::metadata(&socket_path)?.ino();
    let runtime_dir = harness._temp.path().join("runtime");
    let config_home = harness._temp.path().join("config");
    let home = harness._temp.path().join("home");

    let stderr_path = harness._temp.path().join("second-instance.stderr");
    let stderr_file = fs::File::create(&stderr_path)?;
    let mut second = Command::new(env!("CARGO_BIN_EXE_breadd"))
        .env_remove("KNEAD_SOCKET")
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = second.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            second.kill()?;
            second.wait()?;
            return Err(anyhow!("second breadd instance did not exit within 15s"));
        }
        sleep(Duration::from_millis(50)).await;
    };
    assert!(
        !status.success(),
        "second instance should refuse to start, got {status}"
    );
    let stderr_text = fs::read_to_string(&stderr_path)?;
    assert!(
        stderr_text.contains("already running"),
        "second instance stderr should explain the refusal, got: {stderr_text}"
    );

    // The first daemon is untouched: same socket inode, still answering.
    assert_eq!(fs::metadata(&socket_path)?.ino(), inode_before);
    let ping = harness.send_request("ping", json!({})).await?;
    assert_eq!(ping.get("ok").and_then(Value::as_bool), Some(true));

    // Restart flow: kill the first instance and leave its stale socket
    // file and lock file behind. A fresh instance must recover on its
    // own, with no manual cleanup.
    harness.child.kill()?;
    harness.child.wait()?;
    assert!(
        socket_path.exists(),
        "stale socket file should remain after the kill"
    );
    harness.child = Command::new(env!("CARGO_BIN_EXE_breadd"))
        .env_remove("KNEAD_SOCKET")
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    harness.wait_until_ready().await?;
    let ping = harness.send_request("ping", json!({})).await?;
    assert_eq!(ping.get("ok").and_then(Value::as_bool), Some(true));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn unknown_method_returns_error() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness.send_request("not.a.real.method", json!({})).await;
    assert!(result.is_err(), "expected error for unknown method");
    let msg = result.err().unwrap().to_string();
    assert!(
        msg.contains("unknown method"),
        "expected 'unknown method', got: {msg}"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn profile_activate_updates_state() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness
        .send_request("profile.activate", json!({"name": "battery"}))
        .await?;
    assert_eq!(
        result.get("active").and_then(Value::as_str),
        Some("battery")
    );

    let dump = harness.send_request("state.dump", json!({})).await?;
    assert_eq!(
        dump.get("profile")
            .and_then(|v| v.get("active"))
            .and_then(Value::as_str),
        Some("battery")
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn profile_activate_without_name_errors() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness.send_request("profile.activate", json!({})).await;
    assert!(result.is_err());
    let msg = result.err().unwrap().to_string();
    assert!(msg.contains("missing profile name"), "got: {msg}");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_event_errors() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness.send_request("emit", json!({})).await;
    assert!(result.is_err());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_rejects_adapter_owned_event_name() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // A no-`source` emit must not be able to impersonate a real adapter
    // event by event name alone: "power" is a reserved, adapter-owned
    // domain (see `bread_shared::apps::RESERVED_DOMAINS`).
    let result = harness
        .send_request(
            "emit",
            json!({ "event": "bread.power.ac.connected", "data": { "ac_connected": true } }),
        )
        .await;
    assert!(
        result.is_err(),
        "manual emit must not be able to claim an adapter-owned event name"
    );
    let msg = result.err().unwrap().to_string();
    assert!(msg.contains("reserved"), "got: {msg}");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_rejects_every_adapter_owned_domain() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // Every namespace a real adapter (or the daemon itself) publishes
    // under must be closed to the unsourced emit path, not just "power".
    for event in [
        "bread.power.ac.connected",
        "bread.network.connected",
        "bread.device.connected",
        "bread.bluetooth.device.paired",
        "bread.hyprland.event",
        "bread.workspace.changed",
        "bread.monitor.connected",
        "bread.window.opened",
        "bread.system.startup",
    ] {
        let result = harness
            .send_request("emit", json!({ "event": event, "data": {} }))
            .await;
        assert!(
            result.is_err(),
            "expected '{event}' to be rejected on the unsourced emit path"
        );
    }

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_still_allows_custom_event_names() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // The documented `bread emit <custom-name>` debug use case (testing Lua
    // handlers without unplugging cables) must keep working for any event
    // name that isn't a reserved, adapter-owned domain.
    let result = harness
        .send_request(
            "emit",
            json!({ "event": "bread.mymodule.custom_thing", "data": { "n": 1 } }),
        )
        .await;
    assert!(result.is_ok(), "custom event name must still be emittable");
    assert_eq!(
        result.unwrap().get("emitted").and_then(Value::as_bool),
        Some(true)
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_is_tagged_manual_not_system() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-manual",
        "method": "events.subscribe",
        "params": { "filter": "bread.mymodule.*" }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;

    let mut reader = BufReader::new(read_half).lines();
    timeout(Duration::from_secs(5), reader.next_line())
        .await
        .map_err(|_| anyhow!("timed out waiting for subscribe ack"))??
        .ok_or_else(|| anyhow!("missing subscribe ack"))?;

    // The subscribe ack is written to the client before the server task
    // actually registers on the broadcast channel (see `handle_connection`'s
    // "events.subscribe" arm: ack first, `stream_events`/`event_tx.subscribe()`
    // second). A brief settle delay avoids racing that registration under
    // full-suite parallel load, same as the settle delay already used in
    // `workflow_reaches_done_via_wait_any_happy_path` above for the same
    // class of subscribe-then-fire race.
    sleep(Duration::from_millis(100)).await;

    harness
        .send_request(
            "emit",
            json!({ "event": "bread.mymodule.poked", "data": {} }),
        )
        .await?;

    // Bounded by an explicit timeout (not just the `Instant`-deadline-checked
    // loop used elsewhere in this file) so a real regression here fails the
    // test in 5s instead of hanging this test binary, and therefore the
    // whole `cargo test --workspace` run, forever.
    let event = timeout(Duration::from_secs(5), async {
        loop {
            let line = reader
                .next_line()
                .await?
                .ok_or_else(|| anyhow!("event stream closed before match"))?;
            let event: Value = serde_json::from_str(&line)?;
            if event.get("event").and_then(Value::as_str) == Some("bread.mymodule.poked") {
                return Ok::<Value, anyhow::Error>(event);
            }
        }
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for bread.mymodule.poked on the stream"))??;
    // A wire-triggered no-source emit must never be indistinguishable from
    // a daemon-internal `System` event (e.g. `bread.system.startup`,
    // `bread.profile.activated`): it must carry the distinct `Manual` tag.
    assert_eq!(
        event.get("source").and_then(Value::as_str),
        Some("manual"),
        "no-source emit must be tagged 'manual', not 'system': {event:?}"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_internal_source_is_rejected() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // "power" is a real internal AdapterSource: a socket client must not be
    // able to spoof it via sourced emit.
    let result = harness
        .send_request(
            "emit",
            json!({ "source": "power", "kind": "ac.connected", "data": {} }),
        )
        .await;
    assert!(
        result.is_err(),
        "spoofing an internal source must be rejected"
    );
    let msg = result.err().unwrap().to_string();
    assert!(msg.contains("not externally injectable"), "got: {msg}");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_unregistered_app_source_is_rejected() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness
        .send_request(
            "emit",
            json!({ "source": "notanapp", "kind": "bread.notanapp.thing", "data": {} }),
        )
        .await;
    assert!(result.is_err(), "unregistered app id must be rejected");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_known_app_source_routes_through_normalizer() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-app",
        "method": "events.subscribe",
        "params": { "filter": "bread.clip.**" }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;

    let mut reader = BufReader::new(read_half).lines();
    timeout(Duration::from_secs(5), reader.next_line())
        .await
        .map_err(|_| anyhow!("timed out waiting for subscribe ack"))??
        .ok_or_else(|| anyhow!("missing subscribe ack"))?;

    harness
        .send_request(
            "emit",
            json!({
                "source": "clip",
                "kind": "bread.clip.copied",
                "data": { "kind": "url", "len": 42 }
            }),
        )
        .await?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received: Option<Value> = None;
    while Instant::now() < deadline {
        let Some(line) = timeout(Duration::from_secs(5), reader.next_line())
            .await
            .map_err(|_| anyhow!("timed out waiting for bread.clip.copied"))??
        else {
            break;
        };
        let event: Value = serde_json::from_str(&line)?;
        if event.get("event").and_then(Value::as_str) == Some("bread.clip.copied") {
            received = Some(event);
            break;
        }
    }

    let event = received.expect("did not receive bread.clip.copied on the stream");
    assert_eq!(
        event
            .get("source")
            .and_then(|s| s.get("app"))
            .and_then(Value::as_str),
        Some("clip")
    );
    assert_eq!(
        event.get("data").and_then(|d| d.get("len")),
        Some(&json!(42))
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_app_source_rejects_wrong_namespace() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // "clip" is a registered app id, but the event name belongs to "pad":
    // an app may only publish within its own namespace segment.
    let result = harness
        .send_request(
            "emit",
            json!({
                "source": "clip",
                "kind": "bread.pad.reminder.due",
                "data": {}
            }),
        )
        .await;
    assert!(
        result.is_err(),
        "cross-app namespace claim must be rejected"
    );
    let msg = result.err().unwrap().to_string();
    assert!(msg.contains("namespace"), "got: {msg}");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_allows_well_formed_command_event() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // Unsourced `bread-emit bread.command.clip.clear` is the documented
    // command-bus path: `command` is reserved so it cannot be an app id,
    // but a well-formed command to a known app must still go through.
    let result = harness
        .send_request(
            "emit",
            json!({ "event": "bread.command.clip.clear", "data": {} }),
        )
        .await;
    assert!(
        result.is_ok(),
        "unsourced well-formed command event must be accepted: {result:?}"
    );
    assert_eq!(
        result.unwrap().get("emitted").and_then(Value::as_bool),
        Some(true)
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_rejects_command_to_non_app() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // `power` is reserved and is not a known app: this must not sneak
    // through the command-bus exception.
    let result = harness
        .send_request(
            "emit",
            json!({ "event": "bread.command.power.off", "data": {} }),
        )
        .await;
    assert!(
        result.is_err(),
        "command to a reserved/non-app target must be rejected"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_without_source_still_rejects_hyprland_namespace() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness
        .send_request(
            "emit",
            json!({ "event": "bread.hyprland.workspace.changed", "data": {} }),
        )
        .await;
    assert!(
        result.is_err(),
        "unsourced emit must still reject adapter-owned hyprland events"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_app_source_allows_command_to_another_app() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // An app may publish a command addressed to a different known app.
    let result = harness
        .send_request(
            "emit",
            json!({
                "source": "cast",
                "kind": "bread.command.clip.clear",
                "data": {}
            }),
        )
        .await;
    assert!(
        result.is_ok(),
        "sourced command to another known app must be accepted: {result:?}"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_app_source_still_rejects_foreign_app_namespace() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // `cast` must not be able to publish `bread.clip.*` events: only
    // commands to clip, not clip's own inbound namespace.
    let result = harness
        .send_request(
            "emit",
            json!({
                "source": "cast",
                "kind": "bread.clip.copied",
                "data": {}
            }),
        )
        .await;
    assert!(
        result.is_err(),
        "sourced emit must still reject a foreign app namespace"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn emit_with_phone_app_source_accepts_own_namespace_and_rejects_others() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // breadpair publishes under the phone app id and may receive commands.
    let own = harness
        .send_request(
            "emit",
            json!({
                "source": "phone",
                "kind": "bread.phone.ringing",
                "data": {}
            }),
        )
        .await;
    assert!(
        own.is_ok(),
        "phone app must be able to publish bread.phone.*: {own:?}"
    );

    let command = harness
        .send_request(
            "emit",
            json!({
                "source": "phone",
                "kind": "bread.command.phone.answer",
                "data": {}
            }),
        )
        .await;
    assert!(
        command.is_ok(),
        "phone app must be able to publish bread.command.phone.*: {command:?}"
    );

    let foreign = harness
        .send_request(
            "emit",
            json!({
                "source": "clip",
                "kind": "bread.phone.ringing",
                "data": {}
            }),
        )
        .await;
    assert!(
        foreign.is_err(),
        "another app must still be rejected from bread.phone.*"
    );

    let wrong_namespace = harness
        .send_request(
            "emit",
            json!({
                "source": "phone",
                "kind": "bread.clip.copied",
                "data": {}
            }),
        )
        .await;
    assert!(
        wrong_namespace.is_err(),
        "phone app must still be rejected from another app's namespace"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn state_get_returns_specific_subtree() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let modules = harness
        .send_request("state.get", json!({"key": "modules"}))
        .await?;
    assert!(modules.is_array(), "expected modules to be an array");

    let active = harness
        .send_request("state.get", json!({"key": "profile.active"}))
        .await?;
    assert!(
        active.as_str().is_some(),
        "expected profile.active to be a string, got: {active:?}"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn state_get_missing_key_returns_error() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness
        .send_request("state.get", json!({"key": "does.not.exist"}))
        .await;
    assert!(result.is_err());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn modules_list_returns_array() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness.send_request("modules.list", json!({})).await?;
    assert!(result.is_array());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn subscriptions_list_reports_patterns_and_dispatch_counts() -> Result<()> {
    let harness =
        TestHarness::spawn_with_init("bread.on('bread.custom.probe', function(e) end)\n")?;
    harness.wait_until_ready().await?;

    let subs = harness
        .send_request("subscriptions.list", json!({}))
        .await?;
    let entries = subs.as_array().expect("subscriptions.list is an array");
    let probe = entries
        .iter()
        .find(|entry| entry.get("pattern").and_then(Value::as_str) == Some("bread.custom.probe"))
        .expect("probe subscription is listed");
    assert_eq!(probe.get("kind").and_then(Value::as_str), Some("event"));
    assert_eq!(probe.get("count").and_then(Value::as_u64), Some(0));

    harness
        .send_request("emit", json!({"event": "bread.custom.probe", "data": {}}))
        .await?;
    sleep(Duration::from_millis(150)).await;

    let subs = harness
        .send_request("subscriptions.list", json!({}))
        .await?;
    let probe = subs
        .as_array()
        .expect("subscriptions.list is an array")
        .iter()
        .find(|entry| entry.get("pattern").and_then(Value::as_str) == Some("bread.custom.probe"))
        .cloned()
        .expect("probe subscription is still listed");
    assert!(
        probe.get("count").and_then(Value::as_u64).unwrap_or(0) >= 1,
        "dispatch count should increment, got: {probe:?}"
    );
    assert_eq!(
        probe.get("last_event").and_then(Value::as_str),
        Some("bread.custom.probe")
    );
    assert!(probe.get("last_at").and_then(Value::as_u64).is_some());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn handler_trace_is_opt_in_and_reports_timing() -> Result<()> {
    let harness =
        TestHarness::spawn_with_init("bread.on('bread.custom.traced', function(e) end)\n")?;
    harness.wait_until_ready().await?;

    harness
        .send_request("emit", json!({"event": "bread.custom.traced", "data": {}}))
        .await?;
    sleep(Duration::from_millis(100)).await;

    let traces = harness
        .send_request("events.trace", json!({"since_ms": 600_000}))
        .await?;
    assert!(
        !traces
            .as_array()
            .expect("events.trace is an array")
            .iter()
            .any(|entry| entry.get("event").and_then(Value::as_str) == Some("bread.custom.traced")),
        "tracing is off by default and must record nothing"
    );

    let set = harness
        .send_request("trace.set", json!({"enabled": true}))
        .await?;
    assert_eq!(set.get("enabled").and_then(Value::as_bool), Some(true));

    harness
        .send_request("emit", json!({"event": "bread.custom.traced", "data": {}}))
        .await?;
    sleep(Duration::from_millis(150)).await;

    let traces = harness
        .send_request("events.trace", json!({"since_ms": 600_000}))
        .await?;
    let entry = traces
        .as_array()
        .expect("events.trace is an array")
        .iter()
        .find(|entry| entry.get("event").and_then(Value::as_str) == Some("bread.custom.traced"))
        .cloned()
        .expect("enabled tracing records the handler invocation");
    assert_eq!(
        entry.get("pattern").and_then(Value::as_str),
        Some("bread.custom.traced")
    );
    assert_eq!(entry.get("ok").and_then(Value::as_bool), Some(true));
    assert!(entry.get("event_id").and_then(Value::as_str).is_some());
    assert!(entry.get("duration_us").and_then(Value::as_u64).is_some());

    harness
        .send_request("trace.set", json!({"enabled": false}))
        .await?;
    let traces = harness
        .send_request("events.trace", json!({"since_ms": 600_000}))
        .await?;
    assert!(
        traces
            .as_array()
            .expect("events.trace is an array")
            .is_empty(),
        "disabling tracing should clear the ring"
    );

    harness.shutdown();
    Ok(())
}

// ---------------------------------------------------------------------------
// Capability-scoped module API (Workstream D)
// ---------------------------------------------------------------------------

/// Core regression test from the capability-manifest report: a third-party
/// module whose manifest grants only `state.read` can call
/// `bread.state.get(...)`, but `bread.fs` and `bread.exec` must be
/// genuinely *absent* from the `bread` table it sees: `nil`, not merely
/// permission-denied when called.
///
/// *Since Workstream G*: a module that declares `[[permissions]]` (any,
/// including an explicit empty list; see
/// `explicit_empty_permissions_is_scoped_but_not_flagged_ungated` below)
/// now runs out-of-process in a real `bread-module-host` child instead of
/// in-process with a scoped Lua `_ENV` (see `breadd/src/lua/mod.rs`'s
/// `load_module`): the presence/absence check this test exists for still
/// holds, just enforced by what `bread-module-host`'s own `ModuleHostLua`
/// constructs the `bread` table from (see `bread-module-host/src/
/// lua_env.rs`) instead of `build_scoped_env`. `M.store.set(...)` no
/// longer works as the result-reporting channel here, since an
/// out-of-process module's `bread.module().store` is process-local (not
/// synced back to `breadd`'s `RuntimeState`; a documented gap, see
/// `Documentation.md`'s Workstream G section): `bread.emit(...)` is used
/// instead, which *does* cross the process boundary via the RPC bridge.
#[tokio::test]
async fn scoped_module_sees_only_granted_state_read_permission() -> Result<()> {
    let manifest = r#"
name = "scoped-test"
version = "1.0.0"
description = "test"
author = "test"
source = "test"
installed_at = ""

[[permissions]]
type = "state.read"
path = "monitors"
"#;
    let module_lua = r#"
local M = bread.module({ name = "scoped-test", version = "1.0.0" })

bread.on("test.trigger", function()
    local ok = pcall(bread.state.get, "monitors")
    bread.emit("test.scoped_result", {
        state_get_ok = ok,
        fs_present = bread.fs ~= nil,
        exec_present = bread.exec ~= nil,
        exec_capture_present = bread.exec_capture ~= nil,
        bluetooth_present = bread.bluetooth ~= nil,
        -- Baseline must still work from inside a scoped module.
        json_present = bread.json ~= nil,
        log_present = bread.log ~= nil,
    })
end)

return M
"#;

    let harness = TestHarness::spawn_with_module("scoped-test", Some(manifest), module_lua)?;
    harness.wait_until_ready().await?;
    harness.wait_for_module_loaded("scoped-test").await?;

    let modules = harness
        .send_request("state.get", json!({"key": "modules"}))
        .await?;
    let entry = modules
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|m| m.get("name").and_then(Value::as_str) == Some("scoped-test"))
        })
        .cloned()
        .ok_or_else(|| anyhow!("scoped-test module not found in modules state; dump: {modules}"))?;

    assert_eq!(
        entry.get("status").and_then(Value::as_str),
        Some("loaded"),
        "module failed to load: {entry}"
    );
    assert_eq!(
        entry.get("ungated"),
        Some(&json!(false)),
        "a module with a manifest that declares permissions must not be flagged ungated"
    );

    let store = harness
        .trigger_and_await_result("test.scoped_result")
        .await?;
    assert_eq!(store.get("state_get_ok"), Some(&json!(true)));
    assert_eq!(
        store.get("fs_present"),
        Some(&json!(false)),
        "bread.fs must be absent (nil) without an fs.read/fs.write permission"
    );
    assert_eq!(
        store.get("exec_present"),
        Some(&json!(false)),
        "bread.exec must be absent (nil) without an exec permission"
    );
    assert_eq!(store.get("exec_capture_present"), Some(&json!(false)));
    assert_eq!(store.get("bluetooth_present"), Some(&json!(false)));
    assert_eq!(
        store.get("json_present"),
        Some(&json!(true)),
        "baseline bread.json must still be present"
    );
    assert_eq!(
        store.get("log_present"),
        Some(&json!(true)),
        "baseline bread.log must still be present"
    );

    harness.shutdown();
    Ok(())
}

/// A third-party module installed with no `bread.module.toml` manifest at
/// all (the pre-existing/legacy case) keeps full, unscoped `bread.*`
/// access, but is surfaced as `ungated` in module status, which is exactly
/// what `bread doctor` reads to print its "no permissions declared"
/// warning.
#[tokio::test]
async fn module_with_no_manifest_keeps_full_access_but_is_flagged_ungated() -> Result<()> {
    let module_lua = r#"
local M = bread.module({ name = "legacy-test", version = "1.0.0" })

function M.on_load()
    M.store.set("fs_present", bread.fs ~= nil)
    M.store.set("exec_present", bread.exec ~= nil)
    M.store.set("bluetooth_present", bread.bluetooth ~= nil)
end

return M
"#;

    let harness = TestHarness::spawn_with_module("legacy-test", None, module_lua)?;
    harness.wait_until_ready().await?;
    // `wait_until_ready` only proves the IPC socket is accepting
    // connections: module loading runs concurrently on the Lua engine's
    // own thread (see `lua::spawn_runtime`), so without this the check
    // below races module load completion even for an in-process module.
    // Usually fast enough not to matter, but flaky under this suite's
    // heavier concurrent process load (see Workstream G's
    // `module_host_sandbox.rs` tests, which run real sandboxed child
    // processes alongside this one).
    harness.wait_for_module_loaded("legacy-test").await?;

    let modules = harness
        .send_request("state.get", json!({"key": "modules"}))
        .await?;
    let entry = modules
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|m| m.get("name").and_then(Value::as_str) == Some("legacy-test"))
        })
        .cloned()
        .ok_or_else(|| anyhow!("legacy-test module not found in modules state; dump: {modules}"))?;

    assert_eq!(
        entry.get("status").and_then(Value::as_str),
        Some("loaded"),
        "module failed to load: {entry}"
    );

    let store = entry
        .get("store")
        .ok_or_else(|| anyhow!("no store on module status: {entry}"))?;
    assert_eq!(
        store.get("fs_present"),
        Some(&json!(true)),
        "no manifest declared -> backward compat full access, bread.fs must be present"
    );
    assert_eq!(store.get("exec_present"), Some(&json!(true)));
    assert_eq!(store.get("bluetooth_present"), Some(&json!(true)));

    assert_eq!(
        entry.get("ungated"),
        Some(&json!(true)),
        "a module with no permissions manifest must be flagged ungated for `bread doctor`"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn in_process_module_store_supports_read_your_writes_on_startup_and_reload() -> Result<()> {
    let module_lua = r#"
local M = bread.module({ name = "store-rw-test", version = "1.0.0" })
function M.on_load()
    M.store.set("value", 41)
    assert(M.store.get("value") == 41, "read your write lost during on_load")
    M.store.set("value", 42)
    assert(M.store.get("value") == 42, "repeated write did not replace staged value")
    M.store.set("other", "isolated")
    assert(M.store.get("other") == "isolated")
end
return M
"#;
    let harness = TestHarness::spawn_with_module("store-rw-test", None, module_lua)?;
    harness.wait_until_ready().await?;
    harness.wait_for_module_loaded("store-rw-test").await?;

    let modules = harness.send_request("modules.list", json!({})).await?;
    let entry = modules
        .as_array()
        .and_then(|modules| {
            modules
                .iter()
                .find(|m| m.get("name").and_then(Value::as_str) == Some("store-rw-test"))
        })
        .ok_or_else(|| anyhow!("module missing after startup: {modules}"))?;
    assert_eq!(entry["status"], "loaded");
    assert_eq!(entry["store"]["value"], 42);
    assert_eq!(entry["store"]["other"], "isolated");

    let reload = harness.send_request("modules.reload", json!({})).await?;
    assert_eq!(reload["ok"], true);
    let entry = reload["modules"]
        .as_array()
        .and_then(|modules| {
            modules
                .iter()
                .find(|m| m.get("name").and_then(Value::as_str) == Some("store-rw-test"))
        })
        .ok_or_else(|| anyhow!("module missing after reload: {reload}"))?;
    assert_eq!(entry["status"], "loaded");
    assert_eq!(entry["store"]["value"], 42);
    assert_eq!(entry["store"]["other"], "isolated");
    harness.shutdown();
    Ok(())
}

/// Regression test for BREAD-77: a store value written by an event handler
/// after startup must still be visible to the reloaded instance's `on_load`
/// after `modules.reload`, and must still be present in module state after
/// the reload. The test above cannot catch the loss because its `on_load`
/// rewrites the same keys on every load.
#[tokio::test]
async fn in_process_module_store_survives_hot_reload_into_on_load() -> Result<()> {
    let module_lua = r#"
local M = bread.module({ name = "store-reload-test", version = "1.0.0" })
function M.on_load()
    local seen = M.store.get("presence")
    if seen ~= nil then
        M.store.set("presence_seen_on_load", seen)
    end
end
bread.on("test.trigger", function(event)
    local state = event.data and event.data.state or "present"
    M.store.set("presence", state)
end)
return M
"#;
    let harness = TestHarness::spawn_with_module("store-reload-test", None, module_lua)?;
    harness.wait_until_ready().await?;
    harness.wait_for_module_loaded("store-reload-test").await?;

    harness
        .send_request(
            "emit",
            json!({ "event": "test.trigger", "data": { "state": "present" } }),
        )
        .await?;

    // Event dispatch is asynchronous: poll module state until the handler
    // write is visible, then prove `on_load` has not run since (the seen
    // key only appears when a later `on_load` reads the stored value).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let modules = harness
            .send_request("state.get", json!({"key": "modules"}))
            .await?;
        let entry = modules
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("name").and_then(Value::as_str) == Some("store-reload-test"))
            })
            .cloned()
            .ok_or_else(|| anyhow!("store-reload-test module missing: {modules}"))?;
        if entry["store"]["presence"] == json!("present") {
            assert!(
                entry["store"].get("presence_seen_on_load").is_none(),
                "on_load must not have observed presence before any reload: {entry}"
            );
            break;
        }
        if Instant::now() >= deadline {
            anyhow::bail!("store write from event handler never became visible: {entry}");
        }
        sleep(Duration::from_millis(100)).await;
    }

    let reload = harness.send_request("modules.reload", json!({})).await?;
    assert_eq!(reload["ok"], true);
    let entry = reload["modules"]
        .as_array()
        .and_then(|modules| {
            modules
                .iter()
                .find(|m| m.get("name").and_then(Value::as_str) == Some("store-reload-test"))
        })
        .ok_or_else(|| anyhow!("module missing after reload: {reload}"))?;
    assert_eq!(entry["status"], "loaded");
    assert_eq!(
        entry["store"]["presence"],
        json!("present"),
        "store value written before reload was lost: {entry}"
    );
    assert_eq!(
        entry["store"]["presence_seen_on_load"],
        json!("present"),
        "reloaded on_load did not observe the pre-reload store value: {entry}"
    );
    harness.shutdown();
    Ok(())
}

/// An explicit `permissions = []` (present but empty) is a deliberate
/// "baseline only" declaration, distinct from no manifest at all: it must
/// scope the module down for real (no fs/exec/etc.) but must *not* trip the
/// `ungated` doctor warning, since the author made a conscious choice.
///
/// *Since Workstream G*: `Some(vec![])` also opts this module into the
/// out-of-process sandboxed path (same as any other declared
/// `[[permissions]]`), and, as in the test above, results come back via
/// `bread.emit` on a `test.trigger` handler rather than `M.store`. See that
/// test's doc comment for the full explanation.
#[tokio::test]
async fn explicit_empty_permissions_is_scoped_but_not_flagged_ungated() -> Result<()> {
    let manifest = r#"
name = "empty-perms-test"
version = "1.0.0"
description = "test"
author = "test"
source = "test"
installed_at = ""
permissions = []
"#;
    let module_lua = r#"
local M = bread.module({ name = "empty-perms-test", version = "1.0.0" })

bread.on("test.trigger", function()
    bread.emit("test.empty_perms_result", {
        fs_present = bread.fs ~= nil,
        state_present = bread.state ~= nil,
    })
end)

return M
"#;

    let harness = TestHarness::spawn_with_module("empty-perms-test", Some(manifest), module_lua)?;
    harness.wait_until_ready().await?;
    harness.wait_for_module_loaded("empty-perms-test").await?;

    let modules = harness
        .send_request("state.get", json!({"key": "modules"}))
        .await?;
    let entry = modules
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|m| m.get("name").and_then(Value::as_str) == Some("empty-perms-test"))
        })
        .cloned()
        .ok_or_else(|| {
            anyhow!("empty-perms-test module not found in modules state; dump: {modules}")
        })?;

    assert_eq!(entry.get("status").and_then(Value::as_str), Some("loaded"));
    assert_eq!(
        entry.get("ungated"),
        Some(&json!(false)),
        "an explicit empty permissions list is a deliberate declaration, not 'undeclared'"
    );

    let store = harness
        .trigger_and_await_result("test.empty_perms_result")
        .await?;
    assert_eq!(store.get("fs_present"), Some(&json!(false)));
    assert_eq!(store.get("state_present"), Some(&json!(false)));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn modules_reload_succeeds() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let result = harness.send_request("modules.reload", json!({})).await?;
    assert_eq!(result.get("ok").and_then(Value::as_bool), Some(true));
    assert!(result.get("duration_ms").is_some());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn daemon_survives_repeated_reloads_and_pipeline_resumes() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // Event emitted before any reload. A non-reserved event name: `reload` is
    // an adapter-owned domain, so a manual `emit` of `bread.reload.*` is now
    // rejected by the normalizer (see "Allow well-formed bread.command events
    // on the emit bus"). The name here is incidental: this test only cares
    // that events flow through the pipeline before and after a reload storm.
    harness
        .send_request(
            "emit",
            json!({"event": "bread.reloadtest.before", "data": {}}),
        )
        .await?;

    // Hammer reload: each cycle drops and rebuilds the Lua VM, cancels timers,
    // and re-registers subscriptions. A wedge here (lost Lua thread, deadlocked
    // dispatch, paused-and-never-resumed pipeline) is the regression this guards:
    // the previous suite only checked a single happy-path reload.
    for _ in 0..3 {
        let r = harness.send_request("modules.reload", json!({})).await?;
        assert_eq!(r.get("ok").and_then(Value::as_bool), Some(true));
    }

    // Daemon must still answer control requests after the reload storm.
    let ping = harness.send_request("ping", json!({})).await?;
    assert_eq!(ping.get("ok").and_then(Value::as_bool), Some(true));
    let health = harness.send_request("health", json!({})).await?;
    assert_eq!(health.get("ok").and_then(Value::as_bool), Some(true));

    // The pipeline must have resumed: an event emitted *after* the reloads
    // still flows through normalization into the replay buffer.
    harness
        .send_request(
            "emit",
            json!({"event": "bread.reloadtest.after", "data": {}}),
        )
        .await?;
    sleep(Duration::from_millis(100)).await;

    let replay = harness
        .send_request("events.replay", json!({"since_ms": 30_000}))
        .await?;
    let names: Vec<&str> = replay
        .as_array()
        .expect("replay result should be array")
        .iter()
        .filter_map(|e| e.get("event").and_then(Value::as_str))
        .collect();
    assert!(
        names.contains(&"bread.reloadtest.after"),
        "event pipeline did not resume after reload; got {names:?}"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn events_replay_returns_buffered_events() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    // Emit a couple of events.
    harness
        .send_request("emit", json!({"event": "bread.replay.a", "data": {}}))
        .await?;
    harness
        .send_request("emit", json!({"event": "bread.replay.b", "data": {}}))
        .await?;

    // Small delay so the events make it into the buffer.
    sleep(Duration::from_millis(100)).await;

    let result = harness
        .send_request("events.replay", json!({"since_ms": 10_000}))
        .await?;
    let arr = result.as_array().expect("replay result should be array");
    let names: Vec<&str> = arr
        .iter()
        .filter_map(|e| e.get("event").and_then(Value::as_str))
        .collect();
    assert!(names.contains(&"bread.replay.a"));
    assert!(names.contains(&"bread.replay.b"));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn event_stream_filter_excludes_non_matching_events() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-x",
        "method": "events.subscribe",
        "params": {
            "filter": "bread.match.*"
        }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;

    let mut reader = BufReader::new(read_half).lines();
    // Consume the ack line.
    common::next_line_bounded(&mut reader, "subscribe ack", Duration::from_secs(5)).await?;

    // Emit one matching and one non-matching event.
    harness
        .send_request("emit", json!({"event": "bread.nomatch.x", "data": {}}))
        .await?;
    harness
        .send_request("emit", json!({"event": "bread.match.yes", "data": {}}))
        .await?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut matched = false;
    while Instant::now() < deadline {
        let Some(line) =
            common::next_line_bounded(&mut reader, "matching event", Duration::from_secs(5))
                .await?
        else {
            break;
        };
        let event: Value = serde_json::from_str(&line)?;
        let name = event.get("event").and_then(Value::as_str).unwrap_or("");
        assert!(
            !name.starts_with("bread.nomatch"),
            "filter let through non-matching event: {name}"
        );
        if name == "bread.match.yes" {
            matched = true;
            break;
        }
    }
    assert!(matched, "did not receive matching event through filter");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn multiple_concurrent_clients_each_get_response() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    let socket = harness.socket_path().to_path_buf();

    let mut handles = Vec::new();
    for i in 0..8 {
        let socket = socket.clone();
        handles.push(tokio::spawn(async move {
            let stream = UnixStream::connect(&socket).await?;
            let (read_half, mut write_half) = stream.into_split();
            let req = json!({"id": i.to_string(), "method": "ping", "params": {}});
            write_half
                .write_all(format!("{}\n", serde_json::to_string(&req)?).as_bytes())
                .await?;
            let mut lines = BufReader::new(read_half).lines();
            let line = common::next_line_bounded(
                &mut lines,
                "concurrent ping response",
                Duration::from_secs(60),
            )
            .await?
            .ok_or_else(|| anyhow!("eof"))?;
            let parsed: Value = serde_json::from_str(&line)?;
            assert_eq!(
                parsed.get("id").and_then(Value::as_str),
                Some(i.to_string().as_str())
            );
            Ok::<(), anyhow::Error>(())
        }));
    }
    for h in handles {
        h.await??;
    }

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn events_stream_receives_emitted_events() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-1",
        "method": "events.subscribe",
        "params": {
            // "system" is a reserved, adapter/daemon-owned domain (see
            // `emit_without_source_rejects_reserved_domain` below): a
            // manual emit can no longer use it, so this test's custom
            // event lives under "custom" instead, same as it always did
            // for "match"/"nomatch"/"replay"/etc. elsewhere in this file.
            "filter": "bread.custom.*"
        }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;

    let mut reader = BufReader::new(read_half).lines();

    let ack = common::next_line_bounded(&mut reader, "subscribe ack", Duration::from_secs(5))
        .await?
        .ok_or_else(|| anyhow!("missing subscribe ack"))?;
    let ack_json: Value = serde_json::from_str(&ack)?;
    assert_eq!(
        ack_json
            .get("result")
            .and_then(|v| v.get("subscribed"))
            .and_then(Value::as_bool),
        Some(true)
    );

    harness
        .send_request(
            "emit",
            json!({
                "event": "bread.custom.test",
                "data": { "ok": true }
            }),
        )
        .await?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got = false;
    while Instant::now() < deadline {
        let Some(line) =
            common::next_line_bounded(&mut reader, "event stream", Duration::from_secs(5)).await?
        else {
            break;
        };
        let event: Value = serde_json::from_str(&line)?;
        if event.get("event").and_then(Value::as_str) == Some("bread.custom.test") {
            got = true;
            break;
        }
    }

    assert!(got, "did not receive emitted event on stream");
    harness.shutdown();
    Ok(())
}

/// A chain of 3 handlers, each reacting to the previous one's emitted event
/// entirely inside the Lua runtime (no test-side pumping between links):
/// module A handles the external trigger and emits X, module B subscribes
/// to X and emits Y, module C subscribes to Y and emits Z. This exercises
/// the "current dispatch id" mechanism in `breadd::lua::LuaEngine` end to
/// end: `caused_by` must thread through every hop of the chain, not just a
/// single emit.
#[tokio::test]
async fn event_causality_chain_threads_caused_by_across_handlers() -> Result<()> {
    let harness = TestHarness::spawn_with_init(
        r#"
        -- module A: reacts to the external trigger, emits X
        bread.on("bread.chain.trigger", function(event)
            bread.emit("bread.chain.x", {})
        end)

        -- module B: reacts to X, emits Y
        bread.on("bread.chain.x", function(event)
            bread.emit("bread.chain.y", {})
        end)

        -- module C: reacts to Y, emits Z
        bread.on("bread.chain.y", function(event)
            bread.emit("bread.chain.z", {})
        end)
        "#,
    )?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-chain",
        "method": "events.subscribe",
        "params": { "filter": "bread.chain.*" }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;

    let mut reader = BufReader::new(read_half).lines();
    let ack = common::next_line_bounded(&mut reader, "subscribe ack", Duration::from_secs(5))
        .await?
        .ok_or_else(|| anyhow!("missing subscribe ack"))?;
    let ack_json: Value = serde_json::from_str(&ack)?;
    assert_eq!(
        ack_json
            .get("result")
            .and_then(|v| v.get("subscribed"))
            .and_then(Value::as_bool),
        Some(true)
    );

    // The trigger itself comes in over IPC's unsourced `emit`, outside any
    // Lua handler: its `caused_by` must be None. Everything downstream
    // (X, Y, Z) is emitted by `bread.emit()` from inside a running handler.
    harness
        .send_request(
            "emit",
            json!({ "event": "bread.chain.trigger", "data": {} }),
        )
        .await?;

    let mut events: HashMap<String, Value> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while events.len() < 4 && Instant::now() < deadline {
        let Some(line) =
            common::next_line_bounded(&mut reader, "event stream", Duration::from_secs(5)).await?
        else {
            break;
        };
        let event: Value = serde_json::from_str(&line)?;
        let name = event
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if name.starts_with("bread.chain.") {
            events.insert(name, event);
        }
    }

    let trigger = events
        .get("bread.chain.trigger")
        .expect("missing trigger event");
    let x = events.get("bread.chain.x").expect("missing X event");
    let y = events.get("bread.chain.y").expect("missing Y event");
    let z = events.get("bread.chain.z").expect("missing Z event");

    let trigger_id = trigger
        .get("id")
        .and_then(Value::as_str)
        .expect("trigger event missing id")
        .to_string();
    let x_id = x
        .get("id")
        .and_then(Value::as_str)
        .expect("X event missing id")
        .to_string();
    let y_id = y
        .get("id")
        .and_then(Value::as_str)
        .expect("Y event missing id")
        .to_string();
    let z_id = z
        .get("id")
        .and_then(Value::as_str)
        .expect("Z event missing id")
        .to_string();

    assert_eq!(
        trigger.get("caused_by").and_then(Value::as_str),
        None,
        "IPC-originated trigger event should have no caused_by"
    );
    assert_eq!(
        x.get("caused_by").and_then(Value::as_str),
        Some(trigger_id.as_str()),
        "X should be caused_by the trigger event's id"
    );
    assert_eq!(
        y.get("caused_by").and_then(Value::as_str),
        Some(x_id.as_str()),
        "Y should be caused_by X's id, not the original trigger"
    );
    assert_eq!(
        z.get("caused_by").and_then(Value::as_str),
        Some(y_id.as_str()),
        "Z should be caused_by Y's id"
    );

    let ids: std::collections::HashSet<&str> = [
        trigger_id.as_str(),
        x_id.as_str(),
        y_id.as_str(),
        z_id.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        ids.len(),
        4,
        "every event in the chain should have a distinct id"
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn workflow_reaches_done_via_wait_any_happy_path() -> Result<()> {
    let harness = TestHarness::spawn_with_init(
        r#"
        bread.workflow.define("test-flow", function()
            bread.workflow.step("started")
            local event = bread.wait_any({"bread.test.a", "bread.test.b"}, { timeout = 5000 })
            bread.workflow.step("waited")
            if not event then
                error("did not receive expected event")
            end
        end)

        bread.on("bread.test.trigger", function()
            bread.workflow.start("test-flow")
        end)
        "#,
    )?;
    harness.wait_until_ready().await?;

    harness
        .send_request("emit", json!({ "event": "bread.test.trigger", "data": {} }))
        .await?;
    // Give the workflow a moment to register and reach the wait_any point
    // before firing the event it's blocked on.
    sleep(Duration::from_millis(200)).await;
    harness
        .send_request("emit", json!({ "event": "bread.test.a", "data": {} }))
        .await?;

    let status = poll_workflow_status(&harness, "test-flow", "done").await?;
    assert_eq!(status.get("step").and_then(Value::as_str), Some("waited"));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn workflow_times_out_when_deadline_exceeded() -> Result<()> {
    let harness = TestHarness::spawn_with_init(
        r#"
        bread.workflow.define("timeout-flow", function()
            bread.workflow.step("waiting")
            bread.wait("bread.test.never")
            bread.workflow.step("unreachable")
        end)

        bread.on("bread.test.trigger", function()
            bread.workflow.start("timeout-flow", { deadline = 300 })
        end)
        "#,
    )?;
    harness.wait_until_ready().await?;

    harness
        .send_request("emit", json!({ "event": "bread.test.trigger", "data": {} }))
        .await?;

    let status = poll_workflow_status(&harness, "timeout-flow", "timed_out").await?;
    assert_eq!(status.get("step").and_then(Value::as_str), Some("waiting"));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn workflow_captures_error_on_failure() -> Result<()> {
    let harness = TestHarness::spawn_with_init(
        r#"
        bread.workflow.define("fail-flow", function()
            bread.workflow.step("about-to-fail")
            error("boom")
        end)

        bread.on("bread.test.trigger", function()
            bread.workflow.start("fail-flow")
        end)
        "#,
    )?;
    harness.wait_until_ready().await?;

    harness
        .send_request("emit", json!({ "event": "bread.test.trigger", "data": {} }))
        .await?;

    let status = poll_workflow_status(&harness, "fail-flow", "failed").await?;
    let error = status
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(error.contains("boom"), "got error: {error}");

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn rules_toml_absent_is_a_no_op() -> Result<()> {
    // No rules.toml written at all: the daemon must still start cleanly
    // and `bread.rules` (always present as a built-in) must come up
    // `loaded` with nothing registered, not `load_error` or `not_found`.
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    harness.wait_for_initial_modules().await?;

    let health = harness.send_request("health", json!({})).await?;
    let modules = health
        .get("modules")
        .and_then(Value::as_array)
        .expect("modules array");
    let rules_mod = modules
        .iter()
        .find(|m| m.get("name").and_then(Value::as_str) == Some("bread.rules"))
        .expect("bread.rules should always be registered as a built-in");
    assert_eq!(
        rules_mod.get("status").and_then(Value::as_str),
        Some("loaded")
    );
    assert!(rules_mod
        .get("last_error")
        .and_then(Value::as_str)
        .is_none());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn rules_toml_well_formed_all_action_kinds_work_end_to_end() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let assets = tempfile::tempdir()?;
    // Deliberately includes a space to prove `run` shell-quotes the whole
    // path rather than letting `sh -c` word-split it into "dock" + "sh".
    let script_path = assets.path().join("dock connected.sh");
    let run_marker = assets.path().join("run-marker");
    let exec_marker = assets.path().join("exec-marker");

    fs::write(
        &script_path,
        format!("#!/bin/sh\ntouch '{}'\n", run_marker.display()),
    )?;
    let mut perms = fs::metadata(&script_path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms)?;

    // Non-reserved-domain event names ("testrule.*" rather than the
    // realistic "device.*"/"power.*" shown in rules.toml's own docs):
    // Workstream A closed the IPC `emit` method's no-source path to reject
    // any event name claiming a reserved, adapter-owned domain (see
    // `bread_shared::apps::RESERVED_DOMAINS`: "device" and "power" are both
    // in it), so a real `bread.device.dock.connected` can no longer be
    // manually injected over the socket the way this test needs to. What's
    // under test here is rules.toml -> bread.on() -> action wiring, which is
    // exercised identically regardless of which domain the event name lives
    // in, so a custom domain sidesteps that (correct, unrelated) restriction
    // without weakening it.
    let rules_toml = format!(
        r#"
[[rule]]
on = "testrule.dock.connected"
run = "{run_path}"

[[rule]]
on = "testrule.ac.disconnected"
notify = "Unplugged"

[[rule]]
on = "testrule.keyboard.connected"
exec = "touch '{exec_path}'"
"#,
        run_path = script_path.display(),
        exec_path = exec_marker.display(),
    );

    let harness = TestHarness::spawn_with_init_and_rules(
        "bread.on('bread.system.startup', function() end)\n",
        Some(&rules_toml),
    )?;
    harness.wait_until_ready().await?;
    harness.wait_for_initial_modules().await?;

    // rules.toml parsed and registered cleanly: no load_error.
    let health = harness.send_request("health", json!({})).await?;
    let modules = health
        .get("modules")
        .and_then(Value::as_array)
        .expect("modules array");
    let rules_mod = modules
        .iter()
        .find(|m| m.get("name").and_then(Value::as_str) == Some("bread.rules"))
        .expect("bread.rules present");
    assert_eq!(
        rules_mod.get("status").and_then(Value::as_str),
        Some("loaded"),
        "unexpected bread.rules status: {rules_mod:?}"
    );

    // `run`: fire the matching event and expect the script to have run.
    harness
        .send_request(
            "emit",
            json!({"event": "bread.testrule.dock.connected", "data": {}}),
        )
        .await?;
    wait_for_file(&run_marker).await?;

    // `exec`: same, via a raw shell command instead of a script file.
    harness
        .send_request(
            "emit",
            json!({"event": "bread.testrule.keyboard.connected", "data": {}}),
        )
        .await?;
    wait_for_file(&exec_marker).await?;

    // `notify`: bread.notify() always emits bread.notify.sent regardless of
    // whether a real notify-send binary is available, so that's the
    // deterministic way to observe it fired with the right message.
    harness
        .send_request(
            "emit",
            json!({"event": "bread.testrule.ac.disconnected", "data": {}}),
        )
        .await?;
    sleep(Duration::from_millis(150)).await;
    let replay = harness
        .send_request("events.replay", json!({"since_ms": 10_000}))
        .await?;
    let sent = replay
        .as_array()
        .expect("replay array")
        .iter()
        .find(|e| e.get("event").and_then(Value::as_str) == Some("bread.notify.sent"))
        .expect("bread.notify.sent should have been emitted");
    assert_eq!(
        sent.get("data")
            .and_then(|d| d.get("message"))
            .and_then(Value::as_str),
        Some("Unplugged")
    );

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn rules_toml_malformed_rule_surfaces_doctor_visible_error() -> Result<()> {
    // Rule #0 is fine; rule #1 has no action key at all.
    let rules_toml = r#"
[[rule]]
on = "device.dock.connected"
exec = "true"

[[rule]]
on = "power.ac.disconnected"
"#;

    let harness = TestHarness::spawn_with_init_and_rules(
        "bread.on('bread.system.startup', function() end)\n",
        Some(rules_toml),
    )?;
    harness.wait_until_ready().await?;
    harness.wait_for_initial_modules().await?;

    let health = harness.send_request("health", json!({})).await?;
    let modules = health
        .get("modules")
        .and_then(Value::as_array)
        .expect("modules array");
    let rules_mod = modules
        .iter()
        .find(|m| m.get("name").and_then(Value::as_str) == Some("bread.rules"))
        .expect("bread.rules present");
    assert_eq!(
        rules_mod.get("status").and_then(Value::as_str),
        Some("load_error"),
        "malformed rule should surface as load_error: {rules_mod:?}"
    );
    let last_error = rules_mod
        .get("last_error")
        .and_then(Value::as_str)
        .expect("last_error should be set");
    assert!(
        last_error.contains("rule #1"),
        "expected the bad rule's index in the error, got: {last_error}"
    );
    assert!(
        last_error.contains("must set exactly one"),
        "expected the validation message, got: {last_error}"
    );

    // The daemon itself must not have crashed: still reachable.
    let ping = harness.send_request("ping", json!({})).await?;
    assert_eq!(ping.get("ok").and_then(Value::as_bool), Some(true));

    harness.shutdown();
    Ok(())
}

/// Polls for `path` to exist, or times out after 5 seconds: `bread.exec`
/// is fire-and-forget (spawn_blocking + `sh -c`), so its side effects land
/// asynchronously relative to the IPC call that triggered them.
async fn wait_for_file(path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err(anyhow!(
        "expected file was not created in time: {}",
        path.display()
    ))
}

/// Polls `workflows.list` until `name` is present with `expected_state`, or
/// times out after 5 seconds. Returns the matching entry.
async fn poll_workflow_status(
    harness: &TestHarness,
    name: &str,
    expected_state: &str,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let list = harness.send_request("workflows.list", json!({})).await?;
        if let Some(entries) = list.as_array() {
            if let Some(entry) = entries
                .iter()
                .find(|e| e.get("name").and_then(Value::as_str) == Some(name))
            {
                if entry.get("state").and_then(Value::as_str) == Some(expected_state) {
                    return Ok(entry.clone());
                }
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err(anyhow!(
        "workflow '{name}' did not reach state '{expected_state}' in time"
    ))
}

#[tokio::test]
async fn bug_store_survives_daemon_restart_without_marker_collisions() -> Result<()> {
    let mut harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    harness
        .send_request(
            "bug.log",
            json!({"app": "clip", "msg": "remote 203.0.113.42"}),
        )
        .await?;
    harness.child.kill()?;
    harness.child.wait()?;
    let _ = fs::remove_file(harness.socket_path());
    harness.child = Command::new(env!("CARGO_BIN_EXE_breadd"))
        .env_remove("KNEAD_SOCKET")
        .env("XDG_RUNTIME_DIR", harness._temp.path().join("runtime"))
        .env("XDG_CONFIG_HOME", harness._temp.path().join("config"))
        .env("HOME", harness._temp.path().join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    harness.wait_until_ready().await?;
    harness
        .send_request(
            "bug.log",
            json!({"app": "clip", "msg": "remote 198.51.100.8"}),
        )
        .await?;
    let snapshot =
        bread_bug::store::Reader::open(harness.bugstore_root()).snapshot("clip", 10, 0)?;
    assert_eq!(
        snapshot
            .logs
            .iter()
            .map(|log| log.msg.as_str())
            .collect::<Vec<_>>(),
        ["remote <IP:1>", "remote <IP:2>"]
    );
    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_store_survives_module_reload_and_reports_health() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    harness
        .send_request("bug.log", json!({"app": "clip", "msg": "before reload"}))
        .await?;
    harness.send_request("modules.reload", json!({})).await?;
    harness
        .send_request("bug.log", json!({"app": "clip", "msg": "after reload"}))
        .await?;
    let health = harness.send_request("health", json!({})).await?;
    assert_eq!(health["bugstore"]["available"], json!(true));
    let snapshot =
        bread_bug::store::Reader::open(harness.bugstore_root()).snapshot("clip", 10, 0)?;
    assert_eq!(
        snapshot
            .logs
            .iter()
            .map(|log| log.msg.as_str())
            .collect::<Vec<_>>(),
        ["before reload", "after reload"]
    );
    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_log_is_scrubbed_before_it_reaches_disk() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let res = harness
        .send_request(
            "bug.log",
            json!({
                "app": "clip",
                "level": "warn",
                "msg": "sync failed for mail@example.org from 203.0.113.42"
            }),
        )
        .await?;
    assert_eq!(res["stored"], json!(true));

    let reader = bread_bug::store::Reader::open(harness.bugstore_root());
    let snap = reader.snapshot("clip", 10, 0)?;
    assert_eq!(snap.logs.len(), 1);
    assert_eq!(snap.logs[0].msg, "sync failed for <EMAIL:1> from <IP:1>");

    let status = harness.send_request("bug.status", json!({})).await?;
    assert_eq!(status["available"], json!(true));
    assert!(status["apps"]
        .as_array()
        .is_some_and(|a| a.iter().any(|e| e["app"] == "clip")));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_marker_is_stored_and_published_on_the_bus() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-bug",
        "method": "events.subscribe",
        "params": { "filter": "bread.bug.*" }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;
    let mut reader = BufReader::new(read_half).lines();
    timeout(Duration::from_secs(5), reader.next_line())
        .await
        .map_err(|_| anyhow!("timed out waiting for subscribe ack"))??
        .ok_or_else(|| anyhow!("missing subscribe ack"))?;

    let res = harness
        .send_request(
            "bug.marker",
            json!({
                "app": "clip",
                "marker": {
                    "kind": "panic",
                    "message": "called unwrap on None",
                    "frames": [{ "module": "breadclip", "offset": 4660 }]
                }
            }),
        )
        .await?;
    assert_eq!(res["stored"], json!(true));

    let line = timeout(Duration::from_secs(5), reader.next_line())
        .await??
        .ok_or_else(|| anyhow!("no bug event"))?;
    let evt: Value = serde_json::from_str(&line)?;
    assert_eq!(evt["event"], json!("bread.bug.panic"));
    assert_eq!(evt["data"]["app"], json!("clip"));

    let marker = bread_bug::store::Reader::open(harness.bugstore_root())
        .last_marker("clip")
        .ok_or_else(|| anyhow!("marker not on disk"))?;
    assert_eq!(marker.frames[0].offset, Some(4660));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_methods_reject_unregistered_apps_and_bad_input() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;

    for bad in ["../etc", "notanapp", ""] {
        let r = harness
            .send_request("bug.log", json!({ "app": bad, "msg": "x" }))
            .await;
        assert!(r.is_err(), "app {bad:?} was accepted");
    }
    assert!(harness
        .send_request("bug.log", json!({ "app": "clip" }))
        .await
        .is_err());
    assert!(harness
        .send_request(
            "bug.marker",
            json!({ "app": "clip", "marker": { "kind": "nope" } })
        )
        .await
        .is_err());
    // Apps cannot claim the reserved `bug` event domain either.
    assert!(harness
        .send_request(
            "emit",
            json!({ "source": "clip", "kind": "bread.bug.panic", "data": {} })
        )
        .await
        .is_err());

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_wipe_clears_one_app_or_everything() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    for app in ["clip", "pad"] {
        harness
            .send_request("bug.log", json!({ "app": app, "msg": "hello" }))
            .await?;
    }
    let reader = bread_bug::store::Reader::open(harness.bugstore_root());
    assert!(reader.apps().contains(&"clip".to_string()));

    harness
        .send_request("bug.wipe", json!({ "app": "clip" }))
        .await?;
    assert!(!reader.apps().contains(&"clip".to_string()));
    assert!(reader.apps().contains(&"pad".to_string()));

    harness.send_request("bug.wipe", json!({})).await?;
    assert!(!reader.apps().contains(&"pad".to_string()));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn silent_app_with_live_process_is_reported_frozen_then_recovered() -> Result<()> {
    let harness = TestHarness::spawn_with_config_file("breadbug.toml", "freeze_after_ms = 1000\n")?;
    harness.wait_until_ready().await?;

    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe = json!({
        "id": "sub-freeze",
        "method": "events.subscribe",
        "params": { "filter": "bread.bug.*" }
    });
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;
    let mut reader = BufReader::new(read_half).lines();
    timeout(Duration::from_secs(5), reader.next_line())
        .await
        .map_err(|_| anyhow!("timed out waiting for subscribe ack"))??
        .ok_or_else(|| anyhow!("missing subscribe ack"))?;

    // A live breadclip-named child is the tracked app instance.
    let mut child = harness.spawn_app_child("clip").await?;
    let pid = child.id();
    let beat = json!({ "app": "clip", "pid": pid, "interval_ms": 250 });
    harness.send_request("bug.heartbeat", beat.clone()).await?;

    let line = timeout(Duration::from_secs(10), reader.next_line())
        .await??
        .ok_or_else(|| anyhow!("no freeze event"))?;
    let evt: Value = serde_json::from_str(&line)?;
    assert_eq!(evt["event"], json!("bread.bug.freeze"));
    assert_eq!(evt["data"]["app"], json!("clip"));

    let marker = bread_bug::store::Reader::open(harness.bugstore_root())
        .last_marker("clip")
        .ok_or_else(|| anyhow!("freeze marker not stored"))?;
    assert_eq!(marker.pid, Some(pid));

    harness.send_request("bug.heartbeat", beat).await?;
    let line = timeout(Duration::from_secs(5), reader.next_line())
        .await??
        .ok_or_else(|| anyhow!("no recovered event"))?;
    let evt: Value = serde_json::from_str(&line)?;
    assert_eq!(evt["event"], json!("bread.bug.recovered"));

    child.kill()?;
    child.wait()?;
    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn dead_pid_and_clean_stop_never_report_a_freeze() -> Result<()> {
    let harness = TestHarness::spawn_with_config_file("breadbug.toml", "freeze_after_ms = 1000\n")?;
    harness.wait_until_ready().await?;

    // A breadclip-named process that has already exited and been reaped.
    let mut child = harness.spawn_app_child("clip").await?;
    let dead_pid = child.id();
    child.kill()?;
    child.wait()?;
    harness
        .send_request(
            "bug.heartbeat",
            json!({ "app": "clip", "pid": dead_pid, "interval_ms": 250 }),
        )
        .await?;
    let mut pad = harness.spawn_app_child("pad").await?;
    let pad_pid = pad.id();
    harness
        .send_request(
            "bug.heartbeat",
            json!({ "app": "pad", "pid": pad_pid, "interval_ms": 250 }),
        )
        .await?;
    harness
        .send_request(
            "bug.heartbeat",
            json!({ "app": "pad", "pid": pad_pid, "stopping": true }),
        )
        .await?;

    sleep(Duration::from_secs(4)).await;
    let reader = bread_bug::store::Reader::open(harness.bugstore_root());
    assert!(reader.last_marker("clip").is_none());
    assert!(reader.last_marker("pad").is_none());

    assert!(harness
        .send_request("bug.heartbeat", json!({ "app": "clip" }))
        .await
        .is_err());
    assert!(harness
        .send_request("bug.heartbeat", json!({ "app": "nope", "pid": 1 }))
        .await
        .is_err());

    pad.kill()?;
    pad.wait()?;
    harness.shutdown();
    Ok(())
}

/// Regression for the intermittent `Text file busy` failure in
/// `dead_pid_and_clean_stop_never_report_a_freeze`.
///
/// Each spawn must get its own copy path and close the write handle before
/// exec. A shared path let one task truncate the binary another task was
/// already running, which is ETXTBSY. Concurrent rounds make that old race
/// easy to hit while the test itself asserts only what a correct harness
/// guarantees.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_app_child_spawns_never_share_a_copy_path() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().to_path_buf();
    for _ in 0..2 {
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let root = root.clone();
            tasks.push(tokio::spawn(async move {
                let mut child = spawn_named_process(&root, "clip").await?;
                // `Command::spawn` returns as the child crosses exec, so for
                // a moment `/proc/<pid>/exe` can still resolve the forked
                // parent. Poll briefly instead of assuming an instant switch.
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let exe = fs::read_link(format!("/proc/{}/exe", child.id()));
                    let name = exe
                        .as_ref()
                        .ok()
                        .and_then(|exe| exe.file_name())
                        .and_then(|name| name.to_str());
                    if name == Some("breadclip") {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err(anyhow!(
                            "pid {} never ran breadclip (last exe: {:?})",
                            child.id(),
                            exe.map(|path| path.display().to_string())
                        ));
                    }
                    sleep(Duration::from_millis(1)).await;
                }
                child.kill()?;
                child.wait()?;
                Ok::<(), anyhow::Error>(())
            }));
        }
        for task in tasks {
            task.await??;
        }
    }
    Ok(())
}

/// The exec retry must turn a transient ETXTBSY into a successful spawn
/// instead of failing the test. Holding a write handle makes the first exec
/// fail deterministically; releasing it a few milliseconds later is exactly
/// the window the real cross-test race leaves behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_waits_out_a_transient_text_file_busy() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let executable = temp.path().join("breadclip");
    install_test_executable(Path::new("/bin/bash"), &executable)?;

    let hold = fs::OpenOptions::new().write(true).open(&executable)?;
    let release = tokio::spawn(async move {
        sleep(Duration::from_millis(10)).await;
        drop(hold);
    });

    let mut child = spawn_test_executable(&executable).await?;
    release.await?;
    child.kill()?;
    child.wait()?;
    Ok(())
}

#[tokio::test]
async fn heartbeat_from_an_unrelated_executable_is_rejected() -> Result<()> {
    let harness = TestHarness::spawn_with_config_file("breadbug.toml", "freeze_after_ms = 1000\n")?;
    harness.wait_until_ready().await?;
    let mut child = Command::new("sleep").arg("30").spawn()?;
    let pid = child.id();
    let result = harness
        .send_request(
            "bug.heartbeat",
            json!({"app":"clip", "pid": pid, "interval_ms":250}),
        )
        .await;
    child.kill()?;
    child.wait()?;
    assert!(result.is_err(), "unrelated executable was accepted");
    assert!(bread_bug::store::Reader::open(harness.bugstore_root())
        .last_marker("clip")
        .is_none());
    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn configured_excluded_app_never_tracks_or_publishes_a_freeze() -> Result<()> {
    let harness = TestHarness::spawn_with_config_file(
        "breadbug.toml",
        "freeze_after_ms = 1000\nexcluded_apps = [\"clip\"]\n",
    )?;
    harness.wait_until_ready().await?;
    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe =
        json!({"id":"sub","method":"events.subscribe","params":{"filter":"bread.bug.*"}});
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;
    let mut reader = BufReader::new(read_half).lines();
    common::next_line_bounded(&mut reader, "bug event ack", Duration::from_secs(5)).await?;
    harness
        .send_request(
            "bug.heartbeat",
            json!({"app":"clip", "pid":std::process::id(), "interval_ms":250}),
        )
        .await?;
    sleep(Duration::from_secs(3)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), reader.next_line())
            .await
            .is_err()
    );
    assert!(bread_bug::store::Reader::open(harness.bugstore_root())
        .last_marker("clip")
        .is_none());
    assert!(!harness.bugstore_root().join("apps/clip").exists());
    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn frozen_dead_process_is_retired_and_next_instance_is_not_recovery() -> Result<()> {
    let harness = TestHarness::spawn_with_config_file("breadbug.toml", "freeze_after_ms = 1000\n")?;
    harness.wait_until_ready().await?;
    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe =
        json!({"id":"sub","method":"events.subscribe","params":{"filter":"bread.bug.*"}});
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;
    let mut reader = BufReader::new(read_half).lines();
    common::next_line_bounded(&mut reader, "bug event ack", Duration::from_secs(5)).await?;

    // A real child whose executable matches the bread app.
    let mut child = harness.spawn_app_child("clip").await?;
    let old_pid = child.id();
    harness
        .send_request(
            "bug.heartbeat",
            json!({"app":"clip", "pid":old_pid, "interval_ms":250}),
        )
        .await?;
    let freeze = timeout(Duration::from_secs(8), reader.next_line())
        .await??
        .ok_or_else(|| anyhow!("no freeze event"))?;
    assert_eq!(
        serde_json::from_str::<Value>(&freeze)?["event"],
        "bread.bug.freeze"
    );
    child.kill()?;
    child.wait()?;

    // Allow the watchdog tick to observe Gone and store the close marker.
    sleep(Duration::from_secs(2)).await;
    let markers = bread_bug::store::Reader::open(harness.bugstore_root())
        .snapshot("clip", 0, 0)?
        .markers;
    assert!(markers
        .iter()
        .any(|m| m.kind == bread_bug::store::MarkerKind::Stopped));

    // PID reuse is not required: a different instance is sufficient to prove
    // that the old frozen instance is not recovered by a replacement.
    harness
        .send_request(
            "bug.heartbeat",
            json!({"app":"clip", "pid":old_pid, "interval_ms":250}),
        )
        .await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reader.next_line())
            .await
            .is_err()
    );
    let markers = bread_bug::store::Reader::open(harness.bugstore_root())
        .snapshot("clip", 0, 0)?
        .markers;
    assert!(!markers
        .iter()
        .any(|m| m.kind == bread_bug::store::MarkerKind::Recovered));
    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_reload_applies_exclusions_and_wipes_newly_excluded_apps() -> Result<()> {
    let harness = TestHarness::spawn()?;
    harness.wait_until_ready().await?;
    harness
        .send_request("bug.log", json!({ "app": "clip", "msg": "stored before" }))
        .await?;
    let reader = bread_bug::store::Reader::open(harness.bugstore_root());
    assert!(reader.apps().contains(&"clip".to_string()));

    // The user excludes clip in settings, which rewrites breadbug.toml.
    write_config_atomically(
        &harness.config_home().join("bread/breadbug.toml"),
        "excluded_apps = [\"clip\"]\n",
    )?;
    let res = harness.send_request("bug.reload", json!({})).await?;
    assert_eq!(res["excluded"], json!(["clip"]));
    assert!(
        !reader.apps().contains(&"clip".to_string()),
        "excluded app's data must be wiped"
    );
    let after = harness
        .send_request("bug.log", json!({ "app": "clip", "msg": "after" }))
        .await?;
    assert_eq!(after["stored"], json!(false));
    // other apps are unaffected
    let other = harness
        .send_request("bug.log", json!({ "app": "pad", "msg": "still ok" }))
        .await?;
    assert_eq!(other["stored"], json!(true));

    harness.shutdown();
    Ok(())
}

#[tokio::test]
async fn bug_reload_drops_an_excluded_app_from_freeze_tracking() -> Result<()> {
    let harness = TestHarness::spawn_with_config_file("breadbug.toml", "freeze_after_ms = 200\n")?;
    harness.wait_until_ready().await?;
    let stream = UnixStream::connect(harness.socket_path()).await?;
    let (read_half, mut write_half) = stream.into_split();
    let subscribe =
        json!({"id":"sub","method":"events.subscribe","params":{"filter":"bread.bug.*"}});
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
        .await?;
    let mut reader = BufReader::new(read_half).lines();
    common::next_line_bounded(&mut reader, "bug event ack", Duration::from_secs(5)).await?;

    let mut child = harness.spawn_app_child("clip").await?;
    let pid = child.id();
    harness
        .send_request(
            "bug.heartbeat",
            json!({"app":"clip", "pid":pid, "interval_ms":50}),
        )
        .await?;
    let freeze = timeout(Duration::from_secs(8), reader.next_line())
        .await??
        .ok_or_else(|| anyhow!("no freeze event"))?;
    assert_eq!(
        serde_json::from_str::<Value>(&freeze)?["event"],
        json!("bread.bug.freeze")
    );

    // Exclude, then un-exclude. Reload must drop the tracked instance, so the
    // next heartbeat starts fresh instead of reporting a recovery of a freeze
    // the user just opted out of.
    write_config_atomically(
        &harness.config_home().join("bread/breadbug.toml"),
        "excluded_apps = [\"clip\"]\nfreeze_after_ms = 200\n",
    )?;
    let res = harness.send_request("bug.reload", json!({})).await?;
    assert_eq!(res["excluded"], json!(["clip"]));
    write_config_atomically(
        &harness.config_home().join("bread/breadbug.toml"),
        "excluded_apps = []\nfreeze_after_ms = 200\n",
    )?;
    harness.send_request("bug.reload", json!({})).await?;

    harness
        .send_request(
            "bug.heartbeat",
            json!({"app":"clip", "pid":pid, "interval_ms":50}),
        )
        .await?;
    let next = timeout(Duration::from_secs(8), reader.next_line())
        .await??
        .ok_or_else(|| anyhow!("no event after the post-reload heartbeat"))?;
    assert_eq!(
        serde_json::from_str::<Value>(&next)?["event"],
        json!("bread.bug.freeze"),
        "a reload-excluded app must start fresh, not recover: {next}"
    );

    child.kill()?;
    child.wait()?;
    harness.shutdown();
    Ok(())
}

struct TestHarness {
    _temp: TempDir,
    child: Child,
    socket_path: PathBuf,
}

/// How many times to retry a spawn that lost the transient "Text file busy"
/// race. A concurrent `fork` (another test thread starting any process) can
/// duplicate the write handle of an executable this task just copied, and
/// `exec` then sees its target as still open for writing. The copy is fully
/// written, flushed and closed before the exec attempt, so a bounded retry
/// with a short backoff is enough for the duplicated handle to go away.
const TEXT_FILE_BUSY_ATTEMPTS: u32 = 20;

/// Gives every copied executable its own directory, even within one
/// `TestHarness`, so no copy can truncate a binary another child is running.
static SPAWN_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Copy `source` to `dest`, flush the bytes, and close every write handle
/// before returning. No caller can exec a file this function still has open
/// for writing.
fn install_test_executable(source: &Path, dest: &Path) -> Result<()> {
    fs::copy(source, dest)?;
    {
        // `fs::copy` already closes its own descriptor, but make the
        // write-then-close ordering explicit: an exec must never see this
        // path open for writing.
        let file = fs::OpenOptions::new().write(true).open(dest)?;
        file.sync_all()?;
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn is_text_file_busy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy
}

/// Exec `executable`, retrying the transient "Text file busy" failure.
///
/// `fork` in another thread can briefly hold a duplicate of a write
/// descriptor this process opened for the same file, and `exec` then sees its
/// target as still open for writing. The copy is fully written, flushed and
/// closed first, so a bounded retry with a short backoff lets the duplicated
/// handle go away.
async fn spawn_test_executable(executable: &Path) -> Result<Child> {
    let mut attempt: u32 = 0;
    loop {
        let spawned = Command::new(executable)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                wait_for_child_exec(&mut child, executable).await?;
                return Ok(child);
            }
            Err(err) if is_text_file_busy(&err) && attempt < TEXT_FILE_BUSY_ATTEMPTS => {
                attempt += 1;
                // 2 ms, 4 ms, 8 ms, 16 ms, then 32 ms per retry.
                let millis = (2u64 << (attempt - 1).min(4)).min(50);
                sleep(Duration::from_millis(millis)).await;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "could not spawn {} after {attempt} Text file busy retries",
                        executable.display()
                    )
                })
            }
        }
    }
}

/// A freshly forked child reports its parent's executable in `/proc` until the
/// `execve` completes. The daemon decides which app owns a heartbeat by reading
/// `/proc/<pid>/exe`, so a test that sends a heartbeat immediately after
/// `spawn` can lose the race on a loaded builder and be rejected as the wrong
/// executable. Return only once the kernel reports the child as running
/// `executable`.
async fn wait_for_child_exec(child: &mut Child, executable: &Path) -> Result<()> {
    let expected = executable.to_path_buf();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(target) = fs::read_link(format!("/proc/{}/exe", child.id())) {
            if target == expected {
                return Ok(());
            }
        }
        if let Some(status) = child.try_wait()? {
            return Err(anyhow!(
                "child exited with {status} before exec of {}",
                expected.display()
            ));
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            return Err(anyhow!(
                "child {} did not exec {} within 10s",
                child.id(),
                expected.display()
            ));
        }
        sleep(Duration::from_millis(2)).await;
    }
}

/// Copy `bash` to a path whose basename is `bread<app>` and start it.
///
/// The child keeps its stdin pipe open, so bash blocks reading commands and
/// stays alive. A copied `/usr/bin/sleep` does not work on hosts where sleep
/// is a coreutils multicall link: the renamed copy refuses to run as an
/// unknown applet. Every call gets a private directory: an executable is
/// never replaced or truncated while a previous child may still run it.
async fn spawn_named_process(root: &Path, app: &str) -> Result<Child> {
    let sequence = SPAWN_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let dir = root.join(format!("spawn-{sequence}"));
    fs::create_dir_all(&dir)?;
    let executable = dir.join(format!("bread{app}"));
    install_test_executable(Path::new("/bin/bash"), &executable)?;
    spawn_test_executable(&executable).await
}

impl TestHarness {
    fn spawn() -> Result<Self> {
        Self::spawn_with_init("bread.on('bread.system.startup', function() end)\n")
    }

    fn spawn_with_init(init_lua: &str) -> Result<Self> {
        Self::spawn_with_init_and_rules(init_lua, None)
    }

    /// Like `spawn_with_init`, but also writes `rules.toml` (when `Some`)
    /// into the same synthetic `~/.config/bread` before starting the
    /// daemon, and exposes the synthetic `$HOME` so tests can point a
    /// `run = "..."` rule at a script file they've written under it.
    fn spawn_with_init_and_rules(init_lua: &str, rules_toml: Option<&str>) -> Result<Self> {
        Self::spawn_inner(init_lua, rules_toml, None)
    }

    /// Like `spawn`, but also writes one extra file into the synthetic
    /// `~/.config/bread` (e.g. `breadbug.toml`) before the daemon starts.
    fn spawn_with_config_file(name: &str, content: &str) -> Result<Self> {
        Self::spawn_inner(
            "bread.on('bread.system.startup', function() end)\n",
            None,
            Some((name, content)),
        )
    }

    fn spawn_inner(
        init_lua: &str,
        rules_toml: Option<&str>,
        extra_config: Option<(&str, &str)>,
    ) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let runtime_dir = temp.path().join("runtime");
        let config_home = temp.path().join("config");
        let home = temp.path().join("home");
        fs::create_dir_all(&runtime_dir)?;
        fs::create_dir_all(&config_home)?;
        fs::create_dir_all(&home)?;

        let bread_cfg = config_home.join("bread");
        fs::create_dir_all(bread_cfg.join("modules"))?;

        fs::write(bread_cfg.join("init.lua"), init_lua)?;

        if let Some(rules_toml) = rules_toml {
            fs::write(bread_cfg.join("rules.toml"), rules_toml)?;
        }
        if let Some((name, content)) = extra_config {
            fs::write(bread_cfg.join(name), content)?;
        }

        fs::write(
            bread_cfg.join("breadd.toml"),
            r#"
[daemon]
log_level = "error"

[lua]
entry_point = "~/.config/bread/init.lua"
module_path = "~/.config/bread/modules"

[adapters.hyprland]
enabled = false

[adapters.udev]
enabled = false

[adapters.power]
enabled = false

[adapters.network]
enabled = false

[adapters.podman]
enabled = false
"#,
        )?;

        let socket_path = runtime_dir.join("bread").join("breadd.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_breadd"))
            .env_remove("KNEAD_SOCKET")
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        Ok(Self {
            _temp: temp,
            child,
            socket_path,
        })
    }

    /// Like `spawn_with_init`, but also installs one third-party,
    /// directory-based module (`<modules_dir>/<name>/{bread.module.toml,
    /// init.lua}`) (the same on-disk shape `bread modules install`
    /// produces) before starting the daemon. `manifest_toml` is written
    /// verbatim as `bread.module.toml`; pass `None` to install the module
    /// with no manifest file at all (the legacy/backward-compat case).
    fn spawn_with_module(
        module_name: &str,
        manifest_toml: Option<&str>,
        module_init_lua: &str,
    ) -> Result<Self> {
        let module_host_bin = common::ensure_module_host_built();
        let temp = tempfile::tempdir()?;
        let runtime_dir = temp.path().join("runtime");
        let config_home = temp.path().join("config");
        let home = temp.path().join("home");
        fs::create_dir_all(&runtime_dir)?;
        fs::create_dir_all(&config_home)?;
        fs::create_dir_all(&home)?;

        let bread_cfg = config_home.join("bread");
        let module_dir = bread_cfg.join("modules").join(module_name);
        fs::create_dir_all(&module_dir)?;

        fs::write(
            bread_cfg.join("init.lua"),
            "bread.on('bread.system.startup', function() end)\n",
        )?;
        if let Some(manifest) = manifest_toml {
            fs::write(module_dir.join("bread.module.toml"), manifest)?;
        }
        fs::write(module_dir.join("init.lua"), module_init_lua)?;

        fs::write(
            bread_cfg.join("breadd.toml"),
            r#"
[daemon]
log_level = "error"

[lua]
entry_point = "~/.config/bread/init.lua"
module_path = "~/.config/bread/modules"

[modules]
builtin = false

[adapters.hyprland]
enabled = false

[adapters.udev]
enabled = false

[adapters.power]
enabled = false

[adapters.network]
enabled = false

[adapters.podman]
enabled = false
"#,
        )?;

        let socket_path = runtime_dir.join("bread").join("breadd.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_breadd"))
            .env_remove("KNEAD_SOCKET")
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("HOME", &home)
            .env(common::BREAD_MODULE_HOST_BIN_ENV, &module_host_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        Ok(Self {
            _temp: temp,
            child,
            socket_path,
        })
    }

    fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    async fn wait_until_ready(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if self.socket_path.exists() {
                let ping = self.send_request("ping", json!({})).await;
                if ping.is_ok() {
                    return Ok(());
                }
            }
            sleep(Duration::from_millis(100)).await;
        }

        Err(anyhow!("daemon did not become ready in time"))
    }

    fn config_home(&self) -> PathBuf {
        self._temp.path().join("config")
    }

    async fn wait_for_initial_modules(&self) -> Result<()> {
        self.send_request("startup.ready", json!({})).await?;
        Ok(())
    }

    /// Where the daemon keeps breadbug's on-disk store inside the synthetic
    /// `$HOME` (`$HOME/.local/state/bread/bugstore`).
    fn bugstore_root(&self) -> PathBuf {
        self._temp
            .path()
            .join("home")
            .join(".local/state/bread/bugstore")
    }

    /// A real process whose executable basename belongs to the requested
    /// bread app, so the daemon's `/proc/<pid>/exe` identity check is exercised
    /// rather than bypassed with the test runner's pid.
    async fn spawn_app_child(&self, app: &str) -> Result<Child> {
        spawn_named_process(self._temp.path(), app).await
    }

    async fn send_request(&self, method: &str, params: Value) -> Result<Value> {
        let stream = UnixStream::connect(self.socket_path()).await?;
        let (read_half, mut write_half) = stream.into_split();

        let req = json!({
            "id": "1",
            "method": method,
            "params": params,
        });
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&req)?).as_bytes())
            .await?;

        let mut lines = BufReader::new(read_half).lines();
        // A wedged daemon must fail this test, not hold the shared cargo
        // build lock and the CI runner forever (INFRA-100). 60s stays above
        // module_host::READY_TIMEOUT (45s) so a slow out-of-process reload is
        // not misreported as an IPC hang.
        let line = common::next_line_bounded(
            &mut lines,
            &format!("ipc response for {method}"),
            Duration::from_secs(60),
        )
        .await?
        .ok_or_else(|| anyhow!("missing ipc response"))?;
        let parsed: Value = serde_json::from_str(&line)?;

        if let Some(err) = parsed.get("error").and_then(Value::as_str) {
            return Err(anyhow!(err.to_string()));
        }

        Ok(parsed.get("result").cloned().unwrap_or_else(|| json!({})))
    }

    /// Poll `modules.list`/`state.get "modules"`-equivalent status until
    /// `name` reaches `Loaded` (or `LoadError`, which is treated as a test
    /// failure). Out-of-process modules (Workstream G:
    /// `decl.permissions.is_some()`, see `breadd/src/lua/mod.rs`) report
    /// their load outcome asynchronously: a passing `wait_until_ready`
    /// only proves the daemon's IPC socket itself is up, not that any
    /// particular module has finished spawning/connecting/authenticating/
    /// running its `init.lua` yet.
    async fn wait_for_module_loaded(&self, name: &str) -> Result<()> {
        // Comfortably exceeds module_host::READY_TIMEOUT (breadd's own
        // spawn-side wait) so this test-side poll doesn't give up before
        // breadd itself would.
        let deadline = Instant::now() + Duration::from_secs(55);
        while Instant::now() < deadline {
            let modules = self
                .send_request("state.get", json!({"key": "modules"}))
                .await?;
            if let Some(arr) = modules.as_array() {
                for m in arr {
                    if m.get("name").and_then(Value::as_str) == Some(name) {
                        match m.get("status").and_then(Value::as_str) {
                            Some("loaded") => return Ok(()),
                            Some("load_error") => {
                                return Err(anyhow!("module '{name}' failed to load: {m}"))
                            }
                            _ => {}
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(anyhow!(
            "module '{name}' did not reach Loaded within timeout"
        ))
    }

    /// Subscribe to `result_event`, send a `test.trigger` manual emit to
    /// kick off whatever Lua handler is waiting on it, and return the
    /// triggered event's `data`. See `breadd/tests/module_host_sandbox.rs`'s
    /// module doc comment for why this trigger-based pattern exists at all:
    /// a module reporting its result from `on_load` directly would race the
    /// daemon's own startup sequence, since `tokio::sync::broadcast` (what
    /// `events.subscribe` reads from) never replays history to a subscriber
    /// that joins after a send already happened.
    async fn trigger_and_await_result(&self, result_event: &str) -> Result<Value> {
        let stream = UnixStream::connect(self.socket_path()).await?;
        let (read_half, mut write_half) = stream.into_split();
        let subscribe = json!({
            "id": "sub-1",
            "method": "events.subscribe",
            "params": { "filter": result_event },
        });
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&subscribe)?).as_bytes())
            .await?;
        let mut reader = BufReader::new(read_half).lines();
        let _ack =
            common::next_line_bounded(&mut reader, "result event ack", Duration::from_secs(5))
                .await?;

        self.send_request("emit", json!({ "event": "test.trigger", "data": {} }))
            .await?;

        let line = timeout(Duration::from_secs(10), reader.next_line())
            .await
            .map_err(|_| anyhow!("timed out waiting for {result_event}"))??
            .ok_or_else(|| anyhow!("connection closed before {result_event} arrived"))?;
        let event: Value = serde_json::from_str(&line)?;
        event
            .get("data")
            .cloned()
            .ok_or_else(|| anyhow!("{result_event} missing data"))
    }

    fn shutdown(self) {
        // Drop (below) does the actual killing.
        drop(self);
    }
}

impl Drop for TestHarness {
    /// A test that fails partway through (an `?`-propagated error, a
    /// failed `assert!` unwinding) must not leak a live `breadd` process:
    /// worse, since Workstream G, a leaked `breadd` can itself have spawned
    /// `bread-module-host` children under a real Landlock sandbox, which
    /// don't exit on their own once the parent socket's other end goes
    /// away instantly (they notice on their next read and exit, but that's
    /// not instant). Without this, a single failing test in this file
    /// leaves orphaned processes for every *other* concurrently-running
    /// test to contend with for CPU/scheduler time: turning one flaky
    /// failure into cascading slowdowns/timeouts across the whole suite
    /// (observed directly while developing Workstream G's tests).
    fn drop(&mut self) {
        // SIGTERM first, not straight to SIGKILL: `breadd`'s own
        // `wait_for_shutdown()` (src/main.rs) listens for SIGTERM and runs
        // a graceful shutdown path: `lua_runtime.shutdown()`,
        // `module_host_registry.shutdown_all()`, and, as `main()` returns,
        // every adapter task getting dropped, which is what actually fires
        // `kill_on_drop` on a still-running child process like
        // `PodmanAdapter`'s `podman events` watcher. SIGKILL bypasses all of
        // that: the process is torn down before any of its own code, Drop
        // impls included, ever runs. That gap is exactly how a single day
        // of repeated `cargo test --workspace` runs left 1,559 orphaned
        // `podman events` processes system-wide (found and cleaned up
        // separately; see also the `[adapters.podman] enabled = false`
        // fixtures this file now sets, which close the same hole from the
        // other side). Bounded wait, then SIGKILL as a fallback so a
        // genuinely wedged `breadd` doesn't hang the test suite.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
