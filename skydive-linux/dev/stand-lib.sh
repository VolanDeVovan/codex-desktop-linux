# shellcheck shell=bash
# Shared by the stand scripts (sourced). A stand script sets `here` and
# `state`, defines `start` (prints the env file) and optionally `shot FILE`,
# and ends with `stand_main "$@"`.
#
# SKYDIVE_STAND_APPS=0 at start leaves the sample applications (a text
# editor, a calculator) out: an empty desktop for the replay harness.

pkg() { nix build --no-link --print-out-paths "nixpkgs#$1" | grep -v -- '-man$' | head -1; }

# Install Skydive's desktop file into a stand's data directory, pointing at
# the debug build, so the stand's portal knows the helper by its
# application ID the way an installed package makes it known.
install_desktop_file() {
  local data_dir="$1" id=io.github.volandevovan.CodexSkydiveLinux
  mkdir -p "$data_dir/applications"
  sed "s|@HELPER@|$here/../target/debug/codex-skydive-linux|" \
    "$here/../../linux-features/skydive/resources/$id.desktop" >"$data_dir/applications/$id.desktop"
}

# Run a binary of the debug build (`cargo build --features stand`) inside the
# stand. It gets a runtime directory of its own, so its control socket and
# lock are the stand's and an installed helper on the real desktop is never
# reached; with no sound server there, it also stays off the real
# microphone and speakers. A session with the model needs CODEX_CLI_PATH.
in_stand() {
  local binary="$1" real="$XDG_RUNTIME_DIR" env_file
  shift
  env_file="$(start)"
  # shellcheck disable=SC1090
  source "$env_file"
  case "$WAYLAND_DISPLAY" in
  /*) ;;
  *) export WAYLAND_DISPLAY="$real/$WAYLAND_DISPLAY" ;;
  esac
  export XDG_RUNTIME_DIR="$state/run" XDG_STATE_HOME="$state/state" XDG_CONFIG_HOME="$state/config"
  mkdir -p "$XDG_RUNTIME_DIR"
  chmod 700 "$XDG_RUNTIME_DIR"
  exec nix-shell "$here/../shell.nix" --run \
    "LD_LIBRARY_PATH=\$LD_LIBRARY_PATH:/run/opengl-driver/lib exec $here/../target/debug/$binary $(printf '%q ' "$@")"
}

stand_main() {
  local env_file
  case "${1:-start}" in
  start) start ;;
  stop)
    # The session runs in its own process group: this takes down the
    # compositor, the bus and everything started on the stand.
    if [ -f "$state/pid" ]; then
      kill -- "-$(cat "$state/pid")" 2>/dev/null || true
    fi
    rm -f "$state/pid" "$state/env"
    ;;
  run)
    shift
    env_file="$(start)"
    # shellcheck disable=SC1090
    source "$env_file"
    exec "$@"
    ;;
  helper)
    shift
    in_stand codex-skydive-linux "$@"
    ;;
  tool)
    shift
    in_stand skydive-stand "$@"
    ;;
  shot)
    if [ "$(type -t shot)" != function ]; then
      echo "this stand has no screenshot tool of its own" >&2
      exit 2
    fi
    env_file="$(start)"
    # shellcheck disable=SC1090
    source "$env_file"
    shot "${2:?file}" "${3:-}"
    ;;
  *)
    echo "usage: $0 start|stop|run CMD...|helper ARGS...|tool ARGS...|shot FILE [OUTPUT]" >&2
    exit 2
    ;;
  esac
}
