//! `bread.compositor`: what every desktop bread runs on can do, in one form.
//! `bread.knead` is here too, for what only Knead has.
//!
//! Requests go out through the same sender as `bread.hyprland`, which reaches
//! whichever compositor is running. Modules may call this without the right to
//! run commands, so whatever they pass is checked or quoted before it becomes
//! part of any Lua, and nothing here starts a program.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use super::hyprland_compat::{is_ok, lua_str};

/// Carry out one function of `bread.compositor`, or of `bread.knead` if its
/// name starts with `knead.`. `send` makes one request to the compositor.
pub(crate) fn call<F>(send: &mut F, method: &str, args: &Value) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    match method {
        "name" => Ok(json!(name(send)?)),
        "active_window" => {
            let mut all = windows(send)?.into_iter();
            Ok(all.find(|w| w["focused"] == true).unwrap_or(Value::Null))
        }
        "windows" => Ok(windows(send)?.into()),
        "workspaces" => workspaces(send),
        "monitors" => monitors(send),
        "focus" => focus(send, args),
        "move" => move_window(send, args),
        "close" => on_window(send, args, "close", "closewindow", "killactive"),
        "float" => on_window(send, args, "float", "togglefloating", "togglefloating"),
        "fullscreen" => on_window(send, args, "fullscreen", "", "fullscreen 0"),
        "set_monitor" => set_monitor(send, args),
        "screens" => {
            let on = args
                .as_bool()
                .ok_or_else(|| anyhow!("screens needs true or false"))?;
            let word = if on { "on" } else { "off" };
            let lua = format!("hl.dsp.dpms({{ action = '{word}' }})");
            dispatch(send, &lua, &format!("dpms {word}"))
        }
        "knead.act" => {
            let action = args["action"].as_str().unwrap_or("");
            if action == "exec" {
                bail!("bread.knead.act does not run commands: use bread.exec");
            }
            knead(send, "act", args)
        }
        "knead.set" => knead(send, "set", args),
        other => bail!("there is no function called {other}"),
    }
}

fn read<F>(send: &mut F, request: &str) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    let reply = send(request)?;
    serde_json::from_str(&reply).map_err(|_| anyhow!("{request}: {}", reply.trim()))
}

fn list<F>(send: &mut F, request: &str) -> Result<Vec<Value>>
where
    F: FnMut(&str) -> Result<String>,
{
    Ok(read(send, request)?.as_array().cloned().unwrap_or_default())
}

fn name<F>(send: &mut F) -> Result<&'static str>
where
    F: FnMut(&str) -> Result<String>,
{
    let knead = read(send, "j/version")?["compositor"] == "knead";
    Ok(if knead { "knead" } else { "hyprland" })
}

fn knead<F>(send: &mut F, what: &str, args: &Value) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    if name(send)? != "knead" {
        bail!("bread.knead only works in Knead: see bread.compositor.name()");
    }
    if !args.is_object() {
        bail!("bread.knead.{what} needs a table");
    }
    let reply = send(&format!("knead/{what} {args}"))?;
    if is_ok(&reply) {
        Ok(json!(true))
    } else {
        bail!("{}", reply.trim())
    }
}

fn windows<F>(send: &mut F) -> Result<Vec<Value>>
where
    F: FnMut(&str) -> Result<String>,
{
    let active = read(send, "j/activewindow")?["address"].clone();
    let monitors = list(send, "j/monitors")?;
    let screen = |w: &Value| {
        let named = w["monitorName"].as_str().map(|n| json!(n));
        let found = || monitors.iter().find(|m| m["id"] == w["monitor"]);
        named.or_else(|| Some(found()?["name"].clone()))
    };
    let all = list(send, "j/clients")?;
    let shown = all.iter().filter(|w| w["mapped"] != false);
    Ok(shown
        .map(|w| {
            json!({
                "id": w["address"],
                "app": w["class"],
                "title": w["title"],
                "pid": w["pid"],
                "workspace": w["workspace"]["id"],
                "monitor": screen(w),
                "x": w["at"][0], "y": w["at"][1],
                "width": w["size"][0], "height": w["size"][1],
                "floating": w["floating"] == true,
                "fullscreen": w["fullscreen"].as_i64().unwrap_or(0) != 0,
                "focused": active.is_string() && w["address"] == active,
            })
        })
        .collect())
}

fn workspaces<F>(send: &mut F) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    let monitors = list(send, "j/monitors")?;
    let all = list(send, "j/workspaces")?;
    let one = |w: &Value| {
        let shown = |m: &&Value| m["name"] == w["monitor"] && m["activeWorkspace"]["id"] == w["id"];
        let on = monitors.iter().find(shown);
        json!({
            "id": w["id"], "name": w["name"], "monitor": w["monitor"], "windows": w["windows"],
            "visible": on.is_some(),
            "active": on.is_some_and(|m| m["focused"] == true),
        })
    };
    Ok(all.iter().map(one).collect())
}

fn monitors<F>(send: &mut F) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    let one = |m: &Value| {
        json!({
            "name": m["name"], "width": m["width"], "height": m["height"],
            "refresh_rate": m["refreshRate"], "x": m["x"], "y": m["y"],
            "scale": m["scale"], "transform": m["transform"],
            "workspace": m["activeWorkspace"]["id"],
            "focused": m["focused"] == true,
            "enabled": m["disabled"] != true,
            "modes": m["availableModes"],
        })
    };
    Ok(list(send, "j/monitors all")?.iter().map(one).collect())
}

/// Try the form for `hyprland.lua` and Knead, then the one for `hyprland.conf`.
fn dispatch<F>(send: &mut F, lua: &str, classic: &str) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    let reply = send(&format!("eval hl.dispatch({lua})"))?;
    let done = is_ok(&reply)
        || (!classic.is_empty()
            && name(send)? == "hyprland"
            && is_ok(&send(&format!("dispatch {classic}"))?));
    if done {
        Ok(json!(true))
    } else {
        bail!("{}", reply.trim())
    }
}

/// A selector for a window that exists. Hyprland says `ok` for any other too,
/// or uses the one in front. Events give addresses without the `0x`.
fn window<F>(send: &mut F, args: &Value) -> Result<Option<String>>
where
    F: FnMut(&str) -> Result<String>,
{
    let wanted = match &args["window"] {
        Value::Null => return Ok(None),
        Value::String(id) => format!("0x{}", id.trim_start_matches("0x")),
        _ => bail!("window must be the id of a window"),
    };
    let there = list(send, "j/clients")?;
    if there.iter().any(|w| w["address"] == wanted.as_str()) {
        Ok(Some(format!("address:{wanted}")))
    } else {
        bail!("there is no window {wanted}")
    }
}

/// `3`, or `"+1"` and `"-1"` for the next and the one before.
fn workspace(value: &Value) -> Result<String> {
    if let Some(number) = value.as_u64().filter(|n| *n > 0) {
        return Ok(number.to_string());
    }
    let text = value.as_str().unwrap_or("");
    let digits = text.trim_start_matches(['+', '-']);
    let number =
        !digits.is_empty() && digits.len() < 6 && digits.chars().all(|c| c.is_ascii_digit());
    match text.len() - digits.len() {
        0 if number => Ok(text.to_string()),
        1 if number => Ok(format!("e{text}")),
        _ => bail!("workspace must be a number, or \"+1\" or \"-1\""),
    }
}

fn direction(value: &Value) -> Result<&'static str> {
    match value.as_str() {
        Some("left") => Ok("l"),
        Some("right") => Ok("r"),
        Some("up") => Ok("u"),
        Some("down") => Ok("d"),
        _ => bail!("direction must be left, right, up or down"),
    }
}

fn focus<F>(send: &mut F, args: &Value) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    if !args["workspace"].is_null() {
        let to = workspace(&args["workspace"])?;
        let lua = format!("hl.dsp.focus({{ workspace = '{to}' }})");
        return dispatch(send, &lua, &format!("workspace {to}"));
    }
    if let Some(window) = window(send, args)? {
        let lua = format!("hl.dsp.focus({{ window = {} }})", lua_str(&window));
        return dispatch(send, &lua, &format!("focuswindow {window}"));
    }
    if !args["direction"].is_null() {
        let to = direction(&args["direction"])?;
        let lua = format!("hl.dsp.focus({{ direction = '{to}' }})");
        return dispatch(send, &lua, &format!("movefocus {to}"));
    }
    bail!("focus needs a workspace, a window or a direction")
}

fn move_window<F>(send: &mut F, args: &Value) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    if args["workspace"].is_null() {
        let to = direction(&args["direction"])
            .map_err(|_| anyhow!("move needs a workspace or a direction"))?;
        let lua = format!("hl.dsp.window.move({{ direction = '{to}' }})");
        return dispatch(send, &lua, &format!("movewindow {to}"));
    }
    let to = workspace(&args["workspace"])?;
    let window = window(send, args)?;
    // Go along with the window in front, but not with one named elsewhere.
    let follow = args["follow"].as_bool().unwrap_or(window.is_none());
    let mut lua = format!("workspace = '{to}', follow = {follow}");
    let silent = if follow { "" } else { "silent" };
    let mut classic = format!("movetoworkspace{silent} {to}");
    if let Some(window) = window {
        lua += &format!(", window = {}", lua_str(&window));
        classic += &format!(",{window}");
    }
    dispatch(send, &format!("hl.dsp.window.move({{ {lua} }})"), &classic)
}

fn on_window<F>(
    send: &mut F,
    args: &Value,
    lua: &str,
    classic: &str,
    classic_in_front: &str,
) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    let toggle = if lua == "close" {
        ""
    } else {
        "action = 'toggle'"
    };
    match window(send, args)? {
        None => dispatch(
            send,
            &format!("hl.dsp.window.{lua}({{ {toggle} }})"),
            classic_in_front,
        ),
        Some(window) => {
            let comma = if toggle.is_empty() { "" } else { ", " };
            let named = lua_str(&window);
            let lua = format!("hl.dsp.window.{lua}({{ {toggle}{comma}window = {named} }})");
            let classic = match classic {
                "" => String::new(),
                classic => format!("{classic} {window}"),
            };
            dispatch(send, &lua, &classic)
        }
    }
}

fn set_monitor<F>(send: &mut F, args: &Value) -> Result<Value>
where
    F: FnMut(&str) -> Result<String>,
{
    let output = args["output"]
        .as_str()
        .ok_or_else(|| anyhow!("set_monitor needs an output, such as \"eDP-1\""))?;
    let known = list(send, "j/monitors all")?;
    if !known.iter().any(|m| m["name"] == output) {
        bail!("there is no monitor called {output}");
    }
    let mut fields = vec![format!("output = {}", lua_str(output))];
    for (key, value) in args.as_object().into_iter().flatten() {
        let written = match (key.as_str(), value) {
            ("output", _) => continue,
            ("mode" | "position" | "mirror" | "scale", Value::String(text)) => lua_str(text),
            ("scale", Value::Number(n)) => lua_str(&n.to_string()),
            ("transform" | "vrr", Value::Number(n)) if n.as_u64().is_some_and(|n| n < 8) => {
                n.to_string()
            }
            ("disabled", Value::Bool(on)) => on.to_string(),
            _ => bail!("set_monitor: {key} is not a setting, or has the wrong kind of value"),
        };
        fields.push(format!("{key} = {written}"));
    }
    let reply = send(&format!("eval hl.monitor({{ {} }})", fields.join(", ")))?;
    if is_ok(&reply) {
        return Ok(json!(true));
    }
    let text = |key: &str, or: &str| match &args[key] {
        Value::String(text) => text.clone(),
        Value::Number(n) => n.to_string(),
        _ => or.to_string(),
    };
    let mut classic = if args["disabled"] == true {
        format!("{output}, disable")
    } else {
        let (mode, position) = (text("mode", "preferred"), text("position", "auto"));
        format!("{output}, {mode}, {position}, {}", text("scale", "auto"))
    };
    for key in ["transform", "vrr", "mirror"] {
        if !args[key].is_null() {
            classic += &format!(", {key}, {}", text(key, ""));
        }
    }
    if name(send)? == "hyprland" && is_ok(&send(&format!("keyword monitor {classic}"))?) {
        return Ok(json!(true));
    }
    bail!("{}", reply.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for Hyprland. With `lua` off it is one that has no `eval`.
    fn hyprland(lua: bool, method: &str, args: Value) -> (Result<Value>, Vec<String>) {
        let mut sent = Vec::new();
        let mut send = |request: &str| {
            let reply = match request {
                "j/version" => json!({ "version": "0.57.2" }).to_string(),
                "j/activewindow" => json!({ "address": "0xa1" }).to_string(),
                "j/monitors" | "j/monitors all" => json!([
                    { "id": 0, "name": "eDP-1", "focused": true, "activeWorkspace": { "id": 2 },
                      "availableModes": ["1920x1200@60.00Hz"] },
                    { "id": 1, "name": "DVI-I-1", "focused": false, "activeWorkspace": { "id": 3 } },
                ])
                .to_string(),
                "j/workspaces" => json!([
                    { "id": 2, "name": "2", "monitor": "eDP-1", "windows": 1 },
                    { "id": 3, "name": "3", "monitor": "DVI-I-1", "windows": 1 },
                    { "id": 4, "name": "4", "monitor": "eDP-1", "windows": 0 },
                ])
                .to_string(),
                "j/clients" => json!([
                    { "address": "0xa1", "class": "kitty", "title": "one", "pid": 5, "monitor": 0,
                      "workspace": { "id": 2 }, "at": [1, 2], "size": [3, 4], "fullscreen": 0 },
                    { "address": "0xb2", "class": "zen", "title": "two", "pid": 6, "monitor": 1,
                      "workspace": { "id": 3 }, "at": [5, 6], "size": [7, 8], "fullscreen": 2 },
                ])
                .to_string(),
                other => {
                    sent.push(other.to_string());
                    let refused = other.starts_with("eval") && !lua;
                    if refused { "unknown request" } else { "ok" }.to_string()
                }
            };
            Ok(reply)
        };
        let result = call(&mut send, method, &args);
        (result, sent)
    }

    #[test]
    fn windows_are_described_the_same_way_everywhere() {
        let (all, _) = hyprland(true, "windows", Value::Null);
        let all = all.unwrap();
        assert_eq!(all[1]["monitor"], "DVI-I-1");
        assert_eq!(
            (&all[1]["fullscreen"], &all[1]["focused"]),
            (&json!(true), &json!(false))
        );
        let (active, _) = hyprland(true, "active_window", Value::Null);
        let active = active.unwrap();
        assert_eq!(
            (&active["app"], &active["workspace"]),
            (&json!("kitty"), &json!(2))
        );
        let (spaces, _) = hyprland(true, "workspaces", Value::Null);
        let spaces = spaces.unwrap();
        let shown: Vec<_> = (0..3)
            .map(|n| (spaces[n]["visible"] == true, spaces[n]["active"] == true))
            .collect();
        assert_eq!(shown, [(true, true), (true, false), (false, false)]);
        assert_eq!(hyprland(true, "name", Value::Null).0.unwrap(), "hyprland");
        let monitors = hyprland(true, "monitors", Value::Null).0.unwrap();
        assert_eq!(monitors[0]["modes"][0], "1920x1200@60.00Hz");
    }

    #[test]
    fn actions_reach_either_kind_of_hyprland() {
        let one = |method: &str, args: Value, lua: &str, classic: &str| {
            let (done, sent) = hyprland(true, method, args.clone());
            assert_eq!(done.unwrap(), true, "{method}");
            assert_eq!(sent, [format!("eval hl.dispatch({lua})")]);
            let (done, sent) = hyprland(false, method, args);
            assert_eq!(done.unwrap(), true, "{method}");
            assert_eq!(sent[1], format!("dispatch {classic}"));
        };
        one(
            "focus",
            json!({ "workspace": 3 }),
            "hl.dsp.focus({ workspace = '3' })",
            "workspace 3",
        );
        one(
            "focus",
            json!({ "workspace": "+1" }),
            "hl.dsp.focus({ workspace = 'e+1' })",
            "workspace e+1",
        );
        one(
            "move",
            json!({ "workspace": 4, "window": "b2" }),
            "hl.dsp.window.move({ workspace = '4', follow = false, window = 'address:0xb2' })",
            "movetoworkspacesilent 4,address:0xb2",
        );
        one(
            "close",
            json!({ "window": "0xb2" }),
            "hl.dsp.window.close({ window = 'address:0xb2' })",
            "closewindow address:0xb2",
        );
        one(
            "screens",
            json!(false),
            "hl.dsp.dpms({ action = 'off' })",
            "dpms off",
        );
    }

    #[test]
    fn monitors_are_set_in_either_form() {
        let args =
            json!({ "output": "DVI-I-1", "mode": "1920x1080@60", "scale": 1, "transform": 1 });
        let (_, sent) = hyprland(true, "set_monitor", args.clone());
        assert!(
            sent[0].starts_with("eval hl.monitor({ output = 'DVI-I-1'"),
            "{sent:?}"
        );
        assert!(
            sent[0].contains("transform = 1") && sent[0].contains("scale = '1'"),
            "{sent:?}"
        );
        let (_, sent) = hyprland(false, "set_monitor", args);
        assert_eq!(
            sent[1],
            "keyword monitor DVI-I-1, 1920x1080@60, auto, 1, transform, 1"
        );
    }

    #[test]
    fn nothing_a_module_passes_can_become_code() {
        let bad = "'}) hl.dsp.exec_cmd('true') --";
        for (method, args) in [
            ("focus", json!({ "workspace": bad })),
            ("focus", json!({ "window": bad })),
            ("focus", json!({ "direction": bad })),
            ("move", json!({ "workspace": bad })),
            ("close", json!({ "window": "c3" })),
            ("set_monitor", json!({ "output": bad })),
            ("set_monitor", json!({ "output": "eDP-1", "x = 1, y": 1 })),
            (
                "set_monitor",
                json!({ "output": "eDP-1", "transform": bad }),
            ),
            ("screens", json!("off")),
            ("knead.act", json!({ "action": "exec", "command": "true" })),
            ("knead.act", json!({ "action": "overview" })),
            ("eval", json!("hl.dsp.exit()")),
        ] {
            let (done, sent) = hyprland(true, method, args.clone());
            assert!(
                done.is_err() && sent.is_empty(),
                "{method} {args}: {sent:?}"
            );
        }
        let (_, sent) = hyprland(
            true,
            "set_monitor",
            json!({ "output": "eDP-1", "mode": bad }),
        );
        assert!(
            sent[0].contains(r"mode = '\'}) hl.dsp.exec_cmd(\'true\') --'"),
            "{sent:?}"
        );
    }
}
