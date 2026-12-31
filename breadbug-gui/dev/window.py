#!/usr/bin/env python3
"""Uses breadbug-gui with real key events in a hidden Knead, and pictures each
page. Run walkthrough.sh."""

import json
import os
import subprocess
import sys
import time

HOME = os.environ["HOME"]
assert HOME.startswith("/tmp/kn."), HOME
sys.path.insert(0, os.environ["KNEAD_REPO"] + "/scripts")
import smoke
from smoke import check, shot, until, windows

smoke.KEYS |= dict(zip("qwertyuiop", range(16, 26))) | dict(zip("asdfghjkl", range(30, 39)))
smoke.KEYS |= dict(zip("zxcvbnm", range(44, 51))) | {"down": 108, "up": 103, "space": 57}
TAB, ENTER, ESC, SHIFT = "tab", "\n", "esc", smoke.SHIFT

STATE = HOME + "/state"
CONFIG = HOME + "/config"
SAVED = HOME + "/saved.json"


def seed():
    store = STATE + "/bread/bugstore/apps"
    for name in ("clip", "pad"):
        os.makedirs(f"{store}/{name}", exist_ok=True)
    os.makedirs(STATE + "/bakery", exist_ok=True)
    os.makedirs(CONFIG + "/bread", exist_ok=True)
    now = int(time.time() * 1000)

    def line(path, **values):
        with open(path, "w") as f:
            f.write(json.dumps(values) + "\n")

    line(
        f"{store}/clip/log.jsonl",
        t=now - 60000,
        level="WARN",
        msg="sync failed for <EMAIL:1> from <IP:1>",
    )
    line(
        f"{store}/clip/markers.jsonl",
        t=now - 45000,
        kind="panic",
        app_version="0.3.1",
        message="called Option::unwrap() on a None value",
        frames=[{"symbol": "clip::sync::run"}],
    )
    line(
        f"{store}/pad/markers.jsonl",
        t=now - 3600000,
        kind="freeze",
        message="no heartbeat for 20s",
    )
    packages = {
        f"bread{a}": {"version": v, "name": f"bread{a}"}
        for a, v in (("clip", "0.3.1"), ("pad", "0.6.2"), ("bar", "0.4.0"))
    }
    with open(STATE + "/bakery/installed.json", "w") as f:
        json.dump({"track": "stable", "packages": packages}, f)
    with open(CONFIG + "/bread/breadbug.toml", "w") as f:
        f.write('upload_enabled = true\nendpoint = "http://127.0.0.1:9/"\n')


def start(*args, **extra):
    env = (
        os.environ
        | {"XDG_STATE_HOME": STATE, "XDG_CONFIG_HOME": CONFIG, "GTK_USE_PORTAL": "0"}
        | extra
    )
    app = subprocess.Popen([os.environ["BREADBUG"], *args], env=env)
    smoke.apps.append(app)
    until("the window opens", lambda: len(windows()) == 1)
    time.sleep(1.2)
    return app


def close(app):
    smoke.do("close")
    until("it closes", lambda: app.poll() is not None, 3)
    until("its window is gone", lambda: not windows(), 3)
    smoke.apps.remove(app)


def ticks(pid):
    fields = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def fake_chooser():
    """Stands in for the file chooser, which the hidden desktop has none of."""
    os.makedirs(HOME + "/bin", exist_ok=True)
    with open(HOME + "/bin/zenity", "w") as f:
        f.write(f"#!/bin/sh\necho {SAVED}\n")
    os.chmod(HOME + "/bin/zenity", 0o755)
    return f"{HOME}/bin:{os.environ['PATH']}"


def themes(tap):
    """Knead's changes reach the open window."""
    for name, values in (("6-light", {"tone": "light", "panel_colour": "rgba(f4f7f6ff)", "text_colour": "rgba(10201cff)", "active_border": "rgba(0f6a66ff)"}), ("6-still", {"motion": "none"})):
        said = smoke.ask({"request": "set", "values": values})
        check(f"Knead takes {values}", said["ok"], said)
        time.sleep(1)
        shot(name)
    smoke.ask({"request": "set", "values": {"tone": "dark", "motion": "usual", "panel_colour": "rgba(0b1013ff)", "text_colour": "rgba(e8f1efff)", "active_border": "rgba(6ee1c8ff)"}})
    time.sleep(1)


def saving(tap):
    tap(TAB, times=6)
    shot("7-save-focus")
    tap("space")
    time.sleep(1.5)
    shot("7-saved")
    ok = os.path.exists(SAVED)
    check("the report is saved where chosen", ok)
    if ok:
        check("only its owner can read it", os.stat(SAVED).st_mode & 0o777 == 0o600)
        with open(SAVED) as f:
            check("it holds the app", json.load(f)["app"]["id"] == "clip")


def failed_rebuild(tap):
    """A report that cannot be built leaves nothing to save or send."""
    close(smoke.apps[-1])
    marker = STATE + "/bread/bugstore/apps/clip/markers.jsonl"
    with open(marker) as f:
        original = f.read()
    start("--app", "clip", PATH=fake_chooser())
    with open(marker, "w") as f:
        f.write(json.dumps({"t": 1, "kind": "panic", "message": "sample crash message " * 60000}) + "\n")
    tap(ENTER)
    time.sleep(3)
    shot("7-build-error")
    if os.path.exists(SAVED):
        os.remove(SAVED)
    tap(ENTER)
    time.sleep(1)
    check("nothing from before can be saved", not os.path.exists(SAVED))
    with open(marker, "w") as f:
        f.write(original)


def main():
    seed()
    keys = smoke.Input()

    def tap(key, *mods, times=1):
        for _ in range(times):
            keys.tap(key, *mods)
            time.sleep(0.15)
        time.sleep(0.5)

    app = start()
    shot("1-consent")
    tap(ENTER)
    check(
        "Enter accepts the notice",
        os.path.exists(STATE + "/bread/breadbug/consent-shown"),
    )
    shot("2-pick")
    tap("down")
    shot("2-selected")
    tap(ENTER)
    shot("3-details")
    tap("down")
    shot("3-arrows")
    tap("up")
    tap(TAB)
    for c in "copy":
        keys.tap(c)
    time.sleep(0.4)
    shot("3-notes")
    tap(TAB, times=2)
    shot("3-focus")
    tap("space")
    time.sleep(2.5)
    shot("4-preview")
    tap(TAB)
    shot("4-text-focus")
    tap(TAB, times=2)
    shot("4-focus")
    tap("space")
    shot("4-full-report")
    tap(ESC)
    shot("4-again")
    tap(ESC)
    check("Escape steps back without closing", app.poll() is None)
    shot("3-back")
    tap(ESC)
    shot("2-back")
    tap(ESC)
    until("Escape closes from the first step", lambda: app.poll() is not None, 3)
    until("its window is gone", lambda: not windows(), 3)
    smoke.apps.remove(app)

    app = start("--app", "clip", PATH=fake_chooser())
    shot("5-preselected")
    tap(ENTER)
    time.sleep(2.5)
    shot("5-preview")
    themes(tap)
    saving(tap)
    failed_rebuild(tap)
    close(smoke.apps[-1])

    app = start("--app", "clip", PATH=fake_chooser())
    tap(ENTER)
    time.sleep(2.5)
    tap(TAB, times=7)
    shot("8-send-focus")
    tap("space")
    time.sleep(2)
    shot("8-sent")
    queued = os.listdir(STATE + "/bread/breadbug/queue")
    check("an unreachable server queues the report", len(queued) > 0, queued)
    close(app)

    # No Knead to ask: the wallpaper's colours, followed as they change.
    cache = HOME + "/cache/bread"
    os.makedirs(cache, exist_ok=True)

    def wallpaper(bg, fg, accent):
        with open(cache + "/palette.json", "w") as f:
            json.dump({"special": {"background": bg, "foreground": fg}, "colors": {"color4": accent}}, f)

    wallpaper("#1d1026", "#f3e8ff", "#d08bff")
    app = start(KNEAD_SOCKET=HOME + "/none", XDG_CACHE_HOME=HOME + "/cache")
    shot("9-wallpaper")
    wallpaper("#fdf6e3", "#33302a", "#b5651d")
    time.sleep(3)
    shot("9-wallpaper-changed")
    close(app)

    app = start("--app", "clip")
    mine = next(iter(windows()))
    # Splits alternate between beside and below, so the third halves the width again.
    for n in range(3):
        smoke.ask({"request": "do", "action": "show", "window": mine})
        smoke.terminal(f"beside{n}")
    smoke.ask({"request": "do", "action": "show", "window": mine})
    time.sleep(1.5)
    rect = windows()[mine]["rect"]
    check("tiled narrow", 0 < rect["w"] <= 520, rect)
    shot("10-narrow-details")
    tap(ENTER)
    time.sleep(2.5)
    shot("10-narrow-preview")
    before = ticks(app.pid)
    time.sleep(5)
    used = ticks(app.pid) - before
    check("it is still while nothing changes", used <= 2, f"{used} ticks in 5 s")

    for a in smoke.apps:
        a.kill()
    sys.exit(bool(smoke.failures))


main()
