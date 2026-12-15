# Skydive

Skydive is the assistant that watches a shared screen, talks, draws on it and
works the pointer and keyboard. OpenAI ships it for macOS only: the official
Linux build has no Skydive code at all. This optional feature adds a Linux
client, `codex-skydive-linux`, and a **Skydive** section at the top of
**Settings → General**.

It talks to the same service as the macOS app with the ChatGPT account the
desktop app is signed in to. The service is unofficial ground on Linux: it can
change or refuse this client at any time.

## What it needs

- A Wayland session with `xdg-desktop-portal` and its ScreenCast portal: the
  screen is always shared through the portal's own dialog.
- A way to work the pointer and keyboard. Skydive uses the compositor's
  virtual pointer and virtual keyboard where it has them (niri, sway,
  Hyprland, river, Wayfire, labwc), and the RemoteDesktop portal with libei
  where it does not (GNOME 45 and later, KDE Plasma 6.4 and later, COSMIC 1.7
  and later).
- A place for its own surfaces: layer-shell, or XWayland on GNOME.
- A hardware H.264 encoder in GStreamer: `nvh264enc` (NVIDIA, the tested
  path) or `vah264enc` (VA-API, not tested). The service did not accept the
  software `x264enc` stream.
- GStreamer with the base, good and bad plugin sets, `libnice`, and the
  PipeWire plugin.
- PipeWire with PulseAudio compatibility for the microphone and the voice.

A desktop that lacks one of the first three is not supported: Skydive says
which one is missing and starts nothing. An X11 session is one of them.

## Enabling

```json
{
  "enabled": ["skydive"]
}
```

`make install-native` builds the helper once before staging the package. A
direct `./install.sh` build takes it from
`skydive-linux/target/release/codex-skydive-linux` or
`CODEX_SKYDIVE_LINUX_SOURCE`. The crate needs the current stable Rust and the
GStreamer development files; `skydive-linux/shell.nix` has both.

With Nix, add `"skydive"` to `linuxFeatures` (or build
`.#codex-desktop-skydive`). The helper is built with a toolchain from
rust-overlay and wrapped with its GStreamer plugins. The maximal profiles and
the mutable installer leave Skydive out. On NixOS let this flake's `nixpkgs`
follow the system's: the helper loads the host's Vulkan and NVENC drivers
from `/run/opengl-driver`, which need the system's glibc ("No GPU adapter
found" in `helper.log` is that mismatch), and the pointer watch needs the
PipeWire GStreamer plugin 1.6 or newer.

## Using it

ChatGPT starts the helper in the background (turn **Start with ChatGPT** off
to start it on first use). Skydive has no global shortcut of its own: bind
these commands to keys in your desktop.

| Command | What it does | macOS key |
|---|---|---|
| `codex-skydive-linux toggle` | Show the composer and give it the keyboard; again to hide | Control+Space |
| `codex-skydive-linux stop` | Stop the task | Command+Shift+Period |

The Nix package puts `codex-skydive-linux` on `PATH`. Elsewhere the binary
is at `resources/native/codex-skydive-linux` inside the app: link it into
`PATH` or bind the full path. Run without ChatGPT, `toggle` starts the helper
itself.

In the composer: type and press Return; Esc clears the text, then leaves the
keyboard to the applications, and twice within a second stops the task;
Control+D switches to voice. While the composer has the keyboard, or when you
move the pointer or press a key yourself, the model's actions are held back
and answered as interrupted.

Starting Skydive is the consent to let the model work the pointer and
keyboard. The first session asks through the portal which screen to share
(on GNOME and KDE the same dialog also grants the input, and GNOME's needs
**Allow Remote Interaction** turned on); the choice is remembered (**Screen
sharing choice → Forget** in the settings asks again). The session ends when
the share is stopped from the desktop.

The native packages and the Nix package install a desktop file,
`io.github.volandevovan.CodexSkydiveLinux.desktop`, so that the portal knows
Skydive by name in its dialogs.

### Custom instructions

**Settings → General → Skydive → Custom instructions** is sent to the model
at the start of every session, the same way the macOS app does. On first run
it is filled with a description of the detected desktop: compositor, keyboard
layouts, and on niri the key binds from its config. The model is given the
Windows key profile (`win` is Super), so instructions about shortcuts matter
on a tiling compositor. The text lives in
`~/.config/codex-skydive-linux/settings.json`.

## Where it differs from macOS

- There is one pointer on Wayland: the model moves yours. A halo marks where
  the model put it.
- Skydive's own surfaces are in the picture the model gets. It is told so,
  and a click of the model on Skydive's controls is refused.
- The service rejects the "user is active" notice on the profile Linux has to
  use, so the model learns of your hand from interrupted actions only.
- Text the keyboard layout cannot type goes in by spare keys of Skydive's own
  virtual keyboard, by `ei_text` on KDE and COSMIC, and through the clipboard
  and Ctrl+V on GNOME.
- niri up to 26.04 does not run its own key bindings for keys of a virtual
  keyboard: the model's keys reach applications, not niri's shortcuts.
- No blur behind the pills unless the compositor offers
  `ext-background-effect`.
- No memory, notes and canvas windows, recordings, or onboarding.

## Looking inside

- `codex-skydive-linux status` prints the helper's state, with what the
  desktop offers or why it is not supported.
- `codex-skydive-linux check` shares a screen and takes the input without a
  session: the whole path up to the service.
- Sessions are logged to `~/.local/state/codex-skydive-linux/sessions/*.jsonl`
  (they contain what you typed and what the model did), the helper's output
  to `helper.log` next to them.
- `SKYDIVE_TAP=DIR` writes one JPEG a second of the video the model gets.
- `SKYDIVE_VENC`, `SKYDIVE_MIC_SRC`, `SKYDIVE_AUDIO_SINK` replace the encoder,
  microphone and speaker pipeline pieces.

## Tests

```bash
node --test linux-features/skydive/test.js
cargo test --manifest-path skydive-linux/Cargo.toml
```

`skydive-linux/dev/` starts invisible desktops for looking at the surfaces
and for end-to-end runs: `headless-sway.sh` (virtual pointer and keyboard),
`headless-gnome.sh` (portal input, XWayland surfaces; `gnome-hand.sh` answers
the portal dialog), `headless-kwin.sh` (portal input; `kwin-hand.sh`) and
`headless-niri.sh` (niri nested in the headless sway: surfaces, the portal
dialog and `codex-skydive-linux wlr-hand`, but a nested niri cannot
screencast).
