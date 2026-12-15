"""Test hand for the headless KWin session: clicks and keys through KWin's
own EIS socket (org.kde.KWin.EIS.RemoteDesktop), so a test can answer the
portal dialog the way a user would. The stand runs KWin with its permission
checks off, which is what opens that interface.

    dev/headless-kwin.sh run python3 dev/kwin-hand.py HELPER click:1146,707 key:Return wait:1

HELPER is the codex-skydive-linux binary; its `eis-hand` plays the steps.
"""

import subprocess
import sys

from gi.repository import Gio, GLib

SIZE = "1920x1200"
# Keyboard and pointer, the portal's device type bits.
DEVICES = 3

bus = Gio.bus_get_sync(Gio.BusType.SESSION)
reply, fds = bus.call_with_unix_fd_list_sync(
    "org.kde.KWin", "/org/kde/KWin/EIS/RemoteDesktop", "org.kde.KWin.EIS.RemoteDesktop",
    "connectToEIS", GLib.Variant("(i)", (DEVICES,)), GLib.VariantType("(hi)"),
    Gio.DBusCallFlags.NONE, 5000, None, None,
)
fd = fds.get(reply.unpack()[0])
helper, steps = sys.argv[1], sys.argv[2:]
sys.exit(subprocess.run([helper, "eis-hand", str(fd), SIZE, *steps], pass_fds=[fd]).returncode)
