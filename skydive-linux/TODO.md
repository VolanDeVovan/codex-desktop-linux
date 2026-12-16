# TODO

What macOS Skydive has that this client does not, and why. See
`DESIGN.md` for the decisions taken for Linux.

## Needs evidence first

- **Usage.** `server::transport::usage` reads `GET /backend-api/wham/usage` in
  Codex's shape (`rate_limit.limit_reached`, `rate_limit.*.reset_at`,
  `credits.has_credits`). macOS's own usage model (`Paused at N %`, `View
  usage`, `Add credits`, `Request more`) is not recovered, and the shape has
  not been seen from a Skydive account. Until it has, only "Using credits"
  and the reset time of "Out of usage" come from it. The reset time is
  given as hours and minutes left: the crate has no time zone database for
  macOS's "Out of usage until HH:MM".
- **`first_accepted_token` telemetry.** The record exists on macOS; its
  keys (`capture_to_first_accepted_token_ms`,
  `prompt_send_to_first_accepted_token_ms`) are read from strings, not seen
  on the wire. `startup`, `command` and `guardian` are sent.
- **`dot_id`.** The offer carries `session.dot_id` from
  `backend-api/tbo/primary` when that names an available model, as macOS's
  does. The test account answers 200 with no `selection`, so the key has
  never gone to the server; whether the windows profile takes it is not
  known.
- **Frame rate cap.** macOS caps the frame rate by a Statsig value
  (`fpsCap`) not in the binary. The client sends at most 60 frames a second,
  as the bitrate formula assumes.
- **Memory attachments and JSON history pages.** `memory.attachment.*`
  (JPEG and WAV kept for items) and the JSON form of `memory.history.page`
  (base64 chunks, for a request without `stream: "gzip-binary-v1"`) are
  built from the binary's decoders and encoders. The server has never sent
  an attachment or asked for a page without the gzip stream, so neither
  shape has been seen on the wire. Gzip pages, edits, conflicts and resumes
  have.
- **The takeover's figures against the live service** (`docs/takeover.md`).
  Recordings show the server never sends a step while results of the last
  one are out, so holding commands up to 4 s delays the model instead of
  flooding it; a hold that long has not been seen live (the longest result
  so far took 0.94 s). After `interrupted/user_input` the model does not
  wait: it plans again 1 to 6 s later on a fresh picture, so a long pause
  answers a retry every few seconds. Resume's `Continue.` has not been seen
  to resume the same task: every typed input so far opened a new task
  (unfinished tasks come back through `history.resume`, not typed text).
  The stream's cursor rate the suspicion windows rest on is measured on the
  headless KWin and GNOME stands only, not on niri or a real monitor.

## Not built, by decision

- **Memory's encryption and task list.** The client keeps the server's
  tasks, files and items as the server sends them (items and files arrive
  already encrypted for the account; task titles and `user_text` do not)
  under `$XDG_STATE_HOME/codex-skydive-linux/memory/`, readable only by the
  user's own permissions. macOS adds a local Keychain-held key, shows the
  task list in a window, and resumes a deferred task from it; the client
  has no task list, and the offer's `input` stays empty.
- **Reservation reuse.** The offer says `instant_connect: true`, as macOS's
  does, but the client never reuses an answer: webrtcbin makes a new DTLS
  certificate for every connection, and reusing an answer needs the old
  certificate and key.
- **Reconnect beyond a lost transport.** The client resumes the
  conversation (`history.resume`, `last_item_sequence`, the whole state)
  when the connection drops and when the server asks for "the committed task
  snapshot" (`task_state_conflict`). macOS also reconnects on a usage
  checkpoint, an engine failure, a display or a settings change behind a
  server-side switch whose value is unknown; the client does not.
- **Model speed.** macOS's choice comes from a Statsig list whose values
  are not in the binary. The client sends `reasoning_effort: "xhigh"`
  (macOS's Default) and no `model`.
- **Streaming typing** (`computer.text` typed from its deltas before
  `ready`): behind macOS's `skydive-instant-typing` switch, default unknown.
  Text is typed when the command is whole.
- **`computer.input.nack`.** The server refuses it on the windows profile.
  The model learns of the user's hand from `interrupted/user_input` and
  `skipped/stale_context` results only.
- **Keep focus in Skydive.** macOS's three choices decide whether typing
  goes to Skydive while it controls apps; on Wayland the composer has the
  keyboard only while the user gives it.
- **Tab to continue a review.** Wayland has no global key tap; the review
  card's **Continue now** and the continue shortcut
  (`codex-skydive-linux continue`) do it.

## Media, short of macOS

- **RTP header extensions.** The offer has transport-cc, sdes:mid and
  color-space by macOS's ids, plus abs-capture-time (which macOS does not
  offer and the server reads). macOS's libwebrtc also offers abs-send-time,
  toffset, video-orientation, playout-delay, video-content-type,
  video-timing and rid; GStreamer has no element that writes them.
- **Microphone level extension** (`ssrc-audio-level`): GStreamer's writer
  needs a level meta that the Opus encoder drops.
- **Bandwidth estimation.** libwebrtc's GCC is not in GStreamer. The video
  target follows a loss-based controller on the encoders that change their
  bitrate live (NVENC, VA-API); the software encoders run at the fixed
  target of the picture's size.
- **Encoder settings.** macOS's VideoToolbox settings (its profile, its
  real-time and frame-reordering choices) have no one-to-one counterpart;
  each GStreamer encoder gets the low-latency settings of its own kind.
