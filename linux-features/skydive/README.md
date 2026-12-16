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
- PipeWire with PulseAudio compatibility for the microphone. As on macOS,
  the model answers in the status pill, not aloud. Without a sound server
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
as the defaults, and the desktop keeps them. The settings page shows the
keys the desktop chose; where the portal can (version 2), a click there
opens the desktop's dialog to change them, elsewhere they are changed in
the desktop's keyboard shortcut settings. Without the portal (sway and
other wlroots desktops, niri) bind these commands to keys in the desktop's
settings:

| Command | What it does | macOS key |
|---|---|---|
| `codex-skydive-linux toggle` | Show the composer and give it the keyboard; again to hide | Control+Space |
| `codex-skydive-linux stop` | Stop the task | Control+Shift+Period |
| `codex-skydive-linux pause` | Pause the model, or resume it | none |
| `codex-skydive-linux continue` | Go on: a review now, the model after you took over or paused it | Tab, during a review |

Where the portal binds them, Pause is Control+Shift+Comma and Continue
Control+Shift+Slash, beside Stop's Period. macOS continues a review with
Tab while one counts down; a desktop's shortcuts are there all the time,
and Tab for good would be no Tab anywhere.

The Nix package puts `codex-skydive-linux` on `PATH`. Elsewhere the binary
is at `resources/native/codex-skydive-linux` inside the app: link it into
`PATH` or bind the full path. Run without ChatGPT, `toggle` starts the helper
itself. The helper belongs to the desktop session it was started in and
leaves when that session ends; the next `toggle` starts a new one.

In the composer: type and press Return; Up and Down bring back earlier
requests; Esc clears the text, then leaves the keyboard to the
applications; Esc twice within a second stops the task, as on macOS.
Control+D switches to voice, where the status pill has **Mute**. While the
composer has the keyboard the model is paused ("Paused while you type"),
the microphone pauses and the model's pending voice is dropped, as on
macOS.
On niri the composer takes the keyboard the way a launcher does: the
desktop's own focus keys and a click elsewhere take it back.

Your hand comes first, as on macOS. Moving the pointer stops what the model
does with the pointer (moves, clicks, drags, scrolls, waits); a key or a
button of yours stops everything. The status pill says "You have control",
the model's ring stays grey where it stopped, and what it holds is let go.
What the model planned before your input is skipped; what it sends while
you work waits. When you stop for a moment control comes back by itself
(after 0.6 s, longer the longer you worked, at most 3 s; a bar on the pill
shows it), and the model goes on with what it planned after your input.
**Resume** gives control back at once, **Keep control** keeps it until you
resume. Working for 20 s pauses the model. A stray frame of the screen
stream can look like a hand for a moment: the model's ring dims, the
pointer holds still for at most a third of a second, and the model goes on.
The model learns of all this from its commands' results only, as on macOS:
it is told nothing in words.

**Pause** (on the status pill, the pause shortcut or `codex-skydive-linux
pause`) stops the model until **Resume**; what it sends meanwhile is
answered as your input. If the model ended its turn while paused, Resume
asks it to go on with the request "Continue.". Where the desktop cannot
show Skydive your input at all (no cursor in the stream and no idle
notifier), the first session says so: use Pause there.

The model's keyboard is a keyboard of its own: it carries your keymap and
follows it when you change it, and its modifiers and layout go out only with
its own keys. Keys of yours, your desktop's shortcuts and your layout switch
keep working while it types or holds a key, and whatever a command pressed
is let go when it is interrupted and when the session ends. Text and a
review wait until the model lets go of what it holds.

The status pill says what the model is doing in its own words, "Working"
until it has some, with **Pause** and a stop button while it works, and
stops a few seconds after the model has gone quiet.
It says "Checking this action for safety…" while the server checks an
action, and the composer's issues in macOS's words: "Connection lost", "The
conversation ended", "Couldn’t connect to Skydive", "Action blocked by
auto-review", "Slow connection", "Out of usage" and the others, with
macOS's buttons (Try Again resends what you typed and did not get
through; Try Default starts again without the account's own model). When
the connection drops in the middle of a conversation Skydive reconnects and
picks the conversation up where it was, up to three times; when it cannot,
it says "Couldn’t restore the conversation".

Skydive remembers: what you asked, what it did and the notes the model
keeps go back to the server at the start of every session, so a new session
knows the earlier ones. The memory is kept for 30 days under
`$XDG_STATE_HOME/codex-skydive-linux/memory/`, one folder per account.

When the screen locks (logind's `LockedHint`, KDE's and GNOME's screen
savers) the model is paused until it unlocks; a locker that tells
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
picture, and the session ends with "Couldn’t capture your screen".

The model sees the screen as macOS shows it: the display scaled to macOS's
picture size for its pixels and points (1024 wide for most, larger for
wide or low-density displays, never upscaled past what the display has),
and a larger picture while it inspects a detail (`computer.inspect`), up to
60 frames a second. When the shared monitor changes its mode, scale or
rotation mid-task, the picture follows, what the model still had to do is
skipped as stale, and the drawing tools start over.

Before an action that cannot be taken back the model may ask for a review:
the pointer goes to the place, the status pill counts the seconds down with
**Continue now** and **Cancel**, and then the model acts. Continue now (or
the continue shortcut) lets it act at once, Cancel takes the review back.
Moving the mouse stops the countdown ("waiting for you") instead of
cancelling it; after Continue now the pointer goes back to the place
first. A review left waiting for 10 s, or paused, is cancelled.

The model draws with macOS's ink tools: seven pens, a background marker,
an eraser, a lasso that copies, cuts and pastes, and text labels, each at
its own speed. While the model rests, a drawing shows a × by its top-left
when the pointer is over it, as on macOS. Ink within 24 points of other
ink is one drawing, so a cross drawn with two strokes has one ×. Outside a
session, where the pointer cannot be seen, every drawing shows its ×. On
GNOME the overlay takes no clicks, so the status pill has **Erase
drawings** instead. The model is not told when the user erases drawings,
as on macOS.

The native packages and the Nix package install a desktop file,
`io.github.volandevovan.CodexSkydiveLinux.desktop`, so that the portal knows
Skydive by name in its dialogs.

### Settings

**Settings → Skydive** (`codex://settings/native-companion`, the macOS
route), in the Integrations group of the settings navigation; also the
sidebar button's **Skydive settings** and `codex-skydive-linux settings`.

- **Open Skydive**, **Stop Skydive**, **Pause or resume Skydive**,
  **Continue or resume Skydive**: the shortcuts, as above.
- **Custom instructions**: your own words for the model, sent at the start
  of every session the same way the macOS app does. Empty until you write
  something. What the model has to know about the desktop itself (that it is
  Linux, which keys the keyboard profile has, how text gets typed here,
  whether Skydive's own pills are in its picture) is worked out at the
  start of every session and sent along; it is not kept here.
- **Mouse speed**, **Open with voice**, **Start with ChatGPT**.
- **Memory → Reset Skydive's memory → Reset**: deletes the shared notes,
  completed tasks and session history after asking, as macOS does. It is
  refused while a session runs.
- **Screen sharing → Screen sharing choice → Forget**.

The settings live in `~/.config/codex-skydive-linux/settings.json`.

### Developer

Three keys of `settings.json` have no control on the page:

- `"debug_overlay": true`: a panel in the bottom-right corner of the
  overlay that lists, while Skydive is open or a task runs, every command
  the model sends in words, what became of it (`✓`, `✗` with the code the
  model got, or the status and code), your requests and hands on the
  machine, the session's steps and the server's messages; above it, once a
  second, the connection's figures and what the model's keyboard holds.
  The model is told about the panel in sessions started while it is on,
  since the panel is in its picture.
- `"save_task_recordings": true`: keeps the last 20 sessions under
  `$XDG_STATE_HOME/codex-skydive-linux/sessions/` (the context, every
  message in and out, who had control, and why the session stopped).
- `"takeover": { ... }`: the figures of the takeover (quiet period, hold,
  suspicion limits and the others), for tuning;
  `skydive-linux/docs/takeover.md` lists them.

## Where it differs from macOS

- There is one pointer on Wayland: the model moves yours. A halo marks where
  the model put it. Wayland has no event tap either, so Skydive sees your
  hand in the screen stream's cursor and in the desktop's idle notifier,
  both late: that is why taking over, handing back and pausing are states
  the pill shows, which macOS does not need (`skydive-linux/docs/takeover.md`).
  On GNOME, which has no idle notifier, a key with a still mouse is not
  seen: Pause is the way to stop the model while typing.
- Skydive's own surfaces are in the picture the model gets, except on KDE
  Plasma 6.6 and later, where a KWin script keeps them out of every capture.
  The model is told which, and a click of the model on Skydive's pills is
  refused (`failed/invalid_command`). niri from its next release can hide
  them with a layer rule:

  ```kdl
  layer-rule {
      match namespace="^skydive-"
      block-out-from "screencast" kind="hide"
  }
  ```
- The service knows two keyboard profiles, macOS and Windows; Linux gets the
  Windows one (`win` is Super), and the context says that the desktop is
  Linux.
- Wayland has no global key tap, so Tab cannot continue a review the way it
  does on macOS: the review card and the continue shortcut do instead.
- On wlroots compositors, niri and Hyprland, text goes into the focused
  field through an input method (`zwp_input_method_v2`), whatever the
  layouts: GTK, Qt, Firefox, Chromium and Electron with Wayland IME (as
  ChatGPT runs) and the usual terminals take it. Line breaks and tabs are
  keys. Skydive holds the input method only while it types and leaves it
  to fcitx or IBus where one runs. A window that takes no input method
  (XWayland, Chromium without Wayland IME, or any window while fcitx or
  IBus runs) gets keys of the user's layouts only: a text with a character
  no layout has fails (`failed/execution_failed`), and the model types it
  another way. The virtual keyboard carries the user's keymap, every key as
  it is. On GNOME and KDE text goes by `ei_text` where the compositor has
  it, and through the portal session's clipboard and Ctrl+V where it does
  not. Through an input method text is text, not keystrokes: an application
  that acts on a key (`=` in a calculator) sees it typed.
- The model scrolls by logical pixels; toolkits turn a pixel scroll into
  their own distance, so the same number moves a GTK or Qt view further
  than a browser page.
- No blur behind the pills unless the compositor offers
  `ext-background-effect`.
- No task list, onboarding window or model speed; the composer
  cannot be dragged to a corner. `skydive-linux/TODO.md` lists what is left
  and why.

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
of that monitor (in its logical coordinates, as `check` takes them) and
saves the picture the model would get: the pointer is in it where it was
moved, and the drawings of `ui-demo` are where they were drawn.

`skydive-linux/dev/replay/run.sh STAND` plays recorded server scenarios
against the real session on these stands (and on niri in a VM) and judges
the outcome: see [its README](../../skydive-linux/dev/replay/README.md).
