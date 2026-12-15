//! What the helper is doing, as the core keeps it, and what of it the
//! surfaces show.
//!
//! The core owns one `State` and is the only one to change it. After every
//! change it publishes a `Snapshot`: a value the surfaces can draw without
//! asking anybody anything.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::desktop::{SharedOutput, Surfaces};
use crate::session::protocol::Shape;

/// How long a notice stays on the status pill.
const NOTICE: Duration = Duration::from_secs(6);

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
    /// The model's drawings; they outlive the session until cleared.
    pub shapes: Vec<Shape>,
    /// Where the model's pointer is going, in video pixels, and since when.
    pub pointer: Option<((f32, f32), Instant)>,
    pub clicked: Option<Instant>,
    pub video: (u32, u32),
    /// The output the session shares; the surfaces go there.
    pub shared: Option<SharedOutput>,
    /// The activation token of the last `toggle` or `open`.
    pub activation: Option<Arc<str>>,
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
            shapes: Vec::new(),
            pointer: None,
            clicked: None,
            video: (1024, 640),
            shared: None,
            activation: None,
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
    pub shapes: Vec<Shape>,
    pub video: (u32, u32),
    pub pointer: Option<((f32, f32), Instant)>,
    pub clicked: Option<Instant>,
    /// The halo stays while the model works and fades when it rests.
    pub working: bool,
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
        let clear = !self.shapes.is_empty() && self.phase != Phase::Working;
        let status = match self.status(now) {
            None if !clear => None,
            text => Some(StatusLine {
                text: text.unwrap_or_else(|| "Drawings on screen".into()),
                stop: self.voice && self.live(),
                clear,
            }),
        };
        let overlay =
            (self.live() || !self.shapes.is_empty() || self.pointer.is_some()).then(|| Overlay {
                shapes: self.shapes.clone(),
                video: self.video,
                pointer: self.pointer,
                clicked: self.clicked,
                working: self.phase == Phase::Working,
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
        let crate::session::protocol::Command::Draw(shape) =
            crate::session::protocol::Command::parse(&serde_json::json!({
                "type": "computer.line", "from": [0, 0], "to": [10, 10]
            }))
        else {
            panic!("a line")
        };
        state.shapes.push(shape);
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
