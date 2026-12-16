//! The replay harness: a recorded scenario of the server's (scrubbed
//! `computer.commands` batches, with their timing) played against the
//! helper's own session on a stand's desktop, then judged. Not part of the
//! product.
//!
//!     skydive-replay SCENARIO.json [--probe FILE] [--report FILE] [--lag-ms N]
//!                    [--pace balanced|deliberate|fast]
//!
//! It stands where the core and the server stand. A real
//! [`Session`] runs: it asks the desktop's portal for the screen, starts
//! its pipeline, takes the hands, and makes its offer to a [`Service`] of
//! this file's, which answers with a webrtcbin of its own over the loopback
//! and says `session.created` once its end of the data channel opens. Each
//! scenario batch then goes down that channel as the server's message, and
//! what the session sends back (results, the goodbye) comes up it. The
//! harness only watches: which command runs, where the hands go, who has
//! the devices. The stream's pointer reaches the session `--lag-ms` late
//! (its thread hop in the helper).
//!
//! Batches wait for the results the recording had before them and then the
//! recorded pause; coordinates are rescaled from the recorded picture to
//! this stand's. A `human` step moves or clicks with a separate device
//! (`SKYDIVE_REPLAY_HUMAN`, a stand's own test hand) as a user would; a
//! `user` step presses one of Skydive's controls (`continue`, `pause`,
//! `keep`, `cancel`).
//!
//! The verdict: every command answered once, with the outcome the scenario
//! allows (by default `succeeded`); nobody took the devices from the model
//! where no human step played; a takeover cut exactly one command, skipped
//! what was queued and ran what came while the user had control after they
//! gave it back; with `--probe` (the JSON lines of `skydive-probe`), each
//! succeeded move landed where the hands put it, each click reached the
//! window there, and the typed text arrived in order. Exit status 0 is a
//! pass, 1 a failed verdict, 2 a harness error.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use skydive::clock;
use skydive::desktop::Bus;
use skydive::hands::{FromHands, Pace};
use skydive::media::{self, MediaEvent, capture};
use skydive::picture::Picture;
use skydive::server::auth::{Credentials, Unavailable};
use skydive::server::transport::{Answer, Refusal, Usage};
use skydive::server::{Asked, Service};
use skydive::session::{Outcome, Session, SessionEvent, Start};
use skydive::state::State;
use skydive::takeover::{Control, Tuning};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const USAGE: &str = "usage: skydive-replay SCENARIO.json [--probe FILE] [--report FILE] \
                     [--lag-ms N] [--pace balanced|deliberate|fast]";
/// From the first picture to the first step: the stream and the hands
/// settle, as a session's do before the model's first command.
const SETTLE: Duration = Duration::from_millis(1500);
/// After the last step and the last result, before the verdict.
const TAIL: Duration = Duration::from_millis(1200);
/// The server looks at an inspection frame this long after it went out.
const INSPECT_LOOK: Duration = Duration::from_millis(60);
/// How far a probe's pointer may be from where the hands put it, in
/// points (the probe gets fixed-point surface coordinates).
const LANDING: f64 = 1.5;
/// How far to the left of its target a human step's hand comes from, in
/// points.
const HAND_FROM: f64 = 40.0;
/// The session id the loopback server gives.
const SESSION_ID: &str = "replay";

fn now_ms() -> u64 {
    clock::unix_ms_now()
}

struct Args {
    scenario: String,
    probe: Option<String>,
    report: Option<String>,
    lag: Duration,
    pace: Option<Pace>,
}

fn args() -> Result<Args> {
    let mut args = std::env::args().skip(1);
    let mut parsed = Args {
        scenario: String::new(),
        probe: None,
        report: None,
        lag: Duration::ZERO,
        pace: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--probe" => parsed.probe = Some(args.next().context(USAGE)?),
            "--report" => parsed.report = Some(args.next().context(USAGE)?),
            "--lag-ms" => parsed.lag = Duration::from_millis(args.next().context(USAGE)?.parse()?),
            "--pace" => parsed.pace = Some(Pace::named(&args.next().context(USAGE)?)),
            _ if parsed.scenario.is_empty() && !arg.starts_with('-') => parsed.scenario = arg,
            _ => bail!("{USAGE}"),
        }
    }
    if parsed.scenario.is_empty() {
        bail!("{USAGE}");
    }
    Ok(parsed)
}

// ------------------------------------------------------------ scenario

/// One of Skydive's controls, pressed by the user.
#[derive(Clone, Copy, Debug)]
enum Wish {
    /// Continue now, Resume.
    Continue,
    Pause,
    KeepControl,
    CancelReview,
}

/// One step of a scenario.
#[derive(Debug)]
enum Play {
    /// An event of the server's, as recorded (coordinates in the recorded
    /// picture).
    Server(Value),
    /// The user's hand, through the stand's test hand: `move` or `click`
    /// at a point of the recorded picture.
    Human { verb: String, at: (f64, f64) },
    /// The user presses a control.
    User(Wish),
}

#[derive(Debug)]
struct Step {
    /// Results that came before it in the recording.
    after: Vec<String>,
    /// Commands that had begun running.
    started: Vec<String>,
    delay: Duration,
    play: Play,
}

/// What a takeover must come to.
#[derive(Default)]
struct Takeover {
    /// The commands queued or running when the user's hand comes: exactly
    /// one is cut, those before it succeed, those after it are skipped.
    cut: Vec<String>,
    /// Commands that arrive while the user has control: they wait, and run
    /// once control is back.
    held: Vec<String>,
}

struct Scenario {
    name: String,
    picture: (f64, f64),
    pace: Option<Pace>,
    steps: Vec<Step>,
    /// Outcomes allowed per command id ("succeeded", "interrupted/user_input").
    expect: HashMap<String, Vec<String>>,
    takeover: Option<Takeover>,
    /// Reviews whose countdown the user's hand must freeze.
    frozen: Vec<String>,
    /// The requests the session must type for the user, in order.
    requests: Option<Vec<String>>,
    /// Text that must reach the focused window, in order.
    typed: Option<bool>,
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn scenario(path: &str) -> Result<Scenario> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let value: Value = serde_json::from_str(&text).with_context(|| format!("parsing {path}"))?;
    let picture = value["picture"]
        .as_array()
        .and_then(|size| Some((size.first()?.as_f64()?, size.get(1)?.as_f64()?)))
        .context("the scenario names no recorded picture size")?;
    let mut steps = Vec::new();
    for step in value["steps"].as_array().context("no steps")? {
        let play = if let Some(server) = step.get("server") {
            Play::Server(server.clone())
        } else if let Some(human) = step.get("human") {
            let verb = human["verb"].as_str().unwrap_or("move").to_string();
            let at = human["at"]
                .as_array()
                .and_then(|at| Some((at.first()?.as_f64()?, at.get(1)?.as_f64()?)))
                .context("a human step needs at: [x, y]")?;
            Play::Human { verb, at }
        } else if let Some(user) = step.get("user") {
            Play::User(match user.as_str() {
                Some("continue") => Wish::Continue,
                Some("pause") => Wish::Pause,
                Some("keep") => Wish::KeepControl,
                Some("cancel") => Wish::CancelReview,
                _ => bail!("a user step is continue, pause, keep or cancel: {step}"),
            })
        } else {
            bail!("a step is neither server, human nor user: {step}");
        };
        steps.push(Step {
            after: strings(&step["after"]),
            started: strings(&step["started"]),
            delay: Duration::from_millis(step["delay_ms"].as_u64().unwrap_or(0)),
            play,
        });
    }
    let expect = value["expect"]
        .as_object()
        .map(|expect| {
            expect
                .iter()
                .map(|(id, allowed)| {
                    let allowed = match allowed {
                        Value::String(one) => vec![one.clone()],
                        many => strings(many),
                    };
                    (id.clone(), allowed)
                })
                .collect()
        })
        .unwrap_or_default();
    let takeover = value.get("takeover").map(|takeover| Takeover {
        cut: strings(&takeover["cut"]),
        held: strings(&takeover["held"]),
    });
    Ok(Scenario {
        name: value["name"].as_str().unwrap_or(path).to_string(),
        picture,
        pace: value["pace"].as_str().map(Pace::named),
        steps,
        expect,
        takeover,
        frozen: strings(&value["frozen"]),
        requests: value.get("requests").map(strings),
        typed: value["typed"].as_bool(),
    })
}

/// Rescale a recorded point token ("x,y", either signed for relative).
fn token(point: &str, (fx, fy): (f64, f64), (w, h): (u32, u32)) -> String {
    let Some((x, y)) = point.split_once(',') else {
        return point.to_string();
    };
    let axis = |part: &str, factor: f64, size: u32| -> String {
        let part = part.trim();
        let relative = part.starts_with('+') || part.starts_with('-');
        let Ok(value) = part.parse::<f64>() else {
            return part.to_string();
        };
        let scaled = (value * factor).round();
        if relative {
            if scaled >= 0.0 {
                format!("+{scaled}")
            } else {
                format!("{scaled}")
            }
        } else {
            format!("{}", scaled.clamp(0.0, size as f64 - 1.0))
        }
    };
    format!("{},{}", axis(x, fx, w), axis(y, fy, h))
}

/// A command (or an ink preview) in the recorded picture's coordinates,
/// put into this stand's picture.
fn rescale(command: &mut Value, factor: (f64, f64), size: (u32, u32)) {
    let (fx, fy) = factor;
    for (axis, f, extent) in [("x", fx, size.0), ("y", fy, size.1)] {
        if let Some(value) = command.get_mut(axis) {
            if let Some(n) = value.get("absolute").and_then(Value::as_f64) {
                value["absolute"] = json!(((n * f).round()).clamp(0.0, extent as f64 - 1.0) as i64);
            }
            if let Some(n) = value.get("relative").and_then(Value::as_f64) {
                value["relative"] = json!((n * f).round() as i64);
            }
        }
    }
    if let Some(at) = command.get_mut("at").and_then(Value::as_array_mut)
        && at.len() == 2
    {
        for (value, f) in at.iter_mut().zip([fx, fy]) {
            if let Some(n) = value.as_f64() {
                *value = json!((n * f).round());
            }
        }
    }
    if let Some(points) = command.get_mut("points").and_then(Value::as_array_mut) {
        for point in points {
            if let Some(text) = point.as_str() {
                *point = json!(token(text, factor, size));
            }
        }
    }
}

fn rescale_message(message: &mut Value, factor: (f64, f64), size: (u32, u32)) {
    let Some(updates) = message.get_mut("updates").and_then(Value::as_array_mut) else {
        return;
    };
    for update in updates {
        for key in ["command", "preview"] {
            if let Some(command) = update.get_mut(key) {
                rescale(command, factor, size);
            }
        }
        if update["field"] == "points"
            && let Some(append) = update.get_mut("append").and_then(Value::as_array_mut)
        {
            for point in append {
                if let Some(text) = point.as_str() {
                    *point = json!(token(text, factor, size));
                }
            }
        }
    }
}

// ------------------------------------------------------------ the server

enum Event {
    Session(SessionEvent),
    /// The server's end of the call, answered.
    Peer(Peer),
    /// The server's end of the data channel opened.
    PeerOpen,
    /// What the helper sent the server.
    Sent(String),
}

type Tell = UnboundedSender<Event>;

/// The server's end of the call, in this process: a webrtcbin that answers
/// the helper's offer, takes its video and audio into fakesinks and has
/// the other end of its data channel. A pipeline whose call never connects
/// sends its first frame and then no more, so without a peer nothing after
/// the first picture would flow.
struct Peer {
    pipeline: gstreamer::Pipeline,
    channel: gstreamer_webrtc::WebRTCDataChannel,
    /// `session.created`, as the offer asked for it.
    created: Value,
}

impl Peer {
    fn answer(offer: &str, created: Value, tell: Tell) -> Result<(Self, String)> {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_sdp as gst_sdp;
        use gstreamer_webrtc as gst_webrtc;

        let pipeline = gst::Pipeline::new();
        let rtc = gst::ElementFactory::make("webrtcbin")
            .property_from_str("bundle-policy", "max-bundle")
            .build()?;
        pipeline.add(&rtc)?;
        let weak = pipeline.downgrade();
        rtc.connect_pad_added(move |_, pad| {
            let Some(pipeline) = weak.upgrade() else {
                return;
            };
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            if let Ok(sink) = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
            {
                let _ = pipeline.add(&sink);
                let _ = sink.sync_state_with_parent();
                if let Some(input) = sink.static_pad("sink") {
                    let _ = pad.link(&input);
                }
            }
        });
        pipeline.set_state(gst::State::Ready)?;
        // The helper's channel is negotiated out of band, as id 0.
        let channel = rtc
            .emit_by_name::<Option<gst_webrtc::WebRTCDataChannel>>(
                "create-data-channel",
                &[
                    &"",
                    &gst::Structure::builder("config")
                        .field("negotiated", true)
                        .field("id", 0i32)
                        .field("ordered", true)
                        .build(),
                ],
            )
            .context("webrtcbin refused the data channel")?;
        let opened = tell.clone();
        channel.connect_on_open(move |_| {
            let _ = opened.send(Event::PeerOpen);
        });
        channel.connect_on_message_string(move |_, text| {
            if let Some(text) = text {
                let _ = tell.send(Event::Sent(text.to_string()));
            }
        });
        pipeline.set_state(gst::State::Playing)?;
        let offer = gst_sdp::SDPMessage::parse_buffer(offer.as_bytes())
            .map_err(|_| anyhow!("the offer is not SDP"))?;
        let offer =
            gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, offer);
        let promise = gst::Promise::new();
        rtc.emit_by_name::<()>("set-remote-description", &[&offer, &promise]);
        promise.wait();
        let promise = gst::Promise::new();
        rtc.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &promise]);
        promise.wait();
        let answer = promise
            .get_reply()
            .and_then(|reply| {
                reply
                    .get::<gst_webrtc::WebRTCSessionDescription>("answer")
                    .ok()
            })
            .context("webrtcbin made no answer")?;
        let promise = gst::Promise::new();
        rtc.emit_by_name::<()>("set-local-description", &[&answer, &promise]);
        promise.wait();
        let deadline = Instant::now() + Duration::from_secs(8);
        while rtc.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
            != gst_webrtc::WebRTCICEGatheringState::Complete
        {
            if Instant::now() > deadline {
                bail!("the peer gathered no ICE candidates");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let local = rtc
            .property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
            .context("the peer has no answer")?;
        let sdp = local
            .sdp()
            .as_text()
            .map_err(|_| anyhow!("the answer is not text"))?;
        Ok((
            Self {
                pipeline,
                channel,
                created,
            },
            sdp,
        ))
    }

    /// One message of the server's.
    fn send(&self, message: &Value) -> Result<()> {
        self.channel
            .send_string_full(Some(&message.to_string()))
            .map_err(|err| anyhow!("the peer's data channel: {err}"))
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        use gstreamer::prelude::*;
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

/// `session.created` for an offer: the session, and the history session
/// and task state revision the offer asked to restore.
fn created(offer: &Value) -> Value {
    let asked = &offer["session"];
    let mut session = json!({ "id": SESSION_ID });
    if !asked["history"].is_null() {
        session["history"] = asked["history"].clone();
    }
    if let Some(revision) = asked["state_snapshot"]["revision"].as_i64() {
        session["state_revision"] = json!(revision);
    }
    json!({ "type": "session.created", "session": session })
}

/// The server, in this process: an account of its own, no model of its
/// own, no usage, and the loopback peer for an answer.
struct Loopback {
    tell: Tell,
}

impl Service for Loopback {
    fn credentials(&self, _renew: bool) -> Asked<Result<Credentials, Unavailable>> {
        Box::pin(async {
            Ok(Credentials {
                access_token: "replay".into(),
                account_id: "replay".into(),
            })
        })
    }

    fn primary_dot(&self, _credentials: Credentials) -> Asked<Option<String>> {
        Box::pin(async { None })
    }

    fn usage(&self, _credentials: Credentials) -> Asked<Option<Usage>> {
        Box::pin(async { None })
    }

    fn exchange(&self, _credentials: Credentials, body: Value) -> Asked<Result<Answer, Refusal>> {
        let tell = self.tell.clone();
        Box::pin(async move {
            let offer = body["transport"]["sdp"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let created = created(&body);
            let peer = tell.clone();
            let answered =
                tokio::task::spawn_blocking(move || Peer::answer(&offer, created, peer)).await;
            match answered {
                Ok(Ok((peer, sdp))) => {
                    let _ = tell.send(Event::Peer(peer));
                    Ok(Answer {
                        session_id: SESSION_ID.into(),
                        sdp,
                    })
                }
                Ok(Err(err)) => Err(Refusal::Network(format!("the loopback peer: {err:#}"))),
                Err(err) => Err(Refusal::Network(format!("the loopback peer: {err}"))),
            }
        })
    }
}

// ------------------------------------------------------------ the run

/// What one command did.
#[derive(Clone, Debug, Default)]
struct Command {
    /// The command's type, short of `computer.`.
    kind: String,
    /// What `computer.text` types.
    text: Option<String>,
    /// When its batch went to the session.
    ready_ms: Option<u64>,
    began_ms: Option<u64>,
    /// Where the hands last said the pointer was going while it ran.
    target: Option<(f64, f64)>,
    done_ms: Option<u64>,
    status: Option<String>,
    code: Option<String>,
    results: u32,
}

/// Who has the devices, in a word.
fn control_name(control: &Control) -> &'static str {
    match control {
        Control::Model => "model",
        Control::Suspect { .. } => "suspect",
        Control::User { .. } => "user",
        Control::Returning { .. } => "returning",
        Control::Paused(_) => "paused",
    }
}

struct Run {
    args: Args,
    scenario: Scenario,
    session: Option<Session>,
    state: State,
    /// How the session ended, once it did.
    outcome: Option<Outcome>,
    peer: Option<Peer>,
    events: UnboundedReceiver<Event>,
    /// The stream's pointer, held back by the lag.
    lagged: VecDeque<(Instant, SessionEvent)>,
    /// The session's `status` report once it had the devices.
    facts: Value,
    picture: Option<Picture>,
    first_picture: Option<Instant>,
    /// Its capture time (NTP ms).
    first_capture: u64,
    created: Option<Instant>,
    placed: bool,
    next: usize,
    /// When each command id got its result, and when it began.
    answered: HashMap<String, Instant>,
    began: HashMap<String, Instant>,
    order: Vec<String>,
    commands: HashMap<String, Command>,
    running: Option<String>,
    /// Who had the devices, from when.
    controls: Vec<(u64, &'static str)>,
    /// Reviews whose countdown froze.
    frozen: HashSet<String>,
    /// What the session typed for the user.
    requests: Vec<String>,
    cursor: Vec<(u64, f64, f64)>,
    log: Vec<Value>,
    /// Steps of the user's: their hand or their controls.
    users: u32,
    inspect_due: Option<(Instant, u64)>,
}

impl Run {
    fn note(&mut self, what: impl Into<String>) {
        let what = what.into();
        eprintln!("replay: {what}");
        self.log.push(json!({"t": now_ms(), "note": what}));
    }

    /// The session said how it ended.
    fn ended(&mut self, outcome: Option<Outcome>) {
        if let Some(outcome) = outcome {
            match &outcome {
                Ok(()) => self.note("the session ended"),
                Err(failure) => self.note(format!(
                    "the session ended: {}: {:#}",
                    failure.issue.title, failure.cause
                )),
            }
            // The hands let go, the pipeline and the share close.
            self.session = None;
            self.outcome = Some(outcome);
        }
    }

    /// Look at what the session did: the command it runs, who has the
    /// devices, a frozen review.
    fn observe(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        if !self.placed && self.state.shared.is_some() {
            // Nothing of Skydive's is on a stand's screen.
            session.placed(Some(Vec::new()));
            self.placed = true;
            let shared = self.state.shared.clone();
            let report = session.report();
            self.note(format!(
                "{} on {}, display {:?}, pointer metadata {}",
                self.scenario.name,
                shared
                    .as_ref()
                    .and_then(|shared| shared.name.clone())
                    .unwrap_or_else(|| "?".into()),
                self.state.display,
                report["sees_pointer"]
            ));
        }
        let Some(session) = &self.session else {
            return;
        };
        let running = session.running().map(str::to_string);
        if running != self.running {
            if let Some(id) = &running {
                let command = self.commands.entry(id.clone()).or_default();
                command.began_ms.get_or_insert(now_ms());
                self.began.entry(id.clone()).or_insert_with(Instant::now);
            }
            self.running = running;
        }
        let control = control_name(&self.state.control);
        if self
            .controls
            .last()
            .is_none_or(|(_, last)| *last != control)
        {
            eprintln!("replay: control: {control}");
            self.controls.push((now_ms(), control));
        }
        if self
            .state
            .review
            .as_ref()
            .is_some_and(|review| review.frozen)
            && let Some(id) = &self.running
        {
            self.frozen.insert(id.clone());
        }
    }

    /// One event for the session, as the core gives it, after a look at it.
    fn deliver(&mut self, event: SessionEvent) -> Result<()> {
        match &event {
            SessionEvent::Media(
                _,
                MediaEvent::Picture {
                    picture,
                    captured_ntp_ms,
                },
            ) => {
                self.picture = Some(*picture);
                if self.first_picture.is_none() {
                    self.first_picture = Some(Instant::now());
                    self.first_capture = *captured_ntp_ms;
                }
            }
            SessionEvent::Media(
                _,
                MediaEvent::Inspecting {
                    captured_ntp_ms, ..
                },
            ) => self.inspect_due = Some((Instant::now() + INSPECT_LOOK, *captured_ntp_ms)),
            SessionEvent::Media(_, MediaEvent::Cursor(x, y)) => {
                if let Some(picture) = &self.picture {
                    let (x, y) = picture.to_points((*x, *y));
                    self.cursor.push((now_ms(), x, y));
                }
            }
            SessionEvent::Hands(FromHands::Pointer(x, y)) => {
                if let Some(id) = &self.running
                    && let Some(command) = self.commands.get_mut(id)
                {
                    command.target = Some((*x, *y));
                }
            }
            SessionEvent::Hands(FromHands::Ready { keyboard, seat }) => {
                self.note(format!(
                    "hands ready: typing {:?}; the user's input is seen by {seat:?}",
                    keyboard.typing
                ));
            }
            SessionEvent::Hands(FromHands::Learned(what)) => {
                self.note(format!("hands learned: {what}"))
            }
            SessionEvent::Hands(FromHands::Evidence(evidence)) => {
                self.log
                    .push(json!({"t": now_ms(), "evidence": format!("{evidence:?}")}));
            }
            _ => {}
        }
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let outcome = session.handle(event, &mut self.state);
        self.ended(outcome);
        self.observe();
        if self.state.phase == skydive::state::Phase::Ready
            && self.created.is_none()
            && self.session.is_some()
        {
            self.created = Some(Instant::now());
            if let Some(session) = &self.session {
                self.facts = session.report();
            }
            self.note("the session is created");
        }
        Ok(())
    }

    /// What the helper sent the server.
    fn sent(&mut self, text: &str) -> Result<()> {
        let message: Value = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        match message["type"].as_str() {
            Some("computer.command.results") => {
                for result in message["results"].as_array().into_iter().flatten() {
                    let id = result["command_id"].as_str().unwrap_or_default();
                    let command = self.commands.entry(id.to_string()).or_default();
                    command.results += 1;
                    command.done_ms = Some(now_ms());
                    command.status = result["status"].as_str().map(str::to_string);
                    command.code = result["code"].as_str().map(str::to_string);
                    self.answered.insert(id.to_string(), Instant::now());
                    eprintln!(
                        "replay: {} {id} {}{}",
                        command.kind,
                        command.status.as_deref().unwrap_or("?"),
                        command
                            .code
                            .as_deref()
                            .map(|code| format!("/{code}"))
                            .unwrap_or_default()
                    );
                }
            }
            // The server takes typed input up, and says goodbye.
            Some("input.text.append") => {
                self.requests
                    .push(message["text"].as_str().unwrap_or_default().to_string());
                if let Some(peer) = &self.peer {
                    peer.send(&json!({
                        "type": "input.accepted",
                        "delivery": "inference_transport",
                        "client_event_id": message["event_id"],
                    }))?;
                }
            }
            Some("session.close") => {
                if let Some(peer) = &self.peer {
                    peer.send(&json!({ "type": "session.closed", "reason": "client_closed" }))?;
                }
            }
            _ => {}
        }
        self.log.push(json!({"t": now_ms(), "out": message}));
        Ok(())
    }

    fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Session(SessionEvent::Media(generation, MediaEvent::Cursor(x, y))) => {
                // The session's hop from the pipeline's thread.
                self.lagged.push_back((
                    Instant::now() + self.args.lag,
                    SessionEvent::Media(generation, MediaEvent::Cursor(x, y)),
                ));
            }
            Event::Session(event) => self.deliver(event)?,
            Event::Peer(peer) => {
                self.peer = Some(peer);
                self.note("the peer answered");
            }
            Event::PeerOpen => {
                if let Some(peer) = &self.peer {
                    peer.send(&peer.created)?;
                }
            }
            Event::Sent(text) => self.sent(&text)?,
        }
        Ok(())
    }

    /// When the next step may play, if it may at all yet.
    fn due(&self) -> Option<Instant> {
        let step = self.scenario.steps.get(self.next)?;
        let mut at = self.created?.max(self.first_picture? + SETTLE);
        for id in &step.after {
            at = at.max(*self.answered.get(id)?);
        }
        for id in &step.started {
            at = at.max(*self.began.get(id)?);
        }
        Some(at + step.delay)
    }

    fn play(&mut self) -> Result<()> {
        let index = self.next;
        self.next += 1;
        let picture = self.picture.context("no picture")?;
        let factor = (
            picture.size.0 as f64 / self.scenario.picture.0,
            picture.size.1 as f64 / self.scenario.picture.1,
        );
        match &self.scenario.steps[index].play {
            Play::Server(message) => {
                let mut message = message.clone();
                rescale_message(&mut message, factor, picture.size);
                // Ages of the frames planned on, back to capture times on
                // this clock; never before the session's first picture.
                let now_ntp = clock::ntp_ms_now();
                for update in message["updates"].as_array_mut().into_iter().flatten() {
                    if let Some(age) = update
                        .as_object_mut()
                        .and_then(|update| update.remove("capture_age_ms"))
                        .and_then(|age| age.as_u64())
                    {
                        let capture = now_ntp.saturating_sub(age).max(self.first_capture);
                        update["input_video_capture_ntp_ms"] = json!(capture);
                    }
                }
                for update in message["updates"].as_array().into_iter().flatten() {
                    if update["op"] == "ready"
                        && let Some(id) = update["command_id"].as_str()
                    {
                        self.order.push(id.to_string());
                        let command = self.commands.entry(id.to_string()).or_default();
                        command.kind = update["command"]["type"]
                            .as_str()
                            .unwrap_or("?")
                            .trim_start_matches("computer.")
                            .to_string();
                        command.text = update["command"]["text"].as_str().map(str::to_string);
                        command.ready_ms = Some(now_ms());
                    }
                }
                self.log.push(json!({"t": now_ms(), "in": message}));
                self.peer
                    .as_ref()
                    .context("no peer to send from")?
                    .send(&message)?;
            }
            Play::Human { verb, at } => {
                let (x, y) = picture.to_points((at.0 * factor.0, at.1 * factor.1));
                let hand = std::env::var("SKYDIVE_REPLAY_HUMAN")
                    .context("a human step needs SKYDIVE_REPLAY_HUMAN (the stand's test hand)")?;
                // A hand comes from somewhere: the test hand jumps, so it
                // jumps twice, from a little to the left.
                let step = format!(
                    "move:{:.0},{y:.0} {verb}:{x:.0},{y:.0}",
                    (x - HAND_FROM).max(0.0)
                );
                self.note(format!("human: {hand} {step}"));
                self.users += 1;
                std::process::Command::new("sh")
                    .arg("-c")
                    .arg(format!("{hand} {step} >&2"))
                    .spawn()
                    .context("starting the human hand")?;
            }
            Play::User(wish) => {
                let wish = *wish;
                self.note(format!("the user presses {wish:?}"));
                self.users += 1;
                if let Some(session) = &mut self.session {
                    let state = &mut self.state;
                    let outcome = match wish {
                        Wish::Continue => session.go(state),
                        Wish::Pause => session.pause(state),
                        Wish::KeepControl => session.keep_control(state),
                        Wish::CancelReview => session.cancel_review(state),
                    };
                    self.ended(outcome);
                    self.observe();
                }
            }
        }
        Ok(())
    }

    fn finished(&self) -> bool {
        self.next >= self.scenario.steps.len()
            && self.running.is_none()
            && self
                .order
                .iter()
                .all(|id| self.commands.get(id).is_some_and(|c| c.results > 0))
    }

    async fn run(&mut self) -> Result<()> {
        let started = Instant::now();
        let mut finished_at: Option<Instant> = None;
        let total: Duration = self.scenario.steps.iter().map(|step| step.delay).sum();
        let limit = total + Duration::from_secs(90);
        loop {
            if started.elapsed() > limit {
                self.note("the run took too long");
                return Ok(());
            }
            match &self.outcome {
                Some(Err(failure)) => bail!(
                    "the session ended: {}: {:#}",
                    failure.issue.title,
                    failure.cause
                ),
                Some(Ok(())) => return Ok(()),
                None => {}
            }
            let now = Instant::now();
            while self.lagged.front().is_some_and(|(at, _)| *at <= now) {
                if let Some((_, event)) = self.lagged.pop_front() {
                    self.deliver(event)?;
                }
            }
            if let Some((at, captured)) = self.inspect_due
                && at <= now
            {
                self.inspect_due = None;
                if let Some(peer) = &self.peer {
                    peer.send(&json!({
                        "type": "computer.inspect.started",
                        "input_video_capture_ntp_ms": captured,
                    }))?;
                }
            }
            if let Some(session) = &mut self.session
                && session.deadline().is_some_and(|at| at <= now)
            {
                let outcome = session.timeout(&mut self.state);
                self.ended(outcome);
                self.observe();
                continue;
            }
            if let Some(at) = self.due()
                && at <= now
            {
                self.play()?;
                continue;
            }
            if self.finished() {
                let at = *finished_at.get_or_insert(now);
                if now >= at + TAIL {
                    return Ok(());
                }
            } else {
                finished_at = None;
            }
            let wake = [
                self.due(),
                self.session.as_ref().and_then(Session::deadline),
                self.inspect_due.map(|(at, _)| at),
                self.lagged.front().map(|(at, _)| *at),
                finished_at.map(|at| at + TAIL),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(now + Duration::from_millis(100))
            .min(now + Duration::from_millis(100));
            tokio::select! {
                event = self.events.recv() => match event {
                    Some(event) => self.event(event)?,
                    None => bail!("the session's events stopped"),
                },
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake)) => {}
            }
        }
    }
}

// ------------------------------------------------------------ verdict

struct Check {
    name: String,
    ok: bool,
    detail: String,
}

fn check(checks: &mut Vec<Check>, name: &str, ok: bool, detail: impl Into<String>) {
    checks.push(Check {
        name: name.to_string(),
        ok,
        detail: detail.into(),
    });
}

/// The probe's lines.
fn probe_lines(path: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn outcome_name(command: &Command) -> String {
    match (&command.status, &command.code) {
        (Some(status), Some(code)) => format!("{status}/{code}"),
        (Some(status), None) => status.clone(),
        _ => "none".into(),
    }
}

/// Exactly one of the commands the user's hand came upon is cut; those
/// before it ran, those after it were skipped. The commands that came
/// while the user had control waited for it to come back, then ran.
fn takeover(run: &Run, takeover: &Takeover, checks: &mut Vec<Check>) {
    let outcomes: Vec<(String, String)> = takeover
        .cut
        .iter()
        .map(|id| {
            let command = run.commands.get(id).cloned().unwrap_or_default();
            (id.clone(), outcome_name(&command))
        })
        .collect();
    let cut: Vec<usize> = outcomes
        .iter()
        .enumerate()
        .filter(|(_, (_, outcome))| outcome == "interrupted/user_input")
        .map(|(at, _)| at)
        .collect();
    let shape = match cut.as_slice() {
        [at] => {
            outcomes[..*at]
                .iter()
                .all(|(_, outcome)| outcome == "succeeded")
                && outcomes[at + 1..]
                    .iter()
                    .all(|(_, outcome)| outcome == "skipped/stale_context")
        }
        _ => false,
    };
    check(
        checks,
        "a takeover cuts one command and skips the queue",
        shape,
        outcomes
            .iter()
            .map(|(id, outcome)| format!("{id} {outcome}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
    // Control back with the model: the first time after the takeover.
    let taken = run
        .controls
        .iter()
        .position(|(_, control)| *control == "user");
    let back = taken.and_then(|taken| {
        run.controls[taken..]
            .iter()
            .find(|(_, control)| *control == "model")
            .map(|(at, _)| *at)
    });
    let mut wrong = Vec::new();
    for id in &takeover.held {
        let command = run.commands.get(id).cloned().unwrap_or_default();
        let (Some(ready), Some(back)) = (command.ready_ms, back) else {
            wrong.push(format!("{id}: no takeover or never sent"));
            continue;
        };
        if ready >= back {
            wrong.push(format!(
                "{id}: came {} ms after control was back",
                ready - back
            ));
        } else if command.began_ms.is_none_or(|began| began + 5 < back) {
            wrong.push(format!(
                "{id}: began {:?}, control back at {back}",
                command.began_ms
            ));
        } else if outcome_name(&command) != "succeeded" {
            wrong.push(format!("{id}: {}", outcome_name(&command)));
        }
    }
    check(
        checks,
        "what came while the user had control ran when they gave it back",
        wrong.is_empty() && !takeover.held.is_empty(),
        if wrong.is_empty() {
            format!(
                "{} held, control back {} ms after it was taken",
                takeover.held.len(),
                back.zip(taken.map(|at| run.controls[at].0))
                    .map_or(0, |(back, taken)| back.saturating_sub(taken))
            )
        } else {
            wrong.join("; ")
        },
    );
}

fn verdict(run: &Run) -> Vec<Check> {
    let mut checks = Vec::new();
    let cut: HashSet<&String> = run
        .scenario
        .takeover
        .iter()
        .flat_map(|takeover| &takeover.cut)
        .collect();
    // Every command answered exactly once, as the scenario allows.
    for id in &run.order {
        let command = run.commands.get(id).cloned().unwrap_or_default();
        let got = outcome_name(&command);
        if command.results != 1 {
            check(
                &mut checks,
                "answered once",
                false,
                format!("{id} ({}): {} results", command.kind, command.results),
            );
            continue;
        }
        if cut.contains(id) {
            continue;
        }
        let allowed = run
            .scenario
            .expect
            .get(id)
            .cloned()
            .unwrap_or_else(|| vec!["succeeded".into()]);
        if !allowed.contains(&got) {
            check(
                &mut checks,
                "outcome",
                false,
                format!(
                    "{id} ({}): {got}, expected {}",
                    command.kind,
                    allowed.join(" or ")
                ),
            );
        }
    }
    let answered = run
        .order
        .iter()
        .filter(|id| run.commands.get(*id).is_some_and(|c| c.results > 0))
        .count();
    check(
        &mut checks,
        "commands answered",
        answered == run.order.len() && !run.order.is_empty(),
        format!("{answered} of {}", run.order.len()),
    );
    let suspicions = run
        .controls
        .iter()
        .filter(|(_, control)| *control == "suspect")
        .count();
    if run.users == 0 {
        let taken: Vec<String> = run
            .controls
            .iter()
            .filter(|(_, control)| !matches!(*control, "model" | "suspect"))
            .map(|(at, control)| format!("{control} at {at}"))
            .collect();
        check(
            &mut checks,
            "nobody took the devices from the model",
            taken.is_empty(),
            if taken.is_empty() {
                format!("{suspicions} suspicions dismissed")
            } else {
                taken.join(", ")
            },
        );
    }
    if let Some(expected) = &run.scenario.takeover {
        takeover(run, expected, &mut checks);
    }
    if !run.scenario.frozen.is_empty() {
        let unfrozen: Vec<&String> = run
            .scenario
            .frozen
            .iter()
            .filter(|id| !run.frozen.contains(*id))
            .collect();
        check(
            &mut checks,
            "the user's hand freezes a review",
            unfrozen.is_empty(),
            if unfrozen.is_empty() {
                format!("{} frozen", run.scenario.frozen.len())
            } else {
                format!("not frozen: {unfrozen:?}")
            },
        );
    }

    if let Some(expected) = &run.scenario.requests {
        check(
            &mut checks,
            "the session typed for the user what it should",
            &run.requests == expected,
            format!("{:?}", run.requests),
        );
    }

    let Some(probe) = &run.args.probe else {
        return checks;
    };
    let lines = probe_lines(probe);
    let motions: Vec<(u64, f64, f64)> = lines
        .iter()
        .filter(|line| line["ev"] == "motion" || line["ev"] == "enter" && line["of"] == "pointer")
        .filter_map(|line| {
            Some((
                line["t"].as_u64()?,
                line["x"].as_f64()?,
                line["y"].as_f64()?,
            ))
        })
        .collect();
    let presses: Vec<(u64, f64, f64)> = lines
        .iter()
        .filter(|line| line["ev"] == "button" && line["down"] == true)
        .filter_map(|line| {
            Some((
                line["t"].as_u64()?,
                line["x"].as_f64()?,
                line["y"].as_f64()?,
            ))
        })
        .collect();
    let (width, height) = run.state.display;
    let glides = |kind: &str| matches!(kind, "move" | "confirm");
    // Landings: the pointer where the hands put it, once the move (or the
    // review's glide to what it reviews) is done.
    let (mut landed, mut moves, mut missed) = (0, 0, Vec::new());
    for id in &run.order {
        let Some(command) = run.commands.get(id) else {
            continue;
        };
        if command.status.as_deref() != Some("succeeded") || !glides(&command.kind) {
            continue;
        }
        let (Some(target), Some(done)) = (command.target, command.done_ms) else {
            continue;
        };
        moves += 1;
        let target = (
            target.0.clamp(0.0, width - 1.0),
            target.1.clamp(0.0, height - 1.0),
        );
        // Until the hands' next glide begins (and the millisecond it
        // began in), at most 250 ms.
        let until = run
            .commands
            .values()
            .filter(|other| glides(&other.kind))
            .filter_map(|other| other.began_ms)
            .filter(|began| *began >= done)
            .min()
            .map_or(done + 250, |next| (next + 3).min(done + 250));
        // The glide's last step is the target: some motion the window got
        // between the move's start and the next glide's must be there
        // (stamps are milliseconds, and the next glide may begin in the
        // same one).
        let began = command.began_ms.unwrap_or(done);
        let near = |&&(t, x, y): &&(u64, f64, f64)| {
            t >= began
                && t <= until
                && (x - target.0).abs() <= LANDING
                && (y - target.1).abs() <= LANDING
        };
        let last = motions.iter().rev().find(|(t, ..)| *t <= until);
        // A move to where the pointer already was (a relative move against
        // the edge) moves nothing: the window saw it there when the move
        // began. The next glide may begin in that same millisecond, so the
        // millisecond is looked at whole.
        let there = |&(_, x, y): &(u64, f64, f64)| {
            (x - target.0).abs() <= LANDING && (y - target.1).abs() <= LANDING
        };
        let stayed = motions
            .iter()
            .rev()
            .find(|(t, ..)| *t < began)
            .is_some_and(there)
            || motions
                .iter()
                .any(|motion| motion.0 == began && there(motion));
        if stayed || motions.iter().any(|motion| near(&motion)) {
            landed += 1;
        } else {
            let last = last.map(|&(_, x, y)| (x, y));
            missed.push(format!(
                "{id}: hands at ({:.1},{:.1}), window last saw {:?}",
                target.0, target.1, last
            ));
        }
    }
    check(
        &mut checks,
        "moves land where commanded",
        missed.is_empty(),
        if missed.is_empty() {
            format!("{landed} of {moves}")
        } else {
            missed.join("; ")
        },
    );
    // Clicks: a press in the window while the click ran.
    let mut clicks = Vec::new();
    for id in &run.order {
        let Some(command) = run.commands.get(id) else {
            continue;
        };
        if command.status.as_deref() != Some("succeeded")
            || !matches!(command.kind.as_str(), "click" | "drag")
        {
            continue;
        }
        let (Some(began), Some(done)) = (command.began_ms, command.done_ms) else {
            continue;
        };
        let pressed = presses
            .iter()
            .any(|(t, ..)| *t + 50 >= began && *t <= done + 300);
        if !pressed {
            clicks.push(id.clone());
        }
    }
    check(
        &mut checks,
        "clicks reach the window",
        clicks.is_empty(),
        if clicks.is_empty() {
            format!("{} presses seen", presses.len())
        } else {
            format!("no press for {}", clicks.join(", "))
        },
    );
    // Text: what `computer.text` typed arrives, in order.
    if run.scenario.typed.unwrap_or(true) {
        let mut received = String::new();
        for line in &lines {
            let mods = line["mods"].as_u64().unwrap_or(0);
            match line["ev"].as_str() {
                // Control, Alt and Super chords are shortcuts, not text.
                Some("key") if line["down"] == true && mods & (4 | 8 | 64) == 0 => {
                    let utf8 = line["utf8"].as_str().unwrap_or_default();
                    if utf8.chars().all(|c| !c.is_control()) {
                        received.push_str(utf8);
                    }
                }
                Some("commit") => received.push_str(line["text"].as_str().unwrap_or_default()),
                _ => {}
            }
        }
        let mut rest = received.as_str();
        let mut lost = Vec::new();
        let mut texts = 0;
        for id in &run.order {
            let Some(command) = run.commands.get(id) else {
                continue;
            };
            let (Some(text), Some("succeeded")) = (&command.text, command.status.as_deref()) else {
                continue;
            };
            if command.kind != "text" {
                continue;
            }
            texts += 1;
            let wanted: String = text.chars().filter(|c| !c.is_control()).collect();
            match rest.find(&wanted) {
                Some(at) => rest = &rest[at + wanted.len()..],
                None => lost.push(format!("{id}: {wanted:?}")),
            }
        }
        check(
            &mut checks,
            "text reaches the focused window",
            lost.is_empty(),
            if lost.is_empty() {
                format!("{texts} texts")
            } else {
                format!("missing {} (window got {received:?})", lost.join(", "))
            },
        );
    }
    checks
}

// ------------------------------------------------------------ main

fn main() -> std::process::ExitCode {
    // SAFETY: the first thing the process does, before any thread.
    unsafe { capture::gl_without_display() };
    clock::start();
    match replay() {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::from(1),
        Err(err) => {
            eprintln!("replay: error: {err:#}");
            std::process::ExitCode::from(2)
        }
    }
}

fn replay() -> Result<bool> {
    let args = args()?;
    let scenario = scenario(&args.scenario)?;
    media::init()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let bus = Bus::session().await?;
        let (tell, events) = unbounded_channel();
        let post = tell.clone();
        let pace = args.pace.or(scenario.pace).unwrap_or(Pace::Balanced);
        let mut state = State::default();
        let session = Session::start(
            Start {
                id: std::process::id().into(),
                bus: Some(bus),
                request: None,
                voice: false,
                instructions: String::new(),
                pace,
                record: false,
                debug: false,
                own_hidden: false,
                dot: false,
                service: Arc::new(Loopback { tell }),
                tuning: Tuning::default(),
                post: Arc::new(move |event| {
                    let _ = post.send(Event::Session(event));
                }),
            },
            &mut state,
        );
        let mut run = Run {
            args,
            scenario,
            session: Some(session),
            state,
            outcome: None,
            peer: None,
            events,
            lagged: VecDeque::new(),
            facts: Value::Null,
            picture: None,
            first_picture: None,
            first_capture: 0,
            created: None,
            placed: false,
            next: 0,
            answered: HashMap::new(),
            began: HashMap::new(),
            order: Vec::new(),
            commands: HashMap::new(),
            running: None,
            controls: Vec::new(),
            frozen: HashSet::new(),
            requests: Vec::new(),
            cursor: Vec::new(),
            log: Vec::new(),
            users: 0,
            inspect_due: None,
        };
        let failure = run.run().await.err();
        let mut checks = verdict(&run);
        if let Some(err) = &failure {
            check(&mut checks, "the run", false, format!("{err:#}"));
        }
        let ok = checks.iter().all(|check| check.ok);
        for check in &checks {
            println!(
                "{} {}: {}",
                if check.ok { "PASS" } else { "FAIL" },
                check.name,
                check.detail
            );
        }
        println!("{} {}", if ok { "PASSED" } else { "FAILED" }, run.scenario.name);
        if let Some(path) = &run.args.report {
            let report = json!({
                "scenario": run.scenario.name,
                "stand": std::env::var("SKYDIVE_REPLAY_STAND").ok(),
                "session": run.facts,
                "display": run.state.display,
                "picture": run.picture.map(|picture| picture.header()),
                "lag_ms": run.args.lag.as_millis() as u64,
                "ok": ok,
                "checks": checks.iter().map(|check| json!({
                    "name": check.name, "ok": check.ok, "detail": check.detail,
                })).collect::<Vec<_>>(),
                "commands": run.order.iter().map(|id| {
                    let command = run.commands.get(id).cloned().unwrap_or_default();
                    json!({
                        "id": id, "kind": command.kind, "outcome": outcome_name(&command),
                        "ready_ms": command.ready_ms, "began_ms": command.began_ms,
                        "done_ms": command.done_ms,
                        "target": command.target.map(|(x, y)| [x, y]),
                    })
                }).collect::<Vec<_>>(),
                "controls": run.controls.iter().map(|(t, control)| json!([t, control])).collect::<Vec<_>>(),
                "cursor": run.cursor.iter().map(|(t, x, y)| json!([t, x, y])).collect::<Vec<_>>(),
                "debug": run.state.log.lines().map(|line| json!({
                    "s": line.seconds, "kind": format!("{:?}", line.kind), "text": line.text,
                    "id": line.id, "mark": line.mark.map(|mark| format!("{mark:?}")),
                })).collect::<Vec<_>>(),
                "log": run.log,
            });
            std::fs::write(path, serde_json::to_string_pretty(&report)?)?;
        }
        // The session first (the hands let go, the pipeline and the share
        // close), then the server's end.
        drop(run.session.take());
        drop(run.peer.take());
        Ok(ok)
    })
}
