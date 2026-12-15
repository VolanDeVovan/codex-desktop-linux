# Development shell for the Skydive helper: `nix-shell skydive-linux/shell.nix`.
# GPUI tracks the latest stable Rust, ahead of nixpkgs, so the toolchain comes
# from rust-overlay.
let
  # Pinned: an unpinned tarball re-downloads (and rebuilds the toolchain) hourly.
  rustOverlay = import (builtins.fetchTarball "https://github.com/oxalica/rust-overlay/archive/4740c1e9f7ac4f135d7944780e1e891f5605a9cd.tar.gz");
  pkgs = import <nixpkgs> { overlays = [ rustOverlay ]; };
  runtimeLibs = with pkgs; [ wayland libxkbcommon libxcb vulkan-loader fontconfig freetype ];
  gstLibs = with pkgs.gst_all_1; [
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
    gst-plugins-ugly
    pkgs.libnice
    pkgs.pipewire
  ];
in
pkgs.mkShell {
  packages = [
    (pkgs.rust-bin.stable."1.100.0".default.override { extensions = [ "rust-src" "clippy" "rustfmt" ]; })
    pkgs.pkg-config
  ];
  buildInputs = runtimeLibs ++ gstLibs ++ [ pkgs.glib ];
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
}
