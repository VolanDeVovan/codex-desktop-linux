//! State shared by the session, the control socket and the surfaces.
//!
//! Writers bump `generation`; the surfaces poll it and redraw.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::desktop::{Desktop, Monitor, Unsupported};

/// The steps a session starts in. Each has its own deadline and its own
/// words on the status pill.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// The desktop asks the user which screen to share.
    Permission,
    /// Until the first picture arrives.
    Screen,
    /// Until the pointer and the keyboard can be driven.
    Input,
    /// Until the model answers.
    Connection,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// No session.
    Idle,
    Starting(Step),
    /// Session up, the model waits for the user.
    Ready,
    /// The model is acting.
    Working,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShapeKind {
    Label,
    Box,
    Line,
    Rect,
    Fill,
}

/// One drawing from the model, in video coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub kind: ShapeKind,
    pub from: (f32, f32),
    pub to: (f32, f32),
    pub stroke: Option<u32>,
    pub fill: Option<u32>,
    pub width: f32,
    pub text: String,
    /// Text size in video pixels.
    pub size: f32,
    pub emphasized: bool,
}

/// `#RRGGBB`, `#RRGGBBAA` or one of the server's color names, as RGBA.
pub fn color(name: &str) -> Option<u32> {
    if let Some(hex) = name.strip_prefix('#') {
        let value = u32::from_str_radix(hex, 16).ok()?;
        return match hex.len() {
            6 => Some(value << 8 | 0xff),
            8 => Some(value),
            _ => None,
        };
    }
    Some(match name {
        "black" => 0x101114ff,
        "blue" => 0x3b8effff,
        "cyan" => 0x35d0e6ff,
        "gray" => 0x9aa0a8ff,
        "green" => 0x32c276ff,
        "orange" => 0xff9230ff,
        "primary" => 0xf5f6f8ff,
        "purple" => 0xa878ffff,
        "red" => 0xff5148ff,
        "secondary" => 0xc2c6cdff,
        "white" => 0xffffffff,
        "yellow" => 0xffd23cff,
        _ => return None,
    })
}

/// macOS text styles (size, emphasized) at the scale of the model's picture.
fn text_style(name: &str) -> (f32, bool) {
    match name {
        "largetitle" => (26.0, false),
        "title1" => (22.0, false),
        "title2" => (17.0, false),
        "title3" => (15.0, false),
        "headline" => (13.0, true),
        "callout" => (12.0, false),
        "subheadline" => (11.0, false),
        "footnote" => (10.0, false),
        "caption1" => (10.0, false),
        "caption2" => (9.0, false),
        _ => (13.0, false),
    }
}

fn point(value: &Value) -> Option<(f32, f32)> {
    let list = value.as_array()?;
    Some((
        list.first()?.as_f64()? as f32,
        list.get(1)?.as_f64()? as f32,
    ))
}

impl Shape {
    /// A drawing command (`computer.label`, `box`, `line`, `rect`, `fill`).
    pub fn parse(command: &Value) -> Option<Shape> {
        let style = &command["style"];
        let named = |field: &str| style[field].as_str().and_then(color);
        let width = style["width"].as_f64().unwrap_or(2.5) as f32;
        let kind = match command["type"].as_str()? {
            "computer.label" => ShapeKind::Label,
            "computer.box" => ShapeKind::Box,
            "computer.line" => ShapeKind::Line,
            "computer.rect" => ShapeKind::Rect,
            "computer.fill" => ShapeKind::Fill,
            _ => return None,
        };
        if kind == ShapeKind::Label {
            let at = point(&command["at"])?;
            let (mut size, emphasized) = text_style(style["text_style"].as_str().unwrap_or("body"));
            if let Some(explicit) = style["size"].as_f64() {
                size = explicit as f32;
            }
            return Some(Shape {
                kind,
                from: at,
                to: at,
                stroke: named("color").or(Some(0xffffffff)),
                fill: None,
                width,
                text: command["text"].as_str()?.to_string(),
                size,
                emphasized: emphasized || style["emphasized"].as_bool().unwrap_or(false),
            });
        }
        let (a, b) = (point(&command["from"])?, point(&command["to"])?);
        let (from, to) = if kind == ShapeKind::Line {
            (a, b)
        } else {
            ((a.0.min(b.0), a.1.min(b.1)), (a.0.max(b.0), a.1.max(b.1)))
        };
        let stroke = named("stroke").or(named("color"));
        Some(Shape {
            kind,
            from,
            to,
            stroke: match kind {
                ShapeKind::Fill => None,
                ShapeKind::Rect => stroke,
                _ => stroke.or(Some(0xffffffff)),
            },
            fill: match kind {
                ShapeKind::Fill => named("fill").or(stroke).or(Some(0xffffff40)),
                ShapeKind::Rect => named("fill"),
                _ => None,
            },
            width,
            text: String::new(),
            size: 0.0,
            emphasized: false,
        })
    }
}

/// A rectangle of the shared monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    pub fn scaled(&self, by: f32) -> Rect {
        Rect {
            x: self.x * by,
            y: self.y * by,
            width: self.width * by,
            height: self.height * by,
        }
    }
}

/// A risky action waiting for the user's review.
#[derive(Clone, Debug)]
pub struct Confirm {
    pub text: String,
    pub started: Instant,
    pub total: Duration,
}

pub struct Model {
    pub generation: u64,
    /// What this desktop offers, or why Skydive cannot work on it.
    pub desktop: Result<Desktop, Unsupported>,
    /// The composer is on screen.
    pub open: bool,
    /// The composer holds the keyboard.
    pub focused: bool,
    pub voice: bool,
    /// Microphone level, 0..1.
    pub mic_level: f32,
    pub phase: Phase,
    /// What the model is doing, in its own words.
    pub title: String,
    /// A short message that replaces the title for a few seconds.
    pub notice: Option<(String, Instant)>,
    pub safety_check: bool,
    pub confirm: Option<Confirm>,
    pub shapes: Vec<Shape>,
    /// Where the agent last put the pointer, in video coordinates.
    pub agent: Option<(f32, f32)>,
    pub agent_moved: Option<Instant>,
    pub clicked: Option<Instant>,
    /// Size of the video the model sees.
    pub video: (u32, u32),
    /// The monitor the running session shares.
    pub monitor: Option<Monitor>,
    /// Where Skydive's own pills are on that monitor, in its logical
    /// pixels. They are in the model's picture; its clicks must not land
    /// on them.
    pub pills: Vec<Rect>,
    pub quit: bool,
}

pub type Shared = Arc<Mutex<Model>>;

impl Model {
    pub fn shared(desktop: Result<Desktop, Unsupported>) -> Shared {
        Arc::new(Mutex::new(Model {
            generation: 0,
            desktop,
            open: false,
            focused: false,
            voice: false,
            mic_level: 0.0,
            phase: Phase::Idle,
            title: String::new(),
            notice: None,
            safety_check: false,
            confirm: None,
            shapes: Vec::new(),
            agent: None,
            agent_moved: None,
            clicked: None,
            video: (1024, 640),
            monitor: None,
            pills: Vec::new(),
            quit: false,
        }))
    }

    pub fn touch(&mut self) {
        self.generation += 1;
    }

    pub fn notify(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
        self.touch();
    }

    /// The session is connected or starting.
    pub fn live(&self) -> bool {
        matches!(
            self.phase,
            Phase::Starting(_) | Phase::Ready | Phase::Working
        )
    }

    /// The model acts, or the session is on its way there.
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Starting(_) | Phase::Working)
    }

    /// What the surfaces can be made of here, supported desktop or not.
    pub fn surfaces(&self) -> Option<crate::desktop::SurfaceKind> {
        match &self.desktop {
            Ok(desktop) => Some(desktop.surfaces),
            Err(why) => why.surfaces,
        }
    }

    /// Why Skydive cannot work on this desktop, if it cannot.
    pub fn unsupported(&self) -> Option<&str> {
        self.desktop.as_ref().err().map(|why| why.reason.as_str())
    }

    /// The line the status pill shows, if any.
    pub fn status(&self) -> Option<String> {
        if let Some(reason) = self.unsupported() {
            return self.open.then(|| reason.to_string());
        }
        if let Some(confirm) = &self.confirm {
            let left = confirm.total.saturating_sub(confirm.started.elapsed());
            return Some(format!(
                "{} · {:.0} s",
                confirm.text,
                left.as_secs_f32().ceil()
            ));
        }
        if let Some((text, at)) = &self.notice
            && at.elapsed() < Duration::from_secs(6)
        {
            return Some(text.clone());
        }
        match &self.phase {
            Phase::Error(message) => Some(message.clone()),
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
}

/// What the surfaces and the control socket ask of the session.
#[derive(Debug)]
pub enum Cmd {
    /// A typed request.
    Submit(String),
    /// Turn the microphone on or off.
    Voice(bool),
    /// End the task and the session.
    Stop,
    /// The user's answer to a review.
    Confirm(bool),
    /// The user's hand is on the pointer or the keyboard.
    UserActivity,
    ClearDrawings,
    SettingsChanged,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_the_drawing_commands_the_server_sends() {
        let rect = Shape::parse(
            &json!({"style":{"fill":"#32c27660","stroke":"green","width":3.0},
            "type":"computer.rect","from":[954,190],"to":[754,110]}),
        )
        .unwrap();
        assert_eq!((rect.from, rect.to), ((754.0, 110.0), (954.0, 190.0)));
        assert_eq!(
            (rect.fill, rect.stroke),
            (Some(0x32c27660), Some(0x32c276ff))
        );
        let label = Shape::parse(
            &json!({"at":[384,530],"style":{"color":"cyan","text_style":"largetitle"},
            "type":"computer.label","text":"Label"}),
        )
        .unwrap();
        assert_eq!(
            (label.kind, label.size, label.text.as_str()),
            (ShapeKind::Label, 26.0, "Label")
        );
        let fill = Shape::parse(&json!({"style":{"fill":"purple"},"type":"computer.fill",
            "from":[754,270],"to":[954,350]}))
        .unwrap();
        assert_eq!((fill.fill, fill.stroke), (Some(0xa878ffff), None));
        let line = Shape::parse(
            &json!({"style":{"stroke":"orange","width":4.0},"type":"computer.line",
            "from":[70,300],"to":[270,260]}),
        )
        .unwrap();
        assert_eq!(
            (line.from, line.to, line.width),
            ((70.0, 300.0), (270.0, 260.0), 4.0)
        );
        assert!(Shape::parse(&json!({"type":"computer.clear"})).is_none());
    }

    #[test]
    fn status_prefers_review_then_notice_then_phase() {
        let shared = Model::shared(Ok(Desktop {
            input: crate::desktop::InputKind::Wlr,
            surfaces: crate::desktop::SurfaceKind::LayerShell { blur: false },
        }));
        let mut model = shared.lock().unwrap();
        assert_eq!(model.status(), None);
        model.phase = Phase::Starting(Step::Screen);
        assert_eq!(model.status().as_deref(), Some("Starting screen sharing"));
        model.phase = Phase::Working;
        model.title = "Painting the plane".into();
        assert_eq!(model.status().as_deref(), Some("Painting the plane"));
        model.safety_check = true;
        assert_eq!(
            model.status().as_deref(),
            Some("Checking this action for safety")
        );
        model.notify("Microphone muted");
        assert_eq!(model.status().as_deref(), Some("Microphone muted"));
        model.confirm = Some(Confirm {
            text: "Review this click".into(),
            started: Instant::now(),
            total: Duration::from_secs(5),
        });
        assert_eq!(model.status().as_deref(), Some("Review this click · 5 s"));
    }

    #[test]
    fn an_unsupported_desktop_says_why_and_nothing_else() {
        let shared = Model::shared(Err(Unsupported {
            reason: "Skydive needs a Wayland session".into(),
            surfaces: None,
        }));
        let mut model = shared.lock().unwrap();
        assert_eq!(model.status(), None);
        model.open = true;
        model.notify("Microphone muted");
        assert_eq!(
            model.status().as_deref(),
            Some("Skydive needs a Wayland session")
        );
    }

    #[test]
    fn a_rectangle_scales_with_the_video() {
        let pill = Rect {
            x: 680.0,
            y: 12.0,
            width: 560.0,
            height: 52.0,
        };
        let in_video = pill.scaled(1024.0 / 1920.0);
        assert!(in_video.contains(512.0, 20.0));
        assert!(!in_video.contains(512.0, 40.0));
    }
}
