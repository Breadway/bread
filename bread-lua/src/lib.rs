//! The part of the `bread` Lua API that is the same wherever a script runs:
//! in breadd, in its module host, and in Knead.
//!
//! Each of them brings its own events and timers (`on`, `once`, `off`,
//! `after`, `cancel`, `emit`) and its own way to reach the system. What can
//! be built on top of those, or needs nothing at all, is only here.
//! [`SAME`] is a script that all of them have to pass.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mlua::{Lua, LuaSerdeExt, SerializeOptions, Table, Value};
use serde::Serialize;

pub use bread_shared::{glob::matches_pattern, now_unix_ms};

/// Checks everything that is shared, and then emits `bread.same.done` with
/// `failed`, a list of what is different. Needs `on`, `once`, `off`, `after`,
/// `cancel` and `emit`, and skips tables that a host does not have.
pub const SAME: &str = include_str!("same.lua");

/// Repeating faster than this would only waste battery.
const LEAST_INTERVAL: u64 = 10;

/// What only modules in breadd have. Used to explain why it is missing.
const ONLY_BREADD: [&str; 9] = [
    "module",
    "widget",
    "bluetooth",
    "hyprland",
    "compositor",
    "workflow",
    "profile",
    "exec_capture",
    "filter",
];

/// Missing things are `nil` in Lua. mlua would make them a special null value,
/// which `if not value` does not catch.
pub fn to_lua<'lua, T>(lua: &'lua Lua, value: &T) -> mlua::Result<Value<'lua>>
where
    T: Serialize + ?Sized,
{
    let options = SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false);
    lua.to_value_with(value, options)
}

/// A value a script sends along with an event. Nothing, or what cannot be sent
/// such as a function, is an empty table.
pub fn event_data(lua: &Lua, value: Value) -> serde_json::Value {
    let empty = || serde_json::json!({});
    match value {
        Value::Nil => empty(),
        value => lua.from_value(value).unwrap_or_else(|_| empty()),
    }
}

/// The delay of `after` and `every`, given in milliseconds.
pub fn delay(milliseconds: f64, repeating: bool) -> mlua::Result<Duration> {
    if !(0.0..=1e12).contains(&milliseconds) {
        return Err(mlua::Error::RuntimeError(
            "the delay must be a number of milliseconds".into(),
        ));
    }
    let least = if repeating { LEAST_INTERVAL } else { 0 };
    Ok(Duration::from_millis((milliseconds as u64).max(least)))
}

/// Walk a dotted path. Nothing if any part of it is not there.
pub fn lookup<'a>(state: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    if path.is_empty() {
        return Some(state);
    }
    path.split('.')
        .try_fold(state, |value, part| value.get(part))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// `~` and `~/something` are in the home folder.
pub fn expand(path: &str) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => return path.into(),
    };
    match home() {
        Some(home) if rest.len() < 2 => home,
        Some(home) => home.join(rest.trim_start_matches('/')),
        None => path.into(),
    }
}

/// `spawn`, `wait`, `wait_any`, `wait_all`, `debounce` and `json`. The host's
/// events and timers must be in `bread` by now or be put there before a script
/// runs.
pub fn install_helpers(lua: &Lua, bread: &Table) -> mlua::Result<()> {
    let json = lua.create_table()?;
    let decode = lua.create_function(|lua, text: String| {
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) => to_lua(lua, &value).map(|value| (value, None)),
            Err(error) => Ok((Value::Nil, Some(error.to_string()))),
        }
    })?;
    json.set("decode", decode)?;
    bread.set("json", json)?;
    lua.load(include_str!("helpers.lua"))
        .set_name("@bread helpers")
        .call(bread.clone())
}

/// `log`, `warn` and `error`, for any value. `write` gets the level and text.
pub fn install_logging(
    lua: &Lua,
    bread: &Table,
    write: impl Fn(&str, &str) + Clone + 'static,
) -> mlua::Result<()> {
    let tostring: mlua::Function = lua.globals().get("tostring")?;
    let tostring = std::rc::Rc::new(lua.create_registry_value(tostring)?);
    for level in ["log", "warn", "error"] {
        let (write, tostring) = (write.clone(), tostring.clone());
        let log = lua.create_function(move |lua, value: Value| {
            let tostring: mlua::Function = lua.registry_value(&tostring)?;
            let text: mlua::String = tostring.call(value)?;
            write(level, &text.to_string_lossy());
            Ok(())
        })?;
        bread.set(level, log)?;
    }
    Ok(())
}

/// The parts of `fs` that only look. Files longer than `most` are not read, and
/// neither is anything that could wait for ever, such as a pipe.
pub fn reading(lua: &Lua, most: u64) -> mlua::Result<Table<'_>> {
    let fs = lua.create_table()?;
    let read = move |_: &Lua, path: String| Ok(read(&expand(&path), most));
    fs.set("read", lua.create_function(read)?)?;
    let exists = |_: &Lua, path: String| Ok(expand(&path).exists());
    fs.set("exists", lua.create_function(exists)?)?;
    let readlink = |_: &Lua, path: String| {
        let to = std::fs::read_link(expand(&path)).ok();
        Ok(to.map(|to| to.to_string_lossy().into_owned()))
    };
    fs.set("readlink", lua.create_function(readlink)?)?;
    let expanded = |_: &Lua, path: String| Ok(expand(&path).to_string_lossy().into_owned());
    fs.set("expand", lua.create_function(expanded)?)?;
    Ok(fs)
}

fn read(path: &Path, most: u64) -> Option<String> {
    let info = std::fs::metadata(path).ok()?;
    if !info.is_file() || info.len() > most {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// `machine.name`, `tags` and `has_tag`.
pub fn machine(lua: &Lua) -> mlua::Result<Table<'_>> {
    let machine = lua.create_table()?;
    machine.set("name", lua.create_function(|_, ()| Ok(machine_name()))?)?;
    machine.set("tags", lua.create_function(|_, ()| Ok(machine_tags()))?)?;
    let has = |_: &Lua, tag: String| Ok(machine_tags().contains(&tag));
    machine.set("has_tag", lua.create_function(has)?)?;
    Ok(machine)
}

/// `sync.toml` is written by other tools, if at all.
fn about_machine() -> Option<toml::Value> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let config = config.filter(|path| path.is_absolute());
    let config = config.or_else(|| Some(home()?.join(".config")))?;
    let text = std::fs::read_to_string(config.join("bread/sync.toml")).ok()?;
    text.parse::<toml::Value>().ok()?.get("machine").cloned()
}

fn machine_name() -> String {
    let given = about_machine().and_then(|m| Some(m.get("name")?.as_str()?.to_owned()));
    given.unwrap_or_else(|| {
        ["/proc/sys/kernel/hostname", "/etc/hostname"]
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|name| name.trim().to_owned())
            .find(|name| !name.is_empty())
            .unwrap_or_else(|| "unknown".into())
    })
}

fn machine_tags() -> Vec<String> {
    let tags = about_machine().and_then(|m| m.get("tags")?.as_array().cloned());
    let tags = tags.into_iter().flatten();
    tags.filter_map(|tag| tag.as_str().map(ToOwned::to_owned))
        .collect()
}

/// For a mistake in a script that runs in Knead: whether it uses something that
/// is only in breadd, and so belongs there.
pub fn only_in_breadd(error: &str) -> Option<&'static str> {
    if !error.contains("a nil value") {
        return None;
    }
    let is_it = |name: &&&str| error.contains(&format!("(field '{name}')"));
    ONLY_BREADD.iter().find(is_it).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_things_are_nil() {
        let lua = Lua::new();
        let value = serde_json::json!({ "a": null, "b": [1, null], "c": [] });
        lua.globals()
            .set("v", to_lua(&lua, &value).unwrap())
            .unwrap();
        lua.load("assert(v.a == nil and v.b[1] == 1 and v.b[2] == nil and #v.c == 0)")
            .exec()
            .unwrap();
        // An empty list is still one when it comes back.
        let back: serde_json::Value = lua.from_value(lua.globals().get("v").unwrap()).unwrap();
        assert_eq!(back["c"], serde_json::json!([]));
        assert_eq!(event_data(&lua, Value::Nil), serde_json::json!({}));
    }

    #[test]
    fn delays_are_checked() {
        assert_eq!(delay(1.9, false).unwrap(), Duration::from_millis(1));
        assert_eq!(delay(0.0, true).unwrap(), Duration::from_millis(10));
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(delay(bad, false).is_err());
        }
    }

    #[test]
    fn paths_into_state() {
        let state = serde_json::json!({ "a": { "b": 7 } });
        assert_eq!(lookup(&state, "a.b").unwrap(), 7);
        assert_eq!(lookup(&state, "").unwrap(), &state);
        assert!(lookup(&state, "a.x.y").is_none());
    }

    #[test]
    fn only_plain_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "words").unwrap();
        assert_eq!(read(&file, 5).as_deref(), Some("words"));
        assert_eq!(read(&file, 4), None);
        assert_eq!(read(dir.path(), 99), None);
        assert_eq!(read(Path::new("/dev/zero"), u64::MAX), None);
    }

    #[test]
    fn what_belongs_in_breadd_is_named() {
        let error = |code: &str| {
            let lua = Lua::new();
            lua.globals()
                .set("bread", lua.create_table().unwrap())
                .unwrap();
            lua.load(code).exec().unwrap_err().to_string()
        };
        assert_eq!(
            only_in_breadd(&error("bread.widget.register({})")),
            Some("widget")
        );
        assert_eq!(only_in_breadd(&error("bread.module({})")), Some("module"));
        assert_eq!(only_in_breadd(&error("bread.typo()")), None);
        assert_eq!(only_in_breadd(&error("error('widget')")), None);
    }
}
