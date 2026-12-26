//! Follows Knead, and reports its changes as the Hyprland events they match,
//! so rules and modules work the same in both.
//!
//! Knead sends its whole state after each change. The events are the
//! differences between one state and the next.

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Result};
use bread_shared::{now_unix_ms, AdapterSource, RawEvent};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::lua::knead_compat::sockets;

#[derive(Debug, Clone, Default, PartialEq)]
struct Window {
    app: String,
    title: String,
    /// None while it is put away in the bar.
    workspace: Option<u64>,
}

/// The parts of Knead's state that have events.
#[derive(Debug, Clone, Default, PartialEq)]
struct Seen {
    active: Option<u64>,
    workspaces: Vec<u64>,
    windows: BTreeMap<u64, Window>,
    focused: Option<u64>,
    screens: Vec<String>,
    /// Bars and panels, one entry for each that is open.
    layers: Vec<String>,
}

impl Seen {
    fn read(state: &Value) -> Self {
        let mut seen = Self::default();
        for (id, window) in state["windows"].as_object().into_iter().flatten() {
            let text = |key: &str| window[key].as_str().unwrap_or_default().to_string();
            if let Ok(id) = id.parse() {
                let window = Window {
                    app: text("app"),
                    title: text("title"),
                    workspace: None,
                };
                seen.windows.insert(id, window);
            }
        }
        let layers = state["layers"].as_array().into_iter().flatten();
        seen.layers = layers
            .filter_map(|l| Some(l.as_str()?.to_string()))
            .collect();
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        for screen in list(&state["screens"]) {
            seen.screens
                .extend(screen["name"].as_str().map(str::to_string));
            for workspace in list(&screen["workspaces"]) {
                seen.add_workspace(&workspace, screen["active"] == true);
            }
        }
        // An older Knead only tells about the screen in use.
        if seen.screens.is_empty() {
            for workspace in list(&state["workspaces"]) {
                seen.add_workspace(&workspace, true);
            }
        }
        seen.workspaces.sort_unstable();
        seen
    }

    /// `here` is whether its screen is the one in use.
    fn add_workspace(&mut self, workspace: &Value, here: bool) {
        let Some(number) = workspace["number"].as_u64() else {
            return;
        };
        if !self.workspaces.contains(&number) {
            self.workspaces.push(number);
        }
        if here && workspace["active"] == true {
            self.active = Some(number);
        }
        for window in workspace["windows"].as_array().into_iter().flatten() {
            let Some(id) = window["id"].as_u64() else {
                continue;
            };
            if let Some(known) = self.windows.get_mut(&id) {
                known.workspace = Some(number);
            }
            if here && window["focused"] == true {
                self.focused = Some(id);
            }
        }
    }

    /// What Hyprland would have said on the way from `self` to `next`.
    fn events_to(&self, next: &Self) -> Vec<(&'static str, String)> {
        let mut events = Vec::new();
        let place = |w: &Window| w.workspace.map(|n| n.to_string()).unwrap_or_default();
        for screen in only_in(&next.screens, &self.screens) {
            events.push(("monitoradded", screen));
        }
        for layer in only_in(&next.layers, &self.layers) {
            events.push(("openlayer", layer));
        }
        for number in &next.workspaces {
            if !self.workspaces.contains(number) {
                events.push(("createworkspace", number.to_string()));
            }
        }
        for (id, window) in &next.windows {
            match self.windows.get(id) {
                None => events.push((
                    "openwindow",
                    format!("{id:x},{},{},{}", place(window), window.app, window.title),
                )),
                Some(old) if old.workspace != window.workspace && window.workspace.is_some() => {
                    events.push(("movewindow", format!("{id:x},{}", place(window))));
                }
                Some(_) => {}
            }
        }
        for id in self.windows.keys() {
            if !next.windows.contains_key(id) {
                events.push(("closewindow", format!("{id:x}")));
            }
        }
        if let Some(active) = next.active.filter(|_| next.active != self.active) {
            events.push(("workspace", active.to_string()));
        }
        let front = |seen: &Self| {
            let id = seen.focused?;
            let window = seen.windows.get(&id)?;
            Some((id, format!("{},{}", window.app, window.title)))
        };
        let (before, now) = (front(self), front(next));
        if before != now {
            let (id, text) = match now {
                Some((id, text)) => (format!("{id:x}"), text),
                None => (String::new(), ",".to_string()),
            };
            events.push(("activewindow", text));
            if self.focused != next.focused {
                events.push(("activewindowv2", id));
            }
        }
        for number in &self.workspaces {
            if !next.workspaces.contains(number) {
                events.push(("destroyworkspace", number.to_string()));
            }
        }
        for layer in only_in(&self.layers, &next.layers) {
            events.push(("closelayer", layer));
        }
        for screen in only_in(&self.screens, &next.screens) {
            events.push(("monitorremoved", screen.clone()));
            events.push(("monitorremovedv2", format!("0,{screen},")));
        }
        events
    }

    fn snapshot(&self) -> Value {
        let workspace = |n: u64| json!({ "id": n, "name": n.to_string() });
        let window = self
            .focused
            .and_then(|id| Some((id, self.windows.get(&id)?)));
        json!({
            "monitors": self.screens.iter().map(|n| json!({ "name": n })).collect::<Vec<_>>(),
            "workspaces": self.workspaces.iter().map(|n| workspace(*n)).collect::<Vec<_>>(),
            "active_workspace": self.active.map(workspace),
            "active_window": window.map(|(id, w)| json!({
                "address": format!("0x{id:x}"), "class": w.app, "title": w.title,
            })),
        })
    }
}

/// What is in `these` more often than in `those`.
fn only_in(these: &[String], those: &[String]) -> Vec<String> {
    let mut left = those.to_vec();
    let mut extra = Vec::new();
    for name in these {
        match left.iter().position(|n| n == name) {
            Some(at) => drop(left.swap_remove(at)),
            None => extra.push(name.clone()),
        }
    }
    extra
}

/// A running Knead. A socket left behind by an old one does not answer.
pub async fn find() -> Option<UnixStream> {
    for path in sockets() {
        if let Ok(stream) = UnixStream::connect(&path).await {
            debug!("following Knead at {}", path.display());
            return Some(stream);
        }
    }
    None
}

async fn send(tx: &mpsc::Sender<RawEvent>, kind: &str, payload: Value) -> Result<()> {
    tx.send(RawEvent {
        source: AdapterSource::Hyprland,
        kind: kind.to_string(),
        payload,
        timestamp: now_unix_ms(),
    })
    .await
    .map_err(|_| anyhow!("raw channel closed"))
}

pub async fn follow(mut stream: UnixStream, tx: &mpsc::Sender<RawEvent>) -> Result<()> {
    stream.write_all(b"{\"request\":\"subscribe\"}\n").await?;
    let mut lines = BufReader::new(stream).lines();
    let Some(first) = lines.next_line().await? else {
        bail!("Knead closed the socket");
    };
    let reply: Value = serde_json::from_str(&first)?;
    if reply["ok"] != true {
        bail!("Knead refused: {}", reply["error"]);
    }
    let mut seen = Seen::read(&reply["data"]);
    send(tx, "hyprland.snapshot", seen.snapshot()).await?;

    while let Some(line) = lines.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        if event["event"] == "reloaded" {
            let payload =
                json!({ "kind": "configreloaded", "raw": "configreloaded>>", "data": "" });
            send(tx, "hyprland.event", payload).await?;
        }
        if event["event"] != "state" {
            continue;
        }
        let next = Seen::read(&event["data"]);
        for (kind, data) in seen.events_to(&next) {
            let raw = format!("{kind}>>{data}");
            let payload = json!({ "kind": kind, "raw": raw, "data": data });
            send(tx, "hyprland.event", payload).await?;
        }
        seen = next;
    }
    warn!("knead socket closed");
    Err(anyhow!("knead socket closed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(active: u64, spaces: &[(u64, &[u64])], focused: u64, windows: &[u64]) -> Seen {
        let spaces: Vec<Value> = spaces
            .iter()
            .map(|(number, ids)| {
                let here: Vec<Value> = ids
                    .iter()
                    .map(|id| json!({ "id": id, "focused": *id == focused }))
                    .collect();
                json!({ "number": number, "active": *number == active, "windows": here })
            })
            .collect();
        let windows: serde_json::Map<String, Value> = windows
            .iter()
            .map(|id| (id.to_string(), json!({ "app": "kitty", "title": "a, b" })))
            .collect();
        Seen::read(&json!({ "workspaces": spaces, "windows": windows }))
    }

    #[test]
    fn an_opened_window_is_reported_like_hyprland_does() {
        let before = state(1, &[(1, &[])], 0, &[]);
        let after = state(1, &[(1, &[10]), (2, &[])], 10, &[10]);
        assert_eq!(
            before.events_to(&after),
            vec![
                ("createworkspace", "2".to_string()),
                ("openwindow", "a,1,kitty,a, b".to_string()),
                ("activewindow", "kitty,a, b".to_string()),
                ("activewindowv2", "a".to_string()),
            ]
        );
    }

    #[test]
    fn moving_closing_and_changing_workspace_are_reported() {
        let before = state(1, &[(1, &[1, 2]), (2, &[])], 1, &[1, 2]);
        let moved = state(2, &[(1, &[2]), (2, &[1])], 1, &[1, 2]);
        assert_eq!(
            before.events_to(&moved),
            vec![
                ("movewindow", "1,2".to_string()),
                ("workspace", "2".to_string()),
            ]
        );
        let closed = state(1, &[(1, &[2])], 2, &[2]);
        let kinds: Vec<_> = moved.events_to(&closed).iter().map(|(k, _)| *k).collect();
        assert_eq!(
            kinds,
            [
                "closewindow",
                "workspace",
                "activewindow",
                "activewindowv2",
                "destroyworkspace"
            ]
        );
    }

    #[test]
    fn nothing_is_reported_when_nothing_changed() {
        let one = state(1, &[(1, &[1])], 1, &[1]);
        assert!(one.events_to(&one.clone()).is_empty());
    }

    #[test]
    fn the_first_state_becomes_a_snapshot() {
        let snapshot = state(1, &[(1, &[255])], 255, &[255]).snapshot();
        assert_eq!(snapshot["active_window"]["address"], "0xff");
        assert_eq!(snapshot["active_workspace"]["name"], "1");
    }

    #[test]
    fn screens_and_panels_are_reported() {
        let state = |screens: &[&str], layers: &[&str]| {
            let one = |name: &&str| json!({ "name": name, "active": *name == "eDP-1", "workspaces": [{ "number": 1, "active": true }] });
            let screens: Vec<Value> = screens.iter().map(one).collect();
            Seen::read(&json!({ "screens": screens, "layers": layers }))
        };
        let alone = state(&["eDP-1"], &["bar"]);
        let docked = state(&["DVI-I-1", "eDP-1"], &["bar", "bar", "find"]);
        assert_eq!(
            alone.events_to(&docked),
            vec![
                ("monitoradded", "DVI-I-1".to_string()),
                ("openlayer", "bar".to_string()),
                ("openlayer", "find".to_string()),
            ]
        );
        let kinds: Vec<_> = docked.events_to(&alone).iter().map(|(k, _)| *k).collect();
        assert_eq!(
            kinds,
            [
                "closelayer",
                "closelayer",
                "monitorremoved",
                "monitorremovedv2"
            ]
        );
        assert_eq!(docked.snapshot()["monitors"][0]["name"], "DVI-I-1");
    }
}
