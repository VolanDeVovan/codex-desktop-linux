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
use crate::desktop::outputs::shared_output;
use crate::desktop::{Bus, Plan, Rect, Refused, Route, ScreenShare, SharedOutput, survey};
use crate::hands::{
    Action, FromHands, Hands, Id, Interruption, Pace, REST_SKIPPED, Report, Scope, Setup, Status,
    TAKEN_EFFECT, ToHands, now_ms,
};
use crate::state::{DebugKind, DebugMark, Phase, Review, State, Step};
use link::{Link, Speech};
use media::{Media, MediaEvent, NoMedia, Part};
use protocol::{Command, Incoming};
use record::Record;

/// Width of the video the model sees; the height follows the monitor.
const VIDEO_WIDTH: u32 = 1024;

const ACCOUNT_DEADLINE: Duration = Duration::from_secs(5);
/// How long the model is quiet after its last result before the status
/// stops saying it works: the profile has no end-of-turn command short of
/// `task.finish`, which this helper does not get.
const REST_AFTER: Duration = Duration::from_secs(4);
/// What macOS tells the model when the user erases one drawing.
const ERASED: &str = "Dismissed annotation.";
/// What macOS tells the model when the user wipes the drawings.
const CLEARED: &str =
    "User cleared desktop shapes, labels and ink. Tools reset. Start with absolute coordinates.";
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

const NO_CONVERSATION: &str = "The conversation ended";
const NO_CONNECTION: &str = "Couldn’t connect to Skydive";
const NO_SHARE: &str = "Couldn’t start screen sharing";
const NO_HANDS: &str = "Couldn’t take control of pointer and keyboard";
const NO_ACCOUNT: &str = "Couldn’t read your ChatGPT account";
const SHARE_STOPPED: &str = "Screen sharing was stopped";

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
    voice: bool,
    credentials: Option<Credentials>,
    plan: Option<Plan>,
    /// The route the hands are on.
    route: Option<Route>,
    shared: Option<SharedOutput>,
    video: (u32, u32),
    sees_pointer: bool,
    keyboard: Option<Keyboard>,
    first_frame: bool,
    offer: Option<String>,
    channel_open: bool,
    /// The server said `session.created`.
    created: bool,
    /// Skydive's pills on the shared output, in its logical pixels.
    pills: Option<Vec<Rect>>,
    /// Commands waiting for a safety check to finish.
    held: VecDeque<(Id, Action, Option<u64>)>,
    /// Reviews under way, with the model's names for them.
    reviews: Vec<(Id, String)>,
    /// The `computer.stop` whose result ends the model's turn.
    turn_end: Option<Id>,
    /// What the hands last said the model holds.
    held_modifiers: Vec<&'static str>,
    composer_focused: bool,
    /// The screen is locked or the system sleeps.
    locked: bool,
    /// Commands with the hands, not answered yet.
    in_flight: usize,
    /// The model speaks.
    speaking: bool,
    /// When the model, quiet since its last result, counts as resting.
    resting_at: Option<Instant>,
    events: u64,
}

/// The size of the picture the model gets of a monitor of this logical
/// size.
pub fn video_size(monitor: (u32, u32)) -> (u32, u32) {
    let height =
        (VIDEO_WIDTH as f64 * monitor.1 as f64 / monitor.0.max(1) as f64 / 2.0).round() as u32 * 2;
    (VIDEO_WIDTH, height)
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
        Incoming::Closed => log.add(DebugKind::Server, "the server closed the session"),
        Incoming::Label(title) => log.add(DebugKind::Server, format!("title: {title}")),
        Incoming::SafetyStarted => log.add(DebugKind::Server, "safety check…"),
        Incoming::SafetyFinished { allowed } => log.add(
            DebugKind::Server,
            if *allowed {
                "safety check: allowed"
            } else {
                "safety check: blocked"
            },
        ),
        Incoming::Accepted => log.add(DebugKind::Server, "request accepted"),
        Incoming::Error(error) => log.add(DebugKind::Server, format!("error {error}")),
        Incoming::Commands(_) => {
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

impl Session {
    pub fn start(start: Start, state: &mut State) -> Self {
        let post = start.post.clone();
        let step = Task::spawn(async move {
            post(SessionEvent::Credentials(auth::credentials().await));
        });
        state.phase = Phase::Starting(Step::Account);
        state.title.clear();
        state.notice = None;
        state.log.restart();
        state.log.add(DebugKind::Session, "session starting");
        state.link.clear();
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
            link: Link::new((VIDEO_WIDTH, 640)),
            request: start.request,
            voice: start.voice,
            credentials: None,
            plan: None,
            route: None,
            shared: None,
            video: (VIDEO_WIDTH, 640),
            sees_pointer: false,
            keyboard: None,
            first_frame: false,
            offer: None,
            channel_open: false,
            created: false,
            pills: None,
            held: VecDeque::new(),
            reviews: Vec::new(),
            turn_end: None,
            held_modifiers: Vec::new(),
            locked: false,
            in_flight: 0,
            speaking: false,
            resting_at: None,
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

    /// When the session wants `timeout` called.
    pub fn deadline(&self) -> Option<Instant> {
        [self.deadline, self.resting_at].into_iter().flatten().min()
    }

    /// For `status`.
    pub fn report(&self) -> Value {
        json!({
            "stage": format!("{:?}", self.stage),
            "route": self.route.map(Route::name),
            "shared": self.shared.as_ref().map(|shared| format!("{shared:?}")),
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
        if !self.deadline.is_some_and(|deadline| deadline <= now) {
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

    /// The microphone out of the audio and back, voice going on: the
    /// model hears silence meanwhile.
    pub fn set_muted(&mut self, muted: bool, state: &mut State) {
        state.muted = muted;
        if let Some(media) = &mut self.media
            && self.voice
            && let Err(err) = media.set_muted(muted)
        {
            eprintln!("skydive: the microphone: {err:#}");
        }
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

    /// The user erased one drawing with its ×: macOS's words for it.
    pub fn drawing_erased(&mut self, state: &mut State) {
        state
            .log
            .add(DebugKind::Session, format!("to the model: {ERASED}"));
    }

    /// The user wiped the drawings: the model is told, in macOS's words
    /// (through the same sender as `interrupted`, once it is there).
    pub fn drawings_cleared(&mut self, state: &mut State) {
        state
            .log
            .add(DebugKind::Session, format!("to the model: {CLEARED}"));
    }

    /// A typed request.
    pub fn submit(&mut self, text: String, state: &mut State) {
        state.log.add(DebugKind::User, debug::quote(&text));
        if !self.created {
            self.request = Some(text);
            return;
        }
        let id = self.event_id();
        self.send(protocol::request(&id, &text));
        self.link.asked(Instant::now());
        state.phase = Phase::Working;
        self.stirred(state);
    }

    pub fn set_voice(&mut self, on: bool, state: &mut State) {
        self.voice = on;
        if !on {
            state.mic_level = 0.0;
        }
        let Some(media) = &mut self.media else {
            return;
        };
        if let Err(err) = media.set_voice(on) {
            eprintln!("skydive: microphone: {err:#}");
            self.no_voice(state);
        }
    }

    /// The microphone failed: back to typing, and say so.
    fn no_voice(&mut self, state: &mut State) {
        self.voice = false;
        state.voice = false;
        state.mic_level = 0.0;
        if let Some(media) = &mut self.media {
            let _ = media.set_voice(false);
        }
        state.notify("Voice unavailable");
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

    /// One command's result goes to the model.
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
        let id = self.event_id();
        self.send(protocol::result(&id, &report));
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

    /// The composer has the keyboard: the model's input would land in it.
    /// (The user's own input elsewhere is the hands' to judge.)
    fn steered(&self) -> bool {
        self.composer_focused
    }

    /// Commands were cut short or skipped: the model is told why, in
    /// macOS's words. `cut` when the rest of the reply was skipped and
    /// everything held let go.
    ///
    /// The words go out through the sender that carries them to the model
    /// (the protocol's; macOS sends them with the next picture). Until it
    /// is there they reach the debug panel only, and the `interrupted`
    /// results with code `user_input` are what the model gets.
    fn interrupted(&mut self, why: Interruption, cut: bool, state: &mut State) {
        let mut words = vec![why.words()];
        if cut {
            words.push(REST_SKIPPED);
            words.push(TAKEN_EFFECT);
        }
        state.log.add(
            DebugKind::Session,
            format!("to the model: {}", words.join(" ")),
        );
    }

    fn send_guard(&self) {
        if let (Some(hands), Some(pills), Some(shared)) = (&self.hands, &self.pills, &self.shared) {
            let scale = self.video.0 as f64 / shared.logical.width.max(1.0);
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
                let sdp = result.map_err(failed(NO_CONNECTION))?;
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
        self.video = video_size(share.stream.size);
        self.sees_pointer = share.stream.cursor_metadata;
        self.link.video(self.video);
        state.log.add(
            DebugKind::Session,
            format!(
                "sharing {} as a {}×{} picture",
                shared.name.as_deref().unwrap_or("the screen"),
                self.video.0,
                self.video.1
            ),
        );
        state.video = self.video;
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
        let media = Media::start(pipewire, &share.stream, self.video, cursor, move |event| {
            post(SessionEvent::Media(event))
        })
        .map_err(|no| match no {
            NoMedia::NoEncoder => failed("No hardware video encoder")(anyhow!(
                "GStreamer has neither nvh264enc nor vah264enc"
            )),
            NoMedia::Failed(err) => failed(NO_SHARE)(err),
        })?;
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
        if self.voice {
            self.set_voice(true, state);
        }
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
                video: self.video,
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
        let (Some(sdp), Some(keyboard), Some(route), Some(credentials)) = (
            self.offer.take(),
            &self.keyboard,
            self.route,
            self.credentials.take(),
        ) else {
            return Err(failed(NO_CONNECTION)(anyhow!("nothing to offer")));
        };
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let context = describe::context(&Facts {
            video: self.video,
            desktop: desktop.as_deref(),
            route,
            keyboard,
            sees_pointer: self.sees_pointer,
            instructions: &self.instructions,
            debug_panel: self.debug,
            own_hidden: self.own_hidden,
        });
        self.record.write("context", &json!(context));
        let body = signalling::offer(&sdp, &context);
        let post = self.post.clone();
        self.step = Some(Task::spawn(async move {
            post(SessionEvent::Answer(
                signalling::exchange(&credentials, &body).await,
            ));
        }));
        self.enter(Stage::Connecting, Some(CONNECTION_DEADLINE));
        state.phase = Phase::Starting(Step::Connection);
        state.log.add(DebugKind::Session, "connecting");
        Ok(false)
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
            MediaEvent::Cursor(x, y) => {
                if let Some(hands) = &self.hands {
                    hands.send(ToHands::CursorSeen(x, y));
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
                state.log.add(DebugKind::Session, "connected");
                if self.stage == Stage::Connecting {
                    self.step = None;
                    self.enter(Stage::Running, None);
                }
            }
            MediaEvent::Message(text) => return self.message(&text, state),
            MediaEvent::ChannelClosed => return self.drain(),
            MediaEvent::Level(level) => {
                if self.voice {
                    state.mic_level = state.mic_level * 0.5 + level * 0.5;
                    match self.link.you(level, Instant::now()) {
                        Some(Speech::Began) => state.log.add(DebugKind::User, "speaking…"),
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

    /// One data-channel message.
    fn message(&mut self, text: &str, state: &mut State) -> Flow {
        let parsed: Value = serde_json::from_str(text).unwrap_or_default();
        self.record.write("in", &parsed);
        self.link.received(Instant::now());
        let incoming = Incoming::parse(&parsed);
        if matches!(&incoming, Incoming::Commands(commands) if !commands.is_empty()) {
            self.answered(state);
        }
        log_incoming(&parsed, &incoming, state);
        match incoming {
            Incoming::Created => {
                self.created = true;
                state.phase = Phase::Ready;
                if let Some(text) = self.request.take() {
                    self.submit(text, state);
                }
            }
            Incoming::Closed => return self.drain(),
            Incoming::Label(title) => state.title = title,
            Incoming::SafetyStarted => state.safety_check = true,
            Incoming::SafetyFinished { allowed } => {
                state.safety_check = false;
                let held = std::mem::take(&mut self.held);
                if allowed {
                    for (id, action, basis) in held {
                        self.act(id, action, basis, state);
                    }
                } else {
                    state.notify("Action blocked by auto-review");
                    for (id, _, _) in held {
                        self.answer(id, Status::Interrupted, state);
                    }
                }
            }
            Incoming::Accepted => {
                if state.phase == Phase::Ready {
                    state.phase = Phase::Working;
                }
            }
            Incoming::Error(error) => {
                eprintln!("skydive: server error: {error}");
                if !self.created {
                    return Err(failed(NO_CONNECTION)(anyhow!("realtime/sd: {error}")));
                }
            }
            Incoming::Commands(commands) => {
                for (id, command, basis) in commands {
                    if self.command(id, command, basis, state)? {
                        return Ok(true);
                    }
                }
                self.stirred(state);
            }
            Incoming::Other => {}
        }
        Ok(false)
    }

    fn command(&mut self, id: Id, command: Command, basis: Option<u64>, state: &mut State) -> Flow {
        match command {
            Command::Ink(op) => {
                if op != crate::ink::Op::Clear {
                    state.phase = Phase::Working;
                }
                state.ink.apply(op, Instant::now());
                self.answer(id, Status::Succeeded, state);
            }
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
                self.act(id, Action::Stop, basis, state);
            }
            Command::Review { at, wait, action } => {
                self.reviews.push((id.clone(), action));
                state.phase = Phase::Working;
                self.act(id, Action::Review { at, wait }, basis, state);
            }
            Command::Act(action) => {
                state.phase = Phase::Working;
                self.act(id, action, basis, state);
            }
        }
        Ok(false)
    }

    /// Give a command to the hands, unless the user has the machine or a
    /// safety check has to pass first.
    fn act(&mut self, id: Id, action: Action, basis: Option<u64>, state: &mut State) {
        if self.steered() && action != Action::Stop {
            self.answer(id, Status::Interrupted, state);
        } else if state.safety_check {
            state.log.mark(&id, DebugMark::Held);
            self.held.push_back((id, action, basis));
        } else if let Some(hands) = &self.hands {
            self.in_flight += 1;
            hands.send(ToHands::Run(id, action, basis));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_keeps_the_monitor_aspect() {
        assert_eq!(video_size((1920, 1200)), (1024, 640));
        assert_eq!(video_size((3840, 2160)), (1024, 576));
    }
}
