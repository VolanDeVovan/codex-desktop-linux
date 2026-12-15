# Shared by the stand scripts (sourced).

pkg() { nix build --no-link --print-out-paths "nixpkgs#$1" | grep -v -- '-man$' | head -1; }

# Install Skydive's desktop file into a stand's data directory, pointing at
# the debug build, so the stand's portal knows the helper by its
# application ID the way an installed package makes it known.
install_desktop_file() {
  local data_dir="$1" here id=io.github.volandevovan.CodexSkydiveLinux
  here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  mkdir -p "$data_dir/applications"
  sed "s|@HELPER@|$here/../target/debug/codex-skydive-linux|" \
    "$here/../../linux-features/skydive/resources/$id.desktop" >"$data_dir/applications/$id.desktop"
}
