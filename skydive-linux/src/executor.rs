//! Runs `computer.*` commands from the model, one at a time, and reports
//! each result.
//!
//! The input backends only know positions, buttons and keys; what a click,
//! a glide or a held key is, is decided here.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::{Value, json};

use crate::desktop::{Access, Monitor};
use crate::input::{self, Button, Input, Keysym, keysym_for_char, keysym_for_key, modifier_name};
use crate::model::Rect;

/// How long the input backend may take to become ready.
pub const INPUT_DEADLINE: Duration = Duration::from_secs(5);

/// The code of a click the executor refuses because the pointer is on one
/// of Skydive's own pills. The session's context tells the model about it.
pub const OWN_CONTROLS: &str = "skydive_own_controls";

/// Why a command failed, as the server takes it: a `failed` result carries
/// a code word and nothing else (free text in any field is rejected as an
/// invalid event). The words say what went wrong to the model; the detail
/// stays in the helper's log.
#[derive(Debug)]
struct Refused(&'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

fn refused(code: &'static str, detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(Refused(code)).context(detail.to_string())
}

/// The code of a failure: the one it was refused with, or the input
/// backend's.
fn code_of(err: &anyhow::Error) -> &'static str {
    err.downcast_ref::<Refused>()
        .map_or("input_failed", |refused| refused.0)
}

pub struct Job {
    pub command_id: String,
    pub command: Value,
}

/// What the session and the executor share while commands run.
pub struct Control {
    /// Set when the user takes over: the running command stops at its next
    /// step and reports `interrupted`.
    pub interrupt: AtomicBool,
    /// Pointer speed in video pixels per second, as f64 bits.
    speed: AtomicU64,
    /// When the executor last gave the desktop any input.
    injected: Mutex<Instant>,
    /// Where the executor put the pointer lately, in video pixels.
    trail: Mutex<VecDeque<(f64, f64)>>,
    /// Where the pointer is, in video pixels.
    pointer: Mutex<(f64, f64)>,
    /// Skydive's own pills, in video pixels.
    own_surfaces: Mutex<Vec<Rect>>,
}

impl Control {
    pub fn new(speed: f64, video: (u32, u32)) -> Arc<Self> {
        Arc::new(Self {
            interrupt: AtomicBool::new(false),
            speed: AtomicU64::new(speed.to_bits()),
            injected: Mutex::new(Instant::now()),
            trail: Mutex::new(Default::default()),
            pointer: Mutex::new((video.0 as f64 / 2.0, video.1 as f64 / 2.0)),
            own_surfaces: Mutex::new(Vec::new()),
        })
    }

    pub fn set_speed(&self, speed: f64) {
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
    }

    fn speed(&self) -> f64 {
        f64::from_bits(self.speed.load(Ordering::Relaxed))
    }

    pub fn set_own_surfaces(&self, surfaces: Vec<Rect>) {
        *self.own_surfaces.lock().unwrap() = surfaces;
    }

    /// The pointer rests on one of Skydive's own pills.
    fn on_own_surface(&self) -> bool {
        let (x, y) = self.pointer();
        self.own_surfaces
            .lock()
            .unwrap()
            .iter()
            .any(|surface| surface.contains(x as f32, y as f32))
    }

    /// Input is about to reach the desktop, or just did.
    fn touched(&self) {
        *self.injected.lock().unwrap() = Instant::now();
    }

    /// How long ago the executor last gave the desktop any input.
    pub fn since_injection(&self) -> Duration {
        self.injected.lock().unwrap().elapsed()
    }

    pub fn pointer(&self) -> (f64, f64) {
        *self.pointer.lock().unwrap()
    }

    /// The user moved the pointer there.
    pub fn user_moved_pointer(&self, x: f64, y: f64) {
        *self.pointer.lock().unwrap() = (x, y);
    }

    fn placed(&self, at: (f64, f64)) {
        *self.pointer.lock().unwrap() = at;
        let mut trail = self.trail.lock().unwrap();
        if trail.len() == 512 {
            trail.pop_front();
        }
        trail.push_back(at);
    }

    /// The pointer at this place is where the executor put it. Any place
    /// of its recent way counts: a frame carries the position of the moment
    /// the picture last changed, which can be seconds old.
    pub fn put_pointer_near(&self, x: f64, y: f64, within: f64) -> bool {
        let trail = self.trail.lock().unwrap();
        trail
            .iter()
            .any(|(px, py)| ((x - px).powi(2) + (y - py).powi(2)).sqrt() <= within)
    }

    fn interrupted(&self) -> bool {
        self.interrupt.load(Ordering::Relaxed)
    }
}

pub struct Report {
    pub command_id: String,
    pub status: &'static str,
    /// Why a command did not run to its end: `user_input` for an
    /// interrupted one, the failure's code for a failed one.
    pub code: Option<&'static str>,
    pub timestamp_ms: u64,
    pub held_modifiers: Vec<&'static str>,
}

impl Report {
    pub fn to_result(&self) -> Value {
        let mut result = json!({
            "command_id": self.command_id,
            "status": self.status,
            "timestamp": self.timestamp_ms,
        });
        if let Some(code) = self.code {
            result["code"] = json!(code);
        }
        result
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Resolve `{absolute: n}` or `{relative: n}` against the current coordinate.
fn coordinate(value: &Value, current: f64) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    if let Some(n) = value.get("absolute").and_then(Value::as_f64) {
        return Some(n);
    }
    value
        .get("relative")
        .and_then(Value::as_f64)
        .map(|n| current + n)
}

/// Sleep in short steps; false when the user took over meanwhile.
fn pause(control: &Control, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if control.interrupted() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline - Instant::now()));
    }
    !control.interrupted()
}

/// Press and release a button `count` times.
pub fn click(input: &mut dyn Input, button: Button, count: u32) -> Result<()> {
    for index in 0..count.max(1) {
        if index > 0 {
            std::thread::sleep(Duration::from_millis(70));
        }
        input.button(button, true)?;
        std::thread::sleep(Duration::from_millis(25));
        input.button(button, false)?;
    }
    Ok(())
}

/// Press keys in order and release them in reverse: "ctrl", "v".
pub fn chord(input: &mut dyn Input, keys: &[&str]) -> Result<()> {
    let keysyms = keys
        .iter()
        .map(|key| {
            keysym_for_key(key).ok_or_else(|| refused("unknown_key", format!("unknown key {key}")))
        })
        .collect::<Result<Vec<_>>>()?;
    for keysym in &keysyms {
        input.key(*keysym, true)?;
    }
    for keysym in keysyms.iter().rev() {
        input.key(*keysym, false)?;
    }
    Ok(())
}

/// The input devices and what the model holds down on them.
struct Hand<'a> {
    input: Box<dyn Input>,
    control: &'a Control,
    /// Keys held by `computer.hold`, in the order they went down.
    keys: Vec<Keysym>,
    /// The button `computer.drag` holds.
    button: Option<Button>,
}

impl Hand<'_> {
    /// Move the pointer along a straight line at the configured speed;
    /// false when the user took over on the way.
    fn glide(&mut self, x: f64, y: f64) -> Result<bool> {
        let (x0, y0) = self.control.pointer();
        let distance = ((x - x0).powi(2) + (y - y0).powi(2)).sqrt();
        let steps = ((distance / self.control.speed() * 100.0).ceil() as u32).clamp(1, 150);
        for step in 1..=steps {
            if self.control.interrupted() {
                return Ok(false);
            }
            // Ease out: fast start, soft landing.
            let t = 1.0 - (1.0 - step as f64 / steps as f64).powi(2);
            let at = (x0 + (x - x0) * t, y0 + (y - y0) * t);
            self.control.touched();
            self.control.placed(at);
            self.input.move_to(at.0, at.1)?;
            if step < steps {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.control.touched();
        Ok(true)
    }

    /// Let go of everything the model holds.
    fn release_all(&mut self) -> Result<()> {
        self.control.touched();
        if let Some(button) = self.button.take() {
            self.input.button(button, false)?;
        }
        while let Some(keysym) = self.keys.pop() {
            self.input.key(keysym, false)?;
        }
        self.control.touched();
        Ok(())
    }

    fn held_modifiers(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = Vec::new();
        for name in self.keys.iter().filter_map(|keysym| modifier_name(*keysym)) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    fn execute(&mut self, command: &Value) -> Result<&'static str> {
        let control = self.control;
        match command["type"].as_str().unwrap_or("") {
            "computer.move" => {
                let (cx, cy) = control.pointer();
                let x = coordinate(&command["x"], cx)
                    .ok_or_else(|| refused("invalid_command", "move without x"))?;
                let y = coordinate(&command["y"], cy)
                    .ok_or_else(|| refused("invalid_command", "move without y"))?;
                if !self.glide(x, y)? {
                    return Ok("interrupted");
                }
            }
            "computer.click" => {
                if control.on_own_surface() {
                    return Err(refused(
                        OWN_CONTROLS,
                        "the pointer is on one of Skydive's own pills",
                    ));
                }
                let button = Button::named(command["button"].as_str().unwrap_or("left"));
                let count = command["count"]
                    .as_u64()
                    .or_else(|| command["clicks"].as_u64())
                    .unwrap_or(1) as u32;
                control.touched();
                click(self.input.as_mut(), button, count)?;
            }
            "computer.drag" => {
                if control.on_own_surface() {
                    return Err(refused(
                        OWN_CONTROLS,
                        "the pointer is on one of Skydive's own pills",
                    ));
                }
                let button = Button::named(command["button"].as_str().unwrap_or("left"));
                control.touched();
                self.input.button(button, true)?;
                self.button = Some(button);
            }
            "computer.press" => {
                let keysym = if let Some(key) = command["key"].as_str() {
                    keysym_for_key(key)
                        .ok_or_else(|| refused("unknown_key", format!("unknown key {key}")))?
                } else if let Some(c) = command["character"].as_str().and_then(|s| s.chars().next())
                {
                    keysym_for_char(c)
                } else {
                    return Err(refused("invalid_command", "press without key or character"));
                };
                control.touched();
                self.input.key(keysym, true)?;
                self.input.key(keysym, false)?;
            }
            "computer.hold" => {
                let key = command["key"]
                    .as_str()
                    .ok_or_else(|| refused("invalid_command", "hold without key"))?;
                let keysym = keysym_for_key(key)
                    .ok_or_else(|| refused("unknown_key", format!("unknown key {key}")))?;
                control.touched();
                if !self.keys.contains(&keysym) {
                    self.input.key(keysym, true)?;
                    self.keys.push(keysym);
                }
            }
            "computer.release" => self.release_all()?,
            "computer.text" => {
                let text = command["text"]
                    .as_str()
                    .ok_or_else(|| refused("invalid_command", "text without text"))?;
                control.touched();
                self.input.text(text)?;
            }
            "computer.scroll" => {
                let dy = command["dy"]
                    .as_f64()
                    .or_else(|| command["y"].as_f64())
                    .unwrap_or(0.0);
                let dx = command["dx"]
                    .as_f64()
                    .or_else(|| command["x"].as_f64())
                    .unwrap_or(0.0);
                control.touched();
                self.input.scroll(dx, dy)?;
            }
            "computer.sleep" => {
                let ms = command["ms"].as_f64().unwrap_or(0.0).clamp(0.0, 10_000.0) as u64;
                if !pause(control, Duration::from_millis(ms)) {
                    return Ok("interrupted");
                }
            }
            "computer.stop" => {}
            "computer.hotkey" => {
                return Err(refused(
                    "unsupported_command",
                    "no symbolic hotkeys on this platform",
                ));
            }
            other => {
                return Err(refused(
                    "unsupported_command",
                    format!("unsupported command {other}"),
                ));
            }
        }
        control.touched();
        Ok("succeeded")
    }
}

/// Executor thread: opens the input backend, says through `ready` whether
/// it could, then takes jobs until the sender is dropped and keeps the
/// backend's connection serviced in between.
pub fn run(
    access: Access,
    monitor: Monitor,
    video: (u32, u32),
    control: Arc<Control>,
    jobs: Receiver<Job>,
    reports: Sender<Report>,
    ready: impl FnOnce(Result<()>),
) {
    let input = match input::open(access, &monitor, video, INPUT_DEADLINE) {
        Ok(input) => {
            ready(Ok(()));
            input
        }
        Err(err) => {
            ready(Err(err));
            return;
        }
    };
    let mut hand = Hand {
        input,
        control: &control,
        keys: Vec::new(),
        button: None,
    };
    loop {
        let job = match jobs.recv_timeout(Duration::from_millis(50)) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                if let Err(err) = hand.input.pump(Duration::ZERO) {
                    eprintln!("skydive: input stopped: {err:#}");
                    break;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let (status, code) = if control.interrupted() {
            ("interrupted", Some("user_input"))
        } else {
            match hand.execute(&job.command) {
                Ok("interrupted") => ("interrupted", Some("user_input")),
                Ok(status) => (status, None),
                Err(err) => {
                    eprintln!("skydive: {} failed: {err:#}", job.command["type"]);
                    ("failed", Some(code_of(&err)))
                }
            }
        };
        if status == "interrupted" {
            // The user has the machine: let go of everything the model held.
            let _ = hand.release_all();
        }
        let report = Report {
            command_id: job.command_id,
            status,
            code,
            timestamp_ms: now_ms(),
            held_modifiers: hand.held_modifiers(),
        };
        if reports.send(report).is_err() {
            break;
        }
    }
    let _ = hand.release_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend that writes down what it was asked.
    #[derive(Default)]
    struct Tape(Arc<Mutex<Vec<String>>>);

    impl Input for Tape {
        fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
            self.0.lock().unwrap().push(format!("move {x:.0},{y:.0}"));
            Ok(())
        }
        fn button(&mut self, button: Button, pressed: bool) -> Result<()> {
            self.0.lock().unwrap().push(format!("{button:?} {pressed}"));
            Ok(())
        }
        fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
            self.0.lock().unwrap().push(format!("scroll {dx},{dy}"));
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
        fn pump(&mut self, _: Duration) -> Result<()> {
            Ok(())
        }
    }

    fn hand(control: &Control) -> (Hand<'_>, Arc<Mutex<Vec<String>>>) {
        let tape = Tape::default();
        let record = tape.0.clone();
        let hand = Hand {
            input: Box::new(tape),
            control,
            keys: Vec::new(),
            button: None,
        };
        (hand, record)
    }

    #[test]
    fn held_keys_are_reported_and_released_in_reverse() {
        let control = Control::new(100_000.0, (1024, 640));
        let (mut hand, record) = hand(&control);
        for key in ["ctrl", "shift"] {
            hand.execute(&json!({ "type": "computer.hold", "key": key }))
                .unwrap();
        }
        assert_eq!(hand.held_modifiers(), vec!["ctrl", "shift"]);
        hand.execute(&json!({ "type": "computer.press", "key": "t" }))
            .unwrap();
        hand.execute(&json!({ "type": "computer.drag" })).unwrap();
        hand.execute(&json!({ "type": "computer.release" }))
            .unwrap();
        assert!(hand.held_modifiers().is_empty());
        assert_eq!(
            *record.lock().unwrap(),
            [
                "Control_L true",
                "Shift_L true",
                "t true",
                "t false",
                "Left true",
                "Left false",
                "Shift_L false",
                "Control_L false",
            ]
        );
    }

    #[test]
    fn clicks_on_skydives_own_pills_are_refused() {
        let control = Control::new(100_000.0, (1024, 640));
        control.set_own_surfaces(vec![Rect {
            x: 400.0,
            y: 6.0,
            width: 224.0,
            height: 28.0,
        }]);
        let (mut hand, record) = hand(&control);
        hand.execute(&json!({ "type": "computer.move", "x": 500, "y": 20 }))
            .unwrap();
        let refused = hand
            .execute(&json!({ "type": "computer.click" }))
            .unwrap_err();
        assert_eq!(code_of(&refused), OWN_CONTROLS);
        assert!(
            hand.execute(&json!({ "type": "computer.drag" })).is_err(),
            "a drag must not start on a pill either"
        );
        hand.execute(
            &json!({ "type": "computer.move", "x": {"relative": 0}, "y": {"absolute": 300} }),
        )
        .unwrap();
        hand.execute(&json!({ "type": "computer.click", "count": 2 }))
            .unwrap();
        let record = record.lock().unwrap();
        assert_eq!(
            record
                .iter()
                .filter(|line| line.starts_with("Left"))
                .count(),
            4
        );
        assert_eq!(record.last().unwrap(), "Left false");
        assert_eq!(control.pointer(), (500.0, 300.0));
    }

    #[test]
    fn a_glide_stops_when_the_user_takes_over() {
        let control = Control::new(100.0, (1024, 640));
        let (mut hand, record) = hand(&control);
        control.interrupt.store(true, Ordering::Relaxed);
        assert_eq!(
            hand.execute(&json!({ "type": "computer.move", "x": 900, "y": 600 }))
                .unwrap(),
            "interrupted"
        );
        assert!(record.lock().unwrap().is_empty());
    }
}
