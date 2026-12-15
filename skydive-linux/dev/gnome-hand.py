"""Test hand for the headless GNOME session: screenshots and key presses
through mutter's own RemoteDesktop/ScreenCast D-Bus API, so a test can see
and answer the portal dialog the way a user would.

    gnome-hand.py click:1211,506 key:Shift_L+Tab key:Return shot:FILE.png wait:1

It sees and clicks on one monitor: the primary one, or the one GNOME_HAND_MONITOR
names (a connector, e.g. Meta-0).

Run inside the session: dev/headless-gnome.sh run python3 dev/gnome-hand.py ...
"""

import os
import shutil
import subprocess
import tempfile
import sys

from gi.repository import Gio, GLib

BUS = Gio.bus_get_sync(Gio.BusType.SESSION)
MUTTER_RD = "org.gnome.Mutter.RemoteDesktop"
MUTTER_SC = "org.gnome.Mutter.ScreenCast"


def call(name, path, iface, method, args=None, sig=None):
    return BUS.call_sync(
        name, path, iface, method, args, GLib.VariantType(sig) if sig else None,
        Gio.DBusCallFlags.NONE, 5000, None,
    )


def keysym(name):
    table = {
        "Return": 0xFF0D, "Tab": 0xFF09, "Escape": 0xFF1B, "space": 0x20,
        "Left": 0xFF51, "Up": 0xFF52, "Right": 0xFF53, "Down": 0xFF54,
        "Shift_L": 0xFFE1, "Control_L": 0xFFE3, "Alt_L": 0xFFE9,
    }
    if name in table:
        return table[name]
    if len(name) == 1:
        return ord(name)
    raise SystemExit(f"unknown key {name}")


def session_with_stream():
    rd = call(MUTTER_RD, "/org/gnome/Mutter/RemoteDesktop", MUTTER_RD,
              "CreateSession", None, "(o)").unpack()[0]
    sid = BUS.call_sync(MUTTER_RD, rd, "org.freedesktop.DBus.Properties", "Get",
                        GLib.Variant("(ss)", (MUTTER_RD + ".Session", "SessionId")),
                        None, 0, 5000, None).unpack()[0]
    sc = call(MUTTER_SC, "/org/gnome/Mutter/ScreenCast", MUTTER_SC, "CreateSession",
              GLib.Variant("(a{sv})", ({"remote-desktop-session-id": GLib.Variant("s", sid)},)),
              "(o)").unpack()[0]
    stream = call(MUTTER_SC, sc, MUTTER_SC + ".Session", "RecordMonitor",
                  GLib.Variant("(sa{sv})", (os.environ.get("GNOME_HAND_MONITOR", ""),
                                            {"cursor-mode": GLib.Variant("u", 1)})),
                  "(o)").unpack()[0]
    node = {}
    loop = GLib.MainLoop()

    def added(_c, _s, _p, _i, _sig, params):
        node["id"] = params.unpack()[0]
        loop.quit()

    BUS.signal_subscribe(MUTTER_SC, MUTTER_SC + ".Stream", "PipeWireStreamAdded",
                         stream, None, 0, added)
    call(MUTTER_RD, rd, MUTTER_RD + ".Session", "Start")
    GLib.timeout_add(5000, loop.quit)
    loop.run()
    if "id" not in node:
        raise SystemExit("mutter gave no PipeWire stream")
    return rd, stream, node["id"]


def keys(rd, combo):
    # "Shift_L+Tab" holds the keys before the last one.
    syms = [keysym(k) for k in combo.split("+")] if combo != "+" else [ord("+")]
    for sym, down in [(k, True) for k in syms] + [(k, False) for k in reversed(syms)]:
        call(MUTTER_RD, rd, MUTTER_RD + ".Session", "NotifyKeyboardKeysym",
             GLib.Variant("(ub)", (sym, down)))
        GLib.usleep(20_000)
    GLib.usleep(80_000)


def click(rd, stream, x, y):
    for _ in range(2):
        call(MUTTER_RD, rd, MUTTER_RD + ".Session", "NotifyPointerMotionAbsolute",
             GLib.Variant("(sdd)", (stream, x, y)))
        GLib.usleep(50_000)
    for down in (True, False):
        call(MUTTER_RD, rd, MUTTER_RD + ".Session", "NotifyPointerButton",
             GLib.Variant("(ib)", (0x110, down)))
        GLib.usleep(60_000)


def main():
    """Actions run in one session, in order:
    key:Tab key:Shift_L+Tab click:X,Y shot:FILE wait:SECONDS"""
    rd, stream, node = session_with_stream()
    # One consumer for the whole run (a mutter stream takes one): it keeps
    # absolute pointer input mapped and writes the latest frame for shots.
    latest = tempfile.mkdtemp(prefix="gnome-hand-") + "/latest.png"
    sink = subprocess.Popen(
        ["gst-launch-1.0", "-q", "pipewiresrc", f"path={node}", "always-copy=true", "keepalive-time=250",
         "!", "videorate", "!", "video/x-raw,framerate=4/1", "!", "videoconvert",
         "!", "pngenc", "!", "multifilesink", f"location={latest}"])
    GLib.usleep(1_000_000)
    try:
        for action in sys.argv[1:]:
            verb, _, arg = action.partition(":")
            if verb == "key":
                keys(rd, arg)
            elif verb == "click":
                x, y = (float(v) for v in arg.split(","))
                click(rd, stream, x, y)
            elif verb == "wait":
                GLib.usleep(int(float(arg) * 1_000_000))
            elif verb == "shot":
                GLib.usleep(600_000)
                for _ in range(50):
                    if os.path.exists(latest):
                        break
                    GLib.usleep(100_000)
                shutil.copyfile(latest, arg)
            else:
                raise SystemExit(f"unknown action {action}")
    finally:
        sink.terminate()
        call(MUTTER_RD, rd, MUTTER_RD + ".Session", "Stop")


main()
