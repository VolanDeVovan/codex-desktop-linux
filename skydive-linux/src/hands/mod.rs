//! The hands: one thread per session that owns the input devices and runs
//! the model's physical actions on them, one at a time.
//!
//! The session's executor decides what runs: it holds the queue, checks
//! batches, stale pictures and reviews, and sends one [`Action`] at a
//! time. The hands carry it out the way macOS does (its move timing and
//! curve, a 32 ms click, keys 0.25 ms apart, wheel pixels unscaled), refuse
//! what macOS refuses at run time, and answer each `Run` with exactly one
//! `Done` that holds macOS's outcome.
//!
//! Everything is in display points of the shared output, from its top-left
//! corner. The thread sits in one event loop over its command channel, its
//! Wayland connection (the idle notifier, and the virtual devices on that
//! route) and the libei socket. A glide or a pause is a wait in that same
//! loop, so the connections stay served and an interruption is seen
//! between steps.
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
//! Either is reported (`FromHands::User`), cuts short a running action the
//! scope covers (`interrupted/user_input`; a review `review_cancelled`) and
//! lets go of everything held. What runs after that is the executor's to
//! judge.

pub mod idle;

use std::collections::VecDeque;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use calloop::channel::{Channel, Event as ChannelEvent, Sender, channel};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, Mode, PostAction};
use wayland_client::Connection;

use crate::clock::{self, Seconds};
use crate::desktop::describe::Keyboard;
use crate::desktop::portal::Clipboard;
use crate::desktop::{Rect, Route, SharedOutput};
use crate::input::{self, Button, Input, KeyboardState, Keysym, failure_of, modifier_name};
use crate::session::wire::{Failure, Interruption, Outcome, ReviewEnd};
use idle::Idle;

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
/// Cursor travel, in points, that is not the hands' own.
const USER_MOVE: f64 = 12.0;
/// How many of its own pointer positions the hands remember. A frame
/// carries the position of the moment the picture last changed, which can
/// be seconds old.
const TRAIL: usize = 512;
/// macOS's step of a glide.
const GLIDE_STEP: Duration = Duration::from_millis(8);
/// macOS's click: the button stays down this long.
const CLICK_PRESS: Duration = Duration::from_millis(32);
/// macOS's move rates (points per second at the calibration distance) by
/// Mouse speed: deliberate, balanced. Above the fastest a move is instant.
const RATE_DELIBERATE: f64 = 2600.0;
const RATE_BALANCED: f64 = 5200.0;
/// The distance a move's time is calibrated at, in points, and the
/// logarithm that time grows by.
const GLIDE_UNIT: f64 = 100.0;
const GLIDE_SCALE: f64 = 600.0;

pub type Id = String;

/// A coordinate of a move, in display points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Coord {
    Absolute(f64),
    Relative(f64),
}

impl Coord {
    fn from(self, current: Option<f64>) -> Option<f64> {
        match (self, current) {
            (Coord::Absolute(to), _) => Some(to),
            (Coord::Relative(by), Some(current)) => Some(current + by),
            (Coord::Relative(_), None) => None,
        }
    }
}

/// The "Mouse speed" setting: how fast the pointer travels. Nothing else
/// depends on it, as on macOS.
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

    /// How long a move over `points` desktop points takes: macOS's
    /// `600·ln(1 + d/100)/ln 7/rate` seconds; instant when fast.
    pub fn glide(self, points: f64) -> Duration {
        let rate = match self {
            Pace::Fast => return Duration::ZERO,
            Pace::Balanced => RATE_BALANCED,
            Pace::Deliberate => RATE_DELIBERATE,
        };
        let seconds = GLIDE_SCALE * (points.max(0.0) / GLIDE_UNIT).ln_1p() / 7f64.ln() / rate;
        Duration::from_secs_f64(seconds)
    }
}

/// macOS's curve of an ordinary move: quick start, soft landing, exactly
/// 0 and 1 at the ends.
pub fn ease(p: f64) -> f64 {
    let p = p.clamp(0.0, 1.0);
    (1.0 - (1.0 + 7.0 * p) * (-7.0 * p).exp()) / 0.992_704_94
}

/// One physical action of the model's, in display points.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Move {
        x: Coord,
        y: Coord,
    },
    /// At the pointer.
    Click(Button),
    /// Press a button at the pointer and keep it down until `Release`.
    Drag(Button),
    Press(Keysym),
    Hold(Keysym),
    Release,
    Text(String),
    /// The model's wheel pixels, its profile's way (positive is up and
    /// right), posted unscaled as logical pixels.
    Scroll {
        dx: i32,
        dy: i32,
    },
    Sleep(Duration),
    /// Until this time of the session clock.
    Wait(Seconds),
    /// A risky action is coming: glide there and count down in the user's
    /// sight. The model makes the action itself afterwards.
    Review {
        at: (f64, f64),
        wait: Duration,
    },
}

impl Action {
    fn name(&self) -> &'static str {
        match self {
            Action::Move { .. } => "move",
            Action::Click(_) => "click",
            Action::Drag(_) => "drag",
            Action::Press(_) => "press",
            Action::Hold(_) => "hold",
            Action::Release => "release",
            Action::Text(_) => "text",
            Action::Scroll { .. } => "scroll",
            Action::Sleep(_) => "sleep",
            Action::Wait(_) => "wait",
            Action::Review { .. } => "confirm",
        }
    }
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
            Scope::Input => !matches!(action, Action::Release),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Scope::Pointer => "pointer",
            Scope::Input => "input",
        }
    }
}

pub enum ToHands {
    /// Run this action. The hands answer it with one `Done`.
    Run(Id, Action),
    /// Cut the running action short as the user's input and let go of
    /// everything (the user took the composer, the session ends).
    Interrupt,
    /// The model takes its review back.
    CancelReview,
    /// The user lets the review go on (the continue shortcut; Tab on
    /// macOS).
    ContinueReview,
    /// Skydive's own pills, in points of the shared output. Until the
    /// first of these no click is made.
    Guard(Vec<Rect>),
    Pace(Pace),
    /// Where a frame of the stream shows the pointer, in points.
    CursorSeen(f64, f64),
    /// The screen is locked or the system sleeps: nothing but letting go.
    Locked(bool),
}

pub enum FromHands {
    /// The devices take input.
    Ready(Keyboard),
    /// The action ended. `held` is what is still held down, by the
    /// server's names.
    Done {
        id: Id,
        outcome: Outcome,
        held: Vec<&'static str>,
    },
    /// The pointer is on its way to this point.
    Pointer(f64, f64),
    Clicked,
    /// The review of this action began and runs this long.
    Reviewing(Id, Duration),
    /// The user's hand is on the machine.
    User {
        scope: Scope,
        /// Where the stream showed the pointer, in points.
        seen: Option<(f64, f64)>,
        /// The running action was cut and everything held let go.
        cut: bool,
        at: Seconds,
        unix_ms: u64,
    },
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

/// What the loop's sources leave for the thread to act on.
#[derive(Default)]
struct Inbox {
    messages: Vec<ToHands>,
    closed: bool,
    readable: bool,
}

/// Why the running action is being cut short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The user's hand, the composer, the lock, the end.
    User,
    /// The model took its review back.
    Cancelled,
    /// The user let the review go on.
    Continued,
}

/// How an action came out, before it is a wire outcome.
enum Ended {
    Done,
    Reviewed(ReviewEnd),
    Cut,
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

/// An action refused before it touched anything, and why (for the log).
struct Refused(Failure, String);

fn invalid(why: impl Into<String>) -> Refused {
    Refused(Failure::InvalidCommand, why.into())
}

struct Thread<'a> {
    event_loop: EventLoop<'static, Inbox>,
    inbox: Inbox,
    /// None only where there is no compositor: in this file's tests.
    seat: Option<Seat>,
    input: Box<dyn Input>,
    post: &'a dyn Fn(FromHands),
    /// The shared output's size, in points.
    bounds: (f64, f64),
    pace: Pace,
    sees_pointer: bool,
    /// Where the pointer is, in points, when that is known.
    pointer: Option<(f64, f64)>,
    /// Where the hands put it lately.
    trail: VecDeque<(f64, f64)>,
    guard: Option<Vec<Rect>>,
    /// Keys held by `Hold`, in the order they went down.
    keys: Vec<Keysym>,
    /// The button `Drag` holds.
    button: Option<Button>,
    /// The action asked for and not begun yet.
    next: Option<(Id, Action)>,
    /// The action that runs.
    running: Option<Action>,
    /// Set while an action runs, for its next wait to see.
    cut: Option<Cut>,
    /// The running action is a review.
    reviewing: bool,
    /// Input the notifier saw during a review, not judged yet.
    review_input: Option<Instant>,
    /// When the hands last gave the desktop input of each kind.
    injected: [Option<Instant>; 2],
    echo: [Echo; 2],
    /// A first event of a kind on an idle seat, waiting to wake it.
    probe: Option<(Kind, Instant)>,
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
            Route::Wlr => Box::new(input::wlr::Wlr::open(&connection, &setup.shared)?),
            Route::Portal => Box::new(input::ei::Ei::open(
                setup.eis.context("the portal gave no libei socket")?,
                setup.clipboard,
                &setup.shared,
            )?),
        };
        let bounds = (setup.shared.logical.width, setup.shared.logical.height);
        let mut thread = Thread::new(
            input,
            Some(Seat { connection, idle }),
            messages,
            post,
            bounds,
            setup.pace,
            setup.sees_pointer,
        )?;
        let result = thread.serve();
        // Whatever the model still holds must not stay down.
        let _ = thread.release_all();
        result
    }

    fn new(
        input: Box<dyn Input>,
        seat: Option<Seat>,
        messages: Channel<ToHands>,
        post: &'a dyn Fn(FromHands),
        bounds: (f64, f64),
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
            bounds,
            pace,
            sees_pointer,
            pointer: None,
            trail: VecDeque::new(),
            guard: None,
            keys: Vec::new(),
            button: None,
            next: None,
            running: None,
            cut: None,
            reviewing: false,
            review_input: None,
            injected: [None, None],
            echo: [Echo::Unknown, Echo::Unknown],
            probe: None,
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
            if let Some((id, action)) = self.next.take() {
                let (outcome, held) = self.perform(&id, action)?;
                (self.post)(FromHands::Done { id, outcome, held });
            }
            if self.inbox.closed {
                return Ok(());
            }
            if self.next.is_none() {
                self.pump(None)?;
            }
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
        if self.inbox.closed && self.running.is_some() {
            self.cut = Some(Cut::User);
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
            ToHands::Run(id, action) => {
                if self.running.is_some() || self.next.is_some() {
                    // The executor sends one at a time; a second one is
                    // its mistake, answered at once and not run.
                    eprintln!("skydive: hands: {} came while another ran", action.name());
                    (self.post)(FromHands::Done {
                        id,
                        outcome: Outcome::Failed(Failure::ExecutionFailed),
                        held: self.held(),
                    });
                } else {
                    self.next = Some((id, action));
                }
            }
            ToHands::Interrupt => {
                if self.running.is_some() {
                    self.cut = Some(Cut::User);
                }
                self.release_all()?;
            }
            ToHands::CancelReview => {
                if self.reviewing {
                    self.cut = Some(Cut::Cancelled);
                }
            }
            ToHands::ContinueReview => {
                if self.reviewing {
                    self.cut = Some(Cut::Continued);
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
                    if self.running.is_some() {
                        self.cut = Some(Cut::User);
                    }
                    self.release_all()?;
                }
            }
        }
        Ok(())
    }

    /// The user's hand is on the machine. A running action the scope
    /// covers is cut short and everything held let go; a button held is
    /// let go in any case.
    fn user(&mut self, scope: Scope, seen: Option<(f64, f64)>) -> Result<()> {
        let at = Seconds::now();
        let unix_ms = clock::unix_ms_now();
        self.trail.clear();
        self.pointer = match seen {
            Some(at) => Some(at),
            // The stream will say where it went; without that, nobody knows.
            None if self.sees_pointer => self.pointer,
            None => None,
        };
        let cut = self
            .running
            .as_ref()
            .is_some_and(|action| scope.covers(action));
        if cut {
            self.cut = Some(Cut::User);
            self.release_all()?;
        } else if let Some(button) = self.button.take() {
            self.touched(Kind::Pointer);
            self.input.button(button, false)?;
        }
        if cut
            || self
                .reported
                .is_none_or(|at| at.elapsed() >= REPORT_EVERY / 2)
        {
            self.reported = Some(Instant::now());
            (self.post)(FromHands::User {
                scope,
                seen,
                cut,
                at,
                unix_ms,
            });
        }
        Ok(())
    }

    /// The modifiers held, by the server's names.
    fn held(&self) -> Vec<&'static str> {
        let mut held: Vec<&'static str> = Vec::new();
        for name in self.keys.iter().filter_map(|keysym| modifier_name(*keysym)) {
            if !held.contains(&name) {
                held.push(name);
            }
        }
        held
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

    /// Wait, serving the loop, until `deadline`; false when the action was
    /// cut short.
    fn wait_until(&mut self, deadline: Instant) -> Result<bool> {
        loop {
            if self.cut.is_some() {
                return Ok(false);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(true);
            }
            self.pump(Some(left))?;
        }
    }

    fn wait(&mut self, duration: Duration) -> Result<bool> {
        self.wait_until(Instant::now() + duration)
    }

    fn pointer_to(&mut self, at: (f64, f64)) -> Result<()> {
        self.touched(Kind::Pointer);
        self.input.pointer_to(at.0, at.1)?;
        self.pointer = Some(at);
        if self.trail.len() == TRAIL {
            self.trail.pop_front();
        }
        self.trail.push_back(at);
        Ok(())
    }

    /// Move the pointer along a straight line in macOS's time and curve;
    /// false when cut short on the way.
    fn glide(&mut self, to: (f64, f64)) -> Result<bool> {
        let to = (
            to.0.clamp(0.0, (self.bounds.0 - 1.0).max(0.0)),
            to.1.clamp(0.0, (self.bounds.1 - 1.0).max(0.0)),
        );
        (self.post)(FromHands::Pointer(to.0, to.1));
        // From an unknown place there is no line to follow.
        let from = self.pointer.unwrap_or(to);
        let distance = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
        let takes = self.pace.glide(distance);
        let start = Instant::now();
        let steps = (takes.as_secs_f64() / GLIDE_STEP.as_secs_f64()).ceil() as u32;
        for step in 1..=steps {
            let t = ease(step as f64 / steps as f64);
            self.pointer_to((from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t))?;
            if step < steps && !self.wait_until(start + GLIDE_STEP * step)? {
                return Ok(false);
            }
        }
        if steps == 0 {
            self.pointer_to(to)?;
        }
        Ok(true)
    }

    /// A click must not land on Skydive's own pills, and the guard does not
    /// guess: without the pills' places or the pointer's there is no click.
    fn guarded(&self) -> Result<(), Refused> {
        let Some(guard) = self.guard.as_ref() else {
            return Err(Refused(
                Failure::ExecutionFailed,
                "the places of Skydive's pills are not known yet".into(),
            ));
        };
        let Some((x, y)) = self.pointer else {
            return Err(invalid(
                "pointer unknown: the user moved the pointer and the stream does not show where",
            ));
        };
        if guard.iter().any(|pill| pill.contains(x, y)) {
            return Err(invalid(
                "own controls: the pointer is on one of Skydive's own pills",
            ));
        }
        Ok(())
    }

    /// Let go of everything the model holds.
    fn release_all(&mut self) -> Result<()> {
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

    /// What macOS refuses before an action runs.
    fn check_action(&self, action: &Action) -> Result<(), Refused> {
        let held = self.button.is_some() || !self.keys.is_empty();
        let key_name = |keysym: &Keysym| xkbcommon::xkb::keysym_get_name(*keysym);
        match action {
            Action::Move { x, y } => {
                let known = self.pointer;
                if x.from(known.map(|at| at.0)).is_none() || y.from(known.map(|at| at.1)).is_none()
                {
                    return Err(invalid(
                        "pointer unknown: a relative move from an unknown pointer position",
                    ));
                }
            }
            Action::Click(_) | Action::Drag(_) if self.button.is_some() => {
                return Err(invalid("Mouse button is already held."));
            }
            Action::Click(_) | Action::Drag(_) => self.guarded()?,
            Action::Press(keysym) | Action::Hold(keysym) if self.keys.contains(keysym) => {
                return Err(invalid(format!(
                    "Key {} is already held. Use release before tapping it.",
                    key_name(keysym)
                )));
            }
            Action::Text(_) if held => {
                return Err(invalid(
                    "Use release before text when any keys or modifiers are held.",
                ));
            }
            Action::Review { .. } if held => {
                return Err(invalid("Use release before confirm."));
            }
            _ => {}
        }
        Ok(())
    }

    fn act(&mut self, id: &Id, action: &Action) -> Result<Ended> {
        let whole = |done: bool| if done { Ended::Done } else { Ended::Cut };
        match action {
            Action::Move { x, y } => {
                let to = (
                    x.from(self.pointer.map(|at| at.0)).unwrap_or_default(),
                    y.from(self.pointer.map(|at| at.1)).unwrap_or_default(),
                );
                return Ok(whole(self.glide(to)?));
            }
            Action::Click(button) => {
                (self.post)(FromHands::Clicked);
                self.touched(Kind::Pointer);
                self.input.button(*button, true)?;
                // Released whatever happens during the press.
                let pressed = self.wait(CLICK_PRESS);
                self.touched(Kind::Pointer);
                self.input.button(*button, false)?;
                return Ok(whole(pressed?));
            }
            Action::Drag(button) => {
                (self.post)(FromHands::Clicked);
                self.touched(Kind::Pointer);
                self.input.button(*button, true)?;
                self.button = Some(*button);
            }
            Action::Press(keysym) => {
                self.touched(Kind::Keys);
                self.input.key(*keysym, true)?;
                self.input.key(*keysym, false)?;
            }
            Action::Hold(keysym) => {
                self.touched(Kind::Keys);
                self.input.key(*keysym, true)?;
                self.keys.push(*keysym);
            }
            Action::Release => self.release_all()?,
            Action::Text(text) => {
                self.touched(Kind::Keys);
                self.input.text(text)?;
            }
            Action::Scroll { dx, dy } => {
                self.touched(Kind::Pointer);
                // The profile's wheel is positive up and right; Wayland
                // and libei count down and right.
                self.input.scroll(*dx as f64, -(*dy as f64))?;
            }
            Action::Sleep(duration) => return Ok(whole(self.wait(*duration)?)),
            Action::Wait(at) => return Ok(whole(self.wait_until(at.instant())?)),
            Action::Review { at, wait } => {
                if !self.glide(*at)? {
                    return Ok(Ended::Cut);
                }
                (self.post)(FromHands::Reviewing(id.clone(), *wait));
                self.reviewing = true;
                let elapsed = self.wait(*wait);
                self.reviewing = false;
                self.review_input = None;
                return Ok(match (elapsed?, self.cut) {
                    (true, _) => Ended::Reviewed(ReviewEnd::Elapsed),
                    (false, Some(Cut::Continued)) => Ended::Reviewed(ReviewEnd::Continued),
                    (false, _) => Ended::Cut,
                });
            }
        }
        Ok(Ended::Done)
    }

    /// One action, start to outcome. An error is the devices failing in a
    /// way the session cannot go on with; a refusal or a backend's failure
    /// of one action is the action's own outcome.
    fn perform(&mut self, id: &Id, action: Action) -> Result<(Outcome, Vec<&'static str>)> {
        let name = action.name();
        let review = matches!(action, Action::Review { .. });
        let cut_outcome = || {
            Outcome::Interrupted(if review {
                Interruption::ReviewCancelled
            } else {
                Interruption::UserInput
            })
        };
        if self.locked && !matches!(action, Action::Release) {
            eprintln!("skydive: {name} skipped: the screen is locked");
            return Ok((cut_outcome(), self.held()));
        }
        if let Err(Refused(failure, why)) = self.check_action(&action) {
            eprintln!("skydive: {name} refused: {why}");
            return Ok((Outcome::Failed(failure), self.held()));
        }
        let at = Seconds::now();
        self.cut = None;
        self.running = Some(action.clone());
        let ended = self.act(id, &action);
        self.running = None;
        let outcome = match ended {
            Ok(Ended::Done) => Outcome::Succeeded { at, review: None },
            Ok(Ended::Reviewed(end)) => Outcome::Succeeded {
                at,
                review: Some(end),
            },
            Ok(Ended::Cut) => cut_outcome(),
            Err(err) => {
                eprintln!("skydive: {name} failed: {err:#}");
                Outcome::Failed(failure_of(&err))
            }
        };
        if matches!(outcome, Outcome::Interrupted(_)) {
            self.release_all()?;
        }
        self.cut = None;
        let keyboard = self.input.state();
        if keyboard != self.keyboard {
            self.keyboard = keyboard.clone();
            (self.post)(FromHands::Keys(keyboard));
        }
        Ok((outcome, self.held()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::desktop::describe::Typing;
    use crate::input::{Refusal, refused};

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
        fn text(&mut self, text: &str) -> Result<()> {
            if text.contains('✓') {
                return Err(refused(Refusal::Untypeable, "no ✓ here"));
            }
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

    /// Hands on a tape, on a 1440×900 output, with a pointer fast enough
    /// not to wait.
    fn bench(test: impl FnOnce(&mut Thread, &Bench)) {
        let tape = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let (sender, messages) = channel();
        let log = posted.clone();
        let post = move |message: FromHands| {
            log.lock().unwrap().push(match message {
                FromHands::Done { id, outcome, .. } => format!("{id} {outcome:?}"),
                FromHands::User { scope, cut, .. } => format!("user {} {cut}", scope.name()),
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
            (1440.0, 900.0),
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

    fn outcome(thread: &mut Thread, action: Action) -> Outcome {
        thread.perform(&"c".to_string(), action).unwrap().0
    }

    fn succeeded(outcome: Outcome) -> bool {
        matches!(outcome, Outcome::Succeeded { review: None, .. })
    }

    const INVALID: Outcome = Outcome::Failed(Failure::InvalidCommand);

    #[test]
    fn moves_take_macos_time_on_macos_curve() {
        assert_eq!(Pace::Fast.glide(5000.0), Duration::ZERO);
        // 600 points: ln(7)/ln(7)·600/rate.
        let balanced = Pace::Balanced.glide(600.0).as_secs_f64();
        assert!((balanced - 600.0 / 5200.0).abs() < 1e-9, "{balanced}");
        let deliberate = Pace::Deliberate.glide(600.0).as_secs_f64();
        assert!((deliberate - 600.0 / 2600.0).abs() < 1e-9);
        assert_eq!(Pace::Balanced.glide(0.0), Duration::ZERO);
        assert!(ease(0.0).abs() < 1e-12);
        assert!((ease(1.0) - 1.0).abs() < 1e-7);
        assert!(ease(0.25) > 0.5, "fast start: {}", ease(0.25));
        assert!((0..100).all(|i| ease(i as f64 / 100.0) <= ease((i + 1) as f64 / 100.0)));
    }

    #[test]
    fn a_glide_steps_every_8_ms_and_lands_on_the_target() {
        bench(|thread, bench| {
            thread.pace = Pace::Balanced;
            thread.pointer = Some((0.0, 0.0));
            let start = Instant::now();
            assert!(succeeded(outcome(thread, to(600.0, 0.0))));
            let took = start.elapsed();
            let tape = bench.tape.lock().unwrap();
            // 115 ms in 8 ms steps.
            assert_eq!(tape.len(), 15, "{tape:?}");
            assert_eq!(tape.last().unwrap(), "move 600,0");
            assert!(took >= Duration::from_millis(110), "{took:?}");
        });
    }

    #[test]
    fn a_click_holds_the_button_32_ms_at_the_pointer() {
        bench(|thread, bench| {
            thread.guard = Some(Vec::new());
            outcome(thread, to(500.0, 300.0));
            let start = Instant::now();
            assert!(succeeded(outcome(thread, Action::Click(Button::Left))));
            assert!(start.elapsed() >= CLICK_PRESS);
            // A double click is two clicks.
            assert!(succeeded(outcome(thread, Action::Click(Button::Left))));
            assert_eq!(
                *bench.tape.lock().unwrap(),
                [
                    "move 500,300",
                    "Left true",
                    "Left false",
                    "Left true",
                    "Left false"
                ]
            );
        });
    }

    #[test]
    fn no_click_without_the_places_of_the_pills_or_on_them() {
        bench(|thread, bench| {
            outcome(thread, to(500.0, 300.0));
            assert_eq!(
                outcome(thread, Action::Click(Button::Left)),
                Outcome::Failed(Failure::ExecutionFailed)
            );
            thread.guard = Some(vec![Rect {
                x: 400.0,
                y: 0.0,
                width: 200.0,
                height: 40.0,
            }]);
            outcome(thread, to(500.0, 20.0));
            assert_eq!(outcome(thread, Action::Click(Button::Left)), INVALID);
            assert_eq!(outcome(thread, Action::Drag(Button::Left)), INVALID);
            assert_eq!(*bench.tape.lock().unwrap(), ["move 500,300", "move 500,20"]);
        });
    }

    #[test]
    fn what_macos_refuses_at_run_time_is_refused() {
        bench(|thread, _| {
            thread.guard = Some(Vec::new());
            // A relative move from nowhere.
            let relative = Action::Move {
                x: Coord::Relative(5.0),
                y: Coord::Relative(0.0),
            };
            assert_eq!(outcome(thread, relative.clone()), INVALID);
            outcome(thread, to(100.0, 100.0));
            assert!(succeeded(outcome(thread, relative)));
            assert_eq!(thread.pointer, Some((105.0, 100.0)));
            // A held key pressed again; text and a review while held.
            assert!(succeeded(outcome(thread, Action::Hold(Keysym::Control_L))));
            assert_eq!(outcome(thread, Action::Press(Keysym::Control_L)), INVALID);
            assert_eq!(outcome(thread, Action::Hold(Keysym::Control_L)), INVALID);
            assert_eq!(outcome(thread, Action::Text("x".into())), INVALID);
            let review = Action::Review {
                at: (10.0, 10.0),
                wait: Duration::from_millis(5),
            };
            assert_eq!(outcome(thread, review), INVALID);
            assert_eq!(
                thread.perform(&"c".to_string(), Action::Release).unwrap().1,
                Vec::<&str>::new()
            );
            assert!(succeeded(outcome(thread, Action::Text("x".into()))));
            // A button held by a drag.
            assert!(succeeded(outcome(thread, Action::Drag(Button::Left))));
            assert_eq!(outcome(thread, Action::Click(Button::Left)), INVALID);
            assert_eq!(outcome(thread, Action::Drag(Button::Right)), INVALID);
            outcome(thread, Action::Release);
            // Text the route cannot type.
            assert_eq!(
                outcome(thread, Action::Text("✓".into())),
                Outcome::Failed(Failure::ExecutionFailed)
            );
        });
    }

    #[test]
    fn held_modifiers_go_by_macos_names() {
        bench(|thread, _| {
            outcome(thread, Action::Hold(Keysym::Super_L));
            outcome(thread, Action::Hold(Keysym::Alt_R));
            outcome(thread, Action::Hold(Keysym::a));
            let (_, held) = thread
                .perform(&"c".to_string(), Action::Hold(Keysym::Shift_L))
                .unwrap();
            assert_eq!(held, ["cmd", "right_option", "shift"]);
        });
    }

    #[test]
    fn the_start_of_an_action_is_its_timestamp() {
        bench(|thread, _| {
            let before = Seconds::now();
            let Outcome::Succeeded { at, .. } =
                outcome(thread, Action::Sleep(Duration::from_millis(30)))
            else {
                panic!()
            };
            assert!(at.0 >= before.0 && at.0 - before.0 < 0.02);
            let until = Seconds(Seconds::now().0 + 0.03);
            let start = Instant::now();
            assert!(succeeded(outcome(thread, Action::Wait(until))));
            assert!(start.elapsed() >= Duration::from_millis(25));
        });
    }

    #[test]
    fn the_users_hand_cuts_the_action_and_lets_go_of_everything() {
        bench(|thread, bench| {
            thread.guard = Some(Vec::new());
            outcome(thread, to(100.0, 100.0));
            outcome(thread, Action::Hold(Keysym::Control_L));
            outcome(thread, Action::Drag(Button::Left));
            bench.tape.lock().unwrap().clear();
            bench.posted.lock().unwrap().clear();
            // The stream shows the pointer far from where the hands put it
            // while a move runs.
            thread.running = Some(to(300.0, 300.0));
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            thread.running = None;
            assert_eq!(thread.cut, Some(Cut::User));
            assert_eq!(
                *bench.tape.lock().unwrap(),
                ["Left false", "Control_L false"]
            );
            assert_eq!(*bench.posted.lock().unwrap(), ["user pointer true"]);
            assert_eq!(thread.pointer, Some((700.0, 500.0)));
            assert!(thread.keys.is_empty() && thread.button.is_none());
        });
    }

    #[test]
    fn a_cut_action_is_interrupted_by_user_input() {
        bench(|thread, bench| {
            bench.sender.send(ToHands::Interrupt).unwrap();
            assert_eq!(
                outcome(thread, Action::Sleep(Duration::from_secs(5))),
                Outcome::Interrupted(Interruption::UserInput)
            );
            // The pointer scope leaves typing and sleeping alone.
            thread.pointer = Some((10.0, 10.0));
            thread.running = Some(Action::Sleep(Duration::from_secs(1)));
            thread.take(ToHands::CursorSeen(600.0, 400.0)).unwrap();
            thread.running = None;
            assert_eq!(thread.cut, None);
        });
    }

    #[test]
    fn a_pointer_the_user_took_and_nobody_shows_is_unknown() {
        bench(|thread, _| {
            thread.guard = Some(Vec::new());
            outcome(thread, to(100.0, 100.0));
            thread.user(Scope::Input, None).unwrap();
            assert_eq!(thread.pointer, None);
            assert_eq!(outcome(thread, Action::Click(Button::Left)), INVALID);
            // The model's own move makes it known again.
            outcome(thread, to(10.0, 10.0));
            assert!(succeeded(outcome(thread, Action::Click(Button::Left))));
        });
    }

    #[test]
    fn the_cursor_where_the_hands_left_it_is_not_the_user() {
        bench(|thread, bench| {
            outcome(thread, to(300.0, 300.0));
            bench.posted.lock().unwrap().clear();
            thread.take(ToHands::CursorSeen(305.0, 298.0)).unwrap();
            thread.take(ToHands::CursorSeen(300.0, 300.0)).unwrap();
            assert!(bench.posted.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn a_review_elapses_continues_or_is_cancelled() {
        bench(|thread, bench| {
            let review = |wait| Action::Review {
                at: (200.0, 100.0),
                wait: Duration::from_millis(wait),
            };
            assert!(matches!(
                outcome(thread, review(20)),
                Outcome::Succeeded {
                    review: Some(ReviewEnd::Elapsed),
                    ..
                }
            ));
            assert!(
                bench
                    .posted
                    .lock()
                    .unwrap()
                    .contains(&"reviewing c".to_string())
            );
            bench.sender.send(ToHands::ContinueReview).unwrap();
            assert!(matches!(
                outcome(thread, review(5000)),
                Outcome::Succeeded {
                    review: Some(ReviewEnd::Continued),
                    ..
                }
            ));
            bench.sender.send(ToHands::CancelReview).unwrap();
            assert_eq!(
                outcome(thread, review(5000)),
                Outcome::Interrupted(Interruption::ReviewCancelled)
            );
            // The user's hand during a review cancels it too.
            bench.sender.send(ToHands::Interrupt).unwrap();
            assert_eq!(
                outcome(thread, review(5000)),
                Outcome::Interrupted(Interruption::ReviewCancelled)
            );
            // With no review under way, taking one back touches nothing.
            bench.sender.send(ToHands::CancelReview).unwrap();
            assert!(succeeded(outcome(
                thread,
                Action::Sleep(Duration::from_millis(20))
            )));
        });
    }

    #[test]
    fn a_scroll_is_the_wheel_unscaled_the_desktops_way_round() {
        bench(|thread, bench| {
            // The model's {dy: -200} is down, {dx: 100} right.
            outcome(thread, Action::Scroll { dx: 100, dy: -200 });
            assert_eq!(*bench.tape.lock().unwrap(), ["scroll 100,200"]);
        });
    }

    #[test]
    fn a_locked_screen_takes_nothing_but_letting_go() {
        bench(|thread, _| {
            thread.take(ToHands::Locked(true)).unwrap();
            assert_eq!(
                outcome(thread, to(5.0, 5.0)),
                Outcome::Interrupted(Interruption::UserInput)
            );
            assert!(succeeded(outcome(thread, Action::Release)));
            thread.take(ToHands::Locked(false)).unwrap();
            assert!(succeeded(outcome(thread, to(5.0, 5.0))));
        });
    }

    #[test]
    fn a_second_run_while_one_runs_is_answered_and_not_run() {
        bench(|thread, bench| {
            thread.running = Some(Action::Sleep(Duration::from_secs(1)));
            thread
                .take(ToHands::Run("late".into(), Action::Release))
                .unwrap();
            assert!(thread.next.is_none());
            assert_eq!(
                *bench.posted.lock().unwrap(),
                ["late Failed(ExecutionFailed)"]
            );
        });
    }
}
