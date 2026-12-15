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
use crate::input::{self, Button, Input, Keysym, code_of, modifier_name, refused};
use idle::Idle;

/// The code of a click refused because the pointer is on one of Skydive's
/// own pills. The session's context tells the model about it.
pub const OWN_CONTROLS: &str = "skydive_own_controls";
/// The code of a click refused because the user has had the pointer since
/// the model last put it somewhere, and the stream does not show where.
pub const POINTER_UNKNOWN: &str = "pointer_unknown";

/// How long after the hands' last event input on the seat still counts as
/// their own: the idle timeout and the time an event takes through the
/// compositor.
const ECHO: Duration = Duration::from_millis(450);
/// How often a hand that stays on the machine is reported.
const REPORT_EVERY: Duration = Duration::from_millis(300);
/// Cursor travel, in video pixels, that is not the hands' own.
const USER_MOVE: f64 = 12.0;
/// How many of its own pointer positions the hands remember. A frame
/// carries the position of the moment the picture last changed, which can
/// be seconds old.
const TRAIL: usize = 512;
/// The code of a review the model took back.
const REVIEW_CANCELLED: &str = "review_cancelled";
const GLIDE_STEP: Duration = Duration::from_millis(10);
const CLICK_HOLD: Duration = Duration::from_millis(25);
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

/// Why a command is cut short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// The user's hand is on the machine: the hands saw it themselves, or
    /// the session knows (the composer took the keyboard).
    User,
    /// The session is ending.
    Stop,
    /// The model took its review back.
    Cancelled,
}

pub enum ToHands {
    Run(Id, Action),
    /// The user has the machine, or the session ends: cut the running
    /// command short, drop the waiting ones, let go of everything.
    Interrupt,
    /// The model takes back the reviews it asked for.
    CancelReview,
    /// Skydive's own pills, in video pixels. Until the first of these no
    /// click is made.
    Guard(Vec<Rect>),
    /// Pointer speed in video pixels per second.
    Speed(f64),
    /// Where a frame of the stream shows the pointer, in video pixels.
    CursorSeen(f64, f64),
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
    /// A review ran its whole time.
    pub reviewed: bool,
    pub at_ms: u64,
    /// What is still held down, by the server's names.
    pub held: Vec<&'static str>,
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
    /// The user's hand is on the machine. Everything held was let go and
    /// what was running or waiting is reported interrupted.
    UserActivity,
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
    pub speed: f64,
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
    Reviewed,
    Interrupted,
}

/// The hands' own Wayland connection, and the idle notifier on it.
struct Seat {
    connection: Connection,
    idle: Option<Idle>,
}

struct Thread<'a> {
    event_loop: EventLoop<'static, Inbox>,
    inbox: Inbox,
    /// None only where there is no compositor: in this file's tests.
    seat: Option<Seat>,
    input: Box<dyn Input>,
    post: &'a dyn Fn(FromHands),
    video: (u32, u32),
    speed: f64,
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
    queue: VecDeque<(Id, Action)>,
    /// Set while a command runs, for its next wait to see.
    interrupt: Option<Why>,
    /// The running command is a review.
    reviewing: bool,
    /// When the hands last gave the desktop any input.
    injected: Instant,
    /// When to look whether the seat is still busy with somebody else.
    check_at: Option<Instant>,
    reported: Option<Instant>,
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
        let mut thread = Thread::new(
            input,
            Some(Seat { connection, idle }),
            messages,
            post,
            setup.video,
            setup.speed,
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
        video: (u32, u32),
        speed: f64,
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
        Ok(Thread {
            event_loop,
            inbox: Inbox::default(),
            seat,
            input,
            post,
            video,
            speed,
            sees_pointer,
            pointer: None,
            trail: VecDeque::new(),
            guard: None,
            keys: Vec::new(),
            button: None,
            queue: VecDeque::new(),
            interrupt: None,
            reviewing: false,
            injected: Instant::now(),
            check_at: None,
            reported: None,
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
            while let Some((id, action)) = self.queue.pop_front() {
                let report = self.perform(id, action)?;
                (self.post)(FromHands::Done(report));
            }
            if self.inbox.closed {
                return Ok(());
            }
            self.pump(None)?;
        }
    }

    /// Wait in the event loop for up to `timeout`, then act on what came:
    /// serve the connections, take the session's messages, and decide
    /// whether the seat's input was the user's.
    fn pump(&mut self, timeout: Option<Duration>) -> Result<()> {
        let until_check = self
            .check_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        let timeout = match (timeout, until_check) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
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
            self.interrupt = Some(Why::Stop);
            self.queue.clear();
        }
        self.check()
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
        if resumed {
            if self.injected.elapsed() > ECHO {
                self.user(None)?;
            }
            // Input that began under the hands' own may go on after it.
            self.check_at = Some(self.injected.max(Instant::now()) + ECHO);
        }
        Ok(())
    }

    /// The seat is still busy long after the hands' last event: somebody
    /// else is giving input. Looked at again for as long as that lasts.
    fn check(&mut self) -> Result<()> {
        let Some(at) = self.check_at else {
            return Ok(());
        };
        let now = Instant::now();
        if now < at {
            return Ok(());
        }
        self.check_at = None;
        let active = self
            .seat
            .as_ref()
            .and_then(|seat| seat.idle.as_ref())
            .and_then(Idle::active);
        if active != Some(true) {
            return Ok(());
        }
        if self.injected.elapsed() > ECHO {
            self.user(None)?;
            self.check_at = Some(now + REPORT_EVERY);
        } else {
            self.check_at = Some(self.injected + ECHO);
        }
        Ok(())
    }

    fn take(&mut self, message: ToHands) -> Result<()> {
        match message {
            ToHands::Run(id, action) => self.queue.push_back((id, action)),
            ToHands::Interrupt => {
                self.interrupt = Some(Why::User);
                self.drop_queue();
                self.release_all()?;
            }
            ToHands::CancelReview => {
                if self.reviewing {
                    self.interrupt = Some(Why::Cancelled);
                }
                let (cancelled, kept) = std::mem::take(&mut self.queue)
                    .into_iter()
                    .partition(|(_, action)| matches!(action, Action::Review { .. }));
                self.queue = kept;
                for (id, _) in cancelled {
                    let report = self.report(id, Status::Failed(REVIEW_CANCELLED), false);
                    (self.post)(FromHands::Done(report));
                }
            }
            ToHands::Guard(rects) => self.guard = Some(rects),
            ToHands::Speed(speed) => self.speed = speed,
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
                    Some(_) => self.user(Some((x, y)))?,
                }
            }
        }
        Ok(())
    }

    /// The user's hand is on the machine.
    fn user(&mut self, seen: Option<(f64, f64)>) -> Result<()> {
        self.interrupt = Some(Why::User);
        self.trail.clear();
        self.pointer = match seen {
            Some(at) => Some(at),
            // The stream will say where it went; without that, nobody knows.
            None if self.sees_pointer => self.pointer,
            None => None,
        };
        self.drop_queue();
        self.release_all()?;
        if self
            .reported
            .is_none_or(|at| at.elapsed() >= REPORT_EVERY / 2)
        {
            self.reported = Some(Instant::now());
            (self.post)(FromHands::UserActivity);
        }
        Ok(())
    }

    /// Commands that waited behind an interrupted one do not run.
    fn drop_queue(&mut self) {
        for (id, _) in std::mem::take(&mut self.queue) {
            let report = self.report(id, Status::Interrupted, false);
            (self.post)(FromHands::Done(report));
        }
    }

    fn report(&self, id: Id, status: Status, reviewed: bool) -> Report {
        let mut held: Vec<&'static str> = Vec::new();
        for name in self.keys.iter().filter_map(|keysym| modifier_name(*keysym)) {
            if !held.contains(&name) {
                held.push(name);
            }
        }
        Report {
            id,
            status,
            reviewed,
            at_ms: now_ms(),
            held,
        }
    }

    fn touched(&mut self) {
        self.injected = Instant::now();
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

    /// Move the pointer along a straight line at the configured speed;
    /// false when cut short on the way.
    fn glide(&mut self, to: (f64, f64)) -> Result<bool> {
        let to = (
            to.0.clamp(0.0, self.video.0.saturating_sub(1) as f64),
            to.1.clamp(0.0, self.video.1.saturating_sub(1) as f64),
        );
        (self.post)(FromHands::Pointer(to.0, to.1));
        // From an unknown place there is no line to follow.
        let from = self.pointer.unwrap_or(to);
        let distance = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
        let steps = ((distance / self.speed.max(1.0) / GLIDE_STEP.as_secs_f64()).ceil() as u32)
            .clamp(1, 150);
        for step in 1..=steps {
            // Ease out: fast start, soft landing.
            let t = 1.0 - (1.0 - step as f64 / steps as f64).powi(2);
            let at = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            self.touched();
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
        self.touched();
        if let Some(button) = self.button.take() {
            self.input.button(button, false)?;
        }
        while let Some(keysym) = self.keys.pop() {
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
                self.touched();
                self.input.button(button, true)?;
                // Released whatever happens during the wait.
                let whole = self.wait(CLICK_HOLD);
                self.touched();
                self.input.button(button, false)?;
                whole?;
            }
            Action::Drag(button) => {
                self.guarded()?;
                (self.post)(FromHands::Clicked);
                self.touched();
                self.input.button(button, true)?;
                self.button = Some(button);
            }
            Action::Press(keysym) => {
                self.touched();
                self.input.key(keysym, true)?;
                self.input.key(keysym, false)?;
            }
            Action::Hold(keysym) => {
                if !self.keys.contains(&keysym) {
                    self.touched();
                    self.input.key(keysym, true)?;
                    self.keys.push(keysym);
                }
            }
            Action::Release => self.release_all()?,
            Action::Text(text) => {
                self.touched();
                self.input.text(&text)?;
            }
            Action::Scroll { dx, dy } => {
                self.touched();
                // Wayland and libei count down as positive.
                self.input.scroll(dx, -dy)?;
            }
            Action::Sleep(duration) => return Ok(cut(self.wait(duration)?)),
            Action::Review { at, wait } => {
                if self.button.is_some() || !self.keys.is_empty() {
                    return Err(refused(
                        "invalid_command",
                        "a review with keys or a button held",
                    ));
                }
                if !self.glide(at)? {
                    return Ok(Outcome::Interrupted);
                }
                (self.post)(FromHands::Reviewing(id.clone(), wait));
                self.reviewing = true;
                let whole = self.wait(wait);
                self.reviewing = false;
                return match (whole?, self.interrupt) {
                    (true, _) => Ok(Outcome::Reviewed),
                    (false, Some(Why::Cancelled)) => {
                        Err(refused(REVIEW_CANCELLED, "the model took the review back"))
                    }
                    (false, _) => Ok(Outcome::Interrupted),
                };
            }
            Action::Stop => {}
        }
        self.touched();
        Ok(Outcome::Done)
    }

    /// One command, start to report. An error is the devices failing in a
    /// way the session cannot go on with; a refusal is the command's own
    /// result.
    fn perform(&mut self, id: Id, action: Action) -> Result<Report> {
        self.interrupt = None;
        let kind = format!("{action:?}");
        let (status, reviewed) = match self.act(&id, action) {
            Ok(Outcome::Done) => (Status::Succeeded, false),
            Ok(Outcome::Reviewed) => (Status::Succeeded, true),
            Ok(Outcome::Interrupted) => (Status::Interrupted, false),
            Err(err) => {
                let kind = kind.split([' ', '(', '{']).next().unwrap_or_default();
                eprintln!("skydive: {kind} failed: {err:#}");
                (Status::Failed(code_of(&err)), false)
            }
        };
        if status == Status::Interrupted {
            self.release_all()?;
        }
        self.interrupt = None;
        Ok(self.report(id, status, reviewed))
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
                typing: Typing::Any,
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
            self.0.lock().unwrap().push(format!("text {text}"));
            Ok(())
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
                FromHands::UserActivity => "user".into(),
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
            1e9,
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
        thread.perform("c".into(), action).unwrap().status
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
                Status::Failed("input_failed")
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
                thread.report("x".into(), Status::Succeeded, false).held,
                ["ctrl"]
            );
            bench.tape.lock().unwrap().clear();
            bench.posted.lock().unwrap().clear();

            thread.queue.push_back(("waiting".into(), Action::Release));
            // The stream shows the pointer far from where the hands put it.
            thread.take(ToHands::CursorSeen(700.0, 500.0)).unwrap();
            assert_eq!(
                *bench.tape.lock().unwrap(),
                ["Left false", "Control_L false"]
            );
            assert_eq!(
                *bench.posted.lock().unwrap(),
                ["waiting Interrupted", "user"]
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
            thread.user(None).unwrap();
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
            let report = thread.perform("r1".into(), review(20)).unwrap();
            assert_eq!((report.status, report.reviewed), (Status::Succeeded, true));
            assert!(
                bench
                    .posted
                    .lock()
                    .unwrap()
                    .contains(&"reviewing r1".to_string())
            );

            // The model takes it back while it runs.
            bench.sender.send(ToHands::CancelReview).unwrap();
            let report = thread.perform("r2".into(), review(5000)).unwrap();
            assert_eq!(report.status, Status::Failed("review_cancelled"));
            // With no review under way, taking one back touches nothing.
            bench.sender.send(ToHands::CancelReview).unwrap();
            assert_eq!(
                thread
                    .perform("s".into(), Action::Sleep(Duration::from_millis(20)))
                    .unwrap()
                    .status,
                Status::Succeeded
            );

            // The session's interrupt (the user took the composer).
            bench.sender.send(ToHands::Interrupt).unwrap();
            let report = thread.perform("r3".into(), review(5000)).unwrap();
            assert_eq!(report.status, Status::Interrupted);

            // Not with something held.
            status(thread, Action::Hold(Keysym::Shift_L));
            assert_eq!(
                status(thread, review(20)),
                Status::Failed("invalid_command")
            );
        });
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
