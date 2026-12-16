# Skydive for Linux: design

The helper is a Linux client of the server macOS Skydive talks to
(`POST https://chatgpt.com/realtime/sd`, WebRTC, JSON events on a data
channel). It does what macOS Skydive 26.1213.1002518 does, in macOS's
words. It differs only where Linux forces it to: portals and compositors,
global shortcuts, and the server's `windows` keyboard profile (Ctrl
shortcuts, a `win` key) with a context line that says the desktop is
Linux.

## Owners

Four owners, and nothing shared between them but channels.

| Owner | Thread | Owns |
|---|---|---|
| surfaces (`ui`) | main, GPUI | windows, views, the text being typed |
| core (`core`) | one, tokio current-thread | `State`, `Settings`, the `Session`, the bus, both sockets |
| hands (`hands`) | one per session, calloop | input devices, the pointer's place, the witnesses of the user's hand, glides and waits |
| media (`media`) | GStreamer's | the pipeline; posts `MediaEvent`s to core |

Core publishes an `Arc<Snapshot>` on a watch channel; the surfaces draw
it and send `UiAction`s. The session sends `ToHands` and gets `FromHands`.
Who has the devices is the session's `takeover::Arbiter`: the hands report
what they see of the user, the arbiter decides, and the session carries the
decision out as the hands' mode and the executor's gate
(`docs/takeover.md`).

## Data flow of a command

```
data channel ─▶ wire::Incoming::decode ─▶ session::executor
   computer.commands        strict; malformed = protocol error
      batch_seq check (starts at 1, +1)
      begin/delta  ─▶ ink previews, streamed text (off: Statsig default)
      ready        ─▶ wire::Command::decode(picture, clock)   invalid → failed/invalid_command (+client.error)
                   ─▶ stale check (display fence, no picture, planned before the user's input) → skipped/stale_context
                   ─▶ control gate (the user has control: held ≤ 4 s; paused: interrupted/user_input)
                   ─▶ review gate  (a review running or pending refuses other commands)
                   ─▶ route: ink engine │ inspect │ hands │ stop/hangup
results ◀─ one `computer.command.results` per command, at its end, with held_modifiers
```

Statuses and codes are `wire::Outcome`: nothing else can be sent.
`succeeded` carries the start time on the session clock (`clock::Seconds`,
monotonic seconds since the helper started, CLOCK_MONOTONIC); an
inspection's is its start.

## Modules

```
main.rs              CLI verbs; clock::start(); seat; core thread; ui::run
clock.rs             session clock (seconds), NTP/Unix conversions
picture.rs           macOS picture/inspect sizes (edge 1024, 768/2048 tiles), text size, picture ↔ points
config.rs            paths, Settings, the settings page (sections/controls) and its changes
sockets.rs           the control socket and ChatGPT's settings socket, as wire protocols
core.rs              the event loop: requests, UI actions, shortcuts, session events
state.rs             State, Snapshot, Phase; the pill's lines and buttons, the halo
issue.rs             ComposerIssue: macOS's titles, details, buttons
takeover.rs          who has the devices: the arbiter (Model, Suspect, User, Returning, Paused)
desktop/             survey, plan, portal, outputs, describe (context), shortcuts, lock, exclude
input/               trait Input (output points), ei, wlr, typing, keymap
hands/               physical execution: moves, clicks, keys, text, scroll, review;
  witness.rs         the cursor and seat witnesses of the user's hand; idle.rs the idle notifier
ink/                 the ink engine: decode, per-tool state, playback, canvas, drawings
memory/              the server's memory: records, the store (state file + journal), offer, edits, pages, attachments
server/              the server: Service (the seam the replay harness answers), auth (codex
                     app-server credentials), transport (offer, POST realtime/sd, error classes,
                     tbo/primary), wire (every data channel event, both ways)
media/               pipeline, webrtcbin, encoders, voice sender, data channel;
                     capture (picture scaling, inspect frames, capture stamps), sei, abs_capture_time
session/
  mod.rs             Session: start steps, running, ending, resume; owns media, hands, executor, arbiter
  executor.rs        command lifecycle: batches, fence, gate, inspect, results, telemetry
  link.rs, debug.rs, record.rs   debug panel figures, command words, recordings
ui/                  shell (layer-shell | X11), views (composer, status, overlay)
x11.rs               the X11 windows' needs without layer-shell: click-through, above, placement
bin/                 stand tools (--features stand): skydive-stand, skydive-replay, skydive-probe
```

## Rules by area

**Picture.** `picture::Picture::of(Display{pixels, points})`. The capture
scales to `size`; the model's coordinates are picture pixels; the hands
and overlay get display points (`to_points`). On a display change the
executor raises the fence: until the first frame of the new size is sent,
commands are `skipped/stale_context` and a pending inspection
`failed/stale_context`. The picture size and the context follow the
display; nothing tells the model.

**Inspect.** One at a time (`skipped/inspection_pending`), none without an
inspect size (`skipped/no_more_detail`). Media sends frames at the inspect
size on the same track; `computer.inspect.started` for a frame captured at
or after the picture the model asked on ends it `succeeded` (timestamp =
start). The capture branch drops upstream RECONFIGURE at its pacer: a new
picture or inspect size is the scaler's, and a renegotiated PipeWire stream
loses the last frame its keepalive repeats for a still screen;
3 s without it is `failed/inspection_timeout`; the turn's end
`failed/turn_ended`.

**Hands.** Input in display points of the shared output. Moves: macOS
duration `600·ln(1+d/100)/ln 7/rate` s (rate 2600 deliberate, 5200
balanced, fast instant), exp ease, 8 ms steps. Click = 32 ms press at the
pointer. Scroll: wheel pixels as logical pixels, unscaled. Text: 0.25 ms
per key event. Validation at run: held key, held button, release before
text/confirm. Every use of the devices is stamped before and after the
call, so the seat witness never takes the hands' own input (a text that
waits for an input method) for the user's. Review: glide to the target,
count down; the confirm ends `succeeded` with `output.review`
elapsed/continued, or `interrupted/review_cancelled`.

**The user's hand.** `docs/takeover.md`. The witnesses report, the arbiter
decides: an off-trail cursor sample freezes the hands until a second sample
or the seat confirms it (else it is dismissed), seat input is believed at
once. A takeover cuts the running command once (`interrupted/user_input`),
skips the queue (`skipped/stale_context`) and holds what comes until control
returns by itself (600 ms + a quarter of the takeover, at most 3 s) or the
user hands it back; a takeover of 20 s becomes a pause. Pause answers
everything `interrupted/user_input` at once. A review is frozen by the hand,
not cancelled.

**Ink.** `computer.ink` decoded and validated as macOS's translator and
parser do; per-tool state (colour, size, speed, position, gesture) for
pen..pen7, bg, eraser, selection, text1; relative points; answered
`succeeded` at once, played per tool in order, tools in parallel; one
preview at a time. Errors are `failed/invalid_command` only.

**Audio.** The mic is only sent in voice: the sender is inactive (no RTP)
until the first mic buffer. Stopping voice, muting, focusing the composer
and stopping the session drop pending mic audio and send the literal
`{"type":"audio_clear"}`. Downlink audio is never played.

**Transport.** The macOS offer (with `platform: "windows"`), `dot_id` from
`tbo/primary`, deadlines ICE 8 s, HTTP 20 s, channel open 8 s,
`session.created` 20 s; 201 is the only success; errors classed by
`error.code`; 401 refreshes the credentials and retries once; redirects
refused.

**Memory.** `memory::Conversation` over `memory::store::Store`, one
directory per account under `$XDG_STATE_HOME/codex-skydive-linux/memory/`.
Every session offers `history` (a new numbered history session, or the
same one with `resume` and `last_item_sequence`) and the whole state as
`state_snapshot` (up to 7 MiB; items that do not fit are counted in
`remaining_items` and served as `memory.history.page`, gzip frames or JSON
chunks). `session.created` must echo the history and the revision. A
`memory.update` (whole or chunked) is applied as macOS applies it (a retry
of the last update id with the same digest is answered again, a different
one is `storage_failure`; a base other than the current revision is
`revision_conflict`; task ids must be allocated), written to
`journal.jsonl` and fsynced, then answered `memory.updated`. The journal is
folded into `memory.json` (temporary file, fsync, rename) when the store
opens, when a session begins and past 8 MiB; a line a crash cut short was
never answered and is dropped. Items and tasks older than 30 days are
pruned as macOS's SQL prunes them, at each offer. A task still active
when the session ends, or found active by a fresh session (the helper
died), is queued with macOS's reason ("automatically paused because the
user quit the app" / "the app crashed. Resume this task on user
request."), so that the next session does not take it up by itself. A
dropped transport or
`task_state_conflict` resumes up to three times (1, 2, 4 s); a resume the
server refuses is "Couldn’t restore the conversation". "Reset Skydive's
memory" (Settings → Skydive → Memory) clears every account's state while no
session runs.

**UI.** Composer issues are macOS's table (`issue.rs`) with its buttons,
detail and kept text. Pill texts are macOS's; Linux-only pills exist only
where Linux needs them.

**Electron.** Settings page with macOS's control kinds; the sidebar
button; SIGTERM and a 30 s wait on quit.

## Decisions taken for Linux

- Only macOS's statuses and codes go on the wire. A click on Skydive's own
  pills, a relative move or click while the pointer's place is unknown, an
  unknown key and any other refusal before execution are
  `failed/invalid_command` followed by `client.error` ("Invalid Skydive
  command."); text the route cannot type and device errors are
  `failed/execution_failed`. The Linux reason goes to the log.
- The context adds, in macOS's optional slot between the text size and
  the save folder, only what Linux forces: the desktop is Linux under the
  Windows keyboard profile; Skydive's pills (and drawings, halo) are or
  are not in the picture; text outside the layouts is pasted or cannot be
  typed; virtual keys may miss compositor binds (wlr route); the
  developer debug panel when it is on.
- The offer sends `instant_connect: true` always (macOS with no stored
  reservation) and `dot_id` from `tbo/primary`; no `model`, effort
  `xhigh`; no queued `input` (there is no task list to resume from).
- A resume offers the whole state as `state_snapshot`, not a checkpoint:
  the server refuses `last_item_sequence` without "a resumed client
  snapshot".
- The memory is kept in a state file and a journal, not macOS's SQLite
  database: the server edits it for every step of the model (hundreds of
  edits a session), and an appended, fsynced line is what an edit costs.
- Reconnect only when the transport drops or the server asks for the
  committed snapshot; a server close is "The conversation ended" with Try
  Again.
- Focusing the composer pauses the model (macOS's composer pause): what is
  held is let go, the running command and later ones are answered
  `interrupted/user_input`, `audio_clear` is sent and the mic pauses until
  focus leaves. The lock pauses the same way until unlock.
- The user's hand gets states macOS does not show (Suspect, User,
  Returning, Paused) and a pill for them: the witnesses are inexact and the
  pointer is shared, so a takeover must be visible, end by itself and be
  undoable. On the wire it stays macOS's codes.
- Streaming typing is off (text is typed at `ready`); `computer.input.nack`
  is not sent.
- Esc twice within 1 s stops ("Escape pressed twice"), with no hint pill.
- Settings: Open/Stop/Pause/Continue shortcuts (portal bindings), Custom
  instructions, Mouse speed, Open with voice, Start with ChatGPT; a Screen
  sharing section with Forget. Debug overlay and task recordings are
  developer keys in `settings.json`, not on the page, as are the takeover
  figures (`takeover`).

See `TODO.md` for what is not done and why.
