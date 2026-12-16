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
//! loop, so the connections stay served and a change of control is seen
//! between steps.
//!
//! **The user's hand.** The witness reports what it sees of the user
//! (`FromHands::Evidence`); the session's arbiter (`crate::takeover`)
//! decides who has the devices and tells the hands a [`Mode`]:
//!
//! - `Act`: the model's actions run.
//! - `Freeze`: a glide stops where it is and nothing new starts; sleeps,
//!   waits and a click's press keep their clock. On `Act` again the glide
//!   goes on to its target.
//! - `Off`: what runs or waits to run is cut if the scope covers it
//!   (`interrupted/user_input`; a review `review_cancelled`), and
//!   everything held is let go.
//!
//! Evidence is posted before the `Done` of the action it came during, so
//! the session decides on it before it sends the next action.

pub mod idle;
mod witness;

use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use calloop::channel::{Channel, Event as ChannelEvent, Sender, channel};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, PostAction};
use wayland_client::Connection;

use crate::clock::Seconds;
use crate::desktop::describe::Keyboard;
use crate::desktop::portal::Clipboard;
use crate::desktop::{Rect, Route, SharedOutput};
use crate::input::{self, Button, Input, KeyboardState, Keysym, failure_of, modifier_name};
use crate::server::wire::{Failure, Interruption, Outcome, ReviewEnd};
use crate::takeover::{Decision, Evidence, Mode, SeatWitness, Uses};
use idle::Idle;
use witness::{Kind, Look, Witness};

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
/// A pointer this close to a review's target after the user continued it
/// needs no glide back.
const ON_TARGET: f64 = 1.0;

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

    /// What of the desktop it uses, as a takeover's scope sees it.
    pub fn uses(&self) -> Uses {
        match self {
            Action::Move { .. }
            | Action::Click(_)
            | Action::Drag(_)
            | Action::Scroll { .. }
            | Action::Review { .. } => Uses::Pointer,
            Action::Press(_) | Action::Hold(_) | Action::Text(_) => Uses::Keys,
            Action::Sleep(_) | Action::Wait(_) => Uses::Time,
            Action::Release => Uses::Nothing,
        }
    }
}

pub enum ToHands {
    /// Run this action. The hands answer it with one `Done`.
    Run(Id, Action),
    /// Who has the devices, as the session's arbiter decided.
    Mode(Mode),
    /// What becomes of the review under way.
    Review(Decision),
    /// Cut what runs or waits to run and let go of everything held,
    /// whoever has the devices: the display changed, the connection was
    /// lost, the session ends.
    Abort,
    /// Skydive's own pills, in points of the shared output. Until the
    /// first of these no click is made.
    Guard(Vec<Rect>),
    Pace(Pace),
    /// Where a frame of the stream shows the pointer, in points.
    CursorSeen(f64, f64),
}

pub enum FromHands {
    /// The devices take input; the idle notifier can tell this much.
    Ready {
        keyboard: Keyboard,
        seat: SeatWitness,
    },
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
    /// The review of this action began and counts down this long.
    Reviewing(Id, Duration),
    /// Somebody else's hand, as a witness saw it.
    Evidence(Evidence),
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
    /// Cursor travel, in points, that is not the hands' own.
    pub user_move: f64,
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

#[cfg(test)]
impl Hands {
    /// Hands without a thread or devices, for the session's tests: what the
    /// session tells them is read back from the channel.
    pub(crate) fn fake() -> (Self, Channel<ToHands>) {
        let (sender, messages) = channel();
        let hands = Self {
            sender: Some(sender),
            thread: None,
        };
        (hands, messages)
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
}

/// Why the running action is being cut short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The devices are the user's, or the session ends.
    User,
    /// The review was called off.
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

/// The review under way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Countdown {
    Counting,
    /// The user's hand came: it waits for their decision.
    Frozen,
}

/// An action refused before it touched anything, and why (for the log).
struct Refused(Failure, String);

fn invalid(why: impl Into<String>) -> Refused {
    Refused(Failure::InvalidCommand, why.into())
}

/// The outcome of an action cut short.
fn cut_outcome(action: &Action) -> Outcome {
    Outcome::Interrupted(match action {
        Action::Review { .. } => Interruption::ReviewCancelled,
        _ => Interruption::UserInput,
    })
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

struct Thread<'a> {
    event_loop: EventLoop<'static, Inbox>,
    inbox: Inbox,
    /// The hands' own Wayland connection: the idle notifier, and the
    /// virtual devices on that route. None only in this file's tests.
    connection: Option<Connection>,
    /// Used only through `inject`.
    input: Box<dyn Input>,
    witness: Witness,
    post: &'a dyn Fn(FromHands),
    /// The shared output's size, in points.
    bounds: (f64, f64),
    pace: Pace,
    mode: Mode,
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
    review: Option<Countdown>,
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
        let idle = idle.map(|idle| Box::new(idle) as Box<dyn witness::Notifier>);
        let witness = Witness::new(idle, bounds, setup.sees_pointer, setup.user_move);
        let mut thread = Thread::new(
            input,
            witness,
            Some(connection),
            messages,
            post,
            bounds,
            setup.pace,
        )?;
        let result = thread.serve();
        // Whatever the model still holds must not stay down.
        let _ = thread.release_all();
        result
    }

    fn new(
        input: Box<dyn Input>,
        witness: Witness,
        connection: Option<Connection>,
        messages: Channel<ToHands>,
        post: &'a dyn Fn(FromHands),
        bounds: (f64, f64),
        pace: Pace,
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
                    Generic::new(fd, Interest::READ, calloop::Mode::Level),
                    // It only wakes the loop: `pump` reads after every wait.
                    |_, _, _: &mut Inbox| Ok(PostAction::Continue),
                )
                .map(drop)
                .map_err(|err| anyhow!("watching a connection: {err}"))
        };
        if let Some(connection) = &connection {
            watch(connection.as_fd().try_clone_to_owned()?)?;
        }
        if let Some(fd) = input.source() {
            watch(fd.try_clone_to_owned()?)?;
        }
        let keyboard = input.state();
        Ok(Thread {
            event_loop,
            inbox: Inbox::default(),
            connection,
            input,
            witness,
            post,
            bounds,
            pace,
            mode: Mode::Act,
            guard: None,
            keys: Vec::new(),
            button: None,
            next: None,
            running: None,
            cut: None,
            review: None,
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
        (self.post)(FromHands::Ready {
            keyboard: self.input.keyboard(),
            seat: self.witness.seat_witness(),
        });
        loop {
            if self.inbox.closed {
                return Ok(());
            }
            match self.next.take() {
                // A suspicion is being judged: the action waits for the
                // verdict.
                Some(next) if self.mode == Mode::Freeze => {
                    self.next = Some(next);
                    self.pump(None)?;
                }
                Some((id, action)) => {
                    let (outcome, held) = self.perform(&id, action)?;
                    (self.post)(FromHands::Done { id, outcome, held });
                }
                None => self.pump(None)?,
            }
        }
    }

    /// The devices are the user's for this action.
    fn taken(&self, action: &Action) -> bool {
        matches!(self.mode, Mode::Off { scope, .. } if scope.covers(action.uses()))
    }

    /// How the witness reads the cursor now.
    fn look(&self) -> Look {
        match self.mode {
            Mode::Act if self.review == Some(Countdown::Frozen) => Look::Follow,
            Mode::Act => Look::Watch,
            Mode::Freeze => Look::Suspect,
            Mode::Off { .. } => Look::Follow,
        }
    }

    fn counting(&self) -> bool {
        self.review == Some(Countdown::Counting)
    }

    /// Wait in the event loop for up to `timeout`, then act on what came:
    /// serve the connections, take the session's messages, and let the
    /// witness judge the seat.
    fn pump(&mut self, timeout: Option<Duration>) -> Result<()> {
        // A roundtrip of the input's own queue reads every event off the
        // socket, the notifier's too: those wait in their queue and the
        // socket is not readable for them. Taken in before the wait, and
        // after it whether or not the socket woke it.
        self.read()?;
        let now = Instant::now();
        let timeout = [
            timeout,
            self.witness
                .deadline()
                .map(|at| at.saturating_duration_since(now)),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(connection) = &self.connection {
            connection.flush().context("the Wayland connection broke")?;
        }
        self.event_loop
            .dispatch(timeout, &mut self.inbox)
            .context("the hands' event loop")?;
        self.read()?;
        for message in std::mem::take(&mut self.inbox.messages) {
            self.take(message)?;
        }
        if self.inbox.closed && self.running.is_some() {
            self.cut = Some(Cut::User);
        }
        let counting = self.counting();
        self.witness.check(counting, Instant::now(), self.post);
        Ok(())
    }

    fn read(&mut self) -> Result<()> {
        if let Some(connection) = &self.connection
            && let Some(guard) = connection.prepare_read()
        {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(err))
                    if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(anyhow!("the Wayland connection broke: {err}")),
            }
        }
        let counting = self.counting();
        self.witness.read(counting, Instant::now(), self.post)?;
        self.input.dispatch()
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
            ToHands::Mode(mode) => self.control(mode)?,
            ToHands::Abort => {
                if self.running.is_some() {
                    self.cut = Some(Cut::User);
                }
                if let Some((id, action)) = self.next.take() {
                    (self.post)(FromHands::Done {
                        id,
                        outcome: cut_outcome(&action),
                        held: self.held(),
                    });
                }
                self.release_all()?;
            }
            ToHands::Review(decision) if self.review.is_some() => match decision {
                Decision::Freeze => {
                    self.review = Some(Countdown::Frozen);
                    self.witness.look(self.look());
                }
                Decision::Continue => {
                    self.cut = Some(Cut::Continued);
                    self.witness.review_decided();
                }
                Decision::Cancel => {
                    self.cut = Some(Cut::Cancelled);
                    self.witness.review_decided();
                }
            },
            ToHands::Review(_) => {}
            ToHands::Guard(rects) => self.guard = Some(rects),
            ToHands::Pace(pace) => self.pace = pace,
            ToHands::CursorSeen(x, y) => {
                let holding = self.button.is_some();
                self.witness
                    .cursor((x, y), holding, Instant::now(), self.post);
            }
        }
        Ok(())
    }

    /// Who has the devices changed. Taken away, the action that runs is
    /// cut if the scope covers it, and everything held is let go.
    fn control(&mut self, mode: Mode) -> Result<()> {
        self.mode = mode;
        self.witness.look(self.look());
        if let Mode::Off { .. } = mode {
            if self
                .running
                .as_ref()
                .is_some_and(|action| self.taken(action))
            {
                self.cut = Some(Cut::User);
            }
            self.release_all()?;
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

    /// Every use of the devices: the witness knows of it before and after,
    /// however long the call takes.
    fn inject<T>(
        &mut self,
        kind: Kind,
        call: impl FnOnce(&mut dyn Input) -> Result<T>,
    ) -> Result<T> {
        self.witness.own(kind, Instant::now());
        let result = call(self.input.as_mut());
        self.witness.owned(kind, Instant::now());
        result
    }

    /// Wait, serving the loop, until `deadline`; false when the action was
    /// cut short. A freeze does not stop this clock.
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

    /// Wait for the next step of a glide. A freeze holds the glide where
    /// it is and moves its clock on by as long. False when cut short.
    fn step_wait(&mut self, next: &mut Instant) -> Result<bool> {
        loop {
            if self.cut.is_some() {
                return Ok(false);
            }
            if self.mode == Mode::Freeze {
                let since = Instant::now();
                self.pump(None)?;
                *next += since.elapsed();
                continue;
            }
            let left = next.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(true);
            }
            self.pump(Some(left))?;
        }
    }

    fn pointer_to(&mut self, at: (f64, f64)) -> Result<()> {
        self.inject(Kind::Pointer, |input| input.pointer_to(at.0, at.1))?;
        self.witness.put(at);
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
        let from = self.witness.pointer().unwrap_or(to);
        let takes = self.pace.glide(distance(from, to));
        let steps = (takes.as_secs_f64() / GLIDE_STEP.as_secs_f64()).ceil() as u32;
        let mut next = Instant::now();
        for step in 1..=steps {
            let t = ease(step as f64 / steps as f64);
            self.pointer_to((from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t))?;
            next += GLIDE_STEP;
            if step < steps && !self.step_wait(&mut next)? {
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
        let Some((x, y)) = self.witness.pointer() else {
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
            self.inject(Kind::Pointer, |input| input.button(button, false))?;
        }
        while let Some(keysym) = self.keys.pop() {
            self.inject(Kind::Keys, |input| input.key(keysym, false))?;
        }
        Ok(())
    }

    /// What macOS refuses before an action runs.
    fn check_action(&self, action: &Action) -> Result<(), Refused> {
        let held = self.button.is_some() || !self.keys.is_empty();
        let key_name = |keysym: &Keysym| xkbcommon::xkb::keysym_get_name(*keysym);
        match action {
            Action::Move { x, y } => {
                let known = self.witness.pointer();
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
                let pointer = self.witness.pointer();
                let to = (
                    x.from(pointer.map(|at| at.0)).unwrap_or_default(),
                    y.from(pointer.map(|at| at.1)).unwrap_or_default(),
                );
                return Ok(whole(self.glide(to)?));
            }
            Action::Click(button) => {
                let button = *button;
                (self.post)(FromHands::Clicked);
                self.inject(Kind::Pointer, |input| input.button(button, true))?;
                // Released whatever happens during the press.
                let pressed = self.wait(CLICK_PRESS);
                self.inject(Kind::Pointer, |input| input.button(button, false))?;
                return Ok(whole(pressed?));
            }
            Action::Drag(button) => {
                let button = *button;
                (self.post)(FromHands::Clicked);
                self.inject(Kind::Pointer, |input| input.button(button, true))?;
                self.button = Some(button);
            }
            Action::Press(keysym) => {
                let keysym = *keysym;
                self.inject(Kind::Keys, |input| {
                    input.key(keysym, true)?;
                    input.key(keysym, false)
                })?;
            }
            Action::Hold(keysym) => {
                let keysym = *keysym;
                self.inject(Kind::Keys, |input| input.key(keysym, true))?;
                self.keys.push(keysym);
            }
            Action::Release => self.release_all()?,
            Action::Text(text) => self.inject(Kind::Keys, |input| input.text(text))?,
            Action::Scroll { dx, dy } => {
                // The profile's wheel is positive up and right; Wayland
                // and libei count down and right.
                let (dx, dy) = (*dx as f64, -(*dy as f64));
                self.inject(Kind::Pointer, |input| input.scroll(dx, dy))?;
            }
            Action::Sleep(duration) => return Ok(whole(self.wait(*duration)?)),
            Action::Wait(at) => return Ok(whole(self.wait_until(at.instant())?)),
            Action::Review { at, wait } => return self.review(id, *at, *wait),
        }
        Ok(Ended::Done)
    }

    /// Glide to the target and count down in the user's sight. The user's
    /// hand stops the countdown until they decide. Continued after they
    /// moved the pointer, the hands glide back to the target first, so the
    /// model's click lands where it was approved.
    fn review(&mut self, id: &Id, at: (f64, f64), wait: Duration) -> Result<Ended> {
        if !self.glide(at)? {
            return Ok(Ended::Cut);
        }
        (self.post)(FromHands::Reviewing(id.clone(), wait));
        self.review = Some(Countdown::Counting);
        let deadline = Instant::now() + wait;
        let ended = loop {
            match (self.cut, self.review) {
                (Some(Cut::Continued), _) => break Some(ReviewEnd::Continued),
                (Some(_), _) => break None,
                (None, Some(Countdown::Frozen)) => self.pump(None)?,
                (None, _) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break Some(ReviewEnd::Elapsed);
                    }
                    self.pump(Some(left))?;
                }
            }
        };
        self.review = None;
        self.witness.look(self.look());
        let Some(end) = ended else {
            return Ok(Ended::Cut);
        };
        let away = self
            .witness
            .pointer()
            .is_none_or(|pointer| distance(pointer, at) > ON_TARGET);
        if end == ReviewEnd::Continued && away {
            self.cut = None;
            if !self.glide(at)? {
                return Ok(Ended::Cut);
            }
        }
        Ok(Ended::Reviewed(end))
    }

    /// One action, start to outcome. An error is the devices failing in a
    /// way the session cannot go on with; a refusal or a backend's failure
    /// of one action is the action's own outcome. An action the user has
    /// the devices for is cut before it starts.
    fn perform(&mut self, id: &Id, action: Action) -> Result<(Outcome, Vec<&'static str>)> {
        let name = action.name();
        if self.taken(&action) {
            return Ok((cut_outcome(&action), self.held()));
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
            Ok(Ended::Cut) => cut_outcome(&action),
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
    use crate::takeover::Scope;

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
            if text == "slow" {
                // An input method that takes its time, as wlr's does.
                std::thread::sleep(SLOW);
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
    /// not to wait, on a stream that shows the pointer or not.
    fn bench_with(sees_pointer: bool, test: impl FnOnce(&mut Thread, &Bench)) {
        let tape = Arc::new(Mutex::new(Vec::new()));
        let posted = Arc::new(Mutex::new(Vec::new()));
        let (sender, messages) = channel();
        let log = posted.clone();
        let post = move |message: FromHands| {
            log.lock().unwrap().push(match message {
                FromHands::Done { id, outcome, .. } => format!("{id} {outcome:?}"),
                FromHands::Evidence(Evidence::Cursor { at, .. }) => {
                    format!("cursor {:.0},{:.0}", at.0, at.1)
                }
                FromHands::Evidence(Evidence::Seat { .. }) => "seat".into(),
                FromHands::Learned(what) => format!("learned {what}"),
                FromHands::Keys(_) => "keys".into(),
                FromHands::Pointer(x, y) => format!("pointer {x:.0},{y:.0}"),
                FromHands::Clicked => "clicked".into(),
                FromHands::Reviewing(id, _) => format!("reviewing {id}"),
                FromHands::Ready { .. } => "ready".into(),
                FromHands::Lost(why) => format!("lost {why}"),
            })
        };
        let bounds = (1440.0, 900.0);
        let mut thread = Thread::new(
            Box::new(Tape(tape.clone())),
            Witness::new(None, bounds, sees_pointer, 12.0),
            None,
            messages,
            &post,
            bounds,
            Pace::Fast,
        )
        .unwrap();
        let bench = Bench {
            tape,
            posted,
            sender,
        };
        test(&mut thread, &bench);
    }

    fn bench(test: impl FnOnce(&mut Thread, &Bench)) {
        bench_with(true, test)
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

    fn off(scope: Scope) -> ToHands {
        ToHands::Mode(Mode::Off {
            scope,
            paused: false,
        })
    }

    fn posted(bench: &Bench) -> Vec<String> {
        std::mem::take(&mut *bench.posted.lock().unwrap())
    }

    const INVALID: Outcome = Outcome::Failed(Failure::InvalidCommand);
    const SLOW: Duration = Duration::from_millis(20);
    const USER_INPUT: Outcome = Outcome::Interrupted(Interruption::UserInput);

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
            thread.witness.put((0.0, 0.0));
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
    fn a_freeze_holds_a_glide_where_it_is_and_it_goes_on_after() {
        bench(|thread, bench| {
            thread.pace = Pace::Balanced;
            thread.witness.put((0.0, 0.0));
            bench.sender.send(ToHands::Mode(Mode::Freeze)).unwrap();
            let sender = bench.sender.clone();
            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                sender.send(ToHands::Mode(Mode::Act)).unwrap();
            });
            let start = Instant::now();
            assert!(succeeded(outcome(thread, to(600.0, 0.0))));
            release.join().unwrap();
            // Frozen after its first step for 150 ms, then the rest.
            assert!(start.elapsed() >= Duration::from_millis(250));
            let tape = bench.tape.lock().unwrap();
            assert_eq!(tape.len(), 15, "{tape:?}");
            assert_eq!(tape.last().unwrap(), "move 600,0");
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
            assert_eq!(thread.witness.pointer(), Some((105.0, 100.0)));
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
    fn the_hands_own_input_is_theirs_until_the_call_ends() {
        // Text waits for an input method before it types, and its keys
        // reach the compositor at the end of the call: stamped only before
        // it, they were taken for the user's.
        bench(|thread, _| {
            let start = Instant::now();
            assert!(succeeded(outcome(thread, Action::Text("slow".into()))));
            let echo = thread.witness.last_echo().unwrap();
            assert!(
                echo >= start + SLOW,
                "stamped {:?} into a {SLOW:?} call",
                echo - start
            );
        });
    }

    #[test]
    fn a_move_past_the_edge_stops_on_the_shared_output() {
        // The pointer must not leave the shared output for its neighbour.
        bench(|thread, bench| {
            outcome(thread, to(2000.0, -50.0));
            assert_eq!(*bench.tape.lock().unwrap(), ["move 1439,0"]);
            assert_eq!(thread.witness.pointer(), Some((1439.0, 0.0)));
        });
    }

    #[test]
    fn an_abort_answers_what_waits_and_lets_go_of_everything() {
        // The display changed, the connection was lost or the session ends.
        bench(|thread, bench| {
            thread.guard = Some(Vec::new());
            outcome(thread, to(100.0, 100.0));
            outcome(thread, Action::Hold(Keysym::Shift_L));
            outcome(thread, Action::Drag(Button::Left));
            bench.tape.lock().unwrap().clear();
            posted(bench);
            thread.running = Some(to(300.0, 300.0));
            thread.next = Some(("n".into(), Action::Click(Button::Left)));
            thread.take(ToHands::Abort).unwrap();
            assert_eq!(thread.cut, Some(Cut::User));
            assert!(thread.next.is_none());
            assert_eq!(posted(bench), ["n Interrupted(UserInput)"]);
            assert_eq!(*bench.tape.lock().unwrap(), ["Left false", "Shift_L false"]);
        });
    }

    #[test]
    fn a_takeover_cuts_what_it_covers_and_lets_go_of_everything() {
        bench(|thread, bench| {
            thread.guard = Some(Vec::new());
            outcome(thread, to(100.0, 100.0));
            outcome(thread, Action::Hold(Keysym::Control_L));
            outcome(thread, Action::Drag(Button::Left));
            bench.tape.lock().unwrap().clear();
            // While a move runs.
            thread.running = Some(to(300.0, 300.0));
            thread.take(off(Scope::Pointer)).unwrap();
            thread.running = None;
            assert_eq!(thread.cut, Some(Cut::User));
            assert_eq!(
                *bench.tape.lock().unwrap(),
                ["Left false", "Control_L false"]
            );
            assert!(thread.keys.is_empty() && thread.button.is_none());
            // The pointer scope cuts the model's waits and leaves typing
            // alone.
            thread.cut = None;
            thread.running = Some(Action::Sleep(Duration::from_secs(1)));
            thread.take(off(Scope::Pointer)).unwrap();
            assert_eq!(thread.cut, Some(Cut::User));
            thread.cut = None;
            thread.running = Some(Action::Text("x".into()));
            thread.take(off(Scope::Pointer)).unwrap();
            thread.running = None;
            assert_eq!(thread.cut, None);
            assert!(succeeded(outcome(thread, Action::Text("x".into()))));
            // An action that reaches the hands after the takeover is cut
            // before it starts.
            assert_eq!(outcome(thread, to(5.0, 5.0)), USER_INPUT);
            thread.take(off(Scope::Input)).unwrap();
            assert_eq!(outcome(thread, Action::Text("y".into())), USER_INPUT);
            assert!(succeeded(outcome(thread, Action::Release)));
            thread.take(ToHands::Mode(Mode::Act)).unwrap();
            assert!(succeeded(outcome(thread, to(5.0, 5.0))));
        });
    }

    #[test]
    fn a_takeover_during_a_sleep_interrupts_it() {
        bench(|thread, bench| {
            bench.sender.send(off(Scope::Input)).unwrap();
            assert_eq!(
                outcome(thread, Action::Sleep(Duration::from_secs(5))),
                USER_INPUT
            );
        });
    }

    #[test]
    fn a_pause_takes_nothing_but_letting_go() {
        bench(|thread, _| {
            thread
                .take(ToHands::Mode(Mode::Off {
                    scope: Scope::Input,
                    paused: true,
                }))
                .unwrap();
            assert_eq!(outcome(thread, to(5.0, 5.0)), USER_INPUT);
            assert!(succeeded(outcome(thread, Action::Release)));
            thread.take(ToHands::Mode(Mode::Act)).unwrap();
            assert!(succeeded(outcome(thread, to(5.0, 5.0))));
        });
    }

    #[test]
    fn a_pointer_the_user_took_and_nobody_shows_is_unknown() {
        bench_with(false, |thread, _| {
            thread.guard = Some(Vec::new());
            outcome(thread, to(100.0, 100.0));
            thread.take(off(Scope::Input)).unwrap();
            thread.take(ToHands::Mode(Mode::Act)).unwrap();
            assert_eq!(thread.witness.pointer(), None);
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
            posted(bench);
            thread.take(ToHands::CursorSeen(305.0, 298.0)).unwrap();
            thread.take(ToHands::CursorSeen(300.0, 300.0)).unwrap();
            // A hidden cursor shows at the origin.
            thread.take(ToHands::CursorSeen(0.0, 0.0)).unwrap();
            assert!(posted(bench).is_empty());
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            assert_eq!(posted(bench), ["cursor 700,500"]);
        });
    }

    #[test]
    fn a_dismissed_sample_is_not_judged_again() {
        bench(|thread, bench| {
            outcome(thread, to(300.0, 300.0));
            posted(bench);
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            thread.take(ToHands::Mode(Mode::Freeze)).unwrap();
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            assert_eq!(posted(bench), ["cursor 700,500", "cursor 700,500"]);
            // Dismissed: the late frame goes on the trail, the pointer
            // stays where the hands put it.
            thread.take(ToHands::Mode(Mode::Act)).unwrap();
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            assert!(posted(bench).is_empty());
            assert_eq!(thread.witness.pointer(), Some((300.0, 300.0)));
            // Confirmed: the pointer is where the stream showed it.
            thread.take(ToHands::CursorSeen(100.0, 800.0)).unwrap();
            thread.take(off(Scope::Pointer)).unwrap();
            assert_eq!(thread.witness.pointer(), Some((100.0, 800.0)));
        });
    }

    #[test]
    fn a_late_frame_of_where_the_stream_showed_the_pointer_is_not_the_user() {
        bench(|thread, bench| {
            // The stream showed the pointer before the hands ever moved it,
            // and again while the user had it.
            for seen in [(700.0, 500.0), (900.0, 600.0)] {
                if thread.witness.pointer().is_none() {
                    thread.take(ToHands::CursorSeen(seen.0, seen.1)).unwrap();
                } else {
                    thread.take(off(Scope::Pointer)).unwrap();
                    thread.take(ToHands::CursorSeen(seen.0, seen.1)).unwrap();
                    thread.take(ToHands::Mode(Mode::Act)).unwrap();
                }
                posted(bench);
                // The hands move it; a frame of the moment before arrives
                // late, after the move's first step.
                thread.running = Some(to(10.0, 10.0));
                thread.pointer_to((640.0, 450.0)).unwrap();
                thread.take(ToHands::CursorSeen(seen.0, seen.1)).unwrap();
                thread.running = None;
                assert_eq!(thread.cut, None);
                assert!(posted(bench).is_empty());
            }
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
            assert!(posted(bench).contains(&"reviewing c".to_string()));
            bench
                .sender
                .send(ToHands::Review(Decision::Continue))
                .unwrap();
            assert!(matches!(
                outcome(thread, review(5000)),
                Outcome::Succeeded {
                    review: Some(ReviewEnd::Continued),
                    ..
                }
            ));
            bench
                .sender
                .send(ToHands::Review(Decision::Cancel))
                .unwrap();
            assert_eq!(
                outcome(thread, review(5000)),
                Outcome::Interrupted(Interruption::ReviewCancelled)
            );
            // A pause cancels it too.
            bench
                .sender
                .send(ToHands::Mode(Mode::Off {
                    scope: Scope::Input,
                    paused: true,
                }))
                .unwrap();
            assert_eq!(
                outcome(thread, review(5000)),
                Outcome::Interrupted(Interruption::ReviewCancelled)
            );
            thread.take(ToHands::Mode(Mode::Act)).unwrap();
            // With no review under way, a decision touches nothing.
            thread.take(ToHands::Review(Decision::Cancel)).unwrap();
            assert!(succeeded(outcome(
                thread,
                Action::Sleep(Duration::from_millis(20))
            )));
        });
    }

    #[test]
    fn a_frozen_review_waits_and_continued_glides_back_to_its_target() {
        bench(|thread, bench| {
            // The user's hand stops the countdown and takes the pointer to
            // the card; they continue there.
            for message in [
                ToHands::Review(Decision::Freeze),
                ToHands::CursorSeen(700.0, 20.0),
                ToHands::Review(Decision::Continue),
            ] {
                bench.sender.send(message).unwrap();
            }
            let review = Action::Review {
                at: (200.0, 100.0),
                wait: Duration::from_millis(30),
            };
            assert!(matches!(
                outcome(thread, review),
                Outcome::Succeeded {
                    review: Some(ReviewEnd::Continued),
                    ..
                }
            ));
            assert_eq!(
                *bench.tape.lock().unwrap(),
                ["move 200,100", "move 200,100"]
            );
            assert!(posted(bench).contains(&"cursor 700,20".to_string()));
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
    fn a_second_run_while_one_runs_is_answered_and_not_run() {
        bench(|thread, bench| {
            thread.running = Some(Action::Sleep(Duration::from_secs(1)));
            thread
                .take(ToHands::Run("late".into(), Action::Release))
                .unwrap();
            assert!(thread.next.is_none());
            assert_eq!(posted(bench), ["late Failed(ExecutionFailed)"]);
        });
    }
}
