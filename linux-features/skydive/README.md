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

- Wayland with `xdg-desktop-portal`. Skydive asks for one session that shares
  a monitor (ScreenCast), takes input (RemoteDesktop, through libei) and owns
  the clipboard. GNOME (45 and later) and KDE Plasma (6.4 and later) have
  all three. COSMIC (1.7 and later) has no Clipboard portal: Skydive works
  there, but enters only text the keyboard layout can type.
- Where the portal has no RemoteDesktop (niri, sway and the other wlroots
  compositors, Hyprland today), Skydive runs **view only**: it sees the
  screen, talks and draws, points with a highlight, and you do the clicking
  and typing. The model is told so.
- An X11 session has neither portal: Skydive does not work there.
- A hardware H.264 encoder in GStreamer: `nvh264enc` (NVIDIA, the tested
  path) or `vah264enc` (VA-API, not tested). The service did not accept the
  software `x264enc` stream.
- GStreamer with the base, good and bad plugin sets, `libnice`, and the
  PipeWire plugin.
- PipeWire with PulseAudio compatibility for the microphone and the voice.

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
these commands in the compositor.

| Command | What it does | macOS key |
|---|---|---|
| `codex-skydive-linux toggle` | Show the composer and give it the keyboard; again to hide | Control+Space |
| `codex-skydive-linux stop` | Stop the task | Command+Shift+Period |
| `codex-skydive-linux voice` | Switch between voice and typing | Command+D |

The binary is at `resources/native/codex-skydive-linux` inside the app; link
it into `PATH` or bind the full path. Run without ChatGPT, `toggle` starts the
helper itself.

niri:

```kdl
binds {
    Mod+Space { spawn "codex-skydive-linux" "toggle"; }
    Mod+Shift+Period { spawn "codex-skydive-linux" "stop"; }
}
// Keep Skydive's own surfaces out of what the model sees.
layer-rule {
    match namespace="^skydive-"
    block-out-from "screencast"
}
```

Hyprland (0.55 and later, Lua config; bind the two commands the same way):

```lua
hl.layer_rule({ match = { namespace = "^skydive-" }, no_screen_share = true })
```

Hyprland up to 0.52:

```
bind = SUPER, space, exec, codex-skydive-linux toggle
bind = SUPER SHIFT, period, exec, codex-skydive-linux stop
layerrule = noscreenshare, ^skydive-
```

KDE Plasma has the overlay (layer-shell) but no rule a client can set for
it: like on sway, the model sees Skydive's own surfaces.

sway has no such rule: the model sees the overlay and is told so.

In the composer: type and press Return; Esc clears the text, then leaves the
keyboard to the applications, and twice within a second stops the task;
Control+D switches to voice. While the composer has the keyboard, or when you
move the pointer yourself, the model's actions are held back and answered as
interrupted.

The first session asks through the portal which screen to share and whether
Skydive may control it; the choice is remembered (**Screen sharing choice →
Forget** in the settings asks again).

### Custom instructions

**Settings → General → Skydive → Custom instructions** is sent to the model
at the start of every session, the same way the macOS app does. On first run
it is filled with a description of the detected desktop: compositor, keyboard
layouts, and on niri the key binds from its config. The model is given the
Windows key profile (`win` is Super), so instructions about shortcuts matter
on a tiling compositor. The text lives in
`~/.config/codex-skydive-linux/settings.json`.

## Where it differs from macOS

- There is one pointer on Wayland: the model moves yours, and Skydive draws
  it into the video itself so it can tell your hand from the model's. A halo
  marks where the model put the pointer.
- The service rejects the "user is active" notice on the profile Linux has to
  use, so the model learns of your hand from interrupted actions only.
- GNOME has no layer-shell: Skydive is one regular window with the composer,
  the status and the model's labels as a list; boxes and lines are not drawn.
  The window is as small as what it shows; GNOME decides where it sits and
  it goes behind the application the model clicks.
- No blur behind the pills unless the compositor offers
  `ext-background-effect`.
- No memory, notes and canvas windows, recordings, or onboarding.

## Looking inside

- `codex-skydive-linux status` prints the helper's state.
- Sessions are logged to `~/.local/state/codex-skydive-linux/sessions/*.jsonl`
  (they contain what you typed and what the model did), the helper's output
  to `helper.log` next to them.
- `SKYDIVE_TAP=DIR` writes one JPEG a second of the video the model gets.
- `SKYDIVE_VENC`, `SKYDIVE_MIC_SRC`, `SKYDIVE_AUDIO_SINK` replace the encoder,
  microphone and speaker pipeline pieces; `SKYDIVE_CURSOR=embedded` lets the
  compositor draw the pointer into the stream.
- `codex-skydive-linux probe` is the bare protocol probe.

## Tests

```bash
node --test linux-features/skydive/test.js
cargo test --manifest-path skydive-linux/Cargo.toml
```

`skydive-linux/dev/` starts invisible compositors for looking at the surfaces
and for end-to-end runs: `headless-sway.sh`, `headless-gnome.sh` (with
`gnome-hand.sh` to answer the portal dialog), `headless-kwin.sh` (with
`kwin-hand.sh`) and `headless-niri.sh` (niri nested in the headless sway; it
shows the surfaces and the portal dialog, but a nested niri cannot screencast).
