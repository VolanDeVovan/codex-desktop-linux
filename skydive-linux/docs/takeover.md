# Who has the pointer: takeover, pause and review

On Wayland the model works the user's own pointer and keyboard, and there
is no event tap to tell the user's input from the helper's. This is how
Skydive finds the user's hand anyway, what it does then, and what the user
and the model see. The code is `src/takeover.rs` (the arbiter),
`src/hands/witness.rs` (the witnesses) and the gate in
`src/session/executor.rs`.

## States

One value, `takeover::Control`, owned by the session and shown on the
status pill:

```
             off-trail cursor sample
    Model ─────────────────────────────▶ Suspect ──┐ dismissed: Model
      ▲  │ input on the seat                │       │ (≤ 350 ms)
      │  └──────────────────────▶ User ◀────┘ confirmed
      │                            │ ▲
      │       quiet for 300 ms     ▼ │ input again
      └──────────────────────── Returning
         after 600 ms + 1/4 of the takeover, at most 3 s

    Paused ◀── Pause, the composer, the lock, a takeover of 20 s, Keep control
       └────▶ Resume (asked, long), unfocus, unlock
```

| State | Hands | Commands | Pill | Halo |
|---|---|---|---|---|
| Model | act | run | the model's title, Pause, ■ | blue ring |
| Suspect | hold still: a glide stops where it is, nothing new starts | wait | unchanged | dims after 150 ms |
| User | let go of everything; cut what the scope covers | held | "You have control", Resume, Keep control, ■ | hollow grey ring where the model stopped |
| Returning | as User | held | "You have control · resuming" with an emptying bar | the ring refills to blue |
| Paused | let go of everything; act on nothing | answered at once | "Paused", Resume, ■ (composer: "Paused while you type"; lock: "Paused while the screen is locked") | grey ring with a pause mark |

Stop (button, shortcut, Esc twice in the composer, CLI) ends the session
from any state. While the model rests (its turn is over) the user's input
takes nothing away and only dates what the model planned before it; a
takeover under way ends when the model rests.

## Seeing the hand

Two witnesses, both in the hands' thread:

- **The cursor.** The stream's cursor metadata, in points of the shared
  output. The hands keep a trail of the last 512 places they put the
  pointer (and places the stream showed it while the user had it). A sample
  more than 12 pt from all of them is evidence. Frames are late (up to
  seconds on a still screen), which is what the trail is for. Samples at
  exactly (0, 0) or off the output are a hidden cursor and count only next
  to the sample before. Without metadata (PipeWire before 1.6, sway's xdpw)
  there is no cursor witness.
- **The seat.** The compositor's idle notifier (`ext-idle-notify`, 150 ms).
  It cannot say whose input it saw, so the hands stamp every use of the
  devices before and after the call (`Thread::inject`) and learn, from the
  first event of each kind on an idle seat, whether the compositor counts
  their virtual pointer and keyboard as activity at all (niri counts the
  pointer, not the keyboard; wlroots both). Input that wakes the notifier
  more than 150 ms after the hands' own of a counted kind, or a seat still
  busy 450 ms after it, is the user's. GNOME has no idle notifier.

The arbiter judges:

- Seat evidence is believed at once: Model → User with scope `Input`.
- A cursor sample off the trail while the model holds a mouse button is
  believed at once (a drag must never follow the user's hand): scope
  `Pointer`.
- Any other cursor sample raises Suspect. A second sample at least 4 pt
  from the first, or seat evidence, confirms it (`Pointer`); nothing within
  350 ms (250 ms without a level-reporting notifier) dismisses it, and the
  late frame goes on the trail so it is not judged again. A second
  suspicion within 1 s of a dismissal is a takeover.
- Without a seat witness, a pointer takeover takes everything (`Input`): a
  click or a key of the user's would not be seen.
- **Self-check.** A pointer takeover the seat does not back within 1 s,
  where the seat witness reports levels, is contradicted; three within 30 s
  switch the cursor witness off for the session ("pointer watch off" in the
  debug panel). A bug of the lagging-frame kind then costs three short
  takeovers, not a session that cannot move the mouse.

`Pointer` covers moves, clicks, drags, scrolls, reviews and the model's
waits; typing and keys go on. `Input` covers everything. A pointer takeover
is raised to `Input` by seat evidence, never lowered.

## What the model gets

Only macOS's codes, in macOS's meaning. One `computer.command.results` per
command; no `computer.input.nack` (the server refuses it on the windows
profile) and no words.

| Case | Running command | Queued | Arriving later |
|---|---|---|---|
| Suspicion dismissed | `succeeded`, a little late | run | run |
| Takeover | `interrupted/user_input`, once, if the scope covers it | `skipped/stale_context` | held up to 4 s; when control is back they run if planned on a picture captured after the user's last input, else `skipped/stale_context`; past 4 s `skipped/stale_context` |
| Pause, composer, lock | `interrupted/user_input` | `interrupted/user_input` | `interrupted/user_input`, at once |
| Stop, hangup | queue answered, then `session.close` | | |

A command planned before the user's last input is stale whatever the scope:
with focus following the mouse, a moved pointer can change where keys go.
`computer.stop` and `computer.hangup` are never held; they end what waits.

**Resume** after a pause or takeover that cut the model's work, once the
model has ended its turn, sends the typed request `Continue.` for the user:
the protocol has no other "go on". This is the only text the client writes
for the user, and only on their press of Resume.

## Reviews

A review (`computer.confirm`) glides to its target and counts down. The
status pill becomes a card with **Continue now** and **Cancel**.

- The user's hand during the countdown freezes it ("· waiting for you")
  and takes nothing over: the user is most likely on the way to the card.
  It dates none of the model's plans.
- Continue now (the card, the continue shortcut, `codex-skydive-linux
  continue`): `succeeded`, `output.review: continued`. If the pointer left
  the target, the hands glide back first, so the approved click lands where
  it was approved; the hand that pressed Continue now is not judged while
  they do.
- Cancel, a pause, or 10 s frozen without a choice:
  `interrupted/review_cancelled`.
- Untouched, it elapses: `succeeded`, `output.review: elapsed`.
- Seat input during the countdown counts only after 300 ms: the continue
  shortcut is input on the seat too, and its word comes the long way round
  (portal, core, session).

## Controls

| Intent | Pill | Shortcut (portal default) | CLI |
|---|---|---|---|
| Take over | move the mouse, type, click | | |
| Pause / Resume | Pause / Resume | `pause`, Ctrl+Shift+Comma | `codex-skydive-linux pause` |
| Hand back now, continue a review | Resume, Continue now | `continue`, Ctrl+Shift+Slash | `codex-skydive-linux continue` |
| Keep control | Keep control | | |
| Cancel a review | Cancel | | |
| Stop | ■ | `stop`, Ctrl+Shift+Period | `codex-skydive-linux stop` |

The pill is reachable on every desktop because reaching for it is a
takeover: the model lets go of the pointer on the way.

## Per desktop

| Desktop | Cursor witness | Seat witness | What it costs |
|---|---|---|---|
| KDE Plasma | metadata | yes | nothing |
| GNOME | metadata | none | a pointer takeover takes everything; a key with a still mouse is not seen: use Pause |
| niri | metadata (26.04) | counts the virtual pointer, not the keyboard | nothing; its virtual keyboard does not trigger compositor binds, so the model is told to use the pointer for launchers |
| sway and other wlroots | none with xdpw | counts both | during the model's own glide the user's input hides under the hands' |
| no metadata, no notifier | none | none | no automatic takeover: the first session says "Skydive cannot see your input here: use Pause" |

## Tuning

The figures are `takeover::Tuning`. A developer key of `settings.json`
overrides any of them for the next session:

```json
{ "takeover": { "quiet_ms": 300, "return_base_ms": 600, "return_max_ms": 3000,
                "hold_ms": 4000, "long_ms": 20000, "review_frozen_ms": 10000,
                "suspect_level_ms": 350, "suspect_plain_ms": 250, "repeat_ms": 1000,
                "check_window_ms": 1000, "check_span_ms": 30000, "check_count": 3,
                "user_move_pt": 12, "second_sample_pt": 4 } }
```

The witnesses' own figures (echo 150/450 ms, probe 300 ms, review grace
300 ms, the 512-point trail) are constants in `hands/witness.rs`.

The suspicion windows rest on how often the stream reports a moving
cursor. On the replay's KWin and GNOME stands it is every frame at the
capture's 60 Hz cap: a sample every 17 ms, on GNOME at most 36 ms apart,
the first within 15 ms of a glide's start. A real hand's second sample
comes well inside 250 ms.

## Testing

- `cargo test`: the arbiter's state machine (`takeover`), the witnesses
  on an injected clock and a scripted idle notifier (`hands::witness`: what
  each compositor counts, the slow-text regression), the cut (`hands`,
  with the late-frame regression), the gate (`session::executor`), the
  pill and halo (`state`), and the session against the server's messages
  in-process (`session::scenarios`: cut, held and stale commands, pause and
  `Continue.`, reviews, errors, resume).
- `dev/replay/run.sh STAND dev/replay/scenarios/human-interrupts.json`
  drives the real session on a headless desktop with a second test hand:
  one cut, a skipped queue, held commands that run at hand-back, a review
  frozen by the hand and continued from the card.
