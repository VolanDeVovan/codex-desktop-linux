//! The hands: one thread per session that owns the input devices and runs
//! the model's commands on them, one at a time.
//!
//! It also owns what only the one giving input can know: where the pointer
//! is and where it has been, which rectangles of the picture are Skydive's
//! own, and whether an input event on the seat was the user's. The session
//! talks to it through two channels and shares nothing else with it.
//!
//! The thread sits in one event loop over its command channel, its Wayland
//! connection (the idle notifier, and the virtual devices on that route)
//! and the libei socket. A glide or a pause is a wait in that same loop, so
//! the connections stay served and an interruption is seen between steps.
//!
//! **The user's hand.** Two witnesses, as on macOS where the client watches
//! the pointer and the keyboard itself:
//!
//! - the stream's cursor position: away from every place the hands put the
//!   pointer, it is the user's (scope `Pointer`);
//! - the compositor's idle notifier: input on the seat that the hands' own
//!   does not explain (scope `Input`). Compositors differ in which virtual
//!   input they count as activity (niri counts the virtual pointer, not the
//!   virtual keyboard; wlroots both), so the hands learn it: the first event
//!   of a kind on an idle seat either wakes the notifier or does not. Only
//!   kinds that wake it can hide the user's input.
//!
//! Either cuts short a command the scope covers, skips the rest of the
//! reply when any of it is covered, and lets go of everything held. Until
//! the model has a picture from after the user's input (the command's
//! `input_video_capture_ntp_ms`), commands of that scope are skipped as
//! stale; without that time, for a quiet period.

pub mod idle;

use std::collections::VecDeque;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use calloop::channel::{Channel, Event as ChannelEvent, Sender, channel};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, Mode, PostAction};
use wayland_client::Connection;

use crate::desktop::describe::Keyboard;
use crate::desktop::portal::Clipboard;
use crate::desktop::{Rect, Route, SharedOutput};
use crate::input::{self, Button, Input, KeyboardState, Keysym, code_of, modifier_name, refused};
use idle::Idle;

/// The code of a click refused because the pointer is on one of Skydive's
/// own pills. The session's context tells the model about it.
pub const OWN_CONTROLS: &str = "skydive_own_controls";
/// The code of a click refused because the user has had the pointer since
/// the model last put it somewhere, and the stream does not show where.
pub const POINTER_UNKNOWN: &str = "pointer_unknown";

/// Input that wakes the idle notifier this soon after the hands' own of a
/// kind that wakes it is theirs.
const ECHO_RESUME: Duration = Duration::from_millis(150);
/// How long the seat may stay busy after the hands' last event of such a
/// kind before the input is somebody else's: the idle timeout and the time
/// an event takes through the compositor.
const ECHO: Duration = Duration::from_millis(450);
/// How long input during a review waits to be judged: the shortcut that
/// continues the review is input on the seat too, and its word comes the
/// long way round (portal, core, session).
const REVIEW_GRACE: Duration = Duration::from_millis(300);
/// How long a first event of a kind on an idle seat has to wake the
/// notifier.
const PROBE: Duration = Duration::from_millis(300);
/// How often a hand that stays on the machine is reported.
const REPORT_EVERY: Duration = Duration::from_millis(300);
/// A picture captured this long after the user's input shows its effect.
const FRESH_AFTER_MS: u64 = 100;
/// Without the time of the picture a command was planned on, how long
/// commands of the user's scope wait after the user's input.
const QUIET: Duration = Duration::from_millis(700);
/// Cursor travel, in video pixels, that is not the hands' own.
const USER_MOVE: f64 = 12.0;
/// How many of its own pointer positions the hands remember. A frame
/// carries the position of the moment the picture last changed, which can
/// be seconds old.
const TRAIL: usize = 512;
/// The code of a review the model took back.
const REVIEW_CANCELLED: &str = "review_cancelled";
const GLIDE_STEP: Duration = Duration::from_millis(10);
/// Desktop points a glide's timing is calibrated at, as on macOS.
const GLIDE_UNIT: f64 = 600.0;
pub type Id = String;

/// A coordinate of a move.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Coord {
    Absolute(f64),
    Relative(f64),
}

impl Coord {
    fn from(self, current: Option<f64>) -> Result<f64> {
        match (self, current) {
            (Coord::Absolute(to), _) => Ok(to),
            (Coord::Relative(by), Some(current)) => Ok(current + by),
            (Coord::Relative(_), None) => Err(refused(
                POINTER_UNKNOWN,
                "a relative move from an unknown pointer position",
            )),
        }
    }
}

/// The "Mouse speed" setting: how the pointer travels, how long a click
/// holds the button and how fast keys follow each other. Fast moves at
/// once; the others take a time that grows with the logarithm of the
/// distance, as macOS does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    Deliberate,
    Balanced,
    Fast,
}

impl Pace {
    pub fn named(name: &str) -> Pace {
        match name {
            "deliberate" => Pace::Deliberate,
            "fast" => Pace::Fast,
            _ => Pace::Balanced,
        }
    }

    /// How long a glide over `points` desktop points takes.
    pub fn glide(self, points: f64) -> Duration {
        let seconds_per_unit = match self {
            Pace::Fast => return Duration::ZERO,
            Pace::Balanced => 0.45,
            Pace::Deliberate => 0.9,
        };
        Duration::from_secs_f64(seconds_per_unit * (1.0 + points.max(0.0) / GLIDE_UNIT).ln())
    }

    fn click_hold(self) -> Duration {
        Duration::from_millis(match self {
            Pace::Fast => 12,
            Pace::Balanced => 25,
            Pace::Deliberate => 60,
        })
    }

    /// The pause between key events of typed text.
    pub fn key_gap(self) -> Duration {
        Duration::from_micros(match self {
            Pace::Fast => 250,
            Pace::Balanced => 1500,
            Pace::Deliberate => 6000,
        })
    }
}

/// What the model can have the hands do.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Move {
        x: Coord,
        y: Coord,
    },
    Click(Button),
    /// Press a button and keep it down until `Release`.
    Drag(Button),
    Press(Keysym),
    Hold(Keysym),
    Release,
    Text(String),
    /// Scroll by picture pixels, as the model counts them: the way of a
    /// Windows wheel, positive is up and right.
    Scroll {
        dx: f64,
        dy: f64,
    },
    Sleep(Duration),
    /// A risky click put up for review: go to the place and wait there, in
    /// the user's sight. The model makes the click itself afterwards.
    Review {
        at: (f64, f64),
        wait: Duration,
    },
    /// The end of a batch: nothing to do.
    Stop,
}

/// What the user's input takes away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The pointer: moves, clicks, drags, scrolls and reviews.
    Pointer,
    /// Everything: the seat had input of a kind the hands cannot tell
    /// (keys, buttons, the wheel, the pointer).
    Input,
}

impl Scope {
    fn covers(self, action: &Action) -> bool {
        match self {
            Scope::Pointer => matches!(
                action,
                Action::Move { .. }
                    | Action::Click(_)
                    | Action::Drag(_)
                    | Action::Scroll { .. }
                    | Action::Review { .. }
            ),
            Scope::Input => !matches!(action, Action::Release | Action::Stop),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Scope::Pointer => "pointer",
            Scope::Input => "input",
        }
    }
}

/// Why commands were cut short or skipped. The session tells the model
/// with the sentences macOS uses (`words`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruption {
    /// The user's own input.
    UserInput(Scope),
    /// The user took the composer while the model worked.
    Steering,
    /// Planned on a picture from before the user's input.
    StaleContext,
    /// The screen locked, or the system is going to sleep.
    Locked,
    /// The session is ending.
    Ending,
}

impl Interruption {
    /// What macOS says about it, word for word.
    pub fn words(self) -> &'static str {
        match self {
            Interruption::UserInput(_) => "Blocked or interrupted by user input.",
            Interruption::Steering => "Commands interrupted for launcher steering.",
            Interruption::StaleContext => "Skipped Skydive command: stale input context.",
            Interruption::Locked | Interruption::Ending => "Blocked or interrupted by user input.",
        }
    }
}

/// macOS's words after a cut reply.
pub const REST_SKIPPED: &str = "The rest of the affected reply was skipped. All held keys, \
    modifiers, and mouse buttons were released.";
pub const TAKEN_EFFECT: &str = "Earlier commands may already have taken effect. Use this picture \
    to decide what to do next. Do not repeat those actions blindly.";

/// How a review ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewEnd {
    /// It ran its whole time.
    Elapsed,
    /// The user let it go on: the continue shortcut (Tab on macOS).
    Continued,
}

/// Why a command is cut short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    Cut(Interruption),
    /// The model took its review back.
    Cancelled,
    /// The user let the review go on.
    Continued,
}

pub enum ToHands {
    /// A command, with the capture time (Unix ms) of the picture the model
    /// planned it on, when the server said.
    Run(Id, Action, Option<u64>),
    /// Cut the running command short, drop the waiting ones, let go of
    /// everything.
    Interrupt(Interruption),
    /// The model takes back the reviews it asked for.
    CancelReview,
    /// The user lets the review go on (Tab).
    ContinueReview,
    /// Skydive's own pills, in video pixels. Until the first of these no
    /// click is made.
    Guard(Vec<Rect>),
    Pace(Pace),
    /// Where a frame of the stream shows the pointer, in video pixels.
    CursorSeen(f64, f64),
    /// The screen is locked or the system sleeps: nothing but letting go.
    Locked(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Succeeded,
    /// With the code word the model is given.
    Failed(&'static str),
    Interrupted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub id: Id,
    pub status: Status,
    /// How a review ended, for a review that was not cut short.
    pub review: Option<ReviewEnd>,
    /// Why it was interrupted.
    pub why: Option<Interruption>,
    pub at_ms: u64,
    /// What is still held down, by the server's names.
    pub held: Vec<&'static str>,
}

/// The user's hand, as the hands saw it.
#[derive(Clone, Debug, PartialEq)]
pub struct Interference {
    pub scope: Scope,
    /// Where the stream showed the pointer.
    pub at: Option<(f64, f64)>,
    /// The running command or the rest of the reply was cut, and
    /// everything held let go.
    pub cut: bool,
    /// When, Unix ms.
    pub at_ms: u64,
}

pub enum FromHands {
    /// The devices take input.
    Ready(Keyboard),
    Done(Report),
    /// The pointer is on its way to this point of the picture.
    Pointer(f64, f64),
    Clicked,
    /// The review of this command began and runs this long.
    Reviewing(Id, Duration),
    /// The user's hand is on the machine.
    User(Interference),
    /// What the hands learned about the compositor, in words.
    Learned(String),
    /// What the keyboard holds and last told the compositor, when it
    /// changed.
    Keys(KeyboardState),
    /// The devices are gone; the thread has ended.
    Lost(String),
}

/// What a session gives its hands.
pub struct Setup {
    pub route: Route,
    pub shared: SharedOutput,
    pub video: (u32, u32),
    /// The libei socket, on the portal route.
    pub eis: Option<OwnedFd>,
    pub clipboard: Option<Clipboard>,
    pub pace: Pace,
    /// The stream reports where the pointer is (`CursorSeen` will come).
    pub sees_pointer: bool,
}

/// The session's end of the hands. Dropping it lets go of everything held
/// and ends the thread.
pub struct Hands {
    sender: Option<Sender<ToHands>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Hands {
    pub fn start(setup: Setup, post: impl Fn(FromHands) + Send + 'static) -> Result<Self> {
        let (sender, messages) = channel();
        let thread = std::thread::Builder::new()
            .name("skydive-hands".into())
            .spawn(move || {
                if let Err(err) = Thread::run(setup, messages, &post) {
                    post(FromHands::Lost(format!("{err:#}")));
                }
            })
            .context("starting the hands")?;
        Ok(Self {
            sender: Some(sender),
            thread: Some(thread),
        })
    }

    pub fn send(&self, message: ToHands) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(message);
        }
    }
}

impl Drop for Hands {
    fn drop(&mut self) {
        // The closed channel is the thread's order to leave.
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// What the loop's sources leave for the thread to act on.
#[derive(Default)]
struct Inbox {
    messages: Vec<ToHands>,
    closed: bool,
    readable: bool,
}

enum Outcome {
    Done,
    Reviewed(ReviewEnd),
    Interrupted,
}

/// The hands' own Wayland connection, and the idle notifier on it.
struct Seat {
    connection: Connection,
    idle: Option<Idle>,
}

/// The kinds of input the hands give, as the idle notifier may count them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Pointer = 0,
    Keys = 1,
}

/// Whether the compositor counts a kind of the hands' input as activity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Echo {
    /// Not seen yet: taken as waking it, which can hide the user but
    /// never blames them.
    Unknown,
    Wakes,
    Silent,
}

/// The user's last input of a scope.
#[derive(Clone, Copy, Debug)]
struct Quiet {
    /// Unix ms of the input.
    at_ms: u64,
    until: Instant,
}

struct Thread<'a> {
    event_loop: EventLoop<'static, Inbox>,
    inbox: Inbox,
    /// None only where there is no compositor: in this file's tests.
    seat: Option<Seat>,
    input: Box<dyn Input>,
    post: &'a dyn Fn(FromHands),
    video: (u32, u32),
    /// Desktop points per video pixel.
    points: f64,
    pace: Pace,
    sees_pointer: bool,
    /// Where the pointer is, in video pixels, when that is known.
    pointer: Option<(f64, f64)>,
    /// Where the hands put it lately.
    trail: VecDeque<(f64, f64)>,
    guard: Option<Vec<Rect>>,
    /// Keys held by `Hold`, in the order they went down.
    keys: Vec<Keysym>,
    /// The button `Drag` holds.
    button: Option<Button>,
    queue: VecDeque<(Id, Action, Option<u64>)>,
    /// The command that runs.
    running: Option<Action>,
    /// Set while a command runs, for its next wait to see.
    interrupt: Option<Why>,
    /// The running command is a review.
    reviewing: bool,
    /// Input the notifier saw during a review, not judged yet.
    review_input: Option<Instant>,
    /// When the hands last gave the desktop input of each kind.
    injected: [Option<Instant>; 2],
    echo: [Echo; 2],
    /// A first event of a kind on an idle seat, waiting to wake it.
    probe: Option<(Kind, Instant)>,
    /// The user's last input, by scope: pointer, input.
    quiet: [Option<Quiet>; 2],
    locked: bool,
    /// When to look whether the seat is still busy with somebody else.
    check_at: Option<Instant>,
    reported: Option<Instant>,
    keyboard: KeyboardState,
}

impl<'a> Thread<'a> {
    fn run(setup: Setup, messages: Channel<ToHands>, post: &'a dyn Fn(FromHands)) -> Result<()> {
        let connection =
            Connection::connect_to_env().context("connecting to the Wayland compositor")?;
        let idle = Idle::watch(&connection);
        let input: Box<dyn Input> = match setup.route {
            Route::Wlr => Box::new(input::wlr::Wlr::open(
                &connection,
                &setup.shared,
                setup.video,
            )?),
            Route::Portal => Box::new(input::ei::Ei::open(
                setup.eis.context("the portal gave no libei socket")?,
                setup.clipboard,
                &setup.shared,
                setup.video,
            )?),
        };
        let points = setup.shared.logical.width / setup.video.0.max(1) as f64;
        let mut thread = Thread::new(
            input,
            Some(Seat { connection, idle }),
            messages,
            post,
            setup.video,
            points,
            setup.pace,
            setup.sees_pointer,
        )?;
        let result = thread.serve();
        // Whatever the model still holds must not stay down.
        let _ = thread.release_all();
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        input: Box<dyn Input>,
        seat: Option<Seat>,
        messages: Channel<ToHands>,
        post: &'a dyn Fn(FromHands),
        video: (u32, u32),
        points: f64,
        pace: Pace,
        sees_pointer: bool,
    ) -> Result<Self> {
        let event_loop: EventLoop<'static, Inbox> =
            EventLoop::try_new().context("the hands' event loop")?;
        let handle = event_loop.handle();
        handle
            .insert_source(messages, |event, _, inbox: &mut Inbox| match event {
                ChannelEvent::Msg(message) => inbox.messages.push(message),
                ChannelEvent::Closed => inbox.closed = true,
            })
            .map_err(|err| anyhow!("the hands' channel: {err}"))?;
        let watch = |fd: OwnedFd| {
            handle
                .insert_source(
                    Generic::new(fd, Interest::READ, Mode::Level),
                    |_, _, inbox: &mut Inbox| {
                        inbox.readable = true;
                        Ok(PostAction::Continue)
                    },
                )
                .map(drop)
                .map_err(|err| anyhow!("watching a connection: {err}"))
        };
        if let Some(seat) = &seat {
            watch(seat.connection.as_fd().try_clone_to_owned()?)?;
        }
        if let Some(fd) = input.source() {
            watch(fd.try_clone_to_owned()?)?;
        }
        let keyboard = input.state();
        Ok(Thread {
            event_loop,
            inbox: Inbox::default(),
            seat,
            input,
            post,
            video,
            points,
            pace,
            sees_pointer,
            pointer: None,
            trail: VecDeque::new(),
            guard: None,
            keys: Vec::new(),
            button: None,
            queue: VecDeque::new(),
            running: None,
            interrupt: None,
            reviewing: false,
            review_input: None,
            injected: [None, None],
            echo: [Echo::Unknown, Echo::Unknown],
            probe: None,
            quiet: [None, None],
            locked: false,
            check_at: None,
            reported: None,
            keyboard,
        })
    }

    fn serve(&mut self) -> Result<()> {
        // The session has the deadline for this.
        while !self.input.ready() {
            self.pump(None)?;
            if self.inbox.closed {
                return Ok(());
            }
        }
        (self.post)(FromHands::Ready(self.input.keyboard()));
        loop {
            while let Some((id, action, basis)) = self.queue.pop_front() {
                let report = self.perform(id, action, basis)?;
                (self.post)(FromHands::Done(report));
            }
            if self.inbox.closed {
                return Ok(());
            }
            self.pump(None)?;
        }
    }

    fn idle(&self) -> Option<&Idle> {
        self.seat.as_ref().and_then(|seat| seat.idle.as_ref())
    }

    /// Wait in the event loop for up to `timeout`, then act on what came:
    /// serve the connections, take the session's messages, and decide
    /// whether the seat's input was the user's.
    fn pump(&mut self, timeout: Option<Duration>) -> Result<()> {
        let now = Instant::now();
        let timeout = [
            timeout,
            self.check_at.map(|at| at.saturating_duration_since(now)),
            self.probe
                .map(|(_, at)| (at + PROBE).saturating_duration_since(now)),
            self.review_input
                .map(|at| (at + REVIEW_GRACE).saturating_duration_since(now)),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(seat) = &self.seat {
            seat.connection
                .flush()
                .context("the Wayland connection broke")?;
        }
        self.event_loop
            .dispatch(timeout, &mut self.inbox)
            .context("the hands' event loop")?;
        if std::mem::take(&mut self.inbox.readable) {
            self.read()?;
        }
        for message in std::mem::take(&mut self.inbox.messages) {
            self.take(message)?;
        }
        if self.inbox.closed {
            self.interrupt = Some(Why::Cut(Interruption::Ending));
            self.drop_queue(Interruption::Ending);
        }
        self.check()
    }

    /// The last of the hands' input that the notifier counts.
    fn last_echo(&self) -> Option<Instant> {
        [Kind::Pointer, Kind::Keys]
            .into_iter()
            .filter(|kind| self.echo[*kind as usize] != Echo::Silent)
            .filter_map(|kind| self.injected[kind as usize])
            .max()
    }

    fn learned(&mut self, kind: Kind, echo: Echo) {
        self.echo[kind as usize] = echo;
        let kind = match kind {
            Kind::Pointer => "pointer",
            Kind::Keys => "keyboard",
        };
        (self.post)(FromHands::Learned(match echo {
            Echo::Silent => format!(
                "the compositor does not count Skydive's {kind} as activity: your input shows through it"
            ),
            _ => format!(
                "the compositor counts Skydive's {kind} as activity: your input hides under it"
            ),
        }));
    }

    fn read(&mut self) -> Result<()> {
        let mut resumed = false;
        if let Some(seat) = &mut self.seat {
            if let Some(guard) = seat.connection.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(err))
                        if err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(err) => return Err(anyhow!("the Wayland connection broke: {err}")),
                }
            }
            if let Some(idle) = &mut seat.idle {
                resumed = idle.dispatch()?;
            }
        }
        self.input.dispatch()?;
        if !resumed {
            return Ok(());
        }
        let now = Instant::now();
        if let Some((kind, at)) = self.probe.take()
            && now.duration_since(at) <= PROBE
        {
            // The hands' own first event woke it.
            self.learned(kind, Echo::Wakes);
        } else if self
            .last_echo()
            .is_none_or(|at| now.duration_since(at) > ECHO_RESUME)
        {
            if self.reviewing {
                self.review_input.get_or_insert(now);
            } else {
                self.user(Scope::Input, None)?;
            }
        }
        // Input that began under the hands' own may go on after it.
        self.check_at = Some(self.last_echo().map_or(now, |at| at.max(now)) + ECHO);
        Ok(())
    }

    /// A probe that woke nothing, and a seat still busy long after the
    /// hands' last event: somebody else is giving input. Looked at again
    /// for as long as that lasts.
    fn check(&mut self) -> Result<()> {
        let now = Instant::now();
        if let Some(at) = self.review_input
            && now.duration_since(at) >= REVIEW_GRACE
        {
            self.review_input = None;
            self.user(Scope::Input, None)?;
        }
        if let Some((kind, at)) = self.probe
            && now.duration_since(at) > PROBE
        {
            self.probe = None;
            if self.idle().is_some_and(Idle::idle) {
                self.learned(kind, Echo::Silent);
            }
        }
        let Some(at) = self.check_at else {
            return Ok(());
        };
        if now < at {
            return Ok(());
        }
        self.check_at = None;
        if self.idle().and_then(Idle::active) != Some(true) {
            return Ok(());
        }
        match self.last_echo() {
            Some(last) if now.duration_since(last) <= ECHO => self.check_at = Some(last + ECHO),
            _ => {
                self.user(Scope::Input, None)?;
                self.check_at = Some(now + REPORT_EVERY);
            }
        }
        Ok(())
    }

    fn take(&mut self, message: ToHands) -> Result<()> {
        match message {
            ToHands::Run(id, action, basis) => self.queue.push_back((id, action, basis)),
            ToHands::Interrupt(why) => {
                self.interrupt = Some(Why::Cut(why));
                self.drop_queue(why);
                self.release_all()?;
            }
            ToHands::CancelReview => {
                if self.reviewing {
                    self.interrupt = Some(Why::Cancelled);
                }
                let (cancelled, kept) = std::mem::take(&mut self.queue)
                    .into_iter()
                    .partition(|(_, action, _)| matches!(action, Action::Review { .. }));
                self.queue = kept;
                for (id, _, _) in cancelled {
                    let report = self.report(id, Status::Failed(REVIEW_CANCELLED), None, None);
                    (self.post)(FromHands::Done(report));
                }
            }
            ToHands::ContinueReview => {
                if self.reviewing {
                    self.interrupt = Some(Why::Continued);
                    // The shortcut's own keys.
                    self.review_input = None;
                }
            }
            ToHands::Guard(rects) => self.guard = Some(rects),
            ToHands::Pace(pace) => self.pace = pace,
            ToHands::CursorSeen(x, y) => {
                let near = |(px, py): &(f64, f64)| {
                    ((x - px).powi(2) + (y - py).powi(2)).sqrt() <= USER_MOVE
                };
                match self.pointer {
                    None => self.pointer = Some((x, y)),
                    // Where it is, or where the hands had it: frames lag.
                    Some(at) if near(&at) || self.trail.iter().any(near) => {}
                    // Away from every place the hands put it: the user, at
                    // any time, whatever the hands are doing.
                    Some(_) => self.user(Scope::Pointer, Some((x, y)))?,
                }
            }
            ToHands::Locked(locked) => {
                self.locked = locked;
                if locked {
                    self.interrupt = Some(Why::Cut(Interruption::Locked));
                    self.drop_queue(Interruption::Locked);
                    self.release_all()?;
                }
            }
        }
        Ok(())
    }

    /// The user's hand is on the machine. What the scope covers is cut
    /// short, and if any of the reply is covered the rest of it is skipped
    /// and everything held let go; a button held is let go in any case.
    fn user(&mut self, scope: Scope, seen: Option<(f64, f64)>) -> Result<()> {
        let at_ms = now_ms();
        self.quiet[scope as usize] = Some(Quiet {
            at_ms,
            until: Instant::now() + QUIET,
        });
        self.trail.clear();
        self.pointer = match seen {
            Some(at) => Some(at),
            // The stream will say where it went; without that, nobody knows.
            None if self.sees_pointer => self.pointer,
            None => None,
        };
        let affected = self
            .running
            .iter()
            .chain(self.queue.iter().map(|(_, action, _)| action))
            .any(|action| scope.covers(action));
        if affected {
            if self
                .running
                .as_ref()
                .is_some_and(|action| scope.covers(action))
            {
                self.interrupt = Some(Why::Cut(Interruption::UserInput(scope)));
            }
            self.drop_queue(Interruption::UserInput(scope));
            self.release_all()?;
        } else if let Some(button) = self.button.take() {
            self.input.button(button, false)?;
        }
        if affected
            || self
                .reported
                .is_none_or(|at| at.elapsed() >= REPORT_EVERY / 2)
        {
            self.reported = Some(Instant::now());
            (self.post)(FromHands::User(Interference {
                scope,
                at: seen,
                cut: affected,
                at_ms,
            }));
        }
        Ok(())
    }

    /// Commands that waited behind an interrupted one do not run.
    fn drop_queue(&mut self, why: Interruption) {
        for (id, _, _) in std::mem::take(&mut self.queue) {
            let report = self.report(id, Status::Interrupted, None, Some(why));
            (self.post)(FromHands::Done(report));
        }
    }

    fn report(
        &self,
        id: Id,
        status: Status,
        review: Option<ReviewEnd>,
        why: Option<Interruption>,
    ) -> Report {
        let mut held: Vec<&'static str> = Vec::new();
        for name in self.keys.iter().filter_map(|keysym| modifier_name(*keysym)) {
            if !held.contains(&name) {
                held.push(name);
            }
        }
        Report {
            id,
            status,
            review,
            why,
            at_ms: now_ms(),
            held,
        }
    }

    /// The hands give input of this kind now. On an idle seat whose
    /// notifier has not shown yet whether it counts this kind, that is a
    /// probe.
    fn touched(&mut self, kind: Kind) {
        let now = Instant::now();
        self.injected[kind as usize] = Some(now);
        if self.echo[kind as usize] == Echo::Unknown
            && self.probe.is_none()
            && self.idle().is_some_and(Idle::idle)
            && self
                .injected
                .iter()
                .flatten()
                .all(|at| *at == now || now.duration_since(*at) > PROBE)
        {
            self.probe = Some((kind, now));
        }
    }

    /// Wait, serving the loop; false when the command was cut short.
    fn wait(&mut self, duration: Duration) -> Result<bool> {
        let deadline = Instant::now() + duration;
        loop {
            if self.interrupt.is_some() {
                return Ok(false);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(true);
            }
            self.pump(Some(left))?;
        }
    }

    /// Move the pointer along a straight line, in the time the pace gives
    /// the distance; false when cut short on the way.
    fn glide(&mut self, to: (f64, f64)) -> Result<bool> {
        let to = (
            to.0.clamp(0.0, self.video.0.saturating_sub(1) as f64),
            to.1.clamp(0.0, self.video.1.saturating_sub(1) as f64),
        );
        (self.post)(FromHands::Pointer(to.0, to.1));
        // From an unknown place there is no line to follow.
        let from = self.pointer.unwrap_or(to);
        let distance = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
        let takes = self.pace.glide(distance * self.points);
        let steps = ((takes.as_secs_f64() / GLIDE_STEP.as_secs_f64()).ceil() as u32).max(1);
        for step in 1..=steps {
            // Ease out: fast start, soft landing.
            let t = 1.0 - (1.0 - step as f64 / steps as f64).powi(2);
            let at = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            self.touched(Kind::Pointer);
            self.input.pointer_to(at.0, at.1)?;
            self.pointer = Some(at);
            if self.trail.len() == TRAIL {
                self.trail.pop_front();
            }
            self.trail.push_back(at);
            if step < steps && !self.wait(GLIDE_STEP)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A click must not land on Skydive's own pills, and the guard does not
    /// guess: without the pills' places or the pointer's there is no click.
    fn guarded(&self) -> Result<()> {
        let guard = self
            .guard
            .as_ref()
            .ok_or_else(|| anyhow!("the places of Skydive's pills are not known yet"))?;
        let (x, y) = self.pointer.ok_or_else(|| {
            refused(
                POINTER_UNKNOWN,
                "the user moved the pointer and the stream does not show where",
            )
        })?;
        if guard.iter().any(|pill| pill.contains(x, y)) {
            return Err(refused(
                OWN_CONTROLS,
                "the pointer is on one of Skydive's own pills",
            ));
        }
        Ok(())
    }

    /// Let go of everything the model holds.
    fn release_all(&mut self) -> Result<()> {
        if self.button.is_none() && self.keys.is_empty() {
            return Ok(());
        }
        if let Some(button) = self.button.take() {
            self.touched(Kind::Pointer);
            self.input.button(button, false)?;
        }
        while let Some(keysym) = self.keys.pop() {
            self.touched(Kind::Keys);
            self.input.key(keysym, false)?;
        }
        Ok(())
    }

    fn act(&mut self, id: &Id, action: Action) -> Result<Outcome> {
        let cut = |whole: bool| {
            if whole {
                Outcome::Done
            } else {
                Outcome::Interrupted
            }
        };
        let held = self.button.is_some() || !self.keys.is_empty();
        match action {
            Action::Move { x, y } => {
                let to = (
                    x.from(self.pointer.map(|at| at.0))?,
                    y.from(self.pointer.map(|at| at.1))?,
                );
                return Ok(cut(self.glide(to)?));
            }
            Action::Click(button) => {
                self.guarded()?;
                (self.post)(FromHands::Clicked);
                self.touched(Kind::Pointer);
                self.input.button(button, true)?;
                // Released whatever happens during the wait.
                let whole = self.wait(self.pace.click_hold());
                self.touched(Kind::Pointer);
                self.input.button(button, false)?;
                whole?;
            }
            Action::Drag(button) => {
                self.guarded()?;
                (self.post)(FromHands::Clicked);
                self.touched(Kind::Pointer);
                self.input.button(button, true)?;
                self.button = Some(button);
            }
            Action::Press(keysym) => {
                self.touched(Kind::Keys);
                self.input.key(keysym, true)?;
                self.input.key(keysym, false)?;
            }
            Action::Hold(keysym) => {
                if !self.keys.contains(&keysym) {
                    self.touched(Kind::Keys);
                    self.input.key(keysym, true)?;
                    self.keys.push(keysym);
                }
            }
            Action::Release => self.release_all()?,
            // As on macOS: text is text, not a chord.
            Action::Text(_) if held => {
                return Err(refused(
                    "invalid_command",
                    "Use release before text when any keys or modifiers are held.",
                ));
            }
            Action::Text(text) => {
                self.touched(Kind::Keys);
                self.input.text(&text, self.pace.key_gap())?;
            }
            Action::Scroll { dx, dy } => {
                self.touched(Kind::Pointer);
                // Wayland and libei count down as positive.
                self.input.scroll(dx, -dy)?;
            }
            Action::Sleep(duration) => return Ok(cut(self.wait(duration)?)),
            Action::Review { .. } if held => {
                return Err(refused("invalid_command", "Use release before confirm."));
            }
            Action::Review { at, wait } => {
                if !self.glide(at)? {
                    return Ok(Outcome::Interrupted);
                }
                (self.post)(FromHands::Reviewing(id.clone(), wait));
                self.reviewing = true;
                let whole = self.wait(wait);
                self.reviewing = false;
                return match (whole?, self.interrupt) {
                    (true, _) => Ok(Outcome::Reviewed(ReviewEnd::Elapsed)),
                    (false, Some(Why::Continued)) => Ok(Outcome::Reviewed(ReviewEnd::Continued)),
                    (false, Some(Why::Cancelled)) => {
                        Err(refused(REVIEW_CANCELLED, "the model took the review back"))
                    }
                    (false, _) => Ok(Outcome::Interrupted),
                };
            }
            Action::Stop => {}
        }
        Ok(Outcome::Done)
    }

    /// Whether the user's input stands in the way of a command planned on
    /// the picture captured at `basis`: a picture from before the input is
    /// stale; without its time, the quiet period decides.
    fn blocked(&self, action: &Action, basis: Option<u64>) -> Option<Interruption> {
        if self.locked && !matches!(action, Action::Release | Action::Stop) {
            return Some(Interruption::Locked);
        }
        for scope in [Scope::Input, Scope::Pointer] {
            let Some(quiet) = self.quiet[scope as usize] else {
                continue;
            };
            if !scope.covers(action) {
                continue;
            }
            match basis {
                Some(captured) if captured < quiet.at_ms + FRESH_AFTER_MS => {
                    return Some(Interruption::StaleContext);
                }
                Some(_) => {}
                None if Instant::now() < quiet.until => {
                    return Some(Interruption::UserInput(scope));
                }
                None => {}
            }
        }
        None
    }

    /// One command, start to report. An error is the devices failing in a
    /// way the session cannot go on with; a refusal is the command's own
    /// result.
    fn perform(&mut self, id: Id, action: Action, basis: Option<u64>) -> Result<Report> {
        if let Some(why) = self.blocked(&action, basis) {
            return Ok(self.report(id, Status::Interrupted, None, Some(why)));
        }
        self.interrupt = None;
        self.running = Some(action.clone());
        let kind = format!("{action:?}");
        let (status, review) = match self.act(&id, action) {
            Ok(Outcome::Done) => (Status::Succeeded, None),
            Ok(Outcome::Reviewed(end)) => (Status::Succeeded, Some(end)),
            Ok(Outcome::Interrupted) => (Status::Interrupted, None),
            Err(err) => {
                let kind = kind.split([' ', '(', '{']).next().unwrap_or_default();
                eprintln!("skydive: {kind} failed: {err:#}");
                (Status::Failed(code_of(&err)), None)
            }
        };
        self.running = None;
        let why = match (status, self.interrupt) {
            (Status::Interrupted, Some(Why::Cut(why))) => Some(why),
            (Status::Interrupted, _) => Some(Interruption::UserInput(Scope::Input)),
            _ => None,
        };
        if status == Status::Interrupted {
            self.release_all()?;
        }
        self.interrupt = None;
        let keyboard = self.input.state();
        if keyboard != self.keyboard {
            self.keyboard = keyboard.clone();
            (self.post)(FromHands::Keys(keyboard));
        }
        Ok(self.report(id, status, review, why))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::desktop::describe::Typing;

    /// A backend that writes down what it was asked.
    struct Tape(Arc<Mutex<Vec<String>>>);

    impl Input for Tape {
        fn ready(&self) -> bool {
            true
        }
        fn keyboard(&self) -> Keyboard {
            Keyboard {
                layouts: None,
                typing: Typing::Fields,
            }
        }
        fn pointer_to(&mut self, x: f64, y: f64) -> Result<()> {
            self.0.lock().unwrap().push(format!("move {x:.0},{y:.0}"));
            Ok(())
        }
        fn button(&mut self, button: Button, pressed: bool) -> Result<()> {
            self.0.lock().unwrap().push(format!("{button:?} {pressed}"));
            Ok(())
        }
        fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("scroll {dx:.0},{dy:.0}"));
            Ok(())
        }
        fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()> {
            let name = xkbcommon::xkb::keysym_get_name(keysym);
            self.0.lock().unwrap().push(format!("{name} {pressed}"));
            Ok(())
        }
        fn text(&mut self, text: &str, _: Duration) -> Result<()> {
            self.0.lock().unwrap().push(format!("text {text}"));
            Ok(())
        }
        fn state(&self) -> KeyboardState {
            KeyboardState::default()
        }
        fn source(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
            None
        }
        fn dispatch(&mut self) -> Result<()> {
            Ok(())
        }
    }

    struct Bench {
        tape: Arc<Mutex<Vec<String>>>,
        posted: Arc<Mutex<Vec<String>>>,
        sender: Sender<ToHands>,
    }

    /// Hands on a tape, with a pointer that is fast enough not to wait.
    fn bench(test: impl FnOnce(&mut Thread, &Bench)) {
        let tape = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let (sender, messages) = channel();
        let log = posted.clone();
        let post = move |message: FromHands| {
            log.lock().unwrap().push(match message {
                FromHands::Done(report) => format!("{} {:?}", report.id, report.status),
                FromHands::User(seen) => format!("user {}", seen.scope.name()),
                FromHands::Learned(what) => format!("learned {what}"),
                FromHands::Keys(_) => "keys".into(),
                FromHands::Pointer(x, y) => format!("pointer {x:.0},{y:.0}"),
                FromHands::Clicked => "clicked".into(),
                FromHands::Reviewing(id, _) => format!("reviewing {id}"),
                FromHands::Ready(_) => "ready".into(),
                FromHands::Lost(why) => format!("lost {why}"),
            })
        };
        let mut thread = Thread::new(
            Box::new(Tape(tape.clone())),
            None,
            messages,
            &post,
            (1024, 640),
            1.0,
            Pace::Fast,
            false,
        )
        .unwrap();
        let bench = Bench {
            tape,
            posted,
            sender,
        };
        test(&mut thread, &bench);
    }

    fn to(x: f64, y: f64) -> Action {
        Action::Move {
            x: Coord::Absolute(x),
            y: Coord::Absolute(y),
        }
    }

    fn status(thread: &mut Thread, action: Action) -> Status {
        thread.perform("c".into(), action, None).unwrap().status
    }

    #[test]
    fn a_relative_move_needs_a_known_pointer() {
        assert_eq!(Coord::Absolute(5.0).from(None).unwrap(), 5.0);
        assert_eq!(Coord::Relative(-3.0).from(Some(10.0)).unwrap(), 7.0);
        let err = Coord::Relative(1.0).from(None).unwrap_err();
        assert_eq!(code_of(&err), POINTER_UNKNOWN);
    }

    #[test]
    fn no_click_without_the_places_of_the_pills() {
        bench(|thread, bench| {
            assert_eq!(status(thread, to(500.0, 300.0)), Status::Succeeded);
            assert_eq!(
                status(thread, Action::Click(Button::Left)),
                Status::Failed("execution_failed")
            );
            thread.guard = Some(vec![Rect {
                x: 400.0,
                y: 0.0,
                width: 200.0,
                height: 40.0,
            }]);
            assert_eq!(
                status(thread, Action::Click(Button::Left)),
                Status::Succeeded
            );
            assert_eq!(status(thread, to(500.0, 20.0)), Status::Succeeded);
            assert_eq!(
                status(thread, Action::Click(Button::Left)),
                Status::Failed(OWN_CONTROLS)
            );
            assert_eq!(
                status(thread, Action::Drag(Button::Left)),
                Status::Failed(OWN_CONTROLS)
            );
            assert_eq!(
                *bench.tape.lock().unwrap(),
                ["move 500,300", "Left true", "Left false", "move 500,20"]
            );
        });
    }

    #[test]
    fn the_users_hand_lets_go_of_everything_and_empties_the_queue() {
        bench(|thread, bench| {
            thread.guard = Some(Vec::new());
            status(thread, to(100.0, 100.0));
            status(thread, Action::Hold(Keysym::Control_L));
            status(thread, Action::Drag(Button::Left));
            assert_eq!(
                thread
                    .report("x".into(), Status::Succeeded, None, None)
                    .held,
                ["ctrl"]
            );
            bench.tape.lock().unwrap().clear();
            bench.posted.lock().unwrap().clear();

            thread
                .queue
                .push_back(("waiting".into(), Action::Click(Button::Left), None));
            // The stream shows the pointer far from where the hands put it.
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            assert_eq!(
                *bench.tape.lock().unwrap(),
                ["Left false", "Control_L false"]
            );
            assert_eq!(
                *bench.posted.lock().unwrap(),
                ["waiting Interrupted", "user pointer"]
            );
            assert_eq!(thread.pointer, Some((700.0, 500.0)));
            assert!(thread.keys.is_empty() && thread.button.is_none());
        });
    }

    #[test]
    fn a_pointer_the_user_took_and_nobody_shows_is_unknown() {
        bench(|thread, _| {
            thread.guard = Some(Vec::new());
            status(thread, to(100.0, 100.0));
            thread.user(Scope::Input, None).unwrap();
            thread.quiet = [None, None];
            assert_eq!(thread.pointer, None);
            assert_eq!(
                status(thread, Action::Click(Button::Left)),
                Status::Failed(POINTER_UNKNOWN)
            );
            // The model's own move makes it known again.
            status(thread, to(10.0, 10.0));
            assert_eq!(
                status(thread, Action::Click(Button::Left)),
                Status::Succeeded
            );
        });
    }

    #[test]
    fn the_cursor_where_the_hands_left_it_is_not_the_user() {
        bench(|thread, bench| {
            status(thread, to(300.0, 300.0));
            bench.posted.lock().unwrap().clear();
            thread.take(ToHands::CursorSeen(305.0, 298.0)).unwrap();
            // An old frame: the pointer where it was on the way.
            thread.take(ToHands::CursorSeen(300.0, 300.0)).unwrap();
            assert!(bench.posted.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn a_review_waits_in_sight_and_can_be_cut_short() {
        bench(|thread, bench| {
            let review = |wait| Action::Review {
                at: (200.0, 100.0),
                wait: Duration::from_millis(wait),
            };
            let report = thread.perform("r1".into(), review(20), None).unwrap();
            assert_eq!(
                (report.status, report.review),
                (Status::Succeeded, Some(ReviewEnd::Elapsed))
            );
            assert!(
                bench
                    .posted
                    .lock()
                    .unwrap()
                    .contains(&"reviewing r1".to_string())
            );

            // The model takes it back while it runs.
            bench.sender.send(ToHands::CancelReview).unwrap();
            let report = thread.perform("r2".into(), review(5000), None).unwrap();
            assert_eq!(report.status, Status::Failed("review_cancelled"));
            // With no review under way, taking one back touches nothing.
            bench.sender.send(ToHands::CancelReview).unwrap();
            assert_eq!(
                thread
                    .perform("s".into(), Action::Sleep(Duration::from_millis(20)), None)
                    .unwrap()
                    .status,
                Status::Succeeded
            );

            // The continue shortcut lets it go on.
            bench.sender.send(ToHands::ContinueReview).unwrap();
            let report = thread.perform("r4".into(), review(5000), None).unwrap();
            assert_eq!(report.review, Some(ReviewEnd::Continued));

            // The session's interrupt (the user took the composer).
            bench
                .sender
                .send(ToHands::Interrupt(Interruption::Steering))
                .unwrap();
            let report = thread.perform("r3".into(), review(5000), None).unwrap();
            assert_eq!(
                (report.status, report.why),
                (Status::Interrupted, Some(Interruption::Steering))
            );

            // Not with something held.
            status(thread, Action::Hold(Keysym::Shift_L));
            assert_eq!(
                status(thread, review(20)),
                Status::Failed("invalid_command")
            );
        });
    }

    #[test]
    fn the_pointer_scope_leaves_typing_alone_and_stale_pictures_wait() {
        bench(|thread, bench| {
            thread.guard = Some(Vec::new());
            status(thread, to(100.0, 100.0));
            thread
                .queue
                .push_back(("typing".into(), Action::Text("hi".into()), None));
            bench.posted.lock().unwrap().clear();
            thread.take(ToHands::CursorSeen(600.0, 400.0)).unwrap();
            // Nothing of the reply is the pointer's: it stays.
            assert_eq!(*bench.posted.lock().unwrap(), ["user pointer"]);
            assert_eq!(thread.queue.len(), 1);
            let seen = thread.quiet[Scope::Pointer as usize].unwrap().at_ms;
            // A click planned on a picture from before the user moved is
            // stale; one from after it runs.
            let mut click = |basis| {
                thread
                    .perform("k".into(), Action::Click(Button::Left), Some(basis))
                    .unwrap()
            };
            let stale = click(seen - 50);
            assert_eq!(
                (stale.status, stale.why),
                (Status::Interrupted, Some(Interruption::StaleContext))
            );
            assert_eq!(click(seen + 200).status, Status::Succeeded);
            // Keys were never the pointer's.
            assert_eq!(
                thread
                    .perform("t".into(), Action::Text("a".into()), Some(seen - 50))
                    .unwrap()
                    .status,
                Status::Succeeded
            );
        });
    }

    #[test]
    fn text_and_reviews_wait_for_a_release() {
        bench(|thread, _| {
            status(thread, Action::Hold(Keysym::Control_L));
            assert_eq!(
                status(thread, Action::Text("x".into())),
                Status::Failed("invalid_command")
            );
            status(thread, Action::Release);
            assert_eq!(status(thread, Action::Text("x".into())), Status::Succeeded);
        });
    }

    #[test]
    fn a_locked_screen_takes_nothing_but_letting_go() {
        bench(|thread, _| {
            thread.take(ToHands::Locked(true)).unwrap();
            let report = thread.perform("m".into(), to(5.0, 5.0), None).unwrap();
            assert_eq!(report.why, Some(Interruption::Locked));
            assert_eq!(status(thread, Action::Release), Status::Succeeded);
            thread.take(ToHands::Locked(false)).unwrap();
            assert_eq!(status(thread, to(5.0, 5.0)), Status::Succeeded);
        });
    }

    #[test]
    fn the_pace_moves_at_once_or_by_the_logarithm() {
        assert_eq!(Pace::Fast.glide(5000.0), Duration::ZERO);
        let balanced = Pace::Balanced.glide(600.0).as_secs_f64();
        assert!((balanced - 0.45 * 2f64.ln()).abs() < 1e-9);
        assert!(Pace::Deliberate.glide(600.0) > Pace::Balanced.glide(600.0));
        assert!(Pace::Balanced.glide(1800.0) < Pace::Balanced.glide(600.0) * 3);
    }

    #[test]
    fn a_scroll_turns_the_wheel_the_desktops_way() {
        bench(|thread, bench| {
            // Seen: {dy: -200} for "down", {dx: 100} for "right".
            status(
                thread,
                Action::Scroll {
                    dx: 100.0,
                    dy: -200.0,
                },
            );
            assert_eq!(*bench.tape.lock().unwrap(), ["scroll 100,200"]);
        });
    }
}
