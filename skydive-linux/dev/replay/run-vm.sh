#!/usr/bin/env bash
# The replay harness on niri in a NixOS VM (dev/replay/vm/niri.nix): the
# debug build of the working tree, its scenarios, results in
# $XDG_CACHE_HOME/codex-desktop-dev/replay/<time>-niri-vm/.
#
#   dev/replay/run-vm.sh [--no-build] [in-vm.sh options] [SCENARIO.json]...
#
# Scenario paths are given relative to the crate (dev/replay/scenarios/...)
# or as names in dev/replay/scenarios. Needs KVM.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
crate="$(cd "$here/../.." && pwd)"
build=1
if [ "${1:-}" = --no-build ]; then build=; shift; fi
args=()
for arg in "$@"; do
  case "$arg" in
  *.json) args+=("/skydive/dev/replay/scenarios/$(basename "$arg")") ;;
  *) args+=("$arg") ;;
  esac
done
cache="${XDG_CACHE_HOME:-$HOME/.cache}/codex-desktop-dev"
mkdir -p "$cache/tmp"
export TMPDIR="$cache/tmp"
out="$cache/replay/$(date +%Y%m%d-%H%M%S)-niri-vm"
mkdir -p "$out"
if [ -n "$build" ]; then
  (cd "$crate" && nix-shell shell.nix --run "cargo build --features stand" >&2)
fi
nix-shell "$crate/shell.nix" --run 'export -p' |
  grep -E '^declare -x (LD_LIBRARY_PATH|GST_[A-Z_0-9]*|GIO_EXTRA_MODULES)=' >"$out/nix-env.sh"
driver="$cache/replay/niri-driver"
nix-build "$here/vm/niri.nix" -A driver -o "$driver" >&2
SKYDIVE_REPLAY_CRATE="$crate" SKYDIVE_REPLAY_OUT="$out" SKYDIVE_REPLAY_ARGS="${args[*]:-}" \
  "$driver/bin/nixos-test-driver" --output_dir "$out" >"$out/driver.log" 2>&1 || true
grep -E '^(PASS|FAIL|ERROR|PASSED|FAILED)' "$out/driver.log" || tail -30 "$out/driver.log"
echo "results: $out"
status="$(cat "$out/status" 2>/dev/null || echo 2)"
exit "$status"
