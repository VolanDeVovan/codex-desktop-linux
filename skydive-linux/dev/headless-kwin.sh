#!/usr/bin/env bash
# Invisible KDE Plasma (KWin) for Skydive tests: kwin_wayland on its virtual
# backend, xdg-desktop-portal + xdg-desktop-portal-kde on a private D-Bus
# session. Nothing on the real desktop changes.
#
#   dev/headless-kwin.sh start         # prints the env file
#   dev/headless-kwin.sh run CMD       # runs CMD inside the test session
#   dev/headless-kwin.sh helper ARGS   # the debug helper inside it, e.g. `helper toggle`
#   dev/headless-kwin.sh tool ARGS     # the debug skydive-stand inside it, e.g. `tool check`
#   dev/headless-kwin.sh shot FILE     # screenshot (spectacle)
#   dev/headless-kwin.sh stop
#
# SKYDIVE_KWIN_LAYOUT=two is a stand of its own with two 1920x1080 monitors,
# Virtual-0 and Virtual-1; turn and scale them with kscreen-doctor.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
case "${SKYDIVE_KWIN_LAYOUT:-one}" in
one)
  state="${XDG_RUNTIME_DIR:?}/skydive-kwin" display=wayland-skydive-kwin
  monitors="--width 1920 --height 1200"
  ;;
two)
  state="${XDG_RUNTIME_DIR:?}/skydive-kwin-two" display=wayland-skydive-kwin-two
  monitors="--output-count 2 --width 1920 --height 1080"
  ;;
*)
  echo "SKYDIVE_KWIN_LAYOUT is one or two" >&2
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
  rm -f "$state/env" "$state/pid"
  mkdir -p "$state/data" "$state/state" "$state/config" "$state/cache"
  install_desktop_file "$state/data"
  local kwin portal kde_portal calc editor
  kwin="$(pkg kdePackages.kwin)"
  portal="$(pkg xdg-desktop-portal)"
  kde_portal="$(pkg kdePackages.xdg-desktop-portal-kde)"
  calc="$(pkg kdePackages.kcalc)"
  editor="$(pkg kdePackages.kate)"

  cat >"$state/session.sh" <<EOS
set -u
export XDG_CURRENT_DESKTOP=KDE XDG_SESSION_TYPE=wayland KDE_FULL_SESSION=true KDE_SESSION_VERSION=6
export XDG_CONFIG_HOME="$state/config" XDG_CACHE_HOME="$state/cache" XDG_DATA_HOME="$state/data"
export XDG_DESKTOP_PORTAL_DIR=$kde_portal/share/xdg-desktop-portal/portals
export XDG_DATA_DIRS="$kde_portal/share:\${XDG_DATA_DIRS:-}"
# The stand's portal and screenshot tool are not installed applications, so
# KWin cannot match them to a desktop file: open its restricted interfaces.
export KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1
unset DISPLAY WAYLAND_DISPLAY NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE
# Services the bus starts on demand (the portal backend) must land in this
# compositor, not come up without a display.
dbus-update-activation-environment WAYLAND_DISPLAY=$display QT_QPA_PLATFORM=wayland DISPLAY= \
  XDG_CURRENT_DESKTOP XDG_SESSION_TYPE XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_DATA_DIRS \
  XDG_DESKTOP_PORTAL_DIR KWIN_WAYLAND_NO_PERMISSION_CHECKS
$kwin/bin/kwin_wayland --virtual $monitors --no-lockscreen --no-global-shortcuts \
  --socket $display >"$state/kwin.log" 2>&1 &
for _ in \$(seq 100); do [ -S "\$XDG_RUNTIME_DIR/$display" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=$display QT_QPA_PLATFORM=wayland
$portal/libexec/xdg-permission-store --replace >"$state/permission-store.log" 2>&1 &
$kde_portal/libexec/xdg-desktop-portal-kde >"$state/portal-kde.log" 2>&1 &
sleep 1
$portal/libexec/xdg-desktop-portal --replace >"$state/portal.log" 2>&1 &
if [ "${SKYDIVE_STAND_APPS:-1}" = 1 ]; then
  $editor/bin/kwrite >"$state/editor.log" 2>&1 &
  sleep 1
  $calc/bin/kcalc >"$state/calc.log" 2>&1 &
fi
cat >"$state/env" <<ENV
export DBUS_SESSION_BUS_ADDRESS='\$DBUS_SESSION_BUS_ADDRESS'
export WAYLAND_DISPLAY=$display
export XDG_CURRENT_DESKTOP=KDE
export XDG_SESSION_TYPE=wayland
export XDG_STATE_HOME=$state/state
export XDG_CONFIG_HOME=$state/config
export XDG_CACHE_HOME=$state/cache
export KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1
unset DISPLAY NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE
ENV
wait
EOS
  setsid nix shell nixpkgs#dbus -c dbus-run-session -- bash "$state/session.sh" >"$state/session.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 200); do
    [ -f "$state/env" ] && break
    sleep 0.1
  done
  [ -f "$state/env" ] || {
    echo "headless KWin did not start; see $state" >&2
    exit 1
  }
  echo "$state/env"
}

shot() {
  exec nix run nixpkgs#kdePackages.spectacle -- --background --nonotify --fullscreen --output "$1"
}

stand_main "$@"
