//! Colours, sizes and motion: Knead's when it is there, else the wallpaper's,
//! else the defaults in `ui/theme.slint` (which are Knead's).

use std::{
    env,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use serde_json::Value;
use slint::{Color, ComponentHandle, SharedString, Timer, TimerMode};

use crate::{Reporter, Theme};

/// How far text must stand out from what is behind it.
const CONTRAST: f32 = 4.5;

fn colour(value: &Value) -> Option<Color> {
    let text = value.as_str()?;
    if let Some(hex) = text.strip_prefix("rgba(").and_then(|t| t.strip_suffix(')')) {
        let [r, g, b, a] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
        return Some(Color::from_argb_u8(a, r, g, b));
    }
    let hex = text.strip_prefix('#').filter(|h| h.len() == 6)?;
    let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some(Color::from_rgb_u8(r, g, b))
}

fn is_light(c: Color) -> bool {
    0.3 * f32::from(c.red()) + 0.59 * f32::from(c.green()) + 0.11 * f32::from(c.blue()) > 115.0
}

fn brightness(c: Color) -> f32 {
    let line = |byte: u8| {
        let c = f32::from(byte) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * line(c.red()) + 0.7152 * line(c.green()) + 0.0722 * line(c.blue())
}

fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (brightness(a), brightness(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn mix(a: Color, b: Color, of_a: f32) -> Color {
    let part = |a: u8, b: u8| (f32::from(a) * of_a + f32::from(b) * (1.0 - of_a)).round() as u8;
    Color::from_rgb_u8(
        part(a.red(), b.red()),
        part(a.green(), b.green()),
        part(a.blue(), b.blue()),
    )
}

/// `colour`, made lighter or darker until it can be read on `behind`.
fn readable(colour: Color, behind: Color) -> Color {
    let white = Color::from_rgb_u8(255, 255, 255);
    let black = Color::from_rgb_u8(0, 0, 0);
    let far = if contrast(white, behind) > contrast(black, behind) {
        white
    } else {
        black
    };
    (0..20)
        .map(|i| mix(far, colour, i as f32 / 20.0))
        .find(|c| contrast(*c, behind) >= CONTRAST)
        .unwrap_or(far)
}

/// Motion and fade in milliseconds and whether it overshoots, from Knead's
/// spring.
fn timing(stiffness: f64, damping: f64, instant: bool) -> (i64, i64, bool) {
    if instant || stiffness <= 0.0 || damping <= 0.0 {
        return (0, 0, false);
    }
    let half = damping / 2.0;
    let slowest = half - (half * half - stiffness).max(0.0).sqrt();
    let motion = (4000.0 / slowest).clamp(80.0, 600.0).round() as i64;
    (motion, motion / 2, half / stiffness.sqrt() < 0.6)
}

/// Use what Knead says about itself.
pub fn from_knead(window: &Reporter, all: &Value) {
    let theme = window.global::<Theme>();
    macro_rules! take {
        ($read:expr; $($name:literal $set:ident,)*) => {
            $(if let Some(value) = $read(&all[$name]) { theme.$set(value); })*
        };
    }
    take! { colour;
        "panel_colour" set_bg, "text_colour" set_fg, "active_border" set_accent,
        "on_accent" set_on, "raise" set_raise, "raise2" set_raise2, "mute" set_mute,
        "button_hover" set_button_hover, "line_hover" set_line_hover,
    }
    take! { |v: &Value| v.as_f64().map(|n| n as f32);
        "text_note" set_text_note, "text_label" set_text_label,
        "text_body" set_text_body, "text_heading" set_text_heading,
        "radius_dot" set_radius_dot, "radius_chip" set_radius_chip,
        "radius_control" set_radius_control, "radius_row" set_radius_row,
        "radius_card" set_radius_card, "space_adjacent" set_space_adjacent,
        "space_tight" set_space_tight, "space_snug" set_space_snug,
        "space_base" set_space_base, "space_large" set_space_large,
        "space_wider" set_space_wider, "space_section" set_space_section,
        "border_none" set_border_none, "border_thin" set_border_thin,
        "border_focus" set_border_focus, "size_button" set_size_button,
        "size_row" set_size_row, "touch_target" set_touch_target,
        "icon_line" set_icon_line,
    }
    if let Some(day) = all["day"].as_bool() {
        theme.set_day(day);
    }
    if let Some(font) = all["font"].as_str() {
        theme.set_font(font.into());
    }
    if let Some(mono) = all["mono"].as_str() {
        theme.set_mono(mono.into());
    }
    let spring = &all["spring"];
    if let (Some(stiffness), Some(damping)) =
        (spring["stiffness"].as_f64(), spring["damping"].as_f64())
    {
        let (motion, fade, bouncy) = timing(stiffness, damping, spring["instant"] == true);
        theme.set_motion(motion);
        theme.set_fade(fade);
        theme.set_bouncy(bouncy);
    }
    let own = all["glyphs"].as_object().cloned().unwrap_or_default();
    let turn = if own.is_empty() {
        0
    } else {
        theme.get_glyphs() + 1
    };
    theme.on_glyph(move |name, _| {
        let drawing = own.get(name.as_str()).and_then(Value::as_str);
        SharedString::from(drawing.unwrap_or_default())
    });
    theme.set_glyphs(turn);
    window.invoke_match_tone();
}

/// Where the colours of the wallpaper are kept.
fn palette() -> Option<PathBuf> {
    let absolute = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let cache = absolute("XDG_CACHE_HOME").or_else(|| Some(absolute("HOME")?.join(".cache")))?;
    Some(cache.join("bread/palette.json"))
}

fn from_palette(window: &Reporter, all: &Value) {
    let theme = window.global::<Theme>();
    if let (Some(bg), Some(fg)) = (
        colour(&all["special"]["background"]),
        colour(&all["special"]["foreground"]),
    ) {
        let fg = readable(fg, bg);
        theme.set_bg(bg);
        theme.set_fg(fg);
        theme.set_mute(readable(mix(fg, bg, 0.6), bg));
        theme.set_day(is_light(bg));
    }
    if let Some(accent) = colour(&all["colors"]["color4"]) {
        theme.set_accent(accent);
        let ink = if is_light(accent) { 0x10 } else { 0xff };
        theme.set_on(Color::from_rgb_u8(ink, ink, ink));
    }
    window.invoke_match_tone();
}

/// Follow Knead for as long as it runs. Returns false if it is not there.
fn follow_knead(window: &Reporter) -> bool {
    // Not every program is started by Knead, but all know its display.
    let guess = || {
        let folder = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?);
        let mut name = std::ffi::OsString::from("knead-");
        name.push(env::var_os("WAYLAND_DISPLAY")?);
        name.push(".sock");
        Some(folder.join(name))
    };
    let known = env::var_os("KNEAD_SOCKET").map(PathBuf::from);
    let Some(path) = known.or_else(guess) else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    // The answer to the first is the settings, and later ones come by themselves.
    let asked = stream.write_all(b"{\"request\":\"settings\"}\n{\"request\":\"subscribe\"}\n");
    if asked.is_err() {
        return false;
    }
    let window = window.as_weak();
    std::thread::spawn(move || {
        for (n, line) in BufReader::new(stream).lines().enumerate() {
            let Some(mut said) = line
                .ok()
                .and_then(|l| serde_json::from_str::<Value>(&l).ok())
            else {
                return;
            };
            if n == 0 || said["event"] == "settings" {
                let settings = said["data"].take();
                let _ = window.upgrade_in_event_loop(move |w| from_knead(&w, &settings));
            }
        }
    });
    true
}

/// Take the look and keep it current. The returned timer must be kept for as
/// long as the window, or the wallpaper is no longer followed.
pub fn follow(window: &Reporter) -> Option<Timer> {
    if follow_knead(window) {
        return None;
    }
    let path = palette()?;
    let window = window.as_weak();
    let mut seen: Option<SystemTime> = None;
    let mut read = move || {
        let changed = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if changed == seen {
            return;
        }
        seen = changed;
        let text = std::fs::read(&path).ok();
        let all = text.and_then(|t| serde_json::from_slice::<Value>(&t).ok());
        if let (Some(all), Some(window)) = (all, window.upgrade()) {
            from_palette(&window, &all);
        }
    };
    read();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(2), read);
    Some(timer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knead_colours_are_read_in_both_forms() {
        let read = |s: &str| colour(&Value::from(s));
        assert_eq!(read("rgba(0b1013ff)"), Some(Color::from_rgb_u8(11, 16, 19)));
        assert_eq!(read("#0b1013"), Some(Color::from_rgb_u8(11, 16, 19)));
        assert_eq!(read("blue"), None);
    }

    #[test]
    fn springs_become_durations() {
        assert_eq!(timing(420.0, 32.0, false), (250, 125, false));
        assert_eq!(timing(380.0, 18.0, false), (444, 222, true));
        assert_eq!(timing(420.0, 32.0, true), (0, 0, false));
    }

    #[test]
    fn unreadable_wallpaper_text_is_corrected() {
        let dark = Color::from_rgb_u8(16, 16, 16);
        let fixed = readable(Color::from_rgb_u8(40, 40, 40), dark);
        assert!(contrast(fixed, dark) >= CONTRAST);
    }
}
