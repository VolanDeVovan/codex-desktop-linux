# Skydive

Skydive is the assistant that watches a shared screen, talks, draws on it and
works the pointer and keyboard. OpenAI ships it for macOS only: the official
Linux build has no Skydive code at all. This optional feature adds a Linux
client, `codex-skydive-linux`, a Skydive button in the ChatGPT sidebar and a
**Settings → Skydive** section, where the macOS app has them.

It talks to the same service as the macOS app with the ChatGPT account the
desktop app is signed in to. The service is unofficial ground on Linux: it can
change or refuse this client at any time.

## What it needs

- A Wayland session with `xdg-desktop-portal`: the screen is always shared
  through the portal's own dialog.
- A way to work the pointer and keyboard. Skydive asks the portal for it
  (RemoteDesktop with libei: GNOME, KDE Plasma, COSMIC) and uses the
  compositor's virtual pointer and virtual keyboard where the portal offers
  no input (wlroots compositors, niri, Hyprland).
- A place for its own surfaces: layer-shell, or XWayland where the
  compositor has no layer-shell (GNOME).
- An H.264 encoder in GStreamer: `nvh264enc` (NVIDIA, the tested path),
  `vah264enc` (VA-API, not tested), or the software `x264enc` or
  `openh264enc`; the service took all three in live sessions.
- GStreamer with the base, good and bad plugin sets, `libnice`, and the
  PipeWire plugin. Its GL elements scale the screen on the GPU through EGL
  without a display; without them, or without a GPU, the CPU scales.
- PipeWire with PulseAudio compatibility for the microphone and the voice,
  and GStreamer's `webrtcdsp` for echo cancellation. Without a sound server
  Skydive works typed.

Skydive looks at the desktop every time it is opened and every time a
session starts, and keeps nothing about it in between. A desktop that lacks
one of the first three is not supported: Skydive says which one is missing
and starts nothing. An X11 session is one of them.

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
to start it on first use) and the helper leaves with it.

The Skydive button sits at the bottom of the sidebar, right of the profile.
Its tooltip says what a click does: **Open Skydive** shows the composer,
**Hide Skydive** hides it, **Stop Skydive** stops the running task. Its
context menu has **Skydive settings**. The button shows when the helper is
installed.

Where the desktop has the GlobalShortcuts portal (KDE Plasma, GNOME 48 and
later, Hyprland), Skydive asks it once for its shortcuts with the macOS keys
as the defaults, and the desktop keeps them; change them in its keyboard
shortcut settings. The settings page shows the keys the desktop chose.
Elsewhere (sway and other wlroots desktops, niri) bind these commands to
keys in the desktop's settings:

| Command | What it does | Default key |
|---|---|---|
| `codex-skydive-linux toggle` | Show the composer and give it the keyboard; again to hide | Control+Space |
| `codex-skydive-linux stop` | Stop the task | Control+Shift+Period |
| `codex-skydive-linux continue` | Let a review go on before its countdown ends | none |

macOS continues a review with Tab while one counts down. A desktop's
shortcuts are there all the time, and Tab for good would be no Tab
anywhere, so this one has no default key.

The Nix package puts `codex-skydive-linux` on `PATH`. Elsewhere the binary
is at `resources/native/codex-skydive-linux` inside the app: link it into
`PATH` or bind the full path. Run without ChatGPT, `toggle` starts the helper
itself. The helper belongs to the desktop session it was started in and
leaves when that session ends; the next `toggle` starts a new one.

In the composer: type and press Return; Up and Down bring back earlier
requests; Esc clears the text, then leaves the keyboard to the applications,
twice within a second stops the task; Control+D switches to voice, where
the status pill has **Mute**. Speaking over the model, or typing a request
while it speaks, cuts its voice short. On niri the composer takes the keyboard the way a launcher does: the desktop's own focus keys and
a click elsewhere take it back. The first time, a card says how to open and
stop Skydive.

Your hand comes first, as on macOS. Moving the pointer stops what the model
does with the pointer (moves, clicks, drags, scrolls, reviews); a key or a
button of yours stops everything but letting go. The rest of the model's
reply is skipped, everything it holds is let go, the status pill says
"Paused while you use the mouse" for a moment, and commands the model
planned on a picture taken before your input are skipped as stale. While
the composer has the keyboard the model's actions are answered as
interrupted.

The model's keyboard is a keyboard of its own: it carries your keymap and
follows it when you change it, and its modifiers and layout go out only with
its own keys. Keys of yours, your desktop's shortcuts and your layout switch
keep working while it types or holds a key, and whatever a command pressed
is let go when the command ends, when it is interrupted and when the session
ends. Text and a review wait until the model lets go of what it holds.

The status pill says "Working" while the model acts and stops saying it a few
seconds after the model has gone quiet. It also carries the safety check's
verdict with its explanation and a slow connection: lost packets, or the
model acting on pictures more than a few seconds old. (Reconnecting and
usage notices are not there yet.)

When the screen locks (logind's `LockedHint`, KDE's and GNOME's screen
savers) the model's input stops until it unlocks; a locker that tells
nobody, such as swaylock started by a key binding, goes unseen. Before the
system sleeps the session ends.

Starting Skydive is the consent to let the model work the pointer and
keyboard. The first session asks through the portal which screen to share;
where the portal also gives the input, the same dialog grants it (GNOME's
needs **Allow Remote Interaction** turned on). The choice is remembered
(**Screen sharing choice → Forget** in the settings asks again). `stop` works
at any moment, the portal's dialog included. The session ends when the share
is stopped from the desktop.

Skydive shares one screen. KDE Plasma does not ask which in a session that
also gives the input: with more than one monitor it shares them all as one
picture, and the session ends with "Couldn’t tell which screen is shared".

The model sees the screen as macOS shows it: a 1024×640 picture with the
monitor fitted in and black bars where its shape differs, sent when the
screen changes (up to 30 frames a second, about one a second while it
stands still). When the shared monitor changes its mode, scale or
rotation mid-task, the picture follows, what the model still had to do is
dropped, and the model is told, in macOS's words, to look again before it
repeats anything.

Before an action that cannot be taken back the model may ask for a review:
the pointer goes to the place, the status pill counts the seconds down, and
then the model acts. The continue shortcut lets it act at once; touching the
mouse or the keyboard in that time takes the task back.

While the model rests, every drawing has a × at its corner that erases it,
and **Clear** on the status pill erases them all, also while the model works
(not on GNOME, where the overlay takes no clicks: **Clear** only). The
model is told either way.

The native packages and the Nix package install a desktop file,
`io.github.volandevovan.CodexSkydiveLinux.desktop`, so that the portal knows
Skydive by name in its dialogs.

### Settings

**Settings → Skydive** (`codex://settings/native-companion`, the macOS
route), in the Integrations group of the settings navigation; also the
sidebar button's **Skydive settings** and `codex-skydive-linux settings`.

- **Custom instructions**: your own words for the model, sent at the start
  of every session the same way the macOS app does. Empty until you write
  something. What the model has to know about the desktop itself (that it is
  Linux, which keys the keyboard profile has, how text gets typed here, where
  Skydive's own controls are) is worked out at the start of every session
  and sent along; it is not kept here.
- **Open with voice**, **Mouse speed**, **Start with ChatGPT**.
- **Save task recordings**, off by default: keeps the last 20 sessions under
  `$XDG_STATE_HOME/codex-skydive-linux/sessions/` (what the model was told,
  what you typed and what it did).
- **Debug overlay**, off by default: a panel in the bottom-right corner of
  the overlay that lists, while Skydive is open or a task runs, every
  command the model sends in words (`move to 512, 300`, `click left`,
  `type “…”`, `press enter`, `scroll dy -600`, a review, a drawing, or an
  unknown command as it came), what became of it (`✓`, `✗` with the code the
  model got, `✋ interrupted`, `safety…` while a check holds it), your
  requests and hands on the machine, and the session's steps and the
  server's messages. Coordinates are in the model's picture (1024×640).
  Above the log, once a second while a session runs: the connection state
  with its round trip and packet loss; the monitor's size and its size in
  the picture, whether the GPU or the CPU scales it and which encoder
  encodes it, and the frames captured and sent per second (a still screen
  sends about one a second); the video's bitrate against the target the
  connection allows, keyframes sent and asked for, packets sent again; the
  microphone (off until you speak to Skydive, its level, echo
  cancellation); the audio going up and the model's voice coming down; how
  long after its picture the model's last command came; and the data
  channel's message counts with the time since the server last said
  anything. A figure that would explain a slow or silent model is orange. The log also has when
  you and the model start and stop speaking, and how long the model took
  to answer a request.
  Above the log: what the model's keyboard holds and what it last told the
  compositor (modifiers, layout, whose keymap). The log also has every time
  your hand stopped the model, what the model was told about it, and why a
  session stopped ("Escape pressed twice", "Stop shortcut pressed", …).
  Takes effect at once; the model is told about the panel in sessions
  started while it is on, since the panel is in its picture too.

The settings live in `~/.config/codex-skydive-linux/settings.json`.

## Where it differs from macOS

- There is one pointer on Wayland: the model moves yours. A halo marks where
  the model put it. For the same reason a review has no button to approve it
  early: a hand on the mouse is the user taking over.
- Skydive's own surfaces are in the picture the model gets, except on KDE
  Plasma 6.6 and later, where a KWin script keeps them out of every capture.
  The model is told which, and a click of the model on Skydive's controls is
  refused. niri from its next release can hide them with a layer rule:

  ```kdl
  layer-rule {
      match namespace="^skydive-"
      block-out-from "screencast" kind="hide"
  }
  ```
- The service knows two keyboard profiles, macOS and Windows; Linux gets the
  Windows one (`win` is Super), and the model is told what is different.
- The service takes no input on that profile but typed text: it rejects the
  "user is active" notice and every other input source. The model learns of
  your hand from interrupted actions, and macOS's sentences about it (and
  about cleared drawings and a changed display) reach it as typed text: at
  once while it works, with your next request otherwise.
- Wayland has no global key tap, so Tab cannot continue a review the way it
  does on macOS: the continue shortcut does instead.
- On wlroots compositors, niri and Hyprland, text goes into the focused
  field through an input method (`zwp_input_method_v2`), whatever the
  layouts: GTK, Qt, Firefox, Chromium and Electron with Wayland IME (as
  ChatGPT runs) and the usual terminals take it. Line breaks and tabs are
  keys. Skydive holds the input method only while it types and leaves it
  to fcitx or IBus where one runs. A window that takes no input method
  (XWayland, Chromium without Wayland IME, or any window while fcitx or
  IBus runs) gets keys of the user's layouts only: a text with a character
  no layout has fails as `untypeable_text`, and the model types it another
  way. The virtual keyboard carries the user's keymap, every key as it is.
  On GNOME and KDE they go by `ei_text` where the compositor has it, and
  through the portal session's clipboard and Ctrl+V where it does not.
  Through an input method text is text, not keystrokes: an application
  that acts on a key (`=` in a calculator) sees it typed.
- The model scrolls by pixels of the picture; toolkits turn a pixel scroll
  into their own distance, so the same number moves a GTK or Qt view further
  than a browser page.
- The model does not say when it is done short of a task system this
  helper does not have: the status pill stops saying "Working" once the
  model has been quiet for a few seconds after its last action.
- No blur behind the pills unless the compositor offers
  `ext-background-effect`.
- No memory, notes and canvas windows, or onboarding beyond the first-run
  card; the composer cannot be dragged to a corner.

## Looking inside

`codex-skydive-linux status` prints what the desktop offers and what Skydive
would do with it, or why the desktop is not supported, and the helper's
state. The helper's own output goes to
`$XDG_STATE_HOME/codex-skydive-linux/helper.log` when ChatGPT starts it.

## Tests

```bash
node --test linux-features/skydive/test.js
cargo test --manifest-path skydive-linux/Cargo.toml
```

`skydive-linux/dev/` starts invisible desktops for looking at the surfaces
and for end-to-end runs: `headless-sway.sh` (virtual pointer and keyboard),
`headless-gnome.sh` (portal input, XWayland surfaces; `gnome-hand.sh` answers
the portal dialog), `headless-kwin.sh` (portal input) and `headless-niri.sh`
(niri nested in the headless sway: surfaces and the portal dialog, but a
nested niri cannot screencast). Each runs the debug build inside the stand
with a runtime directory of its own (`helper ARGS`), and the stand tools of
`cargo build --features stand` (`tool ARGS`): canned surfaces, a check of
capture and input without the service, and test hands.

The sway, GNOME and KWin stands also come with two monitors
(`SKYDIVE_SWAY_LAYOUT=two`, `SKYDIVE_GNOME_LAYOUT=two`,
`SKYDIVE_KWIN_LAYOUT=two`), for a monitor that is turned and one at a
fractional scale: sway's has both from the start (`SKYDIVE_SWAY_SHARE` names
the one its portal shares), GNOME's and KWin's are laid out with `gdctl` and
`kscreen-doctor`. `tool ui-demo working 20 OUTPUT` shows the surfaces the
way a session that shares that monitor has them, and `tool picture FILE
move:X,Y` shares a monitor through the portal, moves the pointer to a point
of the picture and saves the picture the model would get: the pointer is in
it where the model asked for it, and the drawings of `ui-demo` are where
they were drawn.
