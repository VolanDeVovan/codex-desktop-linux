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
use crate::ink::Ink;
use crate::input::KeyboardState;
use crate::session::link::LinkLine;

/// How long a notice stays on the status pill.
const NOTICE: Duration = Duration::from_secs(6);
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
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusLine {
    pub text: String,
    /// A stop button: the blossom has none of its own.
    pub stop: bool,
    /// A button that wipes the drawings.
    pub clear: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub ink: Ink,
    pub video: (u32, u32),
    pub pointer: Option<((f32, f32), Instant)>,
    pub clicked: Option<Instant>,
    /// The halo stays while the model works and fades when it rests.
    pub working: bool,
    /// The debug panel, when it is on.
    pub debug: Option<DebugPanel>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DebugPanel {
    pub link: Vec<LinkLine>,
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

    /// The line of the status pill.
    pub fn status(&self, now: Instant) -> Option<String> {
        if let Some(reason) = self.unsupported {
            return self.open.then(|| reason.to_string());
        }
        if let Some(review) = &self.review {
            let left = review.until.saturating_duration_since(now);
            let what = if review.action.is_empty() {
                "Review this action".to_string()
            } else {
                format!("Review: {}", review.action)
            };
            return Some(format!("{what} · {:.0} s", left.as_secs_f32().ceil()));
        }
        if let Some((text, until)) = &self.notice
            && now < *until
        {
            return Some(text.clone());
        }
        match &self.phase {
            Phase::Error(message) => Some(message.clone()),
            Phase::Starting(Step::Account) => Some("Starting Skydive".into()),
            Phase::Starting(Step::Permission) => Some("Choose a screen to share".into()),
            Phase::Starting(Step::Screen) => Some("Starting screen sharing".into()),
            Phase::Starting(Step::Input) => Some("Taking control of pointer and keyboard".into()),
            Phase::Starting(Step::Connection) => Some("Connecting".into()),
            Phase::Working if self.safety_check => Some("Checking this action for safety".into()),
            Phase::Working if !self.title.is_empty() => Some(self.title.clone()),
            Phase::Working => Some("Working".into()),
            Phase::Ready if self.voice => Some("Listening".into()),
            Phase::Ready if !self.title.is_empty() => Some(self.title.clone()),
            Phase::Idle if self.voice => Some("Starting voice".into()),
            _ => None,
        }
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
        [review, notice].into_iter().flatten().min()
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
        });
        let clear = !self.ink.is_empty() && self.phase != Phase::Working;
        let status = match self.status(now) {
            None if !clear => None,
            text => Some(StatusLine {
                text: text.unwrap_or_else(|| "Drawings on screen".into()),
                stop: self.voice && self.live(),
                clear,
            }),
        };
        // The panel shows while Skydive is open or a session runs.
        let debug = (self.debug && (self.open || self.live())).then(|| DebugPanel {
            link: self.link.clone(),
            lines: self.log.shown(),
        });
        let overlay =
            (self.live() || !self.ink.is_empty() || self.pointer.is_some() || debug.is_some())
                .then(|| Overlay {
                    ink: self.ink.clone(),
                    video: self.video,
                    pointer: self.pointer,
                    clicked: self.clicked,
                    working: self.phase == Phase::Working,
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
        let line = crate::ink::Op::from_command(&serde_json::json!({
            "type": "computer.ink", "points": [[0, 0], [10, 10]]
        }))
        .expect("a line");
        state.ink.apply(line, now);
        let snapshot = state.snapshot(now);
        assert!(snapshot.overlay.is_some());
        assert_eq!(
            snapshot.status,
            Some(StatusLine {
                text: "Drawings on screen".into(),
                stop: false,
                clear: true
            })
        );
        state.phase = Phase::Working;
        assert!(!state.snapshot(now).status.unwrap().clear);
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
        let overlay = state.snapshot(now).overlay.unwrap();
        assert_eq!(overlay.debug.unwrap().lines[0].text, "Starting");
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
