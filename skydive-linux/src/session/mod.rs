//! One Skydive session, from the request to the goodbye.
//!
//! A session owns everything it opens: the portal session, the pipeline,
//! the hands, the request in flight. It is a state machine driven by the
//! core: events come in through `handle`, the core's clock through
//! `timeout`, the user's wishes through the other methods. Each of them may
//! say that the session is over; dropping the session then closes what it
//! had open, in the order that matters.
//!
//! Starting goes by stages, each with a deadline, each a task that is
//! dropped when the session is: account, permission, picture, hands, offer,
//! connection. A stop at any of them ends the session there and then.

pub mod debug;
pub mod link;
pub mod media;
pub mod protocol;
pub mod record;
pub mod signalling;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use serde_json::{Value, json};

use crate::auth::{self, Credentials};
use crate::capture::{self, CursorImage};
use crate::config;
use crate::desktop::describe::{self, Facts, Keyboard};
use crate::desktop::outputs::{INSPECT, PICTURE, Picture, shared_output};
use crate::desktop::{Bus, Plan, Rect, Refused, Route, ScreenShare, SharedOutput, survey};
use crate::hands::{
    Action, Coord, FromHands, Hands, Id, Interruption, Pace, REST_SKIPPED, Report, Scope, Setup,
    Status, TAKEN_EFFECT, ToHands, now_ms,
};
use crate::ink;
use crate::state::{DebugKind, DebugMark, Guardian, GuardianOutcome, Phase, Review, State, Step};
use link::{Link, Speech};
use media::{Media, MediaEvent, NoMedia, Part};
use protocol::{Command, Incoming, Safety, Update};
use record::Record;

/// How long the server has to take an input up (`input.accepted`) before
/// the user is told it is not answering.
const ACCEPT_DEADLINE: Duration = Duration::from_secs(5);

const ACCOUNT_DEADLINE: Duration = Duration::from_secs(5);
/// From the granted share to its first picture; `pipewiresrc` itself waits
/// without a limit.
const PICTURE_DEADLINE: Duration = Duration::from_secs(8);
const HANDS_DEADLINE: Duration = Duration::from_secs(5);
/// From the pipeline's start to an offer with all its candidates.
const OFFER_DEADLINE: Duration = Duration::from_secs(5);
/// From the offer to an open data channel.
const CONNECTION_DEADLINE: Duration = Duration::from_secs(20);
/// How long the server gets to say goodbye, and the pipeline to run dry.
const CLOSING_DEADLINE: Duration = Duration::from_millis(1500);
const DRAINING_DEADLINE: Duration = Duration::from_millis(500);
/// A command planned on a picture this old says the model is behind.
const BEHIND: Duration = Duration::from_secs(5);
/// macOS's `reasoning_effort` for its Default model speed.
const EFFORT: &str = "xhigh";

const NO_CONVERSATION: &str = "The conversation ended";
const NO_CONNECTION: &str = "Couldn’t connect to Skydive";
const NO_SHARE: &str = "Couldn’t start screen sharing";
const NO_HANDS: &str = "Couldn’t take control of pointer and keyboard";
const NO_ACCOUNT: &str = "Couldn’t read your ChatGPT account";
const SHARE_STOPPED: &str = "Screen sharing was stopped";
const UNAVAILABLE: &str = "Skydive is unavailable";
const IN_USE: &str = "Another Skydive session is using this account";
const OUT_OF_USAGE: &str = "Out of usage";
const TOO_LONG: &str = "Shorten your request to send it";

/// How long the model is quiet after its last result before the status
/// stops saying it works: the profile has no end-of-turn command short of
/// `task.finish`, which this helper does not get.
const REST_AFTER: Duration = Duration::from_secs(4);
/// What macOS tells the model when the user erases one drawing.
const ERASED: &str = "Dismissed annotation.";
/// What macOS tells the model when the user clears the drawings.
const CLEARED: &str =
    "User cleared desktop shapes, labels and ink. Tools reset. Start with absolute coordinates.";
/// And when the display changes under a task.
const DISPLAY_CHANGED: &str = "Continue the unfinished tasks silently using the new picture. \
     The display changed, and earlier actions may already have taken effect. Verify their \
     effects before repeating an action and use only current coordinates.";

/// Why a session ended badly: the words for the status pill, and the cause
/// for the log.
#[derive(Debug)]
pub struct Failure {
    pub words: &'static str,
    pub cause: anyhow::Error,
}

/// Name a failure in the user's words.
fn failed(words: &'static str) -> impl FnOnce(anyhow::Error) -> Failure {
    move |cause| Failure { words, cause }
}

/// How a session ended.
pub type Outcome = Result<(), Failure>;
/// Whether a step ended the session (true: in peace).
type Flow = Result<bool, Failure>;

/// What a granted screen share comes to.
pub struct Opened {
    share: ScreenShare,
    plan: Plan,
    shared: SharedOutput,
}

pub enum SessionEvent {
    Credentials(anyhow::Result<Option<Credentials>>),
    Share(Result<Box<Opened>, Failure>),
    /// The desktop closed the portal session.
    ShareEnded,
    Media(MediaEvent),
    Hands(FromHands),
    /// The server's answer to the offer.
    Answer(anyhow::Result<String>),
}

pub type Post = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// A step under way; given up when dropped.
struct Task(tokio::task::JoinHandle<()>);

impl Task {
    fn spawn(step: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(step))
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Account,
    Permission,
    Picture,
    Hands,
    Offer,
    Connecting,
    Running,
    /// `session.close` is sent; the server's goodbye is awaited.
    Closing,
    /// The pipeline is running dry.
    Draining,
}

/// What a session is started with.
pub struct Start {
    pub id: u64,
    pub bus: Option<Bus>,
    pub request: Option<String>,
    pub voice: bool,
    pub instructions: String,
    /// The "Mouse speed" setting.
    pub pace: Pace,
    pub record: bool,
    /// The debug panel is on: the model is told about it.
    pub debug: bool,
    /// The desktop leaves Skydive's surfaces out of the picture.
    pub own_hidden: bool,
    pub post: Post,
}

/// The commands of one `computer.commands` batch whose results go back
/// together, as macOS sends them.
struct Batch {
    waiting: Vec<Id>,
    done: Vec<Report>,
}

/// What the session tells the model of its own accord, in macOS's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The user erased one drawing with its ×.
    Erased,
    /// The user wiped the drawings.
    Cleared,
    /// The shared monitor changed under the task.
    DisplayChanged,
    /// Commands were cut short or skipped; `true` when the rest of the
    /// reply was skipped and everything held let go.
    Interrupted(Interruption, bool),
}

impl Notice {
    fn words(self) -> String {
        match self {
            Notice::Erased => ERASED.into(),
            Notice::Cleared => CLEARED.into(),
            Notice::DisplayChanged => DISPLAY_CHANGED.into(),
            Notice::Interrupted(why, false) => why.words().into(),
            Notice::Interrupted(why, true) => {
                format!("{} {REST_SKIPPED} {TAKEN_EFFECT}", why.words())
            }
        }
    }
}

pub struct Session {
    // Dropped in this order: the hands let go of what they hold while the
    // devices are still theirs, the pipeline stops reading the stream, and
    // the portal session goes last.
    hands: Option<Hands>,
    media: Option<Media>,
    share: Option<ScreenShare>,
    /// The start step in flight.
    step: Option<Task>,
    share_watch: Option<Task>,

    id: u64,
    post: Post,
    bus: Option<Bus>,
    stage: Stage,
    deadline: Option<Instant>,
    instructions: String,
    pace: Pace,
    record: Record,
    debug: bool,
    own_hidden: bool,
    /// How the connection does, for the debug panel.
    link: Link,
    /// A request typed before the server was there to take it.
    request: Option<String>,
    /// Voice is on, and whether the microphone is muted within it.
    voice: bool,
    muted: bool,
    credentials: Option<Credentials>,
    plan: Option<Plan>,
    /// The route the hands are on.
    route: Option<Route>,
    shared: Option<SharedOutput>,
    /// Where the monitor is in the picture the model gets, now.
    picture: Picture,
    /// The pixels the hands, the overlay and the guard work in: the
    /// monitor's image as the picture had it when the hands started. A
    /// later picture maps into them by the share of the monitor.
    hands_space: (u32, u32),
    sees_pointer: bool,
    keyboard: Option<Keyboard>,
    first_frame: bool,
    offer: Option<String>,
    offered_at: Option<Instant>,
    opened_at: Option<Instant>,
    channel_open: bool,
    /// The server said `session.created`.
    created: bool,
    /// Skydive's pills on the shared output, in its logical pixels.
    pills: Option<Vec<Rect>>,
    /// Commands waiting for a safety check to finish, with the capture
    /// time of the picture they were planned on.
    held: VecDeque<(Id, Action, Option<u64>)>,
    /// Reviews under way, with the model's names for them.
    reviews: Vec<(Id, String)>,
    /// The `computer.stop` whose result ends the model's turn.
    turn_end: Option<Id>,
    /// What the hands last said the model holds.
    held_modifiers: Vec<&'static str>,
    /// Results that go back by batch.
    batches: VecDeque<Batch>,
    /// Ink still streaming in, in picture pixels.
    previews: Vec<(String, ink::Op)>,
    /// When the shared monitor last changed (Unix ms): commands planned on
    /// an earlier picture are stale. (The user's input the hands judge.)
    reshaped_at_ms: Option<u64>,
    /// The screen is locked or the system sleeps.
    locked: bool,
    /// Commands with the hands, not answered yet.
    in_flight: usize,
    /// The model speaks.
    speaking: bool,
    /// When the model, quiet since its last result, counts as resting.
    resting_at: Option<Instant>,
    /// Inputs the server has not taken up yet, and by when it should.
    unaccepted: Vec<(String, Instant)>,
    /// Notices waiting for the next input to go with.
    notices: Vec<Notice>,
    /// Commands planned on pictures older than `BEHIND`, in a row.
    late_commands: u32,
    composer_focused: bool,
    events: u64,
}

/// Ask the desktop for the screen: look at it, plan, and open the first
/// route of the plan. This is where a session learns what the desktop is;
/// nothing found earlier is trusted.
async fn permission(bus: Option<Bus>) -> Result<Box<Opened>, Failure> {
    let survey = survey(bus.as_ref()).await;
    let plan = survey.plan().map_err(|unsupported| Failure {
        words: unsupported.reason,
        cause: anyhow!("the desktop does not support Skydive"),
    })?;
    let bus = bus.ok_or_else(|| failed(NO_SHARE)(anyhow!("no session bus")))?;
    let route = plan.routes[0];
    let metadata = capture::reads_cursor_position()
        && survey.screencast.is_some_and(|cast| cast.cursor_metadata);
    // A token is spent by the attempt, whatever comes of it.
    let token = config::restore::token(route);
    config::restore::forget(route);
    let share = ScreenShare::open(&bus, route, metadata, token.as_deref())
        .await
        .map_err(|refused| match refused {
            Refused::Cancelled => {
                failed("Screen sharing was declined")(anyhow!("the portal dialog was dismissed"))
            }
            Refused::NoRemoteInteraction => failed("Turn on Allow Remote Interaction")(anyhow!(
                "the desktop shared the screen without pointer and keyboard"
            )),
            Refused::Failed(err) => failed(NO_SHARE)(err),
        })?;
    config::restore::keep(route, share.restore_token.as_deref());
    let outputs = survey
        .wayland
        .map(|wayland| wayland.outputs)
        .unwrap_or_default();
    let shared = shared_output(&share.stream, &outputs).ok_or_else(|| {
        failed("Couldn’t tell which screen is shared")(anyhow!(
            "no output matches the stream {:?} among {outputs:?}",
            share.stream
        ))
    })?;
    Ok(Box::new(Opened {
        share,
        plan,
        shared,
    }))
}

/// What the server said, in the debug log. A command is logged as it was
/// sent, before it runs; its result marks it later.
fn log_incoming(message: &Value, incoming: &Incoming, state: &mut State) {
    let log = &mut state.log;
    let kind = message["type"].as_str().unwrap_or("?");
    match incoming {
        Incoming::Created => log.add(DebugKind::Server, "session created"),
        Incoming::Closed(reason) => log.add(
            DebugKind::Server,
            format!("the server closed the session ({reason})"),
        ),
        Incoming::Label(title) => log.add(DebugKind::Server, format!("title: {title}")),
        Incoming::SafetyStarted => log.add(DebugKind::Server, "safety check…"),
        Incoming::SafetyFinished {
            outcome,
            explanation,
        } => log.add(
            DebugKind::Server,
            format!(
                "safety check: {}{}",
                match outcome {
                    Safety::Allowed => "allowed",
                    Safety::Blocked => "blocked",
                    Safety::Unavailable => "unavailable",
                },
                explanation
                    .as_ref()
                    .map_or(String::new(), |why| format!(" ({why})"))
            ),
        ),
        Incoming::Accepted(_) => log.add(DebugKind::Server, "request accepted"),
        Incoming::Error { code, message } => {
            log.add(DebugKind::Server, format!("error {code}: {message}"))
        }
        Incoming::InspectStarted(_) => log.add(DebugKind::Server, "the model looks closer"),
        Incoming::Commands { .. } => {
            for update in message["updates"].as_array().into_iter().flatten() {
                let id = update["command_id"].as_str().unwrap_or("?");
                match update["op"].as_str() {
                    Some("ready") => log.command(id, debug::describe(&update["command"])),
                    Some("cancelled") => log.add(
                        DebugKind::Model,
                        "a command was taken back before it was whole",
                    ),
                    _ => {}
                }
            }
        }
        Incoming::Other => log.add(DebugKind::Server, kind),
    }
}

/// The words for an offer the server turned down.
fn rejected(err: anyhow::Error) -> Failure {
    let words = match err.downcast_ref::<signalling::Rejected>() {
        Some(rejected) => match (rejected.status, rejected.code.as_deref()) {
            (401, _) => "Sign in to ChatGPT to continue",
            (403, _) => "This account doesn’t have Skydive access",
            (409, _) | (_, Some("task_state_conflict")) => IN_USE,
            (429, _) | (_, Some("rate_limit_exceeded")) => OUT_OF_USAGE,
            (500..=599, _) => UNAVAILABLE,
            _ => NO_CONNECTION,
        },
        None => NO_CONNECTION,
    };
    Failure { words, cause: err }
}

/// What a data-channel error means for the session: the words, where it
/// ends it.
fn error_ends(code: &str) -> Option<&'static str> {
    match code {
        "rate_limit_exceeded" => Some(OUT_OF_USAGE),
        "task_state_conflict" => Some(IN_USE),
        "service_unavailable_error" | "usage_check_failed" => Some(UNAVAILABLE),
        _ => None,
    }
}

impl Session {
    pub fn start(start: Start, state: &mut State) -> Self {
        let post = start.post.clone();
        let step = Task::spawn(async move {
            post(SessionEvent::Credentials(auth::credentials().await));
        });
        state.phase = Phase::Starting(Step::Account);
        state.title.clear();
        state.notice = None;
        state.guardian = None;
        state.slow_connection = false;
        state.log.restart();
        state.log.add(DebugKind::Session, "session starting");
        state.link.clear();
        let picture = Picture::of(PICTURE);
        Self {
            hands: None,
            media: None,
            share: None,
            step: Some(step),
            share_watch: None,
            id: start.id,
            post: start.post,
            bus: start.bus,
            stage: Stage::Account,
            deadline: Some(Instant::now() + ACCOUNT_DEADLINE),
            instructions: start.instructions,
            pace: start.pace,
            record: Record::start(start.record),
            debug: start.debug,
            own_hidden: start.own_hidden,
            link: Link::default(),
            request: start.request,
            voice: start.voice,
            muted: false,
            credentials: None,
            plan: None,
            route: None,
            shared: None,
            picture,
            hands_space: picture.content,
            sees_pointer: false,
            keyboard: None,
            first_frame: false,
            offer: None,
            offered_at: None,
            opened_at: None,
            channel_open: false,
            created: false,
            pills: None,
            held: VecDeque::new(),
            reviews: Vec::new(),
            turn_end: None,
            held_modifiers: Vec::new(),
            batches: VecDeque::new(),
            previews: Vec::new(),
            reshaped_at_ms: None,
            locked: false,
            in_flight: 0,
            speaking: false,
            resting_at: None,
            unaccepted: Vec::new(),
            notices: Vec::new(),
            late_commands: 0,
            composer_focused: false,
            events: 0,
        }
    }

    fn enter(&mut self, stage: Stage, deadline: Option<Duration>) {
        self.stage = stage;
        self.deadline = deadline.map(|within| Instant::now() + within);
    }

    fn ending(&self) -> bool {
        matches!(self.stage, Stage::Closing | Stage::Draining)
    }

    /// When the session wants `timeout` called: a stage's deadline, the
    /// time an input should have been taken up by, or when a quiet model
    /// counts as resting.
    pub fn deadline(&self) -> Option<Instant> {
        let accept = self.unaccepted.iter().map(|(_, by)| *by).min();
        [self.deadline, accept, self.resting_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// For `status`.
    pub fn report(&self) -> Value {
        json!({
            "stage": format!("{:?}", self.stage),
            "route": self.route.map(Route::name),
            "shared": self.shared.as_ref().map(|shared| format!("{shared:?}")),
            "picture": format!("{:?}", self.picture),
            "media": self.media.as_ref().map(|media| format!("{:?}", media.equipment())),
            "keyboard": self.keyboard.as_ref().map(|keyboard| format!("{keyboard:?}")),
            "sees_pointer": self.sees_pointer,
            "pills": self.pills.as_ref().map(|pills| {
                pills
                    .iter()
                    .map(|pill| json!([pill.x, pill.y, pill.width, pill.height]))
                    .collect::<Vec<_>>()
            }),
        })
    }

    fn outcome(flow: Flow) -> Option<Outcome> {
        match flow {
            Ok(false) => None,
            Ok(true) => Some(Ok(())),
            Err(failure) => Some(Err(failure)),
        }
    }

    pub fn handle(&mut self, event: SessionEvent, state: &mut State) -> Option<Outcome> {
        Self::outcome(self.event(event, state))
    }

    /// The deadline passed.
    pub fn timeout(&mut self, state: &mut State) -> Option<Outcome> {
        let now = Instant::now();
        if self.resting_at.is_some_and(|at| at <= now) {
            self.resting_at = None;
            if state.phase == Phase::Working && self.quiet(state) {
                state.resting = true;
                state
                    .log
                    .add(DebugKind::Session, "the model is quiet: resting");
            }
        }
        // An input the server did not take up: say so once, and stop
        // waiting for it.
        let before = self.unaccepted.len();
        self.unaccepted.retain(|(_, by)| *by > now);
        if self.unaccepted.len() < before {
            state.log.add(
                DebugKind::Server,
                format!(
                    "the server did not take the request up within {} s",
                    ACCEPT_DEADLINE.as_secs()
                ),
            );
            state.notify("Skydive isn’t answering");
        }
        if self.deadline.is_none_or(|deadline| deadline > now) {
            return None;
        }
        self.deadline = None;
        Self::outcome(match self.stage {
            Stage::Account => Err(failed(NO_ACCOUNT)(anyhow!(
                "codex app-server did not answer"
            ))),
            Stage::Picture => Err(failed(
                "The desktop granted screen sharing but sent no picture",
            )(anyhow!("no frame from the screen share"))),
            Stage::Hands => {
                self.hands_failed(anyhow!("the devices did not come up in time"), state)
            }
            Stage::Offer => Err(failed(NO_CONNECTION)(anyhow!(
                "ICE gathering did not finish"
            ))),
            Stage::Connecting => Err(failed(NO_CONNECTION)(anyhow!(
                "realtime/sd: the data channel did not open"
            ))),
            Stage::Closing => self.drain(),
            Stage::Draining => Ok(true),
            Stage::Permission | Stage::Running => Ok(false),
        })
    }

    /// The user's stop or the helper leaving, and why, in macOS's words
    /// where it has them ("Escape pressed twice", "Stop shortcut pressed").
    pub fn stop(&mut self, why: &str, state: &mut State) -> Option<Outcome> {
        state.log.add(DebugKind::User, format!("stop: {why}"));
        self.record.write("stop", &json!({ "reason": why }));
        Self::outcome(self.close())
    }

    /// Nothing is left of the model's turn: no command with the hands or
    /// waiting for a safety check, no review, no speech.
    fn quiet(&self, state: &State) -> bool {
        self.in_flight == 0
            && self.held.is_empty()
            && !self.speaking
            && !state.safety_check
            && state.review.is_none()
    }

    /// Something of the model's turn happened: it works, and rests only
    /// once it has been quiet a while after it.
    fn stirred(&mut self, state: &mut State) {
        state.resting = false;
        self.resting_at = self.quiet(state).then(|| Instant::now() + REST_AFTER);
    }

    /// A typed request.
    pub fn submit(&mut self, text: String, state: &mut State) {
        if text.len() > protocol::LONGEST_INPUT {
            state.notify(TOO_LONG);
            return;
        }
        state.log.add(DebugKind::User, debug::quote(&text));
        if !self.created {
            self.request = Some(text);
            return;
        }
        // The user speaks over the model: its voice stops.
        if self.link.model_speaking() {
            self.barge_in(state);
        }
        self.flush_notices();
        self.input(&text);
        self.link.asked(Instant::now());
        state.phase = Phase::Working;
        self.stirred(state);
    }

    /// One input for the model, watched until the server takes it up.
    fn input(&mut self, text: &str) {
        let id = self.event_id();
        self.send(protocol::request(&id, text));
        self.unaccepted.push((id, Instant::now() + ACCEPT_DEADLINE));
    }

    /// Tell the model something of the session's own, in macOS's words.
    /// The server takes no input on this profile but typed text (other
    /// sources and `computer.input.nack` are refused), so the words go as
    /// one: at once while the model works, with the next request while it
    /// waits or rests, so that they do not start a turn of their own.
    pub fn tell(&mut self, notice: Notice, state: &State) {
        if !self.notices.contains(&notice) {
            self.notices.push(notice);
        }
        if self.created && state.phase == Phase::Working && !state.resting {
            self.flush_notices();
        }
    }

    fn flush_notices(&mut self) {
        for notice in std::mem::take(&mut self.notices) {
            self.input(&notice.words());
        }
    }

    /// The user wiped the drawings.
    pub fn drawings_cleared(&mut self, state: &mut State) {
        self.previews.clear();
        self.show_previews(state);
        self.notices.retain(|notice| *notice != Notice::Erased);
        self.say(Notice::Cleared, state);
    }

    /// The user erased one drawing with its ×.
    pub fn drawing_erased(&mut self, state: &mut State) {
        self.say(Notice::Erased, state);
    }

    /// `tell`, and the debug log says so.
    fn say(&mut self, notice: Notice, state: &mut State) {
        state.log.add(
            DebugKind::Session,
            format!("to the model: {}", notice.words()),
        );
        self.tell(notice, state);
    }

    /// The model's voice is cut short: what is still to be played is
    /// dropped here, and the server is told to drop the rest.
    fn barge_in(&mut self, state: &mut State) {
        if let Some(media) = &self.media {
            media.silence_model();
        }
        if self.created {
            let id = self.event_id();
            self.send(json!({ "type": "audio_clear", "event_id": id }));
        }
        state
            .log
            .add(DebugKind::User, "the model's voice is cut short");
    }

    pub fn set_voice(&mut self, on: bool, state: &mut State) {
        if self.voice && !on && self.link.model_speaking() {
            self.barge_in(state);
        }
        self.voice = on;
        if !on {
            self.muted = false;
            state.muted = false;
        }
        self.listen(state);
    }

    /// Mute the microphone and keep voice on, or let it through again.
    pub fn set_muted(&mut self, muted: bool, state: &mut State) {
        self.muted = muted;
        state.muted = muted;
        self.listen(state);
    }

    /// Let the microphone through while voice is on and not muted.
    fn listen(&mut self, state: &mut State) {
        let on = self.voice && !self.muted;
        if !on {
            state.mic_level = 0.0;
        }
        self.link.listening(on);
        let Some(media) = &mut self.media else {
            return;
        };
        if let Err(err) = media.set_listening(on) {
            eprintln!("skydive: microphone: {err:#}");
            self.no_voice(state);
        }
    }

    /// The microphone failed: back to typing, and say so.
    fn no_voice(&mut self, state: &mut State) {
        self.voice = false;
        state.voice = false;
        state.mic_level = 0.0;
        self.link.listening(false);
        if let Some(media) = &mut self.media {
            let _ = media.set_listening(false);
        }
        state.notify("Couldn’t start voice");
    }

    pub fn set_pace(&mut self, pace: Pace) {
        self.pace = pace;
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Pace(pace));
        }
    }

    /// The screen locked or unlocked, or the system goes to sleep: no
    /// input may reach a lock screen.
    pub fn set_locked(&mut self, locked: bool, state: &mut State) {
        if locked == self.locked {
            return;
        }
        self.locked = locked;
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Locked(locked));
        }
        if locked {
            for (id, _, _) in std::mem::take(&mut self.held) {
                self.answer(id, Status::Interrupted, state);
            }
            self.interrupted(Interruption::Locked, true, state);
        }
        state.log.add(
            DebugKind::Session,
            if locked {
                "the screen locked: input stopped"
            } else {
                "the screen unlocked"
            },
        );
    }

    /// The review under way goes on now (Tab).
    pub fn continue_review(&mut self) {
        if let Some(hands) = &self.hands {
            hands.send(ToHands::ContinueReview);
        }
    }

    /// Where the surfaces put Skydive's pills on the shared output, or that
    /// they could not put them there. Without that the model would click
    /// blind of them, so there is no session.
    pub fn placed(&mut self, pills: Option<Vec<Rect>>) -> Option<Outcome> {
        self.shared.as_ref()?;
        let Some(pills) = pills else {
            return Some(Err(failed("Couldn’t show Skydive on the shared screen")(
                anyhow!("the surfaces found no place on {:?}", self.shared),
            )));
        };
        self.pills = Some(pills);
        self.send_guard();
        None
    }

    /// The composer took the keyboard or gave it back. While it has it, the
    /// model's keys would land in the composer.
    pub fn composer_focus(&mut self, focused: bool, state: &mut State) {
        if focused && !self.composer_focused {
            if let Some(hands) = &self.hands {
                hands.send(ToHands::Interrupt(Interruption::Steering));
            }
            for (id, _, _) in std::mem::take(&mut self.held) {
                self.answer(id, Status::Interrupted, state);
            }
            self.held_modifiers.clear();
            if state.phase == Phase::Working {
                self.interrupted(Interruption::Steering, true, state);
            }
        }
        self.composer_focused = focused;
    }

    /// The portal changed hands on the bus: its sessions are gone with it.
    pub fn portal_changed(&mut self) -> Option<Outcome> {
        let had_portal = self.share.is_some() || self.stage == Stage::Permission;
        (had_portal && !self.ending()).then(|| {
            Err(failed(SHARE_STOPPED)(anyhow!(
                "xdg-desktop-portal was restarted"
            )))
        })
    }

    fn event_id(&mut self) -> String {
        self.events += 1;
        format!("evt_{:x}_{}", now_ms(), self.events)
    }

    fn send(&mut self, message: Value) {
        if let Some(media) = &self.media {
            media.send(&message.to_string());
        }
        self.link.sent();
        self.record.write("out", &message);
    }

    /// One command's result: it goes to the model with the rest of its
    /// batch.
    fn result(&mut self, report: Report, state: &mut State) {
        state.log.mark(
            &report.id,
            match report.status {
                Status::Succeeded => DebugMark::Succeeded,
                Status::Failed(code) => DebugMark::Failed(code),
                Status::Interrupted => DebugMark::Interrupted,
            },
        );
        if self.turn_end.as_ref() == Some(&report.id) {
            self.turn_end = None;
            if state.phase == Phase::Working {
                state.phase = Phase::Ready;
            }
        }
        if let Some(index) = self.reviews.iter().position(|(id, _)| *id == report.id) {
            self.reviews.remove(index);
            state.review = None;
        }
        let batch = self
            .batches
            .iter_mut()
            .find(|batch| batch.waiting.contains(&report.id));
        match batch {
            Some(batch) => {
                batch.waiting.retain(|id| *id != report.id);
                batch.done.push(report);
            }
            // Not of a batch this session keeps: on its own.
            None => {
                let id = self.event_id();
                let held = self.held_modifiers.clone();
                self.send(protocol::results(&id, &[report], &held));
            }
        }
        // Batches go back in order, each once all of it is done.
        while self
            .batches
            .front()
            .is_some_and(|batch| batch.waiting.is_empty())
        {
            let Some(batch) = self.batches.pop_front() else {
                break;
            };
            if batch.done.is_empty() {
                continue;
            }
            let id = self.event_id();
            let held = self.held_modifiers.clone();
            self.send(protocol::results(&id, &batch.done, &held));
        }
    }

    /// A result the session gives itself, for a command that needs no hands
    /// or does not get them.
    fn answer(&mut self, id: Id, status: Status, state: &mut State) {
        let report = Report {
            id,
            status,
            review: None,
            why: None,
            at_ms: now_ms(),
            held: self.held_modifiers.clone(),
        };
        self.result(report, state);
    }

    /// Commands were cut short or skipped: the model is told why, in
    /// macOS's words (`cut` when the rest of the reply was skipped and
    /// everything held let go), besides the `interrupted` results. The
    /// server takes no other kind of input on this profile than typed
    /// text (`computer.input.nack` and other sources are refused), so the
    /// words go as one, at once while the model works and with the next
    /// request otherwise.
    fn interrupted(&mut self, why: Interruption, cut: bool, state: &mut State) {
        self.say(Notice::Interrupted(why, cut), state);
    }

    /// A point of the picture, in the hands' pixels.
    fn to_hands(&self, at: (f64, f64)) -> (f64, f64) {
        self.picture.to_space(at, self.hands_space)
    }

    /// Hands' pixels per pixel of the monitor's image in the picture.
    fn hands_scale(&self) -> (f64, f64) {
        self.picture.scale_to(self.hands_space)
    }

    /// The model's command, from its picture to the hands'.
    fn place(&self, action: Action) -> Action {
        let (sx, sy) = self.hands_scale();
        match action {
            Action::Move { x, y } => {
                let (left, top) = (self.picture.offset.0 as f64, self.picture.offset.1 as f64);
                let place = |coord, bar: f64, scale: f64| match coord {
                    Coord::Absolute(at) => Coord::Absolute((at - bar) * scale),
                    Coord::Relative(by) => Coord::Relative(by * scale),
                };
                Action::Move {
                    x: place(x, left, sx),
                    y: place(y, top, sy),
                }
            }
            Action::Scroll { dx, dy } => Action::Scroll {
                dx: dx * sx,
                dy: dy * sy,
            },
            Action::Review { at, wait } => Action::Review {
                at: self.to_hands(at),
                wait,
            },
            other => other,
        }
    }

    /// Ink from the picture's pixels to the hands' (the overlay's).
    fn place_ink(&self, op: ink::Op) -> ink::Op {
        let (sx, _) = self.hands_scale();
        op.placed(
            |(x, y)| {
                let (x, y) = self.to_hands((x as f64, y as f64));
                (x as f32, y as f32)
            },
            sx as f32,
        )
    }

    /// The ink still streaming in, as far as it has come, for the overlay.
    fn show_previews(&self, state: &mut State) {
        state.ink_previews = self
            .previews
            .iter()
            .map(|(id, op)| (id.clone(), self.place_ink(op.clone()).shown()))
            .collect();
    }

    fn send_guard(&self) {
        if let (Some(hands), Some(pills), Some(shared)) = (&self.hands, &self.pills, &self.shared) {
            let scale = self.hands_space.0 as f64 / shared.logical.width.max(1.0);
            hands.send(ToHands::Guard(
                pills.iter().map(|pill| pill.scaled(scale)).collect(),
            ));
        }
    }

    fn event(&mut self, event: SessionEvent, state: &mut State) -> Flow {
        match event {
            SessionEvent::Credentials(result) if self.stage == Stage::Account => {
                let credentials = result.map_err(failed(NO_ACCOUNT))?.ok_or_else(|| {
                    failed("Sign in to ChatGPT to continue")(anyhow!(
                        "Codex is not signed in with ChatGPT"
                    ))
                })?;
                self.credentials = Some(credentials);
                // The user reads the desktop's dialog for as long as it
                // takes: no deadline.
                let (post, bus) = (self.post.clone(), self.bus.clone());
                self.step = Some(Task::spawn(async move {
                    post(SessionEvent::Share(permission(bus).await));
                }));
                self.enter(Stage::Permission, None);
                state.phase = Phase::Starting(Step::Permission);
                Ok(false)
            }
            SessionEvent::Share(result) if self.stage == Stage::Permission => {
                self.picture(*result?, state)
            }
            SessionEvent::ShareEnded if !self.ending() => Err(failed(SHARE_STOPPED)(anyhow!(
                "the desktop closed the portal session"
            ))),
            SessionEvent::Media(event) => self.media_event(event, state),
            SessionEvent::Hands(event) => self.hands_event(event, state),
            SessionEvent::Answer(result) if self.stage == Stage::Connecting => {
                let sdp = result.map_err(rejected)?;
                self.media
                    .as_ref()
                    .ok_or_else(|| anyhow!("no pipeline"))
                    .and_then(|media| media.answer(&sdp))
                    .map_err(failed(NO_CONNECTION))?;
                Ok(false)
            }
            // Something a stage that is over had asked for.
            _ => Ok(false),
        }
    }

    /// The share is granted: start the pipeline and wait for a picture.
    fn picture(&mut self, opened: Opened, state: &mut State) -> Flow {
        let Opened {
            mut share,
            plan,
            shared,
        } = opened;
        self.picture = Picture::of(share.stream.size);
        self.hands_space = self.picture.content;
        self.sees_pointer = share.stream.cursor_metadata;
        self.link.picture(self.picture);
        state.log.add(
            DebugKind::Session,
            format!(
                "sharing {} as {}×{} in the {}×{} picture",
                shared.name.as_deref().unwrap_or("the screen"),
                self.picture.content.0,
                self.picture.content.1,
                PICTURE.0,
                PICTURE.1
            ),
        );
        state.video = self.hands_space;
        state.shared = Some(shared.clone());
        state.phase = Phase::Starting(Step::Screen);

        let cursor = self
            .sees_pointer
            .then(|| CursorImage::write(&config::runtime_dir(), self.id))
            .transpose()
            .map_err(failed(NO_SHARE))?;
        let pipewire = share
            .pipewire
            .try_clone()
            .map_err(|err| failed(NO_SHARE)(err.into()))?;
        let post = self.post.clone();
        let media = Media::start(
            media::Setup {
                session: self.id,
                pipewire,
                stream: &share.stream,
                picture: self.picture,
                cursor,
            },
            move |event| post(SessionEvent::Media(event)),
        )
        .map_err(|no| match no {
            NoMedia::NoEncoder => failed("No H.264 video encoder")(anyhow!(
                "GStreamer has none of nvh264enc, vah264enc, x264enc, openh264enc"
            )),
            NoMedia::Failed(err) => failed(NO_SHARE)(err),
        })?;
        let equipment = media.equipment();
        self.link.equipment(equipment);
        state.log.add(
            DebugKind::Session,
            format!(
                "video: {} scaling, {}; microphone: {}",
                equipment.scaler.name(),
                equipment.encoder.element(),
                match (equipment.microphone, equipment.echo_cancel) {
                    (false, _) => "none (no sound server)",
                    (true, true) => "with echo cancellation",
                    (true, false) => "without echo cancellation",
                }
            ),
        );
        self.media = Some(media);

        let (post, ended) = (self.post.clone(), share.ended());
        self.share_watch = Some(Task::spawn(async move {
            ended.await;
            post(SessionEvent::ShareEnded);
        }));
        self.share = Some(share);
        self.plan = Some(plan);
        self.shared = Some(shared);
        self.step = None;
        self.listen(state);
        self.enter(Stage::Picture, Some(PICTURE_DEADLINE));
        Ok(false)
    }

    /// Take the pointer and the keyboard on a route.
    fn take_hands(&mut self, route: Route, state: &mut State) -> Flow {
        self.route = Some(route);
        self.enter(Stage::Hands, Some(HANDS_DEADLINE));
        state.log.add(
            DebugKind::Session,
            format!("taking pointer and keyboard ({})", route.name()),
        );
        state.phase = Phase::Starting(Step::Input);
        let (Some(share), Some(shared)) = (&mut self.share, &self.shared) else {
            return Err(failed(NO_HANDS)(anyhow!("no screen share")));
        };
        let (eis, clipboard) = match route {
            Route::Portal => (share.eis.take(), share.clipboard.take()),
            Route::Wlr => (None, None),
        };
        if route == Route::Portal && eis.is_none() {
            return self.hands_failed(anyhow!("the portal gave no libei socket"), state);
        }
        let post = self.post.clone();
        let hands = Hands::start(
            Setup {
                route,
                shared: shared.clone(),
                video: self.hands_space,
                eis,
                clipboard,
                pace: self.pace,
                sees_pointer: self.sees_pointer,
            },
            move |event| post(SessionEvent::Hands(event)),
        )
        .map_err(failed(NO_HANDS))?;
        self.hands = Some(hands);
        self.send_guard();
        Ok(false)
    }

    /// The devices did not come up. Where the portal granted the session
    /// and the compositor has virtual devices too, those are taken for this
    /// session instead.
    fn hands_failed(&mut self, cause: anyhow::Error, state: &mut State) -> Flow {
        self.hands = None;
        let has_other = self
            .plan
            .as_ref()
            .is_some_and(|plan| plan.routes.contains(&Route::Wlr));
        if self.route == Some(Route::Portal) && has_other {
            eprintln!(
                "skydive: no libei devices ({cause:#}); using the virtual pointer and keyboard"
            );
            return self.take_hands(Route::Wlr, state);
        }
        Err(failed(NO_HANDS)(cause))
    }

    /// There is a picture and there are hands to offer: tell the server.
    fn connect(&mut self, state: &mut State) -> Flow {
        let (Some(sdp), Some(keyboard), Some(route), Some(credentials), Some(shared)) = (
            self.offer.take(),
            &self.keyboard,
            self.route,
            self.credentials.take(),
            &self.shared,
        ) else {
            return Err(failed(NO_CONNECTION)(anyhow!("nothing to offer")));
        };
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let context = describe::context(&Facts {
            picture: PICTURE,
            inspect: INSPECTS.then_some(INSPECT),
            text_size: self.picture.text_size(shared.logical.width),
            desktop: desktop.as_deref(),
            route,
            keyboard,
            sees_pointer: self.sees_pointer,
            instructions: &self.instructions,
            debug_panel: self.debug,
            own_hidden: self.own_hidden,
        });
        if context.len() > describe::LONGEST_CONTEXT {
            return Err(failed("Shorten your custom instructions")(anyhow!(
                "the context is {} bytes, over the server's {}",
                context.len(),
                describe::LONGEST_CONTEXT
            )));
        }
        self.record.write("context", &json!(context));
        let body = signalling::offer(&signalling::Ask {
            sdp: &sdp,
            context: &context,
            effort: EFFORT,
            inspect: INSPECTS,
            // macOS marks every offer after the first of a run.
            instant_connect: self.id > 1,
        });
        let post = self.post.clone();
        self.step = Some(Task::spawn(async move {
            post(SessionEvent::Answer(
                signalling::exchange(&credentials, &body).await,
            ));
        }));
        self.offered_at = Some(Instant::now());
        self.enter(Stage::Connecting, Some(CONNECTION_DEADLINE));
        state.phase = Phase::Starting(Step::Connection);
        state.log.add(DebugKind::Session, "connecting");
        Ok(false)
    }

    /// The shared monitor's frames changed size: a new mode, scale or
    /// turn. The picture is refitted; where the monitor's shape changed,
    /// what the hands hold is let go and the model is told to look again.
    fn reshaped(&mut self, size: (u32, u32), state: &mut State) {
        let picture = Picture::of(size);
        state.log.add(
            DebugKind::Session,
            format!("the shared monitor is now {}×{}", size.0, size.1),
        );
        if picture == self.picture {
            return;
        }
        self.picture = picture;
        self.link.picture(picture);
        if let Some(media) = &self.media {
            media.refit(picture);
        }
        // What the hands still have to do was planned on the old picture.
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Interrupt(Interruption::StaleContext));
        }
        self.reshaped_at_ms = Some(now_ms());
        self.previews.clear();
        self.show_previews(state);
        if self.created {
            self.tell(Notice::DisplayChanged, state);
        }
    }

    fn media_event(&mut self, event: MediaEvent, state: &mut State) -> Flow {
        match event {
            MediaEvent::FirstFrame(size) => {
                self.first_frame = true;
                self.link.capture(size);
                if let Some((width, height)) = size {
                    state.log.add(
                        DebugKind::Session,
                        format!("first picture, {width}×{height}"),
                    );
                }
                if self.stage == Stage::Picture {
                    let route = self.plan.as_ref().map(|plan| plan.routes[0]);
                    let route = route.ok_or_else(|| failed(NO_HANDS)(anyhow!("no plan")))?;
                    return self.take_hands(route, state);
                }
            }
            MediaEvent::Resized(size) => {
                self.link.capture(Some(size));
                self.reshaped(size, state);
            }
            MediaEvent::Cursor(x, y) => {
                if let Some(hands) = &self.hands {
                    let (sx, sy) = self.hands_scale();
                    hands.send(ToHands::CursorSeen(x * sx, y * sy));
                }
            }
            MediaEvent::Offer(sdp) => {
                self.offer = Some(sdp);
                if self.stage == Stage::Offer {
                    return self.connect(state);
                }
            }
            MediaEvent::ChannelOpen => {
                self.channel_open = true;
                self.opened_at = Some(Instant::now());
                state.log.add(DebugKind::Session, "connected");
                if self.stage == Stage::Connecting {
                    self.step = None;
                    self.enter(Stage::Running, None);
                }
            }
            MediaEvent::Message(text) => return self.message(&text, state),
            MediaEvent::ChannelClosed => return self.drain(),
            MediaEvent::Level(level) => {
                if self.voice && !self.muted {
                    state.mic_level = state.mic_level * 0.5 + level * 0.5;
                    match self.link.you(level, Instant::now()) {
                        Some(Speech::Began) => {
                            state.log.add(DebugKind::User, "speaking…");
                            if self.link.model_speaking() {
                                self.barge_in(state);
                            }
                        }
                        Some(Speech::Ended(lasted)) => state.log.add(
                            DebugKind::User,
                            format!("stopped speaking ({:.1} s)", lasted.as_secs_f32()),
                        ),
                        None => {}
                    }
                }
            }
            MediaEvent::ModelLevel(level) => match self.link.model(level, Instant::now()) {
                Some(Speech::Began) => {
                    self.answered(state);
                    self.speaking = true;
                    self.stirred(state);
                    state.log.add(DebugKind::Model, "speaking…");
                }
                Some(Speech::Ended(lasted)) => {
                    self.speaking = false;
                    self.stirred(state);
                    state.log.add(
                        DebugKind::Model,
                        format!("stopped speaking ({:.1} s)", lasted.as_secs_f32()),
                    );
                }
                None => {}
            },
            MediaEvent::Stats(counters) => {
                let lossy = counters.loss.is_some_and(|loss| loss > 0.1);
                state.slow_connection = lossy || self.late_commands >= 2;
                state.link = self.link.counters(counters, Instant::now());
            }
            // The server tears SCTP down right after its goodbye.
            MediaEvent::Error { .. } if self.ending() => return Ok(true),
            MediaEvent::Error {
                part: Part::Capture,
                text,
            } => {
                return Err(failed(SHARE_STOPPED)(anyhow!("the screen share: {text}")));
            }
            // Without a microphone the session goes on, typed.
            MediaEvent::Error {
                part: Part::Microphone,
                text,
            } => {
                eprintln!("skydive: microphone: {text}");
                self.no_voice(state);
            }
            MediaEvent::Error {
                part: Part::Call,
                text,
            } => {
                let words = match self.stage {
                    Stage::Running => NO_CONVERSATION,
                    _ => NO_SHARE,
                };
                return Err(failed(words)(anyhow!("pipeline error: {text}")));
            }
            MediaEvent::Eos if self.stage == Stage::Draining => return Ok(true),
            MediaEvent::Eos => {
                return Err(failed(SHARE_STOPPED)(anyhow!("the screen share ended")));
            }
        }
        Ok(false)
    }

    fn hands_event(&mut self, event: FromHands, state: &mut State) -> Flow {
        match event {
            FromHands::Ready(keyboard) if self.stage == Stage::Hands => {
                state.log.add(
                    DebugKind::Session,
                    format!("pointer and keyboard ready, typing: {:?}", keyboard.typing),
                );
                self.keyboard = Some(keyboard);
                self.enter(Stage::Offer, Some(OFFER_DEADLINE));
                if self.offer.is_some() {
                    return self.connect(state);
                }
            }
            FromHands::Ready(_) => {}
            FromHands::Done(report) => {
                self.in_flight = self.in_flight.saturating_sub(1);
                self.held_modifiers = report.held.clone();
                if report.why == Some(Interruption::StaleContext) {
                    self.interrupted(Interruption::StaleContext, false, state);
                }
                self.result(report, state);
                self.stirred(state);
            }
            FromHands::Learned(what) => state.log.add(DebugKind::Session, what),
            FromHands::Keys(keys) => state.keys = Some(keys),
            FromHands::Pointer(x, y) => {
                state.pointer = Some(((x as f32, y as f32), Instant::now()));
            }
            FromHands::Clicked => state.clicked = Some(Instant::now()),
            FromHands::Reviewing(id, wait) => {
                if let Some((_, action)) = self.reviews.iter().find(|(review, _)| *review == id) {
                    state.review = Some(Review {
                        action: action.clone(),
                        until: Instant::now() + wait,
                    });
                }
            }
            FromHands::User(seen) => {
                let what = match (seen.scope, seen.at) {
                    (Scope::Pointer, Some((x, y))) => {
                        format!("you moved the pointer (seen at {x:.0}, {y:.0})")
                    }
                    (Scope::Pointer, None) => "you moved the pointer".to_string(),
                    (Scope::Input, _) => {
                        "your input on the seat (keys, buttons or the pointer)".to_string()
                    }
                };
                state.log.add(
                    DebugKind::User,
                    if seen.cut {
                        format!("{what}: the reply stopped, everything held let go")
                    } else {
                        format!(
                            "{what}: {} commands wait for a fresh picture",
                            seen.scope.name()
                        )
                    },
                );
                state.paused = Some((seen.scope, Instant::now()));
                if seen.cut {
                    self.held_modifiers.clear();
                    for (id, _, _) in std::mem::take(&mut self.held) {
                        self.answer(id, Status::Interrupted, state);
                    }
                    self.interrupted(Interruption::UserInput(seen.scope), true, state);
                }
            }
            FromHands::Lost(why) if self.stage == Stage::Hands => {
                return self.hands_failed(anyhow!(why), state);
            }
            FromHands::Lost(_) if self.ending() => {}
            FromHands::Lost(why) => {
                return Err(failed("The desktop took back the pointer and keyboard")(
                    anyhow!(why),
                ));
            }
        }
        Ok(false)
    }

    /// The startup figures macOS reports, once the session exists.
    fn report_startup(&mut self) {
        let (Some(offered), Some(opened)) = (self.offered_at, self.opened_at) else {
            return;
        };
        let now = Instant::now();
        let id = self.event_id();
        self.send(json!({
            "type": "telemetry.report",
            "event_id": id,
            "records": [{
                "type": "startup",
                "observed_at_ntp_ms": crate::abs_capture_time::ntp_ms_of_unix_ms(now_ms()),
                "data": {
                    "offer_to_data_channel_open_ms": opened.duration_since(offered).as_millis() as u64,
                    "data_channel_open_to_session_created_ms": now.duration_since(opened).as_millis() as u64,
                },
            }],
        }));
    }

    /// One data-channel message.
    fn message(&mut self, text: &str, state: &mut State) -> Flow {
        let parsed: Value = serde_json::from_str(text).unwrap_or_default();
        self.record.write("in", &parsed);
        self.link.received(Instant::now());
        let incoming = Incoming::parse(&parsed, now_ms());
        if matches!(&incoming, Incoming::Commands { updates, .. } if !updates.is_empty()) {
            self.answered(state);
        }
        log_incoming(&parsed, &incoming, state);
        match incoming {
            Incoming::Created => {
                self.created = true;
                state.phase = Phase::Ready;
                self.report_startup();
                if let Some(text) = self.request.take() {
                    self.submit(text, state);
                }
            }
            Incoming::Closed(reason) => {
                if reason != "client_closed" && !self.ending() {
                    return Err(failed(NO_CONVERSATION)(anyhow!(
                        "the server closed the session: {reason}"
                    )));
                }
                return self.drain();
            }
            Incoming::Label(title) => state.title = title,
            Incoming::SafetyStarted => {
                state.safety_check = true;
                state.guardian = None;
            }
            Incoming::SafetyFinished {
                outcome,
                explanation,
            } => {
                state.safety_check = false;
                let held = std::mem::take(&mut self.held);
                if outcome == Safety::Allowed {
                    for (id, action, seen_ms) in held {
                        self.act(id, action, seen_ms, state);
                    }
                } else {
                    // The pill says it, with the check's explanation.
                    state.guardian = Some(Guardian {
                        outcome: match outcome {
                            Safety::Unavailable => GuardianOutcome::Unavailable,
                            _ => GuardianOutcome::Blocked,
                        },
                        explanation: explanation.unwrap_or_default(),
                    });
                    for (id, _, _) in held {
                        self.answer(id, Status::Interrupted, state);
                    }
                }
            }
            Incoming::Accepted(id) => {
                self.unaccepted.retain(|(waiting, _)| *waiting != id);
                if state.phase == Phase::Ready {
                    state.phase = Phase::Working;
                }
            }
            Incoming::Error { code, message } => {
                eprintln!("skydive: server error: {code}: {message}");
                if !self.created {
                    return Err(failed(error_ends(&code).unwrap_or(NO_CONNECTION))(anyhow!(
                        "realtime/sd: {code}: {message}"
                    )));
                }
                if let Some(words) = error_ends(&code) {
                    return Err(failed(words)(anyhow!("realtime/sd: {code}: {message}")));
                }
                if code == "oversized" {
                    state.notify(TOO_LONG);
                }
            }
            Incoming::InspectStarted(_) => {}
            Incoming::Commands { updates, .. } => {
                let ready: Vec<Id> = updates
                    .iter()
                    .filter_map(|update| match update {
                        Update::Ready { id, .. } => Some(id.clone()),
                        _ => None,
                    })
                    .collect();
                if !ready.is_empty() {
                    self.batches.push_back(Batch {
                        waiting: ready,
                        done: Vec::new(),
                    });
                }
                for update in updates {
                    if self.update(update, state)? {
                        return Ok(true);
                    }
                }
                self.stirred(state);
            }
            Incoming::Other => {}
        }
        Ok(false)
    }

    /// One update of a batch: a preview grows, or a command is whole.
    fn update(&mut self, update: Update, state: &mut State) -> Flow {
        match update {
            // An eraser takes nothing away before it is whole.
            Update::Begin {
                id,
                preview: Some(op),
            } if !matches!(&op, ink::Op::Stroke(stroke) if stroke.tool == ink::Tool::Eraser) => {
                self.previews.push((id, op));
                self.show_previews(state);
            }
            Update::Begin { .. } => {}
            Update::Append { id, field, more } => {
                if let Some((_, op)) = self.previews.iter_mut().find(|(at, _)| *at == id) {
                    op.extend(&field, &more);
                    self.show_previews(state);
                }
            }
            Update::Cancelled { id } => {
                self.previews.retain(|(at, _)| *at != id);
                self.show_previews(state);
            }
            Update::Ready {
                id,
                mut command,
                seen_ms,
            } => {
                if self.previews.iter().any(|(at, _)| *at == id) {
                    self.previews.retain(|(at, _)| *at != id);
                    self.show_previews(state);
                    // Shown as it came: it stays, without drawing itself
                    // again.
                    if let Command::Ink(op) = command {
                        command = Command::Ink(op.shown());
                    }
                }
                if let Some(seen) = seen_ms {
                    let lag = Duration::from_millis(now_ms().saturating_sub(seen));
                    self.link.command_lag(lag);
                    self.late_commands = if lag > BEHIND {
                        self.late_commands + 1
                    } else {
                        0
                    };
                }
                return self.command(id, command, seen_ms, state);
            }
        }
        Ok(false)
    }

    fn command(
        &mut self,
        id: Id,
        command: Command,
        seen_ms: Option<u64>,
        state: &mut State,
    ) -> Flow {
        match command {
            Command::Ink(op) => {
                if op == ink::Op::Clear {
                    self.previews.clear();
                    self.show_previews(state);
                } else {
                    state.phase = Phase::Working;
                }
                state.ink.apply(self.place_ink(op), Instant::now());
                self.answer(id, Status::Succeeded, state);
            }
            // A closer look needs no hands: the next frames are the look.
            Command::Inspect => self.answer(id, Status::Succeeded, state),
            Command::Hangup => {
                self.answer(id, Status::Succeeded, state);
                return self.close();
            }
            Command::ReviewCancel => {
                if let Some(hands) = &self.hands {
                    hands.send(ToHands::CancelReview);
                }
                self.answer(id, Status::Succeeded, state);
            }
            Command::Refused(code) => self.answer(id, Status::Failed(code), state),
            // The end of the turn goes through the hands, so that it comes
            // after what the turn still has them doing.
            Command::Stop => {
                self.turn_end = Some(id.clone());
                self.act(id, Action::Stop, seen_ms, state);
            }
            Command::Review { at, wait, action } => {
                self.reviews.push((id.clone(), action));
                state.phase = Phase::Working;
                let review = self.place(Action::Review { at, wait });
                self.act(id, review, seen_ms, state);
            }
            Command::Act(action) => {
                state.phase = Phase::Working;
                let action = self.place(action);
                self.act(id, action, seen_ms, state);
            }
        }
        Ok(false)
    }

    /// Whether a command was planned on a picture from before the shared
    /// monitor changed: macOS skips those ("stale input context"). Against
    /// the user's own input the hands judge it, by the same capture time.
    fn before_reshape(&self, seen_ms: Option<u64>) -> bool {
        matches!((seen_ms, self.reshaped_at_ms), (Some(seen), Some(at)) if seen < at)
    }

    /// Give a command to the hands, unless the composer has the keyboard,
    /// it was planned on a picture of another monitor shape, or a safety
    /// check has to pass first.
    fn act(&mut self, id: Id, action: Action, seen_ms: Option<u64>, state: &mut State) {
        let stop = action == Action::Stop;
        if !stop && (self.composer_focused || self.before_reshape(seen_ms)) {
            self.answer(id, Status::Interrupted, state);
        } else if state.safety_check {
            state.log.mark(&id, DebugMark::Held);
            self.held.push_back((id, action, seen_ms));
        } else if let Some(hands) = &self.hands {
            self.in_flight += 1;
            hands.send(ToHands::Run(id, action, seen_ms));
        }
    }

    /// The model answered a request: say how long it took.
    fn answered(&mut self, state: &mut State) {
        if let Some(after) = self.link.answered(Instant::now()) {
            state.log.add(
                DebugKind::Server,
                format!("answer {:.1} s after your request", after.as_secs_f32()),
            );
        }
    }

    /// Say goodbye, if there is anybody to say it to.
    fn close(&mut self) -> Flow {
        if self.ending() {
            return Ok(false);
        }
        if !self.channel_open {
            return Ok(true);
        }
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Interrupt(Interruption::Ending));
        }
        let id = self.event_id();
        self.send(protocol::close(&id));
        self.enter(Stage::Closing, Some(CLOSING_DEADLINE));
        Ok(false)
    }

    /// The conversation is over: let the pipeline run dry.
    fn drain(&mut self) -> Flow {
        if self.stage == Stage::Draining {
            return Ok(false);
        }
        self.hands = None;
        let Some(media) = &self.media else {
            return Ok(true);
        };
        media.finish();
        self.enter(Stage::Draining, Some(DRAINING_DEADLINE));
        Ok(false)
    }
}

/// Whether the offer says the client answers `computer.inspect`.
const INSPECTS: bool = true;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_told_in_macos_words() {
        assert_eq!(
            Notice::Interrupted(Interruption::UserInput(Scope::Pointer), true).words(),
            "Blocked or interrupted by user input. The rest of the affected reply was \
             skipped. All held keys, modifiers, and mouse buttons were released. Earlier \
             commands may already have taken effect. Use this picture to decide what to do \
             next. Do not repeat those actions blindly."
        );
        assert_eq!(
            Notice::Interrupted(Interruption::StaleContext, false).words(),
            "Skipped Skydive command: stale input context."
        );
        assert!(
            Notice::DisplayChanged
                .words()
                .starts_with("Continue the unfinished tasks")
        );
        assert_eq!(Notice::Erased.words(), "Dismissed annotation.");
    }

    #[test]
    fn server_errors_are_told_in_macos_words() {
        let rejected = |status, code: Option<&str>| {
            super::rejected(anyhow::Error::new(signalling::Rejected {
                status,
                code: code.map(str::to_string),
                text: String::new(),
            }))
            .words
        };
        assert_eq!(rejected(401, None), "Sign in to ChatGPT to continue");
        assert_eq!(rejected(409, None), IN_USE);
        assert_eq!(rejected(400, Some("rate_limit_exceeded")), OUT_OF_USAGE);
        assert_eq!(rejected(503, None), UNAVAILABLE);
        assert_eq!(rejected(400, None), NO_CONNECTION);
        assert_eq!(super::rejected(anyhow!("timeout")).words, NO_CONNECTION);
        assert_eq!(error_ends("usage_check_failed"), Some(UNAVAILABLE));
        assert_eq!(error_ends("invalid_event"), None);
    }
}
