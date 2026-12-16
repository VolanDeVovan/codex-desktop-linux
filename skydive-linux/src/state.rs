//! What the helper is doing, as the core keeps it, and what of it the
//! surfaces show.
//!
//! The core owns one `State` and is the only one to change it. After every
//! change it publishes a `Snapshot`: a value the surfaces can draw without
//! asking anybody anything. The words are macOS's.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::desktop::{SharedOutput, Surfaces};
use crate::ink::{Ink, Scene};
use crate::input::KeyboardState;
use crate::issue::{self, Issue};
use crate::session::link::LinkLine;

/// How long a notice stays on the status pill.
const NOTICE: Duration = Duration::from_secs(6);
/// How many requests the composer recalls.
pub const HISTORY_KEPT: usize = 50;
/// How many lines the debug log keeps, and how many of them the panel shows.
const DEBUG_KEPT: usize = 200;
const DEBUG_SHOWN: usize = 18;

/// How far the start of a session has come, as far as the user sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The desktop's screen-sharing dialog is up (Linux's one step).
    Permission,
    Connecting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// No session.
    Idle,
    Starting(Step),
    /// A session that waits for a request.
    Ready,
    /// The model works.
    Working,
}

/// A click the model put up for review.
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    /// The model's name for what the click does.
    pub action: String,
    pub until: Instant,
}

/// What the user can wave away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dismiss {
    Issue,
    SlowConnection,
    Usage,
}

/// A button on the status pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Issue(issue::Action),
    Dismiss(Dismiss),
    Mute,
    Unmute,
    /// Where the overlay takes no clicks (GNOME) and the drawings' × with
    /// it, the drawings go from here.
    EraseDrawings,
}

impl Button {
    pub fn label(self) -> &'static str {
        match self {
            Button::Issue(action) => action.label(),
            Button::Dismiss(_) => "Dismiss",
            Button::Mute => "Mute",
            Button::Unmute => "Unmute microphone",
            Button::EraseDrawings => "Erase drawings",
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
    /// Its result: the status and the code.
    Ended(&'static str, Option<&'static str>),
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
    /// The microphone is muted; voice goes on.
    pub muted: bool,
    pub phase: Phase,
    /// The model's name for what it is doing (`computer.label.updated`).
    pub title: String,
    /// What went wrong, until the user waves it away or tries again.
    pub issue: Option<Issue>,
    /// A passing remark of macOS's ("Voice unavailable"), and when it goes.
    pub notice: Option<(String, Instant)>,
    pub safety_check: bool,
    pub review: Option<Review>,
    /// The model's ink; it outlives the session until cleared.
    pub ink: Ink,
    /// Where the model's pointer is going, in display points, and since
    /// when.
    pub pointer: Option<((f32, f32), Instant)>,
    /// Where the shared screen last showed the pointer, in display points:
    /// the user's hand when the model rests. Known only while a session
    /// captures the screen.
    pub user_pointer: Option<(f32, f32)>,
    pub clicked: Option<Instant>,
    /// The output the session shares; the surfaces go there.
    pub shared: Option<SharedOutput>,
    /// Its logical size, in points.
    pub display: (f64, f64),
    /// The activation token of the last `toggle` or `open`.
    pub activation: Option<Arc<str>>,
    /// The developer debug panel is on.
    pub debug: bool,
    pub log: DebugLog,
    /// How the connection does, while a session has one.
    pub link: Vec<LinkLine>,
    /// What the model's keyboard holds and last told the compositor.
    pub keys: Option<KeyboardState>,
    /// The desktop is locked: the hands take nothing.
    pub locked: bool,
    /// The composer's recall, oldest first.
    pub history: Vec<String>,
    /// The keys bound to continuing a review, in words.
    pub continue_keys: Option<String>,
    /// The connection is too slow for the model to keep up, and whether
    /// the user waved that away for this session.
    pub slow_connection: bool,
    pub slow_dismissed: bool,
    /// Work goes on on credits, and whether the user waved that away.
    pub using_credits: bool,
    pub usage_dismissed: bool,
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
            muted: false,
            phase: Phase::Idle,
            title: String::new(),
            issue: None,
            notice: None,
            safety_check: false,
            review: None,
            ink: Ink::default(),
            pointer: None,
            user_pointer: None,
            clicked: None,
            shared: None,
            display: (1024.0, 640.0),
            activation: None,
            debug: false,
            log: DebugLog::default(),
            link: Vec::new(),
            keys: None,
            locked: false,
            history: Vec::new(),
            continue_keys: None,
            slow_connection: false,
            slow_dismissed: false,
            using_credits: false,
            usage_dismissed: false,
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
    /// What the ink shows, in display points.
    pub ink: Scene,
    /// The shared display's logical size: the overlay's units.
    pub display: (f64, f64),
    pub pointer: Option<((f32, f32), Instant)>,
    /// The pointer as the screen shows it, in display points: a drawing's
    /// × shows when it hovers the drawing. Unknown, every drawing shows
    /// its ×.
    pub user_pointer: Option<(f32, f32)>,
    pub clicked: Option<Instant>,
    /// The halo stays while the model works and fades when it rests.
    pub working: bool,
    /// Drawings have their × (layer-shell surfaces, the model at rest).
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

    /// Show an issue; the session, if any, is over or goes on without
    /// what failed.
    pub fn fail(&mut self, issue: Issue) {
        self.issue = Some(issue);
    }

    /// The words of the status pill.
    pub fn status(&self, now: Instant) -> Option<String> {
        self.line(now).map(|line| line.text)
    }

    /// The status pill, most pressing first.
    fn line(&self, now: Instant) -> Option<StatusLine> {
        let plain = |text: &str| StatusLine {
            text: text.to_string(),
            detail: None,
            buttons: Vec::new(),
            stop: false,
        };
        if let Some(reason) = self.unsupported {
            return self.open.then(|| plain(reason));
        }
        let mut line = if let Some(issue) = &self.issue {
            Some(StatusLine {
                text: issue.title.clone(),
                detail: issue.detail.clone(),
                buttons: issue
                    .kind
                    .actions()
                    .iter()
                    .map(|action| Button::Issue(*action))
                    .chain([Button::Dismiss(Dismiss::Issue)])
                    .collect(),
                stop: false,
            })
        } else {
            self.what(now)
        };
        if self.voice && self.live() {
            let line = line.get_or_insert_with(|| plain("Listening"));
            line.stop = true;
            if !self.muted && line.buttons.is_empty() {
                line.buttons.push(Button::Mute);
            }
        }
        if !self.ink.is_empty() && matches!(self.surfaces, Some(Surfaces::X11)) {
            if let Some(line) = &mut line {
                line.buttons.push(Button::EraseDrawings);
            } else if self.open {
                line = Some(StatusLine {
                    buttons: vec![Button::EraseDrawings],
                    ..plain("")
                });
            }
        }
        line
    }

    fn what(&self, now: Instant) -> Option<StatusLine> {
        let line = |text: &str, button: Option<Button>| {
            Some(StatusLine {
                text: text.to_string(),
                detail: None,
                buttons: button.into_iter().collect(),
                stop: false,
            })
        };
        if let Some(review) = &self.review {
            let left = review.until.saturating_duration_since(now);
            let mut text = format!(
                "{} · {:.0} s",
                if review.action.is_empty() {
                    "continue"
                } else {
                    &review.action
                },
                left.as_secs_f32().ceil()
            );
            if let Some(keys) = &self.continue_keys {
                text.push_str(&format!(" · {keys} continues"));
            }
            return line(&text, None);
        }
        if let Some((text, until)) = &self.notice
            && now < *until
        {
            return line(text, None);
        }
        if self.safety_check {
            return line("Checking this action for safety…", None);
        }
        if self.voice && self.muted && self.live() {
            return line("Microphone muted", Some(Button::Unmute));
        }
        if self.slow_connection && !self.slow_dismissed && self.live() {
            return line(
                "Slow connection",
                Some(Button::Dismiss(Dismiss::SlowConnection)),
            );
        }
        if self.using_credits && !self.usage_dismissed && self.live() {
            return line("Using credits", Some(Button::Dismiss(Dismiss::Usage)));
        }
        match self.phase {
            Phase::Starting(Step::Permission) => line("Choose a screen to share", None),
            Phase::Starting(Step::Connecting) if self.voice => line("Starting voice…", None),
            Phase::Starting(Step::Connecting) => line("Connecting", None),
            Phase::Working if !self.title.is_empty() => line(&self.title, None),
            Phase::Working => line("Working", None),
            Phase::Ready if self.voice => line("Listening", None),
            Phase::Ready if !self.title.is_empty() => line(&self.title, None),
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
        let working = self.phase == Phase::Working;
        let overlay =
            (self.live() || !self.ink.is_empty() || self.pointer.is_some() || debug.is_some())
                .then(|| Overlay {
                    ink: self.ink.scene(),
                    display: self.display,
                    pointer: self.pointer,
                    user_pointer: self.user_pointer,
                    clicked: self.clicked,
                    working,
                    erasable: matches!(self.surfaces, Some(Surfaces::LayerShell { .. }))
                        && !working,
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
    use crate::issue::Kind;

    #[test]
    fn status_prefers_issue_then_review_then_notice_then_phase() {
        let now = Instant::now();
        let mut state = State::default();
        assert_eq!(state.status(now), None);
        state.phase = Phase::Starting(Step::Permission);
        assert_eq!(
            state.status(now).as_deref(),
            Some("Choose a screen to share")
        );
        state.phase = Phase::Starting(Step::Connecting);
        assert_eq!(state.status(now).as_deref(), Some("Connecting"));
        state.phase = Phase::Working;
        assert_eq!(state.status(now).as_deref(), Some("Working"));
        state.title = "Painting the plane".into();
        assert_eq!(state.status(now).as_deref(), Some("Painting the plane"));
        state.safety_check = true;
        assert_eq!(
            state.status(now).as_deref(),
            Some("Checking this action for safety…")
        );
        state.notify("Voice unavailable");
        assert_eq!(state.status(now).as_deref(), Some("Voice unavailable"));
        assert_eq!(
            state
                .status(now + NOTICE + Duration::from_secs(1))
                .as_deref(),
            Some("Checking this action for safety…")
        );
        state.review = Some(Review {
            action: "discard document".into(),
            until: now + Duration::from_millis(4200),
        });
        assert_eq!(state.status(now).as_deref(), Some("discard document · 5 s"));
        let next = state.next_change(now).unwrap();
        assert!(next > now + Duration::from_millis(199) && next < now + Duration::from_millis(210));
        state.fail(Issue::new(Kind::Disconnected).detail("The Transceiver data channel closed."));
        let line = state.line(now).unwrap();
        assert_eq!(line.text, "Connection lost");
        assert_eq!(
            line.buttons,
            vec![
                Button::Issue(issue::Action::TryAgain),
                Button::Dismiss(Dismiss::Issue)
            ]
        );
        assert_eq!(
            line.detail.as_deref(),
            Some("The Transceiver data channel closed.")
        );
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
    fn voice_slow_connection_and_credits() {
        let now = Instant::now();
        let mut state = State {
            phase: Phase::Ready,
            voice: true,
            ..State::default()
        };
        let line = state.line(now).unwrap();
        assert_eq!((line.text.as_str(), line.stop), ("Listening", true));
        assert_eq!(line.buttons, vec![Button::Mute]);
        state.muted = true;
        assert_eq!(state.line(now).unwrap().buttons, vec![Button::Unmute]);
        state.voice = false;
        state.slow_connection = true;
        assert_eq!(state.status(now).as_deref(), Some("Slow connection"));
        state.slow_dismissed = true;
        state.using_credits = true;
        assert_eq!(state.status(now).as_deref(), Some("Using credits"));
        state.voice = true;
        state.muted = false;
        state.phase = Phase::Starting(Step::Connecting);
        state.using_credits = false;
        assert_eq!(state.status(now).as_deref(), Some("Starting voice…"));
    }

    #[test]
    fn the_debug_log_marks_commands_and_folds_repeats() {
        let mut log = DebugLog::default();
        log.add(DebugKind::Session, "connecting");
        log.add(DebugKind::Session, "connecting");
        log.command("a", "click left");
        log.mark("a", DebugMark::Ended("failed", Some("invalid_command")));
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].repeats, 2);
        assert_eq!(
            lines[1].mark,
            Some(DebugMark::Ended("failed", Some("invalid_command")))
        );
    }

    #[test]
    fn the_composer_follows_voice_and_focus() {
        let now = Instant::now();
        let mut state = State {
            open: true,
            ..State::default()
        };
        assert_eq!(
            state.snapshot(now).composer.unwrap().kind,
            ComposerKind::Passive
        );
        state.focused = true;
        assert_eq!(
            state.snapshot(now).composer.unwrap().kind,
            ComposerKind::Focused
        );
        state.voice = true;
        assert_eq!(
            state.snapshot(now).composer.unwrap().kind,
            ComposerKind::Blossom
        );
    }
}
