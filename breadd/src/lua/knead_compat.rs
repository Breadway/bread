//! Answers `bread.hyprland` requests from Knead, so the same modules work in
//! both desktops.
//!
//! Requests arrive here as they would go to Hyprland's socket. Queries are
//! answered from Knead's state. `eval` runs the Lua in a small environment of
//! its own, where the `hl.*` functions Knead has a match for are carried out
//! over its socket, and any other raises an error.
//!
//! Knead numbers the workspaces of each screen by themselves, so a workspace
//! cannot be moved to another screen, and a number means the screen in use.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use mlua::{HookTriggers, Lua, LuaSerdeExt, StdLib, Value as LuaValue};
use serde_json::{json, Value};

use super::hyprland_compat::{connect_until, is_retryable, Deadline, MAX_REPLY_BYTES};

/// The functions modules may call in `eval`. `ask` and `state` come from us.
const PRELUDE: &str = include_str!("knead_prelude.lua");

/// Knead's sockets that exist, most likely first.
pub(crate) fn sockets() -> Vec<PathBuf> {
    if let Some(named) = std::env::var_os("KNEAD_SOCKET") {
        return vec![named.into()];
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let entries = std::fs::read_dir(runtime).into_iter().flatten().flatten();
    entries.map(|e| e.path()).filter(|p| is_knead(p)).collect()
}

pub(crate) fn is_knead(socket: &Path) -> bool {
    let name = socket.file_name().and_then(|n| n.to_str());
    name.is_some_and(|n| n.starts_with("knead-") && n.ends_with(".sock"))
}

/// A running Knead's socket. One left behind by a crash does not answer.
pub(crate) fn running() -> Option<PathBuf> {
    let answers = |p: &PathBuf| std::os::unix::net::UnixStream::connect(p).is_ok();
    sockets().into_iter().find(answers)
}

/// One request to Knead, and the data in its reply.
fn ask(socket: &Path, request: &Value, deadline: &Deadline) -> Result<Value> {
    let mut stream = connect_until(socket, deadline)?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    let mut sent = 0;
    while sent < line.len() {
        stream.set_write_timeout(Some(deadline.slice()?))?;
        match stream.write(&line[sent..]) {
            Ok(0) => bail!("Knead closed the socket"),
            Ok(n) => sent += n,
            Err(e) if is_retryable(e.kind()) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut reply = Vec::new();
    let mut chunk = [0u8; 8192];
    while !reply.contains(&b'\n') {
        stream.set_read_timeout(Some(deadline.slice()?))?;
        match stream.read(&mut chunk) {
            Ok(0) => bail!("Knead closed the socket"),
            Ok(n) => reply.extend_from_slice(&chunk[..n]),
            Err(e) if is_retryable(e.kind()) => {}
            Err(e) => return Err(e.into()),
        }
        if reply.len() > MAX_REPLY_BYTES {
            bail!("Knead's reply exceeds the {MAX_REPLY_BYTES} byte limit");
        }
    }
    let mut reply: Value = serde_json::from_slice(&reply)?;
    if reply["ok"] != true {
        let why = reply["error"].as_str().unwrap_or("no reason given");
        bail!("Knead refused: {why}");
    }
    Ok(reply["data"].take())
}

/// The reply Hyprland would have sent.
pub(crate) fn request(socket: &Path, request: &str, deadline: &Deadline) -> Result<String> {
    if let Some(code) = request.strip_prefix("eval ") {
        return Ok(match eval(socket, code, deadline) {
            Ok(()) => "ok".to_string(),
            Err(why) => why.to_string(),
        });
    }
    // From `bread.knead`, already checked.
    for (name, field) in [("knead/act ", "do"), ("knead/set ", "set")] {
        let Some(args) = request.strip_prefix(name) else {
            continue;
        };
        let args: Value = serde_json::from_str(args)?;
        let request = if field == "set" {
            json!({ "request": "set", "values": args })
        } else {
            let mut action = args;
            action["request"] = json!("do");
            action
        };
        return Ok(match ask(socket, &request, deadline) {
            Ok(_) => "ok".to_string(),
            Err(why) => why.to_string(),
        });
    }
    let state = || ask(socket, &json!({ "request": "state" }), deadline);
    let monitors = || ask(socket, &json!({ "request": "monitors" }), deadline);
    let answer = match request {
        "j/version" => json!({ "compositor": "knead" }),
        "j/activewindow" => active_window(&state()?),
        "j/clients" => clients(&state()?),
        "j/workspaces" => workspaces(&state()?),
        "j/monitors" => describe_monitors(&monitors()?, &state()?, false),
        "j/monitors all" => describe_monitors(&monitors()?, &state()?, true),
        "j/binds" => json!([]),
        // The caller tries the same thing through `eval` next.
        _ => return Ok("Knead only takes eval".to_string()),
    };
    Ok(answer.to_string())
}

fn eval(socket: &Path, code: &str, deadline: &Deadline) -> Result<()> {
    let libraries = StdLib::STRING | StdLib::TABLE | StdLib::MATH;
    let lua = Lua::new_with(libraries, mlua::LuaOptions::default())?;
    let clock = deadline.clone();
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_, _| {
            let left = clock.remaining();
            left.map(|_| ()).map_err(mlua::Error::external)
        },
    );
    let (path, clock) = (socket.to_path_buf(), deadline.clone());
    let send = lua.create_function(move |lua, request: LuaValue| {
        let request: Value = lua.from_value(request)?;
        let data = ask(&path, &request, &clock).map_err(mlua::Error::external)?;
        lua.to_value(&data)
    })?;
    lua.globals().set("ask", send)?;
    let run = lua.load(PRELUDE).set_name("knead").exec();
    let run = run.and_then(|()| lua.load(code).set_name("eval").exec());
    run.map_err(|e| anyhow!("{e}"))
}

fn screens(state: &Value) -> impl Iterator<Item = &Value> {
    state["screens"].as_array().into_iter().flatten()
}

/// Every window on a workspace: its screen, workspace and place.
fn placed(state: &Value) -> impl Iterator<Item = (&Value, &Value, &Value)> {
    screens(state).flat_map(|screen| {
        let spaces = screen["workspaces"].as_array().into_iter().flatten();
        spaces.flat_map(move |space| {
            let windows = space["windows"].as_array().into_iter().flatten();
            windows.map(move |window| (screen, space, window))
        })
    })
}

fn describe(state: &Value, (screen, space, window): (&Value, &Value, &Value)) -> Value {
    let id = window["id"].as_u64().unwrap_or(0);
    let about = &state["windows"][id.to_string()];
    let whole = |n: &Value| n.as_f64().unwrap_or(0.0).round() as i64;
    let (r, corner) = (&window["rect"], &screen["rect"]);
    let number = &space["number"];
    json!({
        "address": format!("0x{id:x}"),
        "class": about["app"].as_str().unwrap_or(""),
        "title": about["title"].as_str().unwrap_or(""),
        "pid": about["pid"],
        "at": [whole(&r["x"]) + whole(&corner["x"]), whole(&r["y"]) + whole(&corner["y"])],
        "size": [whole(&r["w"]), whole(&r["h"])],
        "workspace": { "id": number, "name": number.to_string() },
        "monitorName": screen["name"],
        "floating": window["floating"],
        "fullscreen": i32::from(window["fullscreen"] == true),
        "mapped": true,
    })
}

fn active_window(state: &Value) -> Value {
    let focused = |(screen, _, window): &(&Value, &Value, &Value)| {
        screen["active"] == true && window["focused"] == true
    };
    let found = placed(state).find(focused);
    found.map_or_else(|| json!({}), |found| describe(state, found))
}

fn clients(state: &Value) -> Value {
    placed(state).map(|found| describe(state, found)).collect()
}

fn workspaces(state: &Value) -> Value {
    let all = screens(state).flat_map(|screen| {
        let spaces = screen["workspaces"].as_array().into_iter().flatten();
        spaces.map(move |space| {
            json!({
                "id": space["number"],
                "name": space["number"].to_string(),
                "monitor": screen["name"],
                "windows": space["windows"].as_array().map_or(0, Vec::len),
            })
        })
    });
    all.collect()
}

fn describe_monitors(monitors: &Value, state: &Value, all: bool) -> Value {
    let list = monitors.as_array().into_iter().flatten();
    list.enumerate()
        .filter(|(_, m)| all || m["disabled"] != true)
        .map(|(n, monitor)| {
            let mut monitor = monitor.clone();
            let screen = screens(state).find(|s| s["name"] == monitor["name"]);
            let spaces = screen.and_then(|s| s["workspaces"].as_array());
            let shown = spaces.and_then(|s| s.iter().find(|w| w["active"] == true));
            monitor["id"] = json!(n);
            monitor["focused"] = json!(screen.is_some_and(|s| s["active"] == true));
            if let Some(space) = shown {
                let number = &space["number"];
                monitor["activeWorkspace"] = json!({ "id": number, "name": number.to_string() });
            }
            monitor
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn state() -> Value {
        json!({
            "screens": [
                { "name": "DVI-I-1", "active": false, "rect": { "x": 0, "y": 0, "w": 1080, "h": 1920 },
                  "workspaces": [{ "number": 1, "active": true, "windows": [
                      { "id": 16, "focused": true, "rect": { "x": 10, "y": 50, "w": 300, "h": 200 } }] }] },
                { "name": "eDP-1", "active": true, "rect": { "x": 1080, "y": 840, "w": 1920, "h": 1200 },
                  "workspaces": [
                      { "number": 1, "active": false, "windows": [] },
                      { "number": 2, "active": true, "windows": [
                          { "id": 7, "focused": true, "rect": { "x": 10.4, "y": 50, "w": 300, "h": 200 } }] }] },
            ],
            "windows": {
                "7": { "app": "kitty", "title": "one", "pid": 42 },
                "16": { "app": "zen", "title": "two", "pid": 43 },
            },
        })
    }

    /// Stands in for Knead, and keeps what it was asked.
    fn fake() -> (tempfile::TempDir, PathBuf, Arc<Mutex<Vec<Value>>>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("knead-wayland-9.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                let data = match request["request"].as_str() {
                    Some("state") => state(),
                    Some("monitors") => json!([
                        { "name": "eDP-1", "disabled": false },
                        { "name": "DVI-I-2", "disabled": true },
                    ]),
                    _ => Value::Null,
                };
                if request["request"] != "state" {
                    log.lock().unwrap().push(request);
                }
                let _ = writeln!(&stream, "{}", json!({ "ok": true, "data": data }));
            }
        });
        (dir, path, asked)
    }

    fn soon() -> Deadline {
        Deadline::after(Duration::from_secs(5))
    }

    fn run(code: &str) -> (String, Vec<Value>) {
        let (_dir, path, asked) = fake();
        let reply = request(&path, &format!("eval {code}"), &soon()).unwrap();
        let asked = asked.lock().unwrap().clone();
        (reply, asked)
    }

    #[test]
    fn the_active_window_is_on_the_screen_in_use() {
        let window = active_window(&state());
        assert_eq!(window["class"], "kitty");
        assert_eq!(
            (&window["pid"], &window["address"]),
            (&json!(42), &json!("0x7"))
        );
        assert_eq!(window["at"], json!([1090, 890]));
        assert_eq!(window["workspace"]["id"], 2);
        assert_eq!(active_window(&json!({ "screens": [] })), json!({}));
    }

    #[test]
    fn lists_cover_every_screen() {
        assert_eq!(clients(&state()).as_array().unwrap().len(), 2);
        let spaces = workspaces(&state());
        assert_eq!(spaces.as_array().unwrap().len(), 3);
        assert_eq!(spaces[0]["monitor"], "DVI-I-1");
        let (_dir, path, _) = fake();
        let read = |what: &str| -> Value {
            serde_json::from_str(&request(&path, what, &soon()).unwrap()).unwrap()
        };
        let (on, all) = (read("j/monitors"), read("j/monitors all"));
        assert_eq!(
            (on.as_array().unwrap().len(), all.as_array().unwrap().len()),
            (1, 2)
        );
        assert_eq!(
            (&on[0]["focused"], &on[0]["activeWorkspace"]["id"]),
            (&json!(true), &json!(2))
        );
    }

    #[test]
    fn monitors_are_set_as_the_dock_module_does() {
        let (reply, asked) = run(
            r#"hl.monitor({ output = "DVI-I-1", mode = "1920x1080@60", position = "0x0", scale = "1", transform = 1 })"#,
        );
        assert_eq!(reply, "ok");
        assert_eq!(asked[0]["request"], "use_monitors");
        assert_eq!(asked[0]["monitors"][0]["transform"], 1);
    }

    #[test]
    fn workspace_homes_are_left_alone() {
        let (reply, asked) = run(r#"hl.workspace_rule({ workspace = "1", monitor = "eDP-1" })
            if hl.get_workspace("1") then hl.dispatch(hl.dsp.workspace.move({ monitor = "DVI-I-1", workspace = "1" })) end"#);
        assert_eq!(reply, "ok");
        assert!(asked.is_empty(), "{asked:?}");
    }

    #[test]
    fn dispatchers_become_actions() {
        let one = |code: &str| {
            let (reply, asked) = run(&format!("hl.dispatch({code})"));
            assert_eq!(reply, "ok", "{code}");
            asked
        };
        assert_eq!(
            one("hl.dsp.focus({ workspace = '3' })"),
            [json!({ "request": "do", "action": "focus", "workspace": 3 })]
        );
        assert_eq!(
            one("hl.dsp.focus({ window = 'address:0x10' })"),
            [json!({ "request": "do", "action": "show", "window": 16 })]
        );
        assert_eq!(
            one("hl.dsp.dpms({ action = 'off' })"),
            [json!({ "request": "screens", "on": false })]
        );
        let by_event = one("hl.dsp.focus({ window = 'address:10' })");
        assert_eq!(by_event[0]["window"], 16, "events leave out the 0x");
        let silent =
            one("hl.dsp.window.move({ workspace = '3', follow = false, window = 'address:0x10' })");
        let actions: Vec<_> = silent.iter().map(|a| a["action"].clone()).collect();
        assert_eq!(actions, ["show", "move", "show"]);
        assert_eq!(silent[2]["window"], 7, "back to where the user was");
    }

    #[test]
    fn what_knead_cannot_do_is_an_error() {
        for code in [
            "hl.bind('SUPER + X', hl.dsp.exit())",
            "hl.config({ general = {} })",
            "hl.dispatch(hl.dsp.submap('x'))",
            "os.execute('true')",
            "not lua at all",
        ] {
            let (reply, asked) = run(code);
            assert_ne!(reply, "ok", "{code}");
            assert!(asked.is_empty(), "{code}: {asked:?}");
        }
    }

    #[test]
    fn a_script_that_never_ends_is_stopped() {
        let (_dir, path, _) = fake();
        let short = Deadline::after(Duration::from_millis(200));
        assert_ne!(
            request(&path, "eval while true do end", &short).unwrap(),
            "ok"
        );
    }
}
