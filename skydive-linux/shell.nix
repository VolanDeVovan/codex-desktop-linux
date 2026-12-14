# Development shell for the Skydive helper: `nix-shell skydive-linux/shell.nix`.
# GPUI tracks the latest stable Rust, ahead of nixpkgs, so the toolchain comes
# from rust-overlay.
let
  rustOverlay = import (builtins.fetchTarball "https://github.com/oxalica/rust-overlay/archive/master.tar.gz");
  pkgs = import <nixpkgs> { overlays = [ rustOverlay ]; };
  runtimeLibs = with pkgs; [ wayland libxkbcommon vulkan-loader fontconfig freetype ];
in
pkgs.mkShell {
  packages = [
    (pkgs.rust-bin.stable."1.100.0".default.override { extensions = [ "rust-src" "clippy" "rustfmt" ]; })
    pkgs.pkg-config
  ];
  buildInputs = runtimeLibs;
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
}
