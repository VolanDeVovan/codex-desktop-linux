#!/usr/bin/env bash
# Invisible GNOME for Skydive tests: headless mutter with a virtual monitor
# and XWayland, xdg-desktop-portal + xdg-desktop-portal-gnome on a private
# D-Bus session. The real portal stack (ScreenCast, RemoteDesktop,
# Clipboard) without touching the user's desktop, session bus, dconf,
# configuration or permission store.
#
#   dev/headless-gnome.sh start         # prints the env file
#   dev/headless-gnome.sh run CMD       # runs CMD inside the test session
#   dev/headless-gnome.sh helper ARGS   # the debug helper inside it, e.g. `helper toggle`
#   dev/headless-gnome.sh tool ARGS     # the debug skydive-stand inside it, e.g. `tool check`
#   dev/headless-gnome.sh stop
#
# SKYDIVE_GNOME_NO_INPUT=1 at start leaves the RemoteDesktop portal out: a
# desktop that shares its screen and gives no way to control it.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
case "${SKYDIVE_GNOME_LAYOUT:-one}" in
one)
  state="${XDG_RUNTIME_DIR:?}/skydive-gnome" display=wayland-skydive-gnome
  monitors="--virtual-monitor 1920x1200"
  ;;
two)
  state="${XDG_RUNTIME_DIR:?}/skydive-gnome-two" display=wayland-skydive-gnome-two
  monitors="--virtual-monitor 1920x1080 --virtual-monitor 3840x2160"
  ;;
*)
  echo "SKYDIVE_GNOME_LAYOUT is one or two" >&2
  exit 2
  ;;
esac

# shellcheck source=stand-lib.sh
source "$here/stand-lib.sh"

start() {
  if [ -f "$state/env" ] && [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; then
    echo "$state/env"
    return
  fi
  # Portal permissions and restore tokens of the test session live here
  # and survive restarts; the user's own are not touched.
  rm -f "$state/env" "$state/pid"
  mkdir -p "$state/data" "$state/state" "$state/config"
  install_desktop_file "$state/data"
  local mutter portal gnome_portal calculator editor
  mutter="$(pkg mutter)"
  portal="$(pkg xdg-desktop-portal)"
  gnome_portal="$(pkg xdg-desktop-portal-gnome)"
  calculator="$(pkg gnome-calculator)"
  editor="$(pkg gnome-text-editor)"

  # The portal reads its backends and its configuration from one folder.
  rm -rf "$state/portals"
  mkdir -p "$state/portals"
  ln -s "$gnome_portal"/share/xdg-desktop-portal/portals/*.portal "$state/portals/"
  if [ -n "${SKYDIVE_GNOME_NO_INPUT:-}" ]; then
    printf '[preferred]\ndefault=gnome\norg.freedesktop.impl.portal.RemoteDesktop=none\n' \
      >"$state/portals/portals.conf"
  fi

  cat >"$state/session.sh" <<EOF
set -u
export XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_DESKTOP_PORTAL_DIR=$state/portals
export XDG_CONFIG_HOME=$state/config XDG_STATE_HOME=$state/state XDG_DATA_HOME=$state/data
unset DISPLAY WAYLAND_DISPLAY
$mutter/bin/mutter --headless --wayland $monitors \
  --wayland-display $display >"$state/mutter.log" 2>&1 &
for _ in \$(seq 100); do [ -S "\$XDG_RUNTIME_DIR/$display" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=$display
# Mutter picks the X display itself and names it in its log.
x_display=
for _ in \$(seq 50); do
  x_display="\$(sed -n 's/.*Using public X11 display \\(:[0-9]*\\).*/\\1/p' "$state/mutter.log")"
  [ -n "\$x_display" ] && break
  sleep 0.1
done
# Mutter keeps the X authority in a file it names itself; a GNOME session
# publishes it to its clients, here it is the newest one.
x_authority="\$(ls -t "\$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* | head -1)"
export DISPLAY=\$x_display XAUTHORITY=\$x_authority
$portal/libexec/xdg-permission-store --replace >"$state/permission-store.log" 2>&1 &
$gnome_portal/libexec/xdg-desktop-portal-gnome --replace >"$state/portal-gnome.log" 2>&1 &
sleep 1
$portal/libexec/xdg-desktop-portal --replace >"$state/portal.log" 2>&1 &
if [ "${SKYDIVE_STAND_APPS:-1}" = 1 ]; then
  $editor/bin/gnome-text-editor --ignore-session --standalone >"$state/editor.log" 2>&1 &
  sleep 1
  $calculator/bin/gnome-calculator >"$state/calculator.log" 2>&1 &
fi
cat >"$state/env" <<ENV
export DBUS_SESSION_BUS_ADDRESS='\$DBUS_SESSION_BUS_ADDRESS'
export WAYLAND_DISPLAY=$display
export XDG_CURRENT_DESKTOP=GNOME
export XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_STATE_HOME=$state/state
export XDG_CONFIG_HOME=$state/config
export XDG_DATA_HOME=$state/data
export DISPLAY=\$x_display
export XAUTHORITY=\$x_authority
ENV
wait
EOF
  # Own process group, so stop can take the whole session down.
  setsid nix shell nixpkgs#dbus -c dbus-run-session -- bash "$state/session.sh" >"$state/session.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 150); do
    [ -f "$state/env" ] && break
    sleep 0.1
  done
  [ -f "$state/env" ] || {
    echo "headless GNOME did not start; see $state" >&2
    exit 1
  }
  echo "$state/env"
}

stand_main "$@"
