# Replay harness

Plays what the server commanded in real tasks against the real helper on
headless desktops, and judges the outcome. It catches regressions in the
session, the executor, the takeover, the hands, the input routes and the
capture pipeline before a user hits them. It is a development tool. Nothing
here ships.

## Parts

- `src/bin/skydive-replay.rs` (`skydive-replay`, `--features stand`):
  - Runs a real `session::Session`, standing where the core and the server
    stand. The session asks the portal for the screen, starts its pipeline
    and takes the hands as in a task.
  - Its server is a `server::Service` of the harness: fixed credentials, no
    account model, no usage, and an answer from a loopback webrtcbin, which
    says `session.created` (echoing the offer's history and revision) when
    its end of the data channel opens.
  - Sends each scenario batch down that channel as the server's message,
    and reads the results, the goodbye and typed requests coming up it.
  - Watches the session: the command it runs, where the hands go, who has
    the devices, a frozen review.
  - Writes a verdict and a JSON report.
- `src/bin/skydive-probe.rs` (`skydive-probe`): a fullscreen Wayland window.
  - Draws a moving square every frame, so the screen is busy as a real one is.
  - Logs every pointer motion, button, key (decoded with the compositor's
    keymap) and text-input commit as JSON lines.
  - The verdict compares these lines with what the hands meant to do.
- `scrub.py`: turns a recording
  (`~/.local/state/codex-skydive-linux/sessions/*.jsonl`) into a scenario.
  - Keeps only the command batches, safety events, their timing and the
    picture size.
  - Replaces all text: typed text becomes neutral words of the same length,
    ink text becomes `note N`, and a review's action becomes `the action`.
  - Drops context, memory and labels.
  - Review the output before committing it.
- `scenarios/*.json`: the fixtures.
  - `launcher-moves`: from the niri session where every move was cut
    `interrupted/user_input`. It has holds, presses, text, inspect, drag and
    hangup.
  - `drag-and-moves`: 127 moves and 24 drags at a fast pace.
  - `ink-markup`: 33 streamed ink commands.
  - `human-interrupts`: hand-written. A human click during a batch cuts one
    command and skips the rest; the next batch waits for control to come
    back and runs. Then a human move freezes a review, the user continues
    it, and the approved click lands on the review's target.
  - `pause-resume`: hand-written. The user pauses while the model works:
    what runs, what is queued and what comes are `interrupted/user_input`;
    the model ends its turn, Resume types `Continue.` for the user, and the
    next batch runs. No second hand: it runs on every stand.
- `run.sh`: the matrix on the headless stands in `dev/`.
- `run-vm.sh`, `vm/niri.nix`, `vm/in-vm.sh`: niri in a NixOS VM.

## Running

All scratch goes to `~/.cache/codex-desktop-dev/replay/`. Builds go inside
`nix-shell shell.nix`.

```bash
dev/replay/run.sh sway                       # all scenarios, headless sway (wlroots)
dev/replay/run.sh sway-two                   # 4K at 1.5 at (1080,350) beside a portrait monitor
dev/replay/run.sh kwin                       # KWin --virtual, portal + libei, cursor metadata
dev/replay/run.sh gnome                      # mutter --headless, portal, cursor metadata
dev/replay/run.sh --lag-ms 60 kwin dev/replay/scenarios/launcher-moves.json
dev/replay/run-vm.sh dev/replay/scenarios/ink-markup.json          # niri in a VM (KVM)
dev/replay/run-vm.sh --scale 1 --gdb ...                            # options: see vm/in-vm.sh
```

`run.sh` options:

- `--lag-ms N`: how late the stream's pointer reaches the hands. The
  default is 30.
- `--still`: the probe draws one frame and stops.
- `--pace balanced|deliberate|fast`: the movement pace.
- `--keep`: leave the stand running afterwards.
- `--no-build`: use the existing debug build.

Each run restarts its stand without the sample apps (`SKYDIVE_STAND_APPS=0`)
and answers the portal dialog itself.

Environment variables:

- `SKYDIVE_REPLAY_BIN`: a directory with other builds of `skydive-replay`
  and `skydive-probe`. Use it to test a variant, such as an old commit, from
  a copy of the crate.
- `SKYDIVE_ENCODER`: picks the encoder.

Results go under `<time>-<stand>/<scenario>/`:

- `verdict.txt`
- `report.json`: the session's `status` report; every command with its
  outcome, ready, begin and end times and target; who had the devices and
  from when; the pointer the stream showed; the debug panel's lines; and
  the full wire log.
- `probe.jsonl`
- `replay.log`

Exit status: 0 passed, 1 a verdict failed, 2 the harness could not run.

The verdict checks the following:

- Every command is answered once, with an allowed outcome (`expect` in the
  scenario; `succeeded` by default).
- Nobody took the devices from the model when no human or user step
  played (a dismissed suspicion is allowed and counted).
- `takeover`: of the `cut` commands exactly one is
  `interrupted/user_input`, those before it succeeded, those after it are
  `skipped/stale_context`; the `held` commands came while the user had
  control and ran, successfully, only once it was back.
- `frozen`: the user's hand froze these reviews.
- Every move, and every review's glide, lands where the hands put it,
  within 1.5 pt, in the probe's log.
- Clicks reach the window.
- Typed text arrives in order.

### Making a scenario

```bash
dev/replay/scrub.py ~/.local/state/codex-skydive-linux/sessions/<id>.jsonl \
  dev/replay/scenarios/<name>.json --name <name> --about "what it covers" \
  [--from-ms A] [--to-ms B] [--skip-ink]
```

Format:

```json
{
  "name": "...",
  "about": "...",
  "picture": [W, H],
  "pace": "...",
  "steps": [
    { "after": ["c1"], "started": ["c3"], "delay_ms": 0,
      "server": { /* a computer.commands batch, or computer.safety.* */ } },
    { "started": ["c4"], "delay_ms": 150, "human": { "verb": "click", "at": [x, y] } },
    { "started": ["c13"], "delay_ms": 3500, "user": "continue" }
  ],
  "expect": { "c3": ["succeeded", "interrupted/user_input"] },
  "takeover": { "cut": ["c3", "c4", "c5"], "held": ["c10", "c11"] },
  "frozen": ["c13"]
}
```

How the replay plays it:

- Coordinates are in the recorded picture and are rescaled to the stand's
  picture.
- `capture_age_ms` becomes `input_video_capture_ntp_ms` on the replay's
  clock.
- A step waits for the results listed in `after`, for the commands listed in
  `started` to begin, and then for `delay_ms`.
- Human steps run `$SKYDIVE_REPLAY_HUMAN move:x-40,y verb:x,y` with the
  stand's own test hand: the hand comes from a little to the left, so the
  stream shows it move, as a real hand does.
- User steps press one of Skydive's controls on the session: `continue`
  (Continue now, Resume), `pause`, `keep` (Keep control), `cancel` (a
  review's Cancel).

## Coverage

| Stand | Route | Cursor metadata | Status |
| --- | --- | --- | --- |
| sway, sway-two (wlroots, headless) | wlr virtual pointer/keyboard | no (xdpw) | all pass |
| KWin `--virtual` | portal RemoteDesktop + libei | yes | all pass |
| GNOME `mutter --headless` | portal RemoteDesktop | yes | all pass; `human-interrupts` skipped |
| niri 26.04 in a NixOS VM (virgl) | wlr | yes | all pass |

### What is not covered

- **The server.** The HTTP signalling, credentials, `dot_id` and usage are
  the harness's own answers; only what goes over the data channel is the
  protocol. The model is the recording: it does not react to results.
- **The UI.** Ink is executed but not checked: no overlay runs, and nothing
  looks at what it draws.
- **The input-method path.** It runs only with `skydive-probe --ime`. Text
  otherwise goes as keys.
- **Hyprland and X11.** There is no Hyprland stand. Hyprland is wlroots-like
  but not wlroots, so sway stands in only partly. There is no X11 route.
- **Nested niri.** It has no screencast, which is why niri runs in a VM.
- **niri in the VM.** The VM boots niri on virgl. That needs KVM and a
  host GPU with EGL for `-display egl-headless`; the plain llvmpipe setup
  gives niri no render node. The VM has the desk's two outputs; the share
  starts with cursor metadata and the portal dialog is answered. Its
  DMA-BUF frames say they are one byte long, which the capture mends
  (`media::capture`); before that, GStreamer's GL upload crashed on them.
  - `run-vm.sh --gdb` gives a backtrace.
  - `--env NAME=VALUE` passes variables in.
  - `--scale S` sets the shared output's scale.
  - `--share Virtual-2` does not work: the test hand finds no such output.
- **Human steps on GNOME.** The test hand is a second mutter remote-desktop
  session, and mutter refuses to start one while the helper's session is
  active. `SKYDIVE_REPLAY_GNOME_HUMAN=1` tries anyway.
- **The portal dialogs.** They are answered at fixed coordinates: KWin's
  Allow button, and GNOME's "Allow Remote Interaction" toggle and Share
  button. In the VM, the dialog's window position comes from
  `niri msg windows`. A theme or version change can move them. When the
  share never starts, the dialog screenshots are in the results.
- **Sway's cursor.** Sway has no cursor metadata, so the cursor witness
  (and late frames of the hands' own pointer) is exercised only on KWin,
  GNOME and niri; on sway the seat witness alone sees the human hand.
