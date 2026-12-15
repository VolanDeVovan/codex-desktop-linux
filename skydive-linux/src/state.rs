//! What the helper is doing, as the core keeps it, and what of it the
//! surfaces show.
//!
//! The core owns one `State` and is the only one to change it. After every
//! change it publishes a `Snapshot`: a value the surfaces can draw without
//! asking anybody anything.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::desktop::{SharedOutput, Surfaces};
use crate::hands::Scope;
use crate::ink::{Ink, Op};
use crate::input::KeyboardState;
use crate::session::link::LinkLine;

/// How long a notice stays on the status pill.
const NOTICE: Duration = Duration::from_secs(6);
/// How long the status says the model paused for the user's hand.
const PAUSED_SHOWN: Duration = Duration::from_secs(3);
/// How many requests the composer recalls.
pub const HISTORY_KEPT: usize = 50;
/// How many lines the debug log keeps, and how many of them the panel shows.
const DEBUG_KEPT: usize = 200;
const DEBUG_SHOWN: usize = 18;

/// How far the start of a session has come.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Account,
    Permission,
    Screen,
    Input,
    Connection,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// No session.
    Idle,
    Starting(Step),
    /// A session that waits for a request.
    Ready,
    /// The model works.
    Working,
    /// The last session ended badly; the words say how.
    Error(String),
}

/// A click the model put up for review.
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    /// The model's name for what the click does.
    pub action: String,
    pub until: Instant,
}

/// What the safety check said when it did not let an action through:
/// `computer.safety.finished{outcome, explanation}` with an outcome other
/// than `allowed`.
#[derive(Clone, Debug, PartialEq)]
pub struct Guardian {
    pub outcome: GuardianOutcome,
    /// The check's own words; may be empty.
    pub explanation: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardianOutcome {
    Blocked,
    /// The check could not be made: the task stops.
    Unavailable,
}

impl GuardianOutcome {
    fn title(self) -> &'static str {
        match self {
            GuardianOutcome::Blocked => "Action blocked by auto-review",
            GuardianOutcome::Unavailable => "Task stopped for safety",
        }
    }
}

/// A usage notice (`backend-api/wham/usage`).
#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    /// What the pill says: "Using credits", "Out of usage until 14:05".
    pub text: String,
    /// Out of usage: the session cannot go on, and the notice stays.
    pub exhausted: bool,
    /// The user dismissed this notice; a new text shows again.
    pub dismissed: bool,
}

/// What the user can wave away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dismiss {
    Guardian,
    SlowConnection,
    Usage,
    Welcome,
}

/// A button on the status pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Clear,
    Mute,
    Unmute,
    Dismiss(Dismiss),
}

impl Button {
    pub fn label(self) -> &'static str {
        match self {
            Button::Clear => "Clear",
            Button::Mute => "Mute",
            Button::Unmute => "Unmute",
            Button::Dismiss(_) => "Dismiss",
        }
    }
}

/// Who a line of the debug log is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugKind {
    /// The user: a request, a hand on the machine.
    User,
    /// A command of the model's.
    Model,
    /// Something else the server said.
    Server,
    /// The session's own progress.
    Session,
}

/// What became of a command of the model's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugMark {
    /// Given to the hands, or carried out by the session.
    Running,
    /// Waits for the server's safety check.
    Held,
    Succeeded,
    Failed(&'static str),
    Interrupted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DebugLine {
    /// Since the session began.
    pub seconds: f32,
    pub kind: DebugKind,
    pub text: String,
    /// The model's id of the command this line is.
    pub id: Option<String>,
    pub mark: Option<DebugMark>,
    /// The same line again, straight after itself.
    pub repeats: u32,
}

/// What the debug panel lists: the last session's messages, in words.
#[derive(Clone, Debug, PartialEq)]
pub struct DebugLog {
    lines: VecDeque<DebugLine>,
    since: Instant,
}

impl Default for DebugLog {
    fn default() -> Self {
        Self {
            lines: VecDeque::new(),
            since: Instant::now(),
        }
    }
}

impl DebugLog {
    /// A new session: the last one's lines go.
    pub fn restart(&mut self) {
        self.lines.clear();
        self.since = Instant::now();
    }

    pub fn add(&mut self, kind: DebugKind, text: impl Into<String>) {
        self.push(kind, text.into(), None, None);
    }

    /// A command of the model's, on its way.
    pub fn command(&mut self, id: &str, text: impl Into<String>) {
        self.push(
            DebugKind::Model,
            text.into(),
            Some(id.to_string()),
            Some(DebugMark::Running),
        );
    }

    /// What became of the command with this id.
    pub fn mark(&mut self, id: &str, mark: DebugMark) {
        if let Some(line) = self
            .lines
            .iter_mut()
            .rev()
            .find(|line| line.id.as_deref() == Some(id))
        {
            line.mark = Some(mark);
        }
    }

    fn push(&mut self, kind: DebugKind, text: String, id: Option<String>, mark: Option<DebugMark>) {
        if id.is_none()
            && let Some(last) = self.lines.back_mut()
            && last.id.is_none()
            && last.kind == kind
            && last.text == text
        {
            last.repeats += 1;
            return;
        }
        if self.lines.len() == DEBUG_KEPT {
            self.lines.pop_front();
        }
        self.lines.push_back(DebugLine {
            seconds: self.since.elapsed().as_secs_f32(),
            kind,
            text,
            id,
            mark,
            repeats: 1,
        });
    }

    /// The lines the panel has room for, the newest last.
    pub fn shown(&self) -> Vec<DebugLine> {
        let skip = self.lines.len().saturating_sub(DEBUG_SHOWN);
        self.lines.iter().skip(skip).cloned().collect()
    }

    pub fn lines(&self) -> impl Iterator<Item = &DebugLine> {
        self.lines.iter()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    /// What the last look at the desktop found to draw with, and why
    /// Skydive does not work here, if it does not.
    pub surfaces: Option<Surfaces>,
    pub unsupported: Option<&'static str>,
    pub open: bool,
    /// The composer has the keyboard.
    pub focused: bool,
    pub voice: bool,
    pub mic_level: f32,
    pub phase: Phase,
    /// The model's name for what it is doing.
    pub title: String,
    /// A passing remark, and when it goes.
    pub notice: Option<(String, Instant)>,
    pub safety_check: bool,
    pub review: Option<Review>,
    /// The model's ink; it outlives the session until cleared.
    pub ink: Ink,
    /// Ink still coming in, by command, as far as it has come: shown
    /// whole, under the finished ink's animation.
    pub ink_previews: Vec<(String, Op)>,
    /// Where the model's pointer is going, in video pixels, and since when.
    pub pointer: Option<((f32, f32), Instant)>,
    pub clicked: Option<Instant>,
    pub video: (u32, u32),
    /// The output the session shares; the surfaces go there.
    pub shared: Option<SharedOutput>,
    /// The activation token of the last `toggle` or `open`.
    pub activation: Option<Arc<str>>,
    /// The "Debug overlay" setting is on.
    pub debug: bool,
    pub log: DebugLog,
    /// How the connection does, while a session has one.
    pub link: Vec<LinkLine>,
    /// What the model's keyboard holds and last told the compositor.
    pub keys: Option<KeyboardState>,
    /// The user's hand stopped the model, and when.
    pub paused: Option<(Scope, Instant)>,
    /// The model works but has been quiet since its last result: the
    /// status says so instead of "Working" (the profile never says a turn
    /// ended short of `task.finish`).
    pub resting: bool,
    /// The desktop is locked: the hands take nothing.
    pub locked: bool,
    /// The microphone is muted; voice goes on.
    pub muted: bool,
    /// The composer's recall, oldest first.
    pub history: Vec<String>,
    /// The first-run card is due.
    pub welcome: bool,
    /// Skydive's global shortcuts as the desktop bound them, in words;
    /// None where the user binds the CLI.
    pub shortcuts: Option<String>,
    /// The keys bound to continuing a review.
    pub continue_keys: Option<String>,
    // What the session's connection and account say. The protocol's side
    // fills these; the status pill shows them.
    /// The safety check stopped an action.
    pub guardian: Option<Guardian>,
    /// A reconnect is under way: when the next attempt starts.
    pub reconnect: Option<Instant>,
    /// The connection is too slow for the model to keep up.
    pub slow_connection: bool,
    /// The user dismissed the slow-connection notice for this session.
    pub slow_dismissed: bool,
    pub usage: Option<Usage>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            surfaces: None,
            unsupported: None,
            open: false,
            focused: false,
            voice: false,
            mic_level: 0.0,
            phase: Phase::Idle,
            title: String::new(),
            notice: None,
            safety_check: false,
            review: None,
            ink: Ink::default(),
            ink_previews: Vec::new(),
            pointer: None,
            clicked: None,
            video: (1024, 640),
            shared: None,
            activation: None,
            debug: false,
            log: DebugLog::default(),
            link: Vec::new(),
            keys: None,
            paused: None,
            resting: false,
            locked: false,
            muted: false,
            history: Vec::new(),
            welcome: false,
            shortcuts: None,
            continue_keys: None,
            guardian: None,
            reconnect: None,
            slow_connection: false,
            slow_dismissed: false,
            usage: None,
        }
    }
}

/// What the composer is at the moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerKind {
    /// Holds the keyboard; the user types.
    Focused,
    /// Visible, no keyboard; the model works.
    Passive,
    /// Voice mode.
    Blossom,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Composer {
    pub kind: ComposerKind,
    /// A session is starting or the model works: there is something to stop.
    pub busy: bool,
    pub voice: bool,
    pub mic_level: f32,
    pub muted: bool,
    /// Earlier requests, oldest first, for Up and Down.
    pub history: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusLine {
    pub text: String,
    /// More words under the line: the pill becomes a card.
    pub detail: Option<String>,
    pub buttons: Vec<Button>,
    /// A stop button: the blossom has none of its own.
    pub stop: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    /// The finished ink, then what is still coming in.
    pub ink: Ink,
    pub video: (u32, u32),
    pub pointer: Option<((f32, f32), Instant)>,
    pub clicked: Option<Instant>,
    /// The halo stays while the model works and fades when it rests.
    pub working: bool,
    /// Each drawing has its × (layer-shell surfaces, the model at rest).
    pub erasable: bool,
    /// The debug panel, when it is on.
    pub debug: Option<DebugPanel>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DebugPanel {
    pub link: Vec<LinkLine>,
    /// What the model's keyboard holds and last told the compositor.
    pub keys: Option<String>,
    pub lines: Vec<DebugLine>,
}

/// Everything the surfaces show.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub blur: bool,
    pub shared: Option<SharedOutput>,
    pub composer: Option<Composer>,
    pub status: Option<StatusLine>,
    pub overlay: Option<Overlay>,
    pub activation: Option<Arc<str>>,
}

impl State {
    /// A session exists.
    pub fn live(&self) -> bool {
        matches!(
            self.phase,
            Phase::Starting(_) | Phase::Ready | Phase::Working
        )
    }

    /// There is something for a stop button to stop.
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Starting(_) | Phase::Working)
    }

    pub fn notify(&mut self, text: &str) {
        self.notice = Some((text.to_string(), Instant::now() + NOTICE));
    }

    /// The words of the status pill.
    pub fn status(&self, now: Instant) -> Option<String> {
        self.line(now).map(|line| line.text)
    }

    /// The status pill, most pressing first.
    fn line(&self, now: Instant) -> Option<StatusLine> {
        let plain = |text: String| StatusLine {
            text,
            detail: None,
            buttons: Vec::new(),
            stop: false,
        };
        if let Some(reason) = self.unsupported {
            return self.open.then(|| plain(reason.to_string()));
        }
        let mut line = self.what(now).map(|(text, button)| StatusLine {
            buttons: button.into_iter().collect(),
            ..plain(text)
        });
        if let Some(guardian) = &self.guardian {
            line = Some(StatusLine {
                text: guardian.outcome.title().into(),
                detail: Some(guardian.explanation.clone()).filter(|words| !words.is_empty()),
                buttons: vec![Button::Dismiss(Dismiss::Guardian)],
                stop: false,
            });
        } else if self.welcome && self.open && !self.live() && line.is_none() {
            line = Some(StatusLine {
                text: "Welcome to Skydive".into(),
                detail: Some(self.welcome_words()),
                buttons: vec![Button::Dismiss(Dismiss::Welcome)],
                stop: false,
            });
        }
        if self.voice && self.live() {
            let line = line.get_or_insert_with(|| plain("Listening".into()));
            line.stop = true;
            if !self.muted && line.buttons.is_empty() {
                line.buttons.push(Button::Mute);
            }
        }
        // macOS lets the drawings go at any time.
        if !self.ink.is_empty() {
            line.get_or_insert_with(|| plain("Drawings on screen".into()))
                .buttons
                .push(Button::Clear);
        }
        line
    }

    /// The line's words, and the button that goes with them.
    fn what(&self, now: Instant) -> Option<(String, Option<Button>)> {
        let text = |text: &str| Some((text.to_string(), None));
        if let Some(review) = &self.review {
            let left = review.until.saturating_duration_since(now);
            let what = if review.action.is_empty() {
                "Review this action".to_string()
            } else {
                format!("Review: {}", review.action)
            };
            let mut line = format!("{what} · {:.0} s", left.as_secs_f32().ceil());
            if let Some(keys) = &self.continue_keys {
                line.push_str(&format!(" · {keys} continues"));
            }
            return Some((line, None));
        }
        if let Some(at) = self.reconnect {
            let left = at.saturating_duration_since(now).as_secs_f32().ceil();
            return Some((
                format!("Reconnecting in {left:.0} s. Escape cancels."),
                None,
            ));
        }
        if let Some(usage) = self.usage.as_ref().filter(|usage| usage.exhausted) {
            return Some((usage.text.clone(), None));
        }
        if let Some((text, until)) = &self.notice
            && now < *until
        {
            return Some((text.clone(), None));
        }
        if self.locked && self.live() {
            return text("Paused while the screen is locked");
        }
        if let Some((scope, at)) = self.paused
            && now.duration_since(at) < PAUSED_SHOWN
            && self.phase == Phase::Working
        {
            return text(match scope {
                Scope::Pointer => "Paused while you use the mouse",
                Scope::Input => "Paused while you type or click",
            });
        }
        if self.voice && self.muted && self.live() {
            return Some(("Microphone muted".into(), Some(Button::Unmute)));
        }
        if self.slow_connection && !self.slow_dismissed && self.live() {
            return Some((
                "Slow connection: the model may fall behind".into(),
                Some(Button::Dismiss(Dismiss::SlowConnection)),
            ));
        }
        if let Some(usage) = self.usage.as_ref().filter(|usage| !usage.dismissed) {
            return Some((usage.text.clone(), Some(Button::Dismiss(Dismiss::Usage))));
        }
        let resting = self.phase == Phase::Working && self.resting && !self.safety_check;
        match &self.phase {
            Phase::Error(message) => text(message),
            Phase::Starting(Step::Account) => text("Starting Skydive"),
            Phase::Starting(Step::Permission) => text("Choose a screen to share"),
            Phase::Starting(Step::Screen) => text("Starting screen sharing"),
            Phase::Starting(Step::Input) => text("Taking control of pointer and keyboard"),
            Phase::Starting(Step::Connection) => text("Connecting"),
            Phase::Working if self.safety_check => text("Checking this action for safety"),
            Phase::Working if !self.title.is_empty() => text(&self.title),
            Phase::Working if !resting => text("Working"),
            Phase::Working | Phase::Ready if self.voice => text("Listening"),
            Phase::Ready if !self.title.is_empty() => text(&self.title),
            Phase::Idle if self.voice => text("Starting voice"),
            _ => None,
        }
    }

    /// The first-run card: how to open and stop Skydive here.
    fn welcome_words(&self) -> String {
        let keys = match &self.shortcuts {
            Some(keys) => format!("Your shortcuts: {keys}."),
            None => "Bind codex-skydive-linux toggle and codex-skydive-linux stop to keys \
                     in your desktop's settings."
                .into(),
        };
        format!(
            "Type a request and press Enter; the first one asks which screen to share. \
             Press Esc twice to stop. {keys}"
        )
    }

    /// When the picture changes by the clock alone: a notice goes, a
    /// review's countdown moves on.
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        let review = self.review.as_ref().map(|review| {
            let left = review.until.saturating_duration_since(now);
            // The next whole second of what is left.
            now + Duration::from_nanos(left.subsec_nanos() as u64) + Duration::from_millis(1)
        });
        let notice = self
            .notice
            .as_ref()
            .map(|(_, until)| *until)
            .filter(|until| *until > now);
        let paused = self
            .paused
            .map(|(_, at)| at + PAUSED_SHOWN)
            .filter(|until| *until > now);
        // The reconnect countdown, second by second.
        let reconnect = self.reconnect.filter(|at| *at > now).map(|at| {
            let left = at.duration_since(now);
            now + Duration::from_nanos(left.subsec_nanos() as u64) + Duration::from_millis(1)
        });
        [review, notice, paused, reconnect]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn snapshot(&self, now: Instant) -> Snapshot {
        let composer = (self.open && self.unsupported.is_none()).then(|| Composer {
            kind: if self.voice {
                ComposerKind::Blossom
            } else if self.focused {
                ComposerKind::Focused
            } else {
                ComposerKind::Passive
            },
            busy: self.busy(),
            voice: self.voice,
            mic_level: self.mic_level,
            muted: self.muted,
            history: self.history.clone(),
        });
        let status = self.line(now);
        // The panel shows while Skydive is open or a session runs.
        let debug = (self.debug && (self.open || self.live())).then(|| DebugPanel {
            link: self.link.clone(),
            keys: self.keys.as_ref().map(|keys| {
                let held = if keys.held.is_empty() {
                    "nothing held".to_string()
                } else {
                    format!("holds {}", keys.held.join("+"))
                };
                format!("keyboard: {held} · told {}", keys.told)
            }),
            lines: self.log.shown(),
        });
        let overlay =
            (self.live() || !self.ink.is_empty() || self.pointer.is_some() || debug.is_some())
                .then(|| Overlay {
                    ink: {
                        let mut ink = self.ink.clone();
                        for (_, op) in &self.ink_previews {
                            ink.apply(op.clone(), now);
                        }
                        ink
                    },
                    video: self.video,
                    pointer: self.pointer,
                    clicked: self.clicked,
                    working: self.phase == Phase::Working && !self.resting,
                    erasable: matches!(self.surfaces, Some(Surfaces::LayerShell { .. }))
                        && !(self.phase == Phase::Working && !self.resting),
                    debug,
                });
        Snapshot {
            blur: matches!(self.surfaces, Some(Surfaces::LayerShell { blur: true })),
            shared: self.shared.clone(),
            composer,
            status,
            overlay,
            activation: self.activation.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_prefers_review_then_notice_then_phase() {
        let now = Instant::now();
        let mut state = State::default();
        assert_eq!(state.status(now), None);
        state.phase = Phase::Starting(Step::Screen);
        assert_eq!(
            state.status(now).as_deref(),
            Some("Starting screen sharing")
        );
        state.phase = Phase::Working;
        state.title = "Painting the plane".into();
        assert_eq!(state.status(now).as_deref(), Some("Painting the plane"));
        state.safety_check = true;
        assert_eq!(
            state.status(now).as_deref(),
            Some("Checking this action for safety")
        );
        state.notify("Voice unavailable");
        assert_eq!(state.status(now).as_deref(), Some("Voice unavailable"));
        assert_eq!(
            state
                .status(now + NOTICE + Duration::from_secs(1))
                .as_deref(),
            Some("Checking this action for safety")
        );
        state.review = Some(Review {
            action: "discard document".into(),
            until: now + Duration::from_millis(4200),
        });
        assert_eq!(
            state.status(now).as_deref(),
            Some("Review: discard document · 5 s")
        );
        // The countdown's next step is when 4 s are left.
        let next = state.next_change(now).unwrap();
        assert!(next > now + Duration::from_millis(199) && next < now + Duration::from_millis(210));
    }

    #[test]
    fn an_unsupported_desktop_says_why_and_nothing_else() {
        let now = Instant::now();
        let mut state = State {
            unsupported: Some("Skydive needs a Wayland session"),
            ..State::default()
        };
        assert_eq!(state.snapshot(now).status, None);
        state.open = true;
        state.notify("Voice unavailable");
        let snapshot = state.snapshot(now);
        assert_eq!(snapshot.composer, None);
        assert_eq!(
            snapshot.status.unwrap().text,
            "Skydive needs a Wayland session"
        );
    }

    #[test]
    fn drawings_outlive_the_session_with_a_way_to_clear_them() {
        let now = Instant::now();
        let mut state = State::default();
        assert_eq!(state.snapshot(now).overlay, None);
        let crate::session::protocol::Command::Ink(line) =
            crate::session::protocol::Command::parse(
                &serde_json::json!({
                    "type": "computer.ink", "tool": "pen", "points": ["0,0", "10,10"]
                }),
                0,
            )
        else {
            panic!("a line")
        };
        state.ink.apply(line, now);
        let snapshot = state.snapshot(now);
        assert!(snapshot.overlay.is_some());
        assert_eq!(
            snapshot.status,
            Some(StatusLine {
                text: "Drawings on screen".into(),
                detail: None,
                buttons: vec![Button::Clear],
                stop: false,
            })
        );
        // As on macOS, they can go while the model works.
        state.phase = Phase::Working;
        let status = state.snapshot(now).status.unwrap();
        assert_eq!(
            (status.text.as_str(), status.buttons),
            ("Working", vec![Button::Clear])
        );
    }

    #[test]
    fn a_quiet_model_rests_and_the_users_hand_pauses_it() {
        let now = Instant::now();
        let mut state = State {
            phase: Phase::Working,
            ..State::default()
        };
        assert_eq!(state.status(now).as_deref(), Some("Working"));
        state.resting = true;
        assert_eq!(state.status(now), None);
        assert!(
            !state
                .snapshot(now)
                .overlay
                .is_some_and(|overlay| overlay.working)
        );
        state.title = "Booking the flight".into();
        assert_eq!(state.status(now).as_deref(), Some("Booking the flight"));
        state.paused = Some((Scope::Pointer, now));
        assert_eq!(
            state.status(now).as_deref(),
            Some("Paused while you use the mouse")
        );
        assert_eq!(state.next_change(now), Some(now + PAUSED_SHOWN));
        assert_eq!(
            state.status(now + PAUSED_SHOWN).as_deref(),
            Some("Booking the flight")
        );
    }

    #[test]
    fn cards_and_notices_from_the_connection() {
        let now = Instant::now();
        let mut state = State {
            phase: Phase::Working,
            open: true,
            ..State::default()
        };
        state.guardian = Some(Guardian {
            outcome: GuardianOutcome::Blocked,
            explanation: "Sending money needs your approval.".into(),
        });
        let card = state.snapshot(now).status.unwrap();
        assert_eq!(card.text, "Action blocked by auto-review");
        assert_eq!(
            card.detail.as_deref(),
            Some("Sending money needs your approval.")
        );
        assert_eq!(card.buttons, vec![Button::Dismiss(Dismiss::Guardian)]);
        state.guardian = None;

        state.reconnect = Some(now + Duration::from_millis(1500));
        assert_eq!(
            state.status(now).as_deref(),
            Some("Reconnecting in 2 s. Escape cancels.")
        );
        state.reconnect = None;

        state.slow_connection = true;
        let slow = state.snapshot(now).status.unwrap();
        assert_eq!(slow.buttons, vec![Button::Dismiss(Dismiss::SlowConnection)]);
        state.slow_dismissed = true;
        state.usage = Some(Usage {
            text: "Out of usage until 14:05".into(),
            exhausted: true,
            dismissed: false,
        });
        let out = state.snapshot(now).status.unwrap();
        assert_eq!(
            (out.text.as_str(), out.buttons.len()),
            ("Out of usage until 14:05", 0)
        );

        state.usage = None;
        state.voice = true;
        let voice = state.snapshot(now).status.unwrap();
        assert_eq!((voice.stop, voice.buttons), (true, vec![Button::Mute]));
        state.muted = true;
        let muted = state.snapshot(now).status.unwrap();
        assert_eq!(
            (muted.text.as_str(), muted.buttons),
            ("Microphone muted", vec![Button::Unmute])
        );
    }

    #[test]
    fn the_first_run_card_names_the_shortcuts() {
        let now = Instant::now();
        let mut state = State {
            open: true,
            welcome: true,
            ..State::default()
        };
        let card = state.snapshot(now).status.unwrap();
        assert_eq!(card.text, "Welcome to Skydive");
        assert!(card.detail.unwrap().contains("codex-skydive-linux toggle"));
        state.shortcuts = Some("Open Skydive: Ctrl+Space".into());
        let card = state.snapshot(now).status.unwrap();
        assert!(card.detail.unwrap().contains("Ctrl+Space"));
        state.phase = Phase::Ready;
        assert_eq!(state.snapshot(now).status, None);
    }

    #[test]
    fn the_debug_log_marks_commands_and_folds_repeats() {
        let mut log = DebugLog::default();
        log.add(DebugKind::User, "open the browser");
        log.command("a", "move to 10, 20");
        log.command("b", "click left");
        log.add(DebugKind::User, "your hand on the machine");
        log.add(DebugKind::User, "your hand on the machine");
        log.mark("a", DebugMark::Succeeded);
        log.mark("b", DebugMark::Failed("skydive_own_controls"));
        let lines: Vec<_> = log.lines().cloned().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[1].mark, Some(DebugMark::Succeeded));
        assert_eq!(
            lines[2].mark,
            Some(DebugMark::Failed("skydive_own_controls"))
        );
        assert_eq!(lines[3].repeats, 2);
        for i in 0..DEBUG_KEPT {
            log.command(&i.to_string(), "wait");
        }
        assert_eq!(log.lines().count(), DEBUG_KEPT);
        assert_eq!(log.shown().len(), DEBUG_SHOWN);
        assert_eq!(log.shown().last().unwrap().id.as_deref(), Some("199"));
        log.restart();
        assert_eq!(log.lines().count(), 0);
    }

    #[test]
    fn the_debug_panel_shows_only_when_on_and_open() {
        let now = Instant::now();
        let mut state = State::default();
        state.log.add(DebugKind::Session, "Starting");
        state.open = true;
        assert_eq!(state.snapshot(now).overlay, None);
        state.debug = true;
        state.keys = Some(KeyboardState {
            held: vec!["ctrl".into()],
            told: "mods Control, layout English (US)".into(),
        });
        let overlay = state.snapshot(now).overlay.unwrap();
        let panel = overlay.debug.unwrap();
        assert_eq!(panel.lines[0].text, "Starting");
        assert_eq!(
            panel.keys.as_deref(),
            Some("keyboard: holds ctrl · told mods Control, layout English (US)")
        );
        state.open = false;
        assert_eq!(state.snapshot(now).overlay, None);
    }

    #[test]
    fn the_composer_follows_voice_and_focus() {
        let now = Instant::now();
        let mut state = State {
            open: true,
            focused: true,
            ..State::default()
        };
        let kind = |state: &State| state.snapshot(now).composer.map(|composer| composer.kind);
        assert_eq!(kind(&state), Some(ComposerKind::Focused));
        state.focused = false;
        assert_eq!(kind(&state), Some(ComposerKind::Passive));
        state.voice = true;
        assert_eq!(kind(&state), Some(ComposerKind::Blossom));
        state.open = false;
        assert_eq!(kind(&state), None);
    }
}
