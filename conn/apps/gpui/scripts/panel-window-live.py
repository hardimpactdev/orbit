#!/usr/bin/env python3
"""Checks what AppKit has for the panel windows of a running conn-app (`--features automation`).

Open at least one panel window first, or start the app with a `panel_windows.json` in its
CONN_GPUI_CONFIG_DIR. Reads the port from $CONN_GPUI_AUTOMATION, as `automate.py` does.
"""
import json
import os
import socket
import sys

UNDER_WINDOW_BACKGROUND = 21
FOLLOWS_WINDOW, ACTIVE = 0, 1


def windows():
    port_file = os.environ.get("CONN_GPUI_AUTOMATION", "/tmp/conn-gpui-dev/automation-port")
    with open(port_file) as file:
        port = int(file.read().strip())
    with socket.create_connection(("127.0.0.1", port), timeout=30) as connection:
        stream = connection.makefile("rw")
        stream.write('{"cmd":"windows"}\n')
        stream.flush()
        return json.loads(stream.readline())["result"]


def main():
    found = windows()
    panels = [window for window in found if window["panelWindow"]]
    others = [window for window in found if not window["panelWindow"]]
    failures = []

    def check(holds, what):
        print(("ok   " if holds else "FAIL ") + what)
        if not holds:
            failures.append(what)

    check(len(panels) > 0, f"{len(panels)} panel window(s) open")
    for at, window in enumerate(panels):
        name = f"panel window {at}: "
        check(window["resizable"], name + "has the resizable style")
        check(window["shadow"], name + "has the system's shadow")
        check(not window["opaque"], name + "is transparent, so the material shows")
        shown = window["buttons"]
        check(shown in ([True] * 3, [False] * 3), name + f"close, minimise and zoom: {shown}")
        check(
            window["materials"] == [[UNDER_WINDOW_BACKGROUND, ACTIVE]],
            name + "has the main window's material, always active",
        )
    check(any(all(window["buttons"]) for window in panels), "a panel window shows its buttons")
    for window in others:
        check(
            window["materials"] == [[UNDER_WINDOW_BACKGROUND, FOLLOWS_WINDOW]],
            "the main window's material follows its window",
        )
        check(all(window["buttons"]) and window["resizable"], "the main window's buttons and style")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
