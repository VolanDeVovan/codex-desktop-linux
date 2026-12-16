//! One Skydive session, from the request to the goodbye.
//!
//! A session owns everything it opens: the portal session, the pipeline,
//! the hands, the requests in flight. It is a state machine driven by the
//! core: events come in through `handle`, the core's clock through
//! `timeout`, the user's wishes through the other methods. Each of them may
//! say that the session is over; dropping the session then closes what it
//! had open, in the order that matters.
//!
//! Starting goes by stages, each with a deadline, each a task that is
//! dropped with the session: account, permission, picture, hands, offer
//! (ICE), exchange (HTTP), channel, created. A stop at any of them ends the
//! session there and then.
//!
//! The session carries the account's memory (`crate::memory`): it offers
//! the history session and the task state, keeps the server's edits and
//! answers its pages. When the connection drops after `session.created`,
//! the session reconnects on its own: the screen share and the hands stay,
//! the pipeline and the offer are made again, and the offer resumes the
//! same history session. A resume the server refuses is "Couldn’t restore
//! the conversation"; one that cannot connect, "Connection lost".
//!
//! The model's commands go through the [`executor::Executor`]; this module
//! carries out its effects on the devices, the pipeline and the channel.
//!
//! Who has the devices is the [`Arbiter`]'s to say (`crate::takeover`): the
//! session gives it what the hands' witnesses saw, the user's controls and
//! the clock, and carries out its word as the hands' mode and the
//! executor's gate.

pub mod debug;
pub mod executor;
pub mod link;
pub mod record;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use serde_json::{Value, json};

use crate::clock;
use crate::config;
use crate::desktop::describe::{self, Facts, Keyboard};
use crate::desktop::outputs::shared_output;
use crate::desktop::{Bus, Plan, Rect, Refused, Route, ScreenShare, SharedOutput, survey};
use crate::hands::{FromHands, Hands, Pace, Setup, ToHands};
use crate::issue::{Issue, Kind};
use crate::media::capture::{self, CursorImage};
use crate::media::{self, Media, MediaEvent, NoMedia, Part};
use crate::memory::{self, Conversation, NotRestored};
use crate::picture::{Display, Picture};
use crate::server::Service;
use crate::server::auth::{Credentials, Unavailable};
use crate::server::transport::{self, Answer, ErrorClass, Refusal, Usage};
use crate::server::wire::{self, CloseReason, Incoming, Safety};
use crate::state::{DebugKind, DebugMark, Phase, Review, State, Step};
use crate::takeover::{
    Arbiter, Control, Decision, Mode, Said, SeatWitness, Tuning, Went, Why, Witnesses,
};
use executor::{Effect, Executor, Gate};
use link::Link;
use record::Record;

const ACCOUNT_DEADLINE: Duration = Duration::from_secs(10);
/// From the granted share to its first picture; `pipewiresrc` itself
/// waits without a limit.
const PICTURE_DEADLINE: Duration = Duration::from_secs(8);
const HANDS_DEADLINE: Duration = Duration::from_secs(5);
/// macOS's deadlines: ICE gathering, the data channel after the answer,
/// and `session.created` after the channel. The HTTP exchange keeps its
/// own (20 s).
const ICE_DEADLINE: Duration = Duration::from_secs(8);
const CHANNEL_DEADLINE: Duration = Duration::from_secs(8);
const CREATED_DEADLINE: Duration = Duration::from_secs(20);
/// How long `dot_id` may hold the offer back.
const DOT_DEADLINE: Duration = Duration::from_secs(3);
/// How long the server has to take an input up (`input.accepted`) before
/// the task counts as not started.
const ACCEPT_DEADLINE: Duration = Duration::from_secs(10);
/// How long the server gets to say goodbye, and the pipeline to run dry.
const CLOSING_DEADLINE: Duration = Duration::from_millis(1500);
const DRAINING_DEADLINE: Duration = Duration::from_millis(500);
/// How often a lost session tries to resume before it gives up, and how
/// long it waits before each try.
const RESUMES: u32 = 3;
const RESUME_WAIT: Duration = Duration::from_secs(1);
/// A command planned on a picture this old says the connection is slow.
const BEHIND: Duration = Duration::from_secs(5);
/// How long the model is quiet, nothing of its turn left, before the
/// status stops saying it works (voice turns end without `computer.stop`).
const REST_AFTER: Duration = Duration::from_secs(4);
/// What Resume says for the user when a pause cut the model's work and the
/// model ended its turn meanwhile: the protocol has no other "go on".
const CONTINUE: &str = "Continue.";

/// Why a session ended badly: what the composer says, and the cause for
/// the log.
#[derive(Debug)]
pub struct Failure {
    pub issue: Issue,
    pub cause: anyhow::Error,
}

fn failed(kind: Kind) -> impl FnOnce(anyhow::Error) -> Failure {
    move |cause| Failure {
        issue: Issue::new(kind),
        cause,
    }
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
    Credentials {
        renewed: bool,
        credentials: Result<Credentials, Unavailable>,
    },
    Dot(Option<String>),
    Usage(Option<Usage>),
    Share(Result<Box<Opened>, Failure>),
    /// The desktop closed the portal session.
    ShareEnded,
    /// From the pipeline of this generation (a resume makes a new one).
    Media(u32, MediaEvent),
    Hands(FromHands),
    /// The server's answer to the offer.
    Answer(Result<Answer, Refusal>),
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
    /// The hands are ready; the offer (ICE) and `dot_id` are awaited.
    Offer,
    Exchange,
    Channel,
    Created,
    Running,
    /// `session.close` is sent; the server's goodbye is awaited.
    Closing,
    /// The pipeline is running dry.
    Draining,
    /// The connection was lost; the next try to resume waits.
    Waiting,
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
    /// Developer: keep a recording of the session.
    pub record: bool,
    /// Developer: the debug panel is on, and the model is told.
    pub debug: bool,
    /// The desktop leaves Skydive's surfaces out of the picture.
    pub own_hidden: bool,
    /// Ask for the account's model (`dot_id`); off after Try Default.
    pub dot: bool,
    pub service: Arc<dyn Service>,
    /// The figures of the takeover mechanism.
    pub tuning: Tuning,
    pub post: Post,
}

/// An input the server has not taken up yet.
struct Unaccepted {
    event_id: String,
    text: String,
    by: Instant,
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
    side: Vec<Task>,
    share_watch: Option<Task>,

    id: u64,
    post: Post,
    service: Arc<dyn Service>,
    bus: Option<Bus>,
    stage: Stage,
    deadline: Option<Instant>,
    instructions: String,
    pace: Pace,
    record: Record,
    debug: bool,
    own_hidden: bool,
    link: Link,
    /// What the user typed that has not gone to the server yet.
    request: Option<String>,
    voice: bool,
    muted: bool,
    /// The microphone goes to the model.
    sending: bool,
    credentials: Option<Credentials>,
    /// The 401 was answered with renewed credentials once.
    renewed: bool,
    /// `dot_id`: None while asked, then what came (Some(None): nothing).
    dot: Option<Option<String>>,
    dot_by: Option<Instant>,
    usage: Option<Usage>,
    plan: Option<Plan>,
    route: Option<Route>,
    shared: Option<SharedOutput>,
    /// The display behind the stream: its pixels and points.
    display: Option<Display>,
    sees_pointer: bool,
    keyboard: Option<Keyboard>,
    offer: Option<String>,
    /// The offer's body, kept for the retry after a renewal.
    asked: Option<Value>,
    /// The session id the answer named; `session.created` must match.
    expected: Option<String>,
    offered_at: Option<Instant>,
    opened_at: Option<Instant>,
    channel_open: bool,
    created: bool,
    pills: Option<Vec<Rect>>,
    executor: Executor,
    arbiter: Arbiter,
    /// The mode the hands were last told.
    mode: Mode,
    /// The user's control cut the model's work, and nothing ran since.
    cut_work: bool,
    locked: bool,
    composer_focused: bool,
    unaccepted: Vec<Unaccepted>,
    /// When a quiet model counts as resting.
    resting_at: Option<Instant>,
    late_commands: u32,
    /// The account's memory; none where the store could not be used.
    memory: Option<Conversation>,
    /// The connection is being made again for the same conversation.
    resuming: bool,
    /// Tries to resume since the last success.
    resumes: u32,
    /// The pipeline's generation: one more for each pipeline started.
    generation: u32,
    /// What went to the server, for the tests (there is no channel).
    #[cfg(test)]
    sent: Vec<Value>,
}

/// Ask the desktop for the screen: look at it, plan, and open the first
/// route of the plan. This is where a session learns what the desktop is;
/// nothing found earlier is trusted.
async fn permission(bus: Option<Bus>) -> Result<Box<Opened>, Failure> {
    let survey = survey(bus.as_ref()).await;
    let plan = survey.plan().map_err(|unsupported| Failure {
        issue: Issue::new(Kind::CaptureFailed).detail(unsupported.reason),
        cause: anyhow!("the desktop does not support Skydive"),
    })?;
    let bus = bus.ok_or_else(|| failed(Kind::CaptureFailed)(anyhow!("no session bus")))?;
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
                failed(Kind::ScreenCaptureDenied)(anyhow!("the portal dialog was dismissed"))
            }
            Refused::NoRemoteInteraction => failed(Kind::RemoteInteraction)(anyhow!(
                "the desktop shared the screen without pointer and keyboard"
            )),
            Refused::Failed(err) => failed(Kind::CaptureFailed)(err),
        })?;
    config::restore::keep(route, share.restore_token.as_deref());
    let outputs = survey
        .wayland
        .map(|wayland| wayland.outputs)
        .unwrap_or_default();
    let shared = shared_output(&share.stream, &outputs).ok_or_else(|| Failure {
        issue: Issue::new(Kind::CaptureFailed).detail("Couldn’t tell which screen is shared."),
        cause: anyhow!(
            "no output matches the stream {:?} among {outputs:?}",
            share.stream
        ),
    })?;
    Ok(Box::new(Opened {
        share,
        plan,
        shared,
    }))
}

/// The display of a stream on an output: the stream's pixels upright, the
/// output's logical size.
/// The shared output as `size` pixels of stream: its points are its
/// logical size, whatever its pixels (the portal states a logical size; the
/// stream comes at the monitor's own), with the sides swapped where the
/// stream is turned the other way.
fn display_of(size: (u32, u32), shared: &SharedOutput) -> Display {
    let (width, height) = (shared.logical.width, shared.logical.height);
    let turned = (size.0 > size.1 && width < height) || (size.0 < size.1 && width > height);
    Display {
        pixels: size,
        points: if turned {
            (height, width)
        } else {
            (width, height)
        },
    }
}

/// The issue for a server error, by macOS's classes.
fn server_issue(code: &str, kind: Option<&str>, message: &str) -> Issue {
    let issue = match (transport::classify(code, kind), code) {
        (_, code) if history_error(code) => Issue::new(Kind::HistoryUnavailable),
        (ErrorClass::Forbidden, _) => Issue::new(Kind::AccessDenied),
        (ErrorClass::ModelUnavailable, _) => Issue::new(Kind::ModelUnavailable),
        (ErrorClass::Transient, "model_busy") => Issue::new(Kind::ModelBusy),
        (ErrorClass::Transient, _) => Issue::new(Kind::ServiceUnavailable),
        (_, "rate_limit_exceeded" | "usage_limit_reached") => Issue::new(Kind::OutOfUsage),
        (_, "service_unavailable_error" | "usage_check_failed") => {
            Issue::new(Kind::ServiceUnavailable)
        }
        _ => Issue::new(Kind::ConnectionFailed),
    };
    issue.detail(message)
}

/// The server's history could not be continued: macOS's error codes for it.
fn history_error(code: &str) -> bool {
    matches!(
        code,
        "history_unavailable"
            | "history_already_started"
            | "history_writer_fenced"
            | "history_checkpoint_failed"
            | "history_store_unavailable"
    )
}

/// Whether a server error ends a running session.
fn ends_session(code: &str, kind: Option<&str>) -> bool {
    history_error(code)
        || !matches!(transport::classify(code, kind), ErrorClass::Other)
        || matches!(
            code,
            "rate_limit_exceeded"
                | "usage_limit_reached"
                | "task_state_conflict"
                | "service_unavailable_error"
                | "usage_check_failed"
        )
}

impl Drop for Session {
    /// Over for good (a lost connection resumes in the same session): a
    /// task still under way waits for the user, as when macOS quits.
    fn drop(&mut self) {
        if let Some(memory) = &mut self.memory {
            memory.ended(memory::now());
        }
    }
}

impl Session {
    pub fn start(start: Start, state: &mut State) -> Self {
        let post = start.post.clone();
        let credentials = start.service.credentials(false);
        let step = Task::spawn(async move {
            post(SessionEvent::Credentials {
                renewed: false,
                credentials: credentials.await,
            });
        });
        state.phase = Phase::Starting(Step::Connecting);
        state.title.clear();
        state.notice = None;
        state.issue = None;
        state.slow_connection = false;
        state.slow_dismissed = false;
        state.log.restart();
        state.log.add(DebugKind::Session, "session starting");
        state.link.clear();
        Self {
            hands: None,
            media: None,
            share: None,
            step: Some(step),
            side: Vec::new(),
            share_watch: None,
            id: start.id,
            post: start.post,
            service: start.service,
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
            sending: false,
            credentials: None,
            renewed: false,
            dot: (!start.dot).then_some(None),
            dot_by: None,
            usage: None,
            plan: None,
            route: None,
            shared: None,
            display: None,
            sees_pointer: false,
            keyboard: None,
            offer: None,
            asked: None,
            expected: None,
            offered_at: None,
            opened_at: None,
            channel_open: false,
            created: false,
            pills: None,
            executor: Executor::new(start.tuning.hold),
            arbiter: Arbiter::new(start.tuning, Witnesses::default()),
            mode: Mode::Act,
            cut_work: false,
            locked: false,
            composer_focused: false,
            unaccepted: Vec::new(),
            resting_at: None,
            late_commands: 0,
            memory: None,
            resuming: false,
            resumes: 0,
            generation: 0,
            #[cfg(test)]
            sent: Vec::new(),
        }
    }

    fn enter(&mut self, stage: Stage, deadline: Option<Duration>) {
        self.stage = stage;
        self.deadline = deadline.map(|within| Instant::now() + within);
    }

    fn ending(&self) -> bool {
        matches!(self.stage, Stage::Closing | Stage::Draining)
    }

    /// The text that did not get through, for Try Again.
    fn unsent(&self) -> Option<String> {
        self.request
            .clone()
            .or_else(|| self.unaccepted.first().map(|input| input.text.clone()))
    }

    /// When the session wants `timeout` called.
    pub fn deadline(&self) -> Option<Instant> {
        let accept = self.unaccepted.iter().map(|input| input.by).min();
        [
            self.deadline,
            accept,
            self.resting_at,
            self.dot_by,
            self.executor.deadline(),
            self.arbiter.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The command the devices are carrying out.
    pub fn running(&self) -> Option<&str> {
        self.executor.running()
    }

    /// For `status`.
    pub fn report(&self) -> Value {
        json!({
            "stage": format!("{:?}", self.stage),
            "control": format!("{:?}", self.arbiter.control()),
            "running": self.executor.running(),
            "route": self.route.map(Route::name),
            "shared": self.shared.as_ref().map(|shared| format!("{shared:?}")),
            "picture": self.executor.picture().map(|picture| json!({
                "size": [picture.size.0, picture.size.1],
                "inspect": picture.inspect.map(|size| [size.0, size.1]),
                "display": format!("{:?}", picture.display),
            })),
            "media": self.media.as_ref().map(|media| format!("{:?}", media.equipment())),
            "keyboard": self.keyboard.as_ref().map(|keyboard| format!("{keyboard:?}")),
            "sees_pointer": self.sees_pointer,
            "dot_id": self.dot.as_ref().map(Option::is_some),
            "pills": self.pills.as_ref().map(|pills| {
                pills
                    .iter()
                    .map(|pill| json!([pill.x, pill.y, pill.width, pill.height]))
                    .collect::<Vec<_>>()
            }),
        })
    }

    fn outcome(&self, flow: Flow) -> Option<Outcome> {
        match flow {
            Ok(false) => None,
            Ok(true) => Some(Ok(())),
            Err(mut failure) => {
                failure.issue.unsent = failure.issue.unsent.or_else(|| self.unsent());
                Some(Err(failure))
            }
        }
    }

    pub fn handle(&mut self, event: SessionEvent, state: &mut State) -> Option<Outcome> {
        let flow = self.event(event, state);
        self.outcome(flow)
    }

    /// A deadline passed.
    pub fn timeout(&mut self, state: &mut State) -> Option<Outcome> {
        let now = Instant::now();
        if self.arbiter.deadline().is_some_and(|at| at <= now) {
            self.arbiter.tick(now, state.phase == Phase::Working);
            let flow = self.settle(state);
            if !matches!(flow, Ok(false)) {
                return self.outcome(flow);
            }
        }
        let effects = self.executor.tick(now, &mut state.ink);
        let flow = self.apply(effects, state);
        if !matches!(flow, Ok(false)) {
            return self.outcome(flow);
        }
        if self.resting_at.is_some_and(|at| at <= now) {
            self.resting_at = None;
            if state.phase == Phase::Working && !self.executor.busy() {
                state.phase = Phase::Ready;
                state.log.add(DebugKind::Session, "the model is quiet");
            }
        }
        // An input the server did not take up: the task did not start.
        if let Some(late) = self.unaccepted.iter().position(|input| input.by <= now) {
            let input = self.unaccepted.remove(late);
            state.log.add(
                DebugKind::Server,
                format!(
                    "the server did not take the request up within {} s",
                    ACCEPT_DEADLINE.as_secs()
                ),
            );
            let mut issue = Issue::new(Kind::TaskNotStarted);
            issue.unsent = Some(input.text);
            state.fail(issue);
        }
        if self.dot_by.is_some_and(|by| by <= now) {
            self.dot_by = None;
            if self.dot.is_none() {
                self.dot = Some(None);
                state.log.add(
                    DebugKind::Session,
                    "dot_id: no answer in time, offering without",
                );
                if self.stage == Stage::Offer {
                    let flow = self.connect(state);
                    return self.outcome(flow);
                }
            }
        }
        if self.deadline.is_none_or(|deadline| deadline > now) {
            return None;
        }
        self.deadline = None;
        let late = |what: &str| failed(Kind::ConnectionFailed)(anyhow!("{what}"));
        let flow = match self.stage {
            Stage::Waiting => self.resume(state),
            Stage::Offer if self.resuming => {
                self.resume_failed(late("ICE gathering did not finish"), state)
            }
            Stage::Channel if self.resuming => {
                self.resume_failed(late("the data channel did not open"), state)
            }
            Stage::Created if self.resuming => self.resume_failed(
                late("no session.created after the data channel opened"),
                state,
            ),
            Stage::Account => Err(failed(Kind::CredentialsUnavailable)(anyhow!(
                "codex app-server did not answer"
            ))),
            Stage::Picture => Err(Failure {
                issue: Issue::new(Kind::CaptureFailed)
                    .detail("The desktop granted screen sharing but sent no picture."),
                cause: anyhow!("no frame from the screen share"),
            }),
            Stage::Hands => {
                self.hands_failed(anyhow!("the devices did not come up in time"), state)
            }
            Stage::Offer => Err(failed(Kind::ConnectionFailed)(anyhow!(
                "ICE gathering did not finish"
            ))),
            Stage::Channel => Err(failed(Kind::ConnectionFailed)(anyhow!(
                "the data channel did not open"
            ))),
            Stage::Created => Err(failed(Kind::ConnectionFailed)(anyhow!(
                "no session.created after the data channel opened"
            ))),
            Stage::Closing => self.drain(),
            Stage::Draining => Ok(true),
            Stage::Permission | Stage::Exchange | Stage::Running => Ok(false),
        };
        self.outcome(flow)
    }

    /// The user's stop or the helper leaving, in macOS's words ("Escape
    /// pressed twice", "Stop shortcut pressed").
    pub fn stop(&mut self, why: &str, state: &mut State) -> Option<Outcome> {
        state.log.add(DebugKind::User, format!("stop: {why}"));
        self.record.write("stop", &json!({ "reason": why }));
        let flow = self.close();
        self.outcome(flow)
    }

    /// Something of the model's turn happened: it rests only once it has
    /// been quiet a while after it.
    fn stirred(&mut self) {
        self.resting_at = (!self.executor.busy()).then(|| Instant::now() + REST_AFTER);
    }

    /// A typed request.
    pub fn submit(&mut self, text: String, state: &mut State) {
        if text.len() > wire::LONGEST_INPUT {
            let mut issue = Issue::new(Kind::RequestTooLong);
            issue.unsent = Some(text);
            state.fail(issue);
            return;
        }
        state.log.add(DebugKind::User, debug::quote(&text));
        if !self.created {
            self.request = Some(text);
            return;
        }
        self.input(text);
        self.link.asked(Instant::now());
        state.phase = Phase::Working;
        self.stirred();
    }

    /// One input for the model, watched until the server takes it up.
    fn input(&mut self, text: String) {
        let submission = wire::event_id();
        let (event_id, message) = wire::text_input(&text, Some(&submission));
        self.send(message);
        self.unaccepted.push(Unaccepted {
            event_id,
            text,
            by: Instant::now() + ACCEPT_DEADLINE,
        });
    }

    /// The microphone sends while voice is on, not muted, and the
    /// composer does not have the keyboard.
    fn listen(&mut self, state: &mut State) {
        let on = self.voice && !self.muted && !self.composer_focused;
        if !on {
            state.mic_level = 0.0;
        }
        self.link.listening(on);
        let Some(media) = &self.media else {
            return;
        };
        self.sending = on;
        if let Err(err) = media.set_voice(on) {
            eprintln!("skydive: microphone: {err:#}");
            self.no_voice(state);
        }
    }

    /// The microphone failed: back to typing, and say so.
    fn no_voice(&mut self, state: &mut State) {
        self.voice = false;
        self.sending = false;
        state.voice = false;
        state.mic_level = 0.0;
        self.link.listening(false);
        if let Some(media) = &self.media {
            let _ = media.set_voice(false);
        }
        state.notify("Voice unavailable");
    }

    /// The server drops what the model was going to say.
    fn audio_clear(&mut self) {
        if self.created
            && let Some(media) = &self.media
        {
            if let Err(err) = media.send_raw(wire::AUDIO_CLEAR) {
                eprintln!("skydive: audio_clear: {err:#}");
            }
            self.record.write("out", &json!({ "type": "audio_clear" }));
        }
    }

    /// Voice on or off. Off, the server drops what the model was going to
    /// say, as on macOS.
    pub fn set_voice(&mut self, on: bool, state: &mut State) {
        if self.voice && !on {
            self.audio_clear();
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
        if muted && self.sending {
            self.audio_clear();
        }
        self.muted = muted;
        state.muted = muted;
        self.listen(state);
    }

    pub fn set_pace(&mut self, pace: Pace) {
        self.pace = pace;
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Pace(pace));
        }
    }

    /// The screen locked or unlocked: no input may reach a lock screen,
    /// and the model goes on once it is unlocked.
    pub fn set_locked(&mut self, locked: bool, state: &mut State) -> Option<Outcome> {
        if locked == self.locked {
            return None;
        }
        self.locked = locked;
        state.log.add(
            DebugKind::Session,
            if locked {
                "the screen locked: paused"
            } else {
                "the screen unlocked"
            },
        );
        self.arbiter.pause(Why::Locked, locked);
        let flow = self.settle(state);
        self.outcome(flow)
    }

    /// Continue (the continue shortcut or command, Resume, Continue now):
    /// the review under way goes on, the user's control ends now, or the
    /// pause ends. A pause that cut the model's work, after which the model
    /// ended its turn, sends the request "Continue." for the user.
    pub fn go(&mut self, state: &mut State) -> Option<Outcome> {
        let went = self.arbiter.go();
        let flow = self.settle(state);
        if went == Went::Resumed && self.cut_work && state.phase == Phase::Ready && self.created {
            self.submit(CONTINUE.into(), state);
        }
        self.outcome(flow)
    }

    /// Pause until Resume.
    pub fn pause(&mut self, state: &mut State) -> Option<Outcome> {
        self.arbiter.pause(Why::Asked, true);
        let flow = self.settle(state);
        self.outcome(flow)
    }

    /// The pause shortcut and command: pause, or resume a pause.
    pub fn toggle_pause(&mut self, state: &mut State) -> Option<Outcome> {
        match self.arbiter.control() {
            Control::Paused(pause) if pause.resumable() => self.go(state),
            _ => self.pause(state),
        }
    }

    /// Keep control: what the user took becomes a pause.
    pub fn keep_control(&mut self, state: &mut State) -> Option<Outcome> {
        self.arbiter.keep();
        let flow = self.settle(state);
        self.outcome(flow)
    }

    /// The review card's Cancel.
    pub fn cancel_review(&mut self, state: &mut State) -> Option<Outcome> {
        self.arbiter.cancel_review();
        let flow = self.settle(state);
        self.outcome(flow)
    }

    /// Where the surfaces put Skydive's pills on the shared output, in its
    /// points; nothing when they are not on it.
    pub fn placed(&mut self, pills: Option<Vec<Rect>>) {
        if self.shared.is_none() {
            return;
        }
        let pills = pills.unwrap_or_default();
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Guard(pills.clone()));
        }
        self.pills = Some(pills);
    }

    /// The composer took the keyboard or gave it back. While it has it the
    /// model's voice is dropped, the microphone pauses, and the model is
    /// paused, as on macOS.
    pub fn composer_focus(&mut self, focused: bool, state: &mut State) -> Option<Outcome> {
        if focused == self.composer_focused {
            return None;
        }
        self.composer_focused = focused;
        if focused {
            self.audio_clear();
        }
        self.arbiter.pause(Why::Composer, focused);
        let flow = self.settle(state);
        self.listen(state);
        self.outcome(flow)
    }

    /// Carry out who has the devices, as the arbiter says: the hands' mode,
    /// the executor's gate, the review, the pill.
    fn settle(&mut self, state: &mut State) -> Flow {
        let control = self.arbiter.control();
        let mode = control.mode();
        if mode != self.mode {
            self.mode = mode;
            if let Some(hands) = &self.hands {
                hands.send(ToHands::Mode(mode));
            }
        }
        self.tell(state);
        state.control = control;
        let (gate, last) = self.gate();
        let effects = self.executor.control(gate, last, &mut state.ink);
        self.apply(effects, state)
    }

    /// The executor's gate as the arbiter has it, and the user's last input
    /// on the server's clock.
    fn gate(&self) -> (Gate, Option<u64>) {
        let gate = match self.arbiter.control() {
            Control::Model | Control::Suspect { .. } => Gate::Open,
            Control::User { scope, .. } | Control::Returning { scope, .. } => Gate::Held(scope),
            Control::Paused(_) => Gate::Paused,
        };
        let last = self.arbiter.last_input().map(clock::ntp_ms_of_instant);
        (gate, last)
    }

    /// What the arbiter said: the review's fate to the hands, the
    /// transitions to the log and the recording.
    fn tell(&mut self, state: &mut State) {
        for said in self.arbiter.said() {
            match said {
                Said::Note(text) => {
                    self.record.write("control", &json!(text));
                    state.log.add(DebugKind::User, text);
                }
                Said::Review(decision) => {
                    if let Some(hands) = &self.hands {
                        hands.send(ToHands::Review(decision));
                    }
                    // A decision takes the card away: the review closes
                    // on the user's word.
                    match decision {
                        Decision::Freeze => {
                            if let Some(review) = &mut state.review {
                                review.frozen = true;
                            }
                        }
                        Decision::Continue | Decision::Cancel => state.review = None,
                    }
                }
            }
        }
    }

    /// The portal changed hands on the bus: its sessions are gone with it.
    pub fn portal_changed(&mut self) -> Option<Outcome> {
        let had_portal = self.share.is_some() || self.stage == Stage::Permission;
        (had_portal && !self.ending()).then(|| {
            Err(Failure {
                issue: Issue::new(Kind::CaptureFailed).detail("xdg-desktop-portal was restarted."),
                cause: anyhow!("xdg-desktop-portal was restarted"),
            })
        })
    }

    fn send(&mut self, message: Value) {
        #[cfg(test)]
        self.sent.push(message.clone());
        self.record.write("out", &message);
        self.link.sent();
        if let Some(media) = &self.media
            && let Err(err) = media.send(&message)
        {
            eprintln!("skydive: the data channel: {err:#}");
        }
    }

    /// Carry out what the executor wants.
    fn apply(&mut self, effects: Vec<Effect>, state: &mut State) -> Flow {
        if effects.is_empty() {
            return Ok(false);
        }
        let mut flow = Ok(false);
        for effect in effects {
            match effect {
                Effect::Send(message) => self.send(message),
                Effect::Hands(id, action) => {
                    state.phase = Phase::Working;
                    self.cut_work = false;
                    match &self.hands {
                        Some(hands) => hands.send(ToHands::Run(id, action)),
                        None => eprintln!("skydive: no hands for {id}"),
                    }
                }
                Effect::CancelReview => {
                    self.arbiter.cancel_review();
                    self.tell(state);
                }
                Effect::Inspect(size) => {
                    if let Some(media) = &self.media {
                        media.inspect(size);
                    }
                    state.log.add(
                        DebugKind::Session,
                        format!("inspect: frames at {}×{}", size.0, size.1),
                    );
                }
                Effect::InspectDone => {
                    if let Some(media) = &self.media {
                        media.inspect_done();
                    }
                }
                Effect::TurnEnded => {
                    state.phase = Phase::Ready;
                    self.resting_at = None;
                }
                Effect::Hangup => flow = self.close(),
                Effect::Began(id, _) => state.log.mark(&id, DebugMark::Running),
                Effect::Ended(id, outcome) => {
                    if self.executor.reviewing().is_none() {
                        state.review = None;
                    }
                    let users = matches!(
                        outcome,
                        wire::Outcome::Interrupted(wire::Interruption::UserInput)
                            | wire::Outcome::Skipped(wire::Skip::StaleContext)
                    );
                    if users && self.arbiter.control() != Control::Model {
                        self.cut_work = true;
                    }
                    state
                        .log
                        .mark(&id, DebugMark::Ended(outcome.status(), outcome.code()));
                }
                Effect::Note(text) => {
                    eprintln!("skydive: {text}");
                    state.log.add(DebugKind::Session, text);
                }
            }
        }
        if state.phase == Phase::Working {
            self.stirred();
        }
        flow
    }

    fn event(&mut self, event: SessionEvent, state: &mut State) -> Flow {
        match event {
            SessionEvent::Credentials {
                renewed,
                credentials,
            } => {
                let credentials = credentials.map_err(|unavailable| match unavailable {
                    Unavailable::SignIn => failed(Kind::SignIn)(anyhow!("codex is not signed in")),
                    Unavailable::NetworkRequirements => failed(Kind::NetworkRequirements)(anyhow!(
                        "codex network requirements block chatgpt.com"
                    )),
                    Unavailable::Failed(err) if renewed => failed(Kind::CredentialsNotRenewed)(err),
                    Unavailable::Failed(err) => failed(Kind::CredentialsUnavailable)(err),
                })?;
                if renewed {
                    // The account must stay the one the session began with.
                    if self
                        .credentials
                        .as_ref()
                        .is_some_and(|old| old.account_id != credentials.account_id)
                    {
                        return Err(failed(Kind::AccountChanged)(anyhow!(
                            "the renewed credentials are another account's"
                        )));
                    }
                    self.credentials = Some(credentials);
                    return self.exchange();
                }
                self.memory = Some(Conversation::open(&credentials.account_id));
                self.credentials = Some(credentials.clone());
                self.ask_on_the_side(credentials);
                let bus = self.bus.clone();
                let post = self.post.clone();
                self.step = Some(Task::spawn(async move {
                    post(SessionEvent::Share(permission(bus).await));
                }));
                self.enter(Stage::Permission, None);
                state.phase = Phase::Starting(Step::Permission);
                state.log.add(DebugKind::Session, "asking for the screen");
            }
            SessionEvent::Dot(dot) => {
                state.log.add(
                    DebugKind::Session,
                    if dot.is_some() {
                        "dot_id: the account has a model"
                    } else {
                        "dot_id: none"
                    },
                );
                self.dot = Some(dot);
                self.dot_by = None;
                if self.stage == Stage::Offer {
                    return self.connect(state);
                }
            }
            SessionEvent::Usage(usage) => {
                if let Some(usage) = &usage {
                    state.using_credits = usage.using_credits;
                }
                self.usage = usage;
            }
            SessionEvent::Share(opened) => {
                self.step = None;
                return self.picture(*opened?, state);
            }
            SessionEvent::ShareEnded if self.ending() => {}
            SessionEvent::ShareEnded => {
                return Err(Failure {
                    issue: Issue::new(Kind::CaptureFailed)
                        .detail("The desktop stopped sharing the screen."),
                    cause: anyhow!("the desktop closed the screen share"),
                });
            }
            SessionEvent::Media(generation, event) => {
                // What a pipeline left behind says nothing of the new one.
                if generation == self.generation {
                    return self.media_event(event, state);
                }
            }
            SessionEvent::Hands(event) => return self.hands_event(event, state),
            SessionEvent::Answer(answer) => {
                let flow = self.answered(answer, state);
                return match flow {
                    Err(failure) if self.resuming => self.resume_failed(failure, state),
                    flow => flow,
                };
            }
        }
        Ok(false)
    }

    /// `dot_id` and the usage, asked beside the permission.
    fn ask_on_the_side(&mut self, credentials: Credentials) {
        if self.dot.is_none() {
            let (post, dot) = (
                self.post.clone(),
                self.service.primary_dot(credentials.clone()),
            );
            self.side.push(Task::spawn(async move {
                post(SessionEvent::Dot(dot.await));
            }));
        }
        let (post, usage) = (self.post.clone(), self.service.usage(credentials));
        self.side.push(Task::spawn(async move {
            post(SessionEvent::Usage(usage.await));
        }));
    }

    fn picture(&mut self, opened: Opened, state: &mut State) -> Flow {
        let Opened {
            mut share,
            plan,
            shared,
        } = opened;
        let display = display_of(share.stream.size, &shared);
        let picture = Picture::of(display);
        self.display = Some(display);
        self.sees_pointer = share.stream.cursor_metadata;
        self.link.picture(picture);
        state.log.add(
            DebugKind::Session,
            format!(
                "sharing {} ({}×{} px, {}×{} pt): {}",
                shared.name.as_deref().unwrap_or("the screen"),
                display.pixels.0,
                display.pixels.1,
                display.points.0,
                display.points.1,
                picture.header(),
            ),
        );
        state.shared = Some(shared.clone());
        state.display = display.points;
        state.phase = Phase::Starting(Step::Connecting);

        self.start_media(&share, display, state)?;
        let (post, ended) = (self.post.clone(), share.ended());
        self.share_watch = Some(Task::spawn(async move {
            ended.await;
            post(SessionEvent::ShareEnded);
        }));
        self.share = Some(share);
        self.plan = Some(plan);
        self.shared = Some(shared);
        self.listen(state);
        self.enter(Stage::Picture, Some(PICTURE_DEADLINE));
        Ok(false)
    }

    /// The pipeline on the shared stream: capture, encoders, the peer
    /// connection and its data channel.
    fn start_media(
        &mut self,
        share: &ScreenShare,
        display: Display,
        state: &mut State,
    ) -> Result<(), Failure> {
        let cursor = self
            .sees_pointer
            .then(|| CursorImage::write(&config::runtime_dir(), self.id))
            .transpose()
            .map_err(failed(Kind::CaptureFailed))?;
        let pipewire = share
            .pipewire
            .try_clone()
            .map_err(|err| failed(Kind::CaptureFailed)(err.into()))?;
        self.generation += 1;
        let (post, generation) = (self.post.clone(), self.generation);
        let media = Media::start(
            media::Setup {
                pipewire,
                stream: &share.stream,
                points: display.points,
                cursor,
            },
            move |event| post(SessionEvent::Media(generation, event)),
        )
        .map_err(|no| match no {
            NoMedia::NoEncoder => Failure {
                issue: Issue::new(Kind::CaptureFailed).detail("No H.264 video encoder."),
                cause: anyhow!("GStreamer has none of the H.264 encoders Skydive uses"),
            },
            NoMedia::Failed(err) => failed(Kind::CaptureFailed)(err),
        })?;
        let equipment = media.equipment();
        self.link.equipment(equipment);
        state.log.add(
            DebugKind::Session,
            format!(
                "video: {}, {} scaling; microphone: {}",
                equipment.encoder.element(),
                equipment.scaler.name(),
                if equipment.microphone {
                    "yes"
                } else {
                    "none (no sound server)"
                },
            ),
        );
        self.media = Some(media);
        Ok(())
    }

    /// The connection is gone mid-session: make it again for the same
    /// conversation, after a pause, unless that was tried enough.
    fn lost(&mut self, cause: anyhow::Error, state: &mut State) -> Flow {
        let resumable = self
            .memory
            .as_ref()
            .is_some_and(|memory| memory.store().current.is_some());
        if !resumable || self.resumes >= RESUMES {
            return Err(Failure {
                issue: Issue::new(Kind::Disconnected),
                cause,
            });
        }
        eprintln!("skydive: connection lost ({cause:#}); resuming");
        state.log.add(
            DebugKind::Session,
            format!("connection lost ({cause:#}): resuming the conversation"),
        );
        // What the model was doing stops; nothing can be answered on the
        // dead channel.
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Abort);
        }
        self.media = None;
        self.generation += 1;
        self.step = None;
        self.executor = Executor::new(self.arbiter.tuning().hold);
        let (gate, last) = self.gate();
        self.executor.control(gate, last, &mut state.ink);
        state.review = None;
        state.safety_check = false;
        self.created = false;
        self.channel_open = false;
        self.expected = None;
        self.offer = None;
        self.asked = None;
        self.offered_at = None;
        self.opened_at = None;
        self.renewed = false;
        self.resuming = true;
        self.resting_at = None;
        state.phase = Phase::Starting(Step::Connecting);
        self.enter(Stage::Waiting, Some(RESUME_WAIT * (1 << self.resumes)));
        Ok(false)
    }

    /// Try to resume: a new pipeline, whose offer resumes the history.
    fn resume(&mut self, state: &mut State) -> Flow {
        self.resumes += 1;
        let (Some(share), Some(display)) = (self.share.take(), self.display) else {
            return Err(failed(Kind::Disconnected)(anyhow!(
                "nothing to resume with"
            )));
        };
        let started = self.start_media(&share, display, state);
        self.share = Some(share);
        started?;
        self.listen(state);
        self.enter(Stage::Offer, Some(ICE_DEADLINE));
        state.log.add(
            DebugKind::Session,
            format!("resuming (try {})", self.resumes),
        );
        Ok(false)
    }

    /// A step of a resume failed: the conversation is gone, or the
    /// connection, after the last try.
    fn resume_failed(&mut self, failure: Failure, state: &mut State) -> Flow {
        match failure.issue.kind {
            Kind::HistoryUnavailable => Err(failure),
            Kind::ConnectionFailed | Kind::Disconnected | Kind::ServiceUnavailable => {
                self.lost(failure.cause, state)
            }
            _ => Err(failure),
        }
    }

    /// Take the pointer and the keyboard on a route.
    fn take_hands(&mut self, route: Route, state: &mut State) -> Flow {
        self.route = Some(route);
        self.enter(Stage::Hands, Some(HANDS_DEADLINE));
        state.log.add(
            DebugKind::Session,
            format!("taking pointer and keyboard ({})", route.name()),
        );
        let (Some(share), Some(shared)) = (&mut self.share, &self.shared) else {
            return Err(failed(Kind::InputFailed)(anyhow!("no screen share")));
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
                eis,
                clipboard,
                pace: self.pace,
                sees_pointer: self.sees_pointer,
                user_move: self.arbiter.tuning().user_move,
            },
            move |event| post(SessionEvent::Hands(event)),
        )
        .map_err(failed(Kind::InputFailed))?;
        if let Some(pills) = &self.pills {
            hands.send(ToHands::Guard(pills.clone()));
        }
        if self.mode != Mode::Act {
            hands.send(ToHands::Mode(self.mode));
        }
        self.hands = Some(hands);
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
        Err(failed(Kind::InputFailed)(cause))
    }

    /// The offer, once there is an SDP, a keyboard and `dot_id` (or its
    /// deadline passed).
    fn connect(&mut self, state: &mut State) -> Flow {
        if self.offer.is_none() {
            return Ok(false);
        }
        if self.dot.is_none() {
            self.dot_by.get_or_insert(Instant::now() + DOT_DEADLINE);
            return Ok(false);
        }
        let (Some(sdp), Some(keyboard), Some(route), Some(display)) =
            (self.offer.take(), &self.keyboard, self.route, self.display)
        else {
            return Err(failed(Kind::ConnectionFailed)(anyhow!("nothing to offer")));
        };
        let picture = Picture::of(display);
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let context = describe::context(&Facts {
            picture: &picture,
            desktop: desktop.as_deref(),
            route,
            keyboard,
            instructions: &self.instructions,
            debug_panel: self.debug,
            own_hidden: self.own_hidden,
        });
        if context.len() > transport::LONGEST_CONTEXT {
            return Err(Failure {
                issue: Issue::new(Kind::RequestTooLong).detail("Shorten your custom instructions."),
                cause: anyhow!(
                    "the context is {} bytes, over the server's {}",
                    context.len(),
                    transport::LONGEST_CONTEXT
                ),
            });
        }
        self.record.write("context", &json!(context));
        let dot_id = self.dot.clone().flatten();
        let memory = match self
            .memory
            .as_mut()
            .map(|memory| memory.offer(self.resuming, memory::now()))
        {
            Some(Ok(offer)) => Some(offer),
            Some(Err(err)) if self.resuming => {
                return Err(failed(Kind::HistoryUnavailable)(err));
            }
            Some(Err(err)) => {
                // The session goes on without memory rather than not at all.
                eprintln!("skydive: memory: {err:#}; this session has none");
                self.memory = None;
                None
            }
            None => None,
        };
        if let Some(memory) = &memory {
            state.log.add(
                DebugKind::Session,
                format!(
                    "memory: history {} #{}{}, state revision {}",
                    memory.history.id,
                    memory.history.number,
                    if memory.history.resume {
                        " (resumed)"
                    } else {
                        ""
                    },
                    memory.revision
                ),
            );
        }
        let offer = transport::offer(&transport::Ask {
            sdp: &sdp,
            context: &context,
            inspect: picture.inspect.is_some(),
            dot_id: dot_id.as_deref(),
            memory: memory.as_ref(),
        });
        // The offer as sent, short of the SDP and of the account's model.
        let mut recorded = offer.clone();
        recorded["transport"]["sdp"] = json!(format!("({} bytes)", sdp.len()));
        if dot_id.is_some() {
            recorded["session"]["dot_id"] = json!("(present)");
        }
        if let Some(session) = recorded["session"].as_object_mut() {
            session.remove("context");
        }
        self.record.write("offer", &recorded);
        self.asked = Some(offer);
        self.offered_at = Some(Instant::now());
        state.log.add(DebugKind::Session, "connecting");
        self.exchange()
    }

    /// Send the offer.
    fn exchange(&mut self) -> Flow {
        let (Some(credentials), Some(body)) = (self.credentials.clone(), self.asked.clone()) else {
            return Err(failed(Kind::ConnectionFailed)(anyhow!("nothing to offer")));
        };
        let (post, answer) = (self.post.clone(), self.service.exchange(credentials, body));
        self.step = Some(Task::spawn(async move {
            post(SessionEvent::Answer(answer.await));
        }));
        self.enter(Stage::Exchange, None);
        Ok(false)
    }

    /// The server's answer to the offer.
    fn answered(&mut self, answer: Result<Answer, Refusal>, state: &mut State) -> Flow {
        self.step = None;
        let answer = match answer {
            Ok(answer) => answer,
            Err(Refusal::Unauthorized) if !self.renewed => {
                self.renewed = true;
                state
                    .log
                    .add(DebugKind::Session, "401: renewing the credentials");
                let (post, credentials) = (self.post.clone(), self.service.credentials(true));
                self.step = Some(Task::spawn(async move {
                    post(SessionEvent::Credentials {
                        renewed: true,
                        credentials: credentials.await,
                    });
                }));
                return Ok(false);
            }
            Err(Refusal::Unauthorized) => {
                return Err(failed(Kind::SignIn)(anyhow!(
                    "the server refused the renewed credentials"
                )));
            }
            Err(Refusal::Server {
                status,
                code,
                class,
                message,
            }) => {
                let mut issue = server_issue(&code, None, &message);
                if class == ErrorClass::Other && status >= 500 {
                    issue = Issue::new(Kind::ServiceUnavailable).detail(&message);
                }
                if issue.kind == Kind::OutOfUsage {
                    issue = self.out_of_usage();
                }
                return Err(Failure {
                    issue,
                    cause: anyhow!("HTTP {status}: {code}: {message}"),
                });
            }
            Err(Refusal::Status(status)) if status >= 500 => {
                return Err(failed(Kind::ServiceUnavailable)(anyhow!(
                    "Transceiver rejected the WebRTC offer (HTTP {status})"
                )));
            }
            Err(refusal) => {
                return Err(Failure {
                    issue: Issue::new(Kind::ConnectionFailed).detail(refusal.to_string()),
                    cause: anyhow!("{refusal}"),
                });
            }
        };
        let Some(media) = &self.media else {
            return Err(failed(Kind::ConnectionFailed)(anyhow!("no pipeline")));
        };
        media
            .set_answer(&answer.sdp)
            .map_err(failed(Kind::ConnectionFailed))?;
        self.expected = Some(answer.session_id);
        self.enter(Stage::Channel, Some(CHANNEL_DEADLINE));
        Ok(false)
    }

    fn out_of_usage(&self) -> Issue {
        let issue = Issue::new(Kind::OutOfUsage);
        match self.usage.as_ref().and_then(|usage| usage.resets_at) {
            Some(at) => {
                let left = at.saturating_sub(clock::unix_ms_now() / 1000);
                issue.detail(format!(
                    "Resets in {} h {} min.",
                    left / 3600,
                    left % 3600 / 60
                ))
            }
            None => issue,
        }
    }

    /// The display behind the share changed: a new mode, scale or turn.
    fn reshaped(&mut self, size: (u32, u32), state: &mut State) -> Flow {
        let Some(shared) = &self.shared else {
            return Ok(false);
        };
        let display = display_of(size, shared);
        state.log.add(
            DebugKind::Session,
            format!("the shared monitor is now {}×{}", size.0, size.1),
        );
        let before = self.display.replace(display);
        // Only the stream's pixels changed (the portal stated the logical
        // size): the model's points, and what it planned in them, hold.
        if before.is_some_and(|before| before.points == display.points) {
            return Ok(false);
        }
        state.display = display.points;
        if let Some(media) = &self.media {
            media.set_points(display.points);
        }
        if let Some(hands) = &self.hands {
            hands.send(ToHands::Abort);
        }
        let effects = self.executor.display_changed(&mut state.ink);
        self.apply(effects, state)
    }

    fn media_event(&mut self, event: MediaEvent, state: &mut State) -> Flow {
        match event {
            MediaEvent::Stream(size) => {
                self.link.capture(Some(size));
                if self.display.is_some_and(|display| display.pixels != size) {
                    return self.reshaped(size, state);
                }
            }
            MediaEvent::Picture {
                picture,
                captured_ntp_ms,
            } => {
                self.link.picture(picture);
                state
                    .log
                    .add(DebugKind::Session, format!("picture: {}", picture.header()));
                let effects = self
                    .executor
                    .picture_sent(picture, captured_ntp_ms, &mut state.ink);
                let flow = self.apply(effects, state);
                if self.stage == Stage::Picture && matches!(flow, Ok(false)) {
                    let route = self.plan.as_ref().map(|plan| plan.routes[0]);
                    let route =
                        route.ok_or_else(|| failed(Kind::InputFailed)(anyhow!("no plan")))?;
                    return self.take_hands(route, state);
                }
                return flow;
            }
            MediaEvent::Inspecting { size, .. } => state.log.add(
                DebugKind::Session,
                format!("inspect frames at {}×{} going out", size.0, size.1),
            ),
            MediaEvent::Cursor(x, y) => {
                if let Some(picture) = self.executor.picture() {
                    let (x, y) = picture.to_points((x, y));
                    if let Some(hands) = &self.hands {
                        hands.send(ToHands::CursorSeen(x, y));
                    }
                    state.user_pointer = Some((x as f32, y as f32));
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
                state.log.add(DebugKind::Session, "data channel open");
                if self.stage == Stage::Channel {
                    self.enter(Stage::Created, Some(CREATED_DEADLINE));
                }
            }
            MediaEvent::Message(text) => return self.message(&text, state),
            MediaEvent::ChannelClosed if self.ending() => return self.drain(),
            MediaEvent::ChannelClosed => {
                return self.transport_failed(
                    anyhow!("the data channel closed"),
                    "The Transceiver data channel closed.",
                    state,
                );
            }
            MediaEvent::Level(level) => {
                if self.sending {
                    self.link.mic(level);
                    state.mic_level = state.mic_level * 0.5 + level * 0.5;
                }
            }
            MediaEvent::ConnectionFailed(_) if self.ending() => return Ok(true),
            MediaEvent::ConnectionFailed(text) => {
                return self.transport_failed(anyhow!("the connection: {text}"), "", state);
            }
            MediaEvent::Stats(counters) => {
                let lossy = counters.loss.is_some_and(|loss| loss > 0.1);
                state.slow_connection = lossy || self.late_commands >= 2;
                state.link = self.link.counters(counters, Instant::now());
            }
            // The server tears the connection down right after its goodbye.
            MediaEvent::Error { .. } if self.ending() => return Ok(true),
            MediaEvent::Error {
                part: Part::Capture,
                text,
            } => {
                return Err(Failure {
                    issue: Issue::new(Kind::CaptureFailed).detail(&text),
                    cause: anyhow!("the screen share: {text}"),
                });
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
                return self.transport_failed(anyhow!("the connection: {text}"), "", state);
            }
            MediaEvent::Eos if self.stage == Stage::Draining => return Ok(true),
            MediaEvent::Eos => {
                return Err(Failure {
                    issue: Issue::new(Kind::CaptureFailed)
                        .detail("The desktop stopped sharing the screen."),
                    cause: anyhow!("the screen share ended"),
                });
            }
        }
        Ok(false)
    }

    /// The peer connection or its channel went down (not at the end).
    fn transport_failed(&mut self, cause: anyhow::Error, detail: &str, state: &mut State) -> Flow {
        if self.created || self.resuming {
            return self.lost(cause, state);
        }
        Err(Failure {
            issue: Issue::new(Kind::ConnectionFailed).detail(detail),
            cause,
        })
    }

    fn hands_event(&mut self, event: FromHands, state: &mut State) -> Flow {
        match event {
            FromHands::Ready { keyboard, seat } if self.stage == Stage::Hands => {
                let witnesses = Witnesses {
                    cursor: self.sees_pointer,
                    seat,
                };
                state.log.add(
                    DebugKind::Session,
                    format!(
                        "pointer and keyboard ready, typing: {:?}; your hand is seen by {}",
                        keyboard.typing,
                        match (witnesses.cursor, seat) {
                            (false, SeatWitness::None) => "nothing: use Pause",
                            (true, SeatWitness::None) => "the pointer only",
                            (false, _) => "the desktop's input report only",
                            (true, _) => "the pointer and the desktop's input report",
                        }
                    ),
                );
                if witnesses.blind() {
                    state.notify("Skydive cannot see your input here: use Pause");
                }
                self.arbiter.witnesses(witnesses);
                self.keyboard = Some(keyboard);
                self.enter(Stage::Offer, Some(ICE_DEADLINE));
                return self.connect(state);
            }
            FromHands::Ready { .. } => {}
            FromHands::Done { id, outcome, held } => {
                if self.executor.reviewing() == Some(id.as_str()) {
                    self.arbiter.review_ended();
                }
                let effects = self.executor.done(&id, outcome, held, &mut state.ink);
                return self.apply(effects, state);
            }
            FromHands::Evidence(evidence) => {
                self.arbiter
                    .evidence(evidence, state.phase == Phase::Working);
                return self.settle(state);
            }
            FromHands::Learned(what) => state.log.add(DebugKind::Session, what),
            FromHands::Keys(keys) => state.keys = Some(keys),
            FromHands::Pointer(x, y) => {
                state.pointer = Some(((x as f32, y as f32), Instant::now()));
            }
            FromHands::Clicked => state.clicked = Some(Instant::now()),
            FromHands::Reviewing(id, wait) => {
                state.review = Some(Review {
                    action: self.executor.review_action(&id).unwrap_or_default(),
                    until: Instant::now() + wait,
                    frozen: false,
                });
                self.arbiter.review_began();
            }
            FromHands::Lost(why) if self.stage == Stage::Hands => {
                return self.hands_failed(anyhow!(why), state);
            }
            FromHands::Lost(_) if self.ending() => {}
            FromHands::Lost(why) => {
                return Err(Failure {
                    issue: Issue::new(Kind::InputFailed)
                        .detail("The desktop took back the pointer and keyboard."),
                    cause: anyhow!(why),
                });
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
        self.send(wire::telemetry(&[wire::Record::Startup {
            offer_to_data_channel_open_ms: opened.duration_since(offered).as_millis() as u64,
            data_channel_open_to_session_created_ms: now.duration_since(opened).as_millis() as u64,
        }]));
    }

    /// One data-channel message. Anything malformed ends the session, as on
    /// macOS.
    fn message(&mut self, text: &str, state: &mut State) -> Flow {
        self.link.received(Instant::now());
        let malformed = |malformed: wire::Malformed| Failure {
            issue: Issue::new(Kind::ConversationEnded).detail(&malformed.0),
            cause: anyhow!("protocol: {}", malformed.0),
        };
        let incoming = Incoming::decode(text).map_err(malformed)?;
        self.record
            .write("in", &serde_json::from_str(text).unwrap_or_default());
        debug::log_incoming(text, &incoming, &mut state.log);
        if let Incoming::Commands { .. } = incoming
            && self.memory.as_ref().is_some_and(Conversation::editing)
        {
            return Err(malformed(wire::Malformed(
                "Command inside an incomplete Skydive state edit.".into(),
            )));
        }
        match incoming {
            Incoming::Created {
                session_id,
                history,
                state_revision,
                window_index,
            } => {
                if self.created {
                    return Err(failed(Kind::ConversationEnded)(anyhow!(
                        "a second session.created"
                    )));
                }
                if self.expected.as_deref() != Some(session_id.as_str()) {
                    return Err(failed(Kind::ConnectionFailed)(anyhow!(
                        "session.created names {session_id}, the answer {:?}",
                        self.expected
                    )));
                }
                if let Some(memory) = &mut self.memory
                    && let Err(not) = memory.created(history.as_ref(), state_revision, window_index)
                {
                    let why = match not {
                        NotRestored::History => {
                            "Skydive did not restore the requested history session."
                        }
                        NotRestored::Revision => {
                            "Skydive did not restore the requested task state revision."
                        }
                    };
                    let kind = if self.resuming {
                        Kind::HistoryUnavailable
                    } else {
                        Kind::ConnectionFailed
                    };
                    return Err(failed(kind)(anyhow!(
                        "{why} (session.created: history {history:?}, state revision {state_revision:?})"
                    )));
                }
                self.created = true;
                self.enter(Stage::Running, None);
                self.report_startup();
                state.phase = Phase::Ready;
                if std::mem::take(&mut self.resuming) {
                    self.resumes = 0;
                    state
                        .log
                        .add(DebugKind::Session, "the conversation resumed");
                    // What the server had not taken up goes again.
                    for input in std::mem::take(&mut self.unaccepted) {
                        self.input(input.text);
                    }
                    if !self.unaccepted.is_empty() {
                        state.phase = Phase::Working;
                    }
                }
                if let Some(request) = self.request.take() {
                    self.input(request);
                    self.link.asked(Instant::now());
                    state.phase = Phase::Working;
                }
            }
            Incoming::MemoryUpdate(body) => return self.memory_update(body, state),
            Incoming::HistoryRequest {
                origin_revision,
                page_index,
                stream,
            } => self.history_page(origin_revision, page_index, stream.as_deref()),
            Incoming::AttachmentRequest {
                transfer_id,
                attachment_id,
                ..
            } => {
                let bytes = self
                    .memory
                    .as_ref()
                    .and_then(|memory| memory.attachment(&attachment_id));
                match bytes {
                    Some(bytes) => {
                        for chunk in wire::attachment_chunks(&transfer_id, &attachment_id, &bytes) {
                            self.send(chunk);
                        }
                    }
                    None => self.send(wire::attachment_unavailable(&transfer_id, &attachment_id)),
                }
            }
            Incoming::AttachmentChunk {
                transfer_id,
                attachment_id,
                index,
                count,
                data,
            } => {
                if let Some(memory) = &mut self.memory {
                    memory
                        .attachment_chunk(&transfer_id, &attachment_id, index, count, data)
                        .map_err(|invalid| malformed(wire::Malformed(invalid.0)))?;
                }
            }
            Incoming::AttachmentUnavailable { transfer_id, .. } => {
                if let Some(memory) = &mut self.memory {
                    memory.attachment_unavailable(&transfer_id);
                }
            }
            Incoming::Closed(reason) => {
                if self.ending() {
                    return self.drain();
                }
                let detail = match reason {
                    CloseReason::Expired => "The session expired.",
                    CloseReason::ProtocolError => "The server closed the session on an error.",
                    CloseReason::ServerClosed | CloseReason::ClientClosed => "",
                };
                return Err(Failure {
                    issue: Issue::new(Kind::ConversationEnded).detail(detail),
                    cause: anyhow!("the server closed the session ({reason:?})"),
                });
            }
            Incoming::Label { title, .. } => {
                if let Some(title) = title {
                    state.title = title;
                }
            }
            Incoming::SafetyStarted { check_id } => {
                state.safety_check = true;
                self.executor.safety_started(check_id);
            }
            Incoming::SafetyFinished {
                check_id, outcome, ..
            } => {
                state.safety_check = false;
                if outcome == Safety::Blocked {
                    state.fail(Issue::new(Kind::SafetyBlocked));
                }
                let effects = self
                    .executor
                    .safety_finished(&check_id, outcome, &mut state.ink);
                return self.apply(effects, state);
            }
            Incoming::ToolCall { call_id } => self.send(wire::tool_not_declared(&call_id)),
            Incoming::Accepted {
                client_event_id, ..
            } => {
                if let Some(after) = self.link.answered(Instant::now()) {
                    state.log.add(
                        DebugKind::Server,
                        format!("taken up {:.1} s after the request", after.as_secs_f32()),
                    );
                }
                self.unaccepted
                    .retain(|input| input.event_id != client_event_id);
                if state.phase == Phase::Ready {
                    state.phase = Phase::Working;
                }
                self.stirred();
            }
            Incoming::Error {
                code,
                message,
                kind,
                client_event_id,
            } => {
                eprintln!("skydive: server error: {code}: {message}");
                // After a memory edit this client could not keep, the
                // server asks for "the committed task snapshot": the same
                // conversation, offered again.
                if code == "task_state_conflict" && self.created && !self.ending() {
                    return self.lost(anyhow!("server error {code}: {message}"), state);
                }
                let input = client_event_id.and_then(|id| {
                    let at = self
                        .unaccepted
                        .iter()
                        .position(|input| input.event_id == id)?;
                    Some(self.unaccepted.remove(at))
                });
                if !self.created || ends_session(&code, kind.as_deref()) {
                    let mut issue = server_issue(&code, kind.as_deref(), &message);
                    // The server turned the resumed conversation down.
                    if self.resuming && !self.created {
                        issue = Issue::new(Kind::HistoryUnavailable).detail(&message);
                    }
                    if issue.kind == Kind::OutOfUsage {
                        issue = self.out_of_usage();
                    }
                    issue.unsent = input.map(|input| input.text);
                    return Err(Failure {
                        issue,
                        cause: anyhow!("server error {code}: {message}"),
                    });
                }
                if let Some(input) = input {
                    let mut issue = Issue::new(if code == "oversized" {
                        Kind::RequestTooLong
                    } else {
                        Kind::TaskNotStarted
                    })
                    .detail(&message);
                    issue.unsent = Some(input.text);
                    state.fail(issue);
                }
            }
            Incoming::InspectStarted { capture_ntp_ms } => {
                let effects = self.executor.inspect_started(capture_ntp_ms);
                return self.apply(effects, state);
            }
            Incoming::Commands { batch, updates } => {
                for update in &updates {
                    if let wire::Op::Ready {
                        capture_ntp_ms: Some(capture),
                        ..
                    } = &update.op
                    {
                        let lag =
                            Duration::from_millis(clock::ntp_ms_now().saturating_sub(*capture));
                        self.link.command_lag(lag);
                        self.late_commands = if lag > BEHIND {
                            self.late_commands + 1
                        } else {
                            0
                        };
                    }
                }
                let effects = self
                    .executor
                    .commands(batch, updates, &mut state.ink)
                    .map_err(malformed)?;
                return self.apply(effects, state);
            }
            Incoming::Ignored(_) => {}
        }
        Ok(false)
    }

    /// `memory.update`: kept on disk, then answered.
    fn memory_update(&mut self, body: memory::UpdateBody, state: &mut State) -> Flow {
        let Some(memory) = &mut self.memory else {
            state
                .log
                .add(DebugKind::Session, "memory: an edit, but no memory offered");
            return Ok(false);
        };
        let answer = memory.update(body).map_err(|invalid| Failure {
            issue: Issue::new(Kind::ConversationEnded).detail(&invalid.0),
            cause: anyhow!("protocol: {}", invalid.0),
        })?;
        if let Some((update_id, applied)) = answer {
            state
                .log
                .add(DebugKind::Session, format!("memory: {applied:?}"));
            if let memory::Applied::Rejected { reason, .. } = &applied {
                eprintln!("skydive: memory: update {update_id} rejected ({reason})");
            }
            self.send(wire::memory_updated(&update_id, &applied));
        }
        Ok(false)
    }

    /// `memory.history.request`: the page, as JSON or as the gzip stream.
    fn history_page(&mut self, origin_revision: i64, page_index: i64, stream: Option<&str>) {
        let Some(memory) = &self.memory else {
            return;
        };
        match memory.page(origin_revision, page_index, stream) {
            Ok(chunks) => {
                for chunk in chunks {
                    if chunk.binary {
                        let frame = chunk.frame();
                        self.record.write(
                            "out",
                            &json!({ "binary": "memory.history.page", "bytes": frame.len() }),
                        );
                        if let Some(media) = &self.media
                            && let Err(err) = media.send_bytes(&frame)
                        {
                            eprintln!("skydive: the data channel: {err:#}");
                        }
                    } else {
                        self.send(wire::history_page(&chunk));
                    }
                }
            }
            Err(invalid) => eprintln!("skydive: memory: {invalid}"),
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
            hands.send(ToHands::Abort);
        }
        if self.voice {
            self.audio_clear();
        }
        for effect in self.executor.end() {
            if let Effect::Send(message) = effect {
                self.send(message);
            }
        }
        self.send(wire::close());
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
        media.close();
        self.enter(Stage::Draining, Some(DRAINING_DEADLINE));
        Ok(false)
    }
}

#[cfg(test)]
mod scenarios;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_errors_become_macos_issues() {
        assert_eq!(server_issue("forbidden", None, "").kind, Kind::AccessDenied);
        assert_eq!(
            server_issue("main_dot_unavailable", None, "").kind,
            Kind::ModelUnavailable
        );
        assert_eq!(
            server_issue("model_busy", Some("service_unavailable_error"), "").kind,
            Kind::ModelBusy
        );
        assert_eq!(
            server_issue("rate_limit_exceeded", None, "").kind,
            Kind::OutOfUsage
        );
        let issue = server_issue("weird", None, "Something odd.");
        assert_eq!(
            (issue.kind, issue.detail.as_deref()),
            (Kind::ConnectionFailed, Some("Something odd."))
        );
        assert!(ends_session("forbidden", None));
        assert!(!ends_session("oversized", None));
    }
}
