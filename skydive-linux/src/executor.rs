//! Runs `computer.*` commands from the model through libei, one at a time,
//! and reports each result.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::ei::{EiInput as Input, keysym_for_char, keysym_for_key};
use crate::portal::Paster;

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
    /// When the executor last moved the pointer itself.
    pub last_pointer_action: Mutex<Instant>,
    /// Where the executor put the pointer lately, in video pixels.
    trail: Mutex<std::collections::VecDeque<(f64, f64)>>,
    /// The executor is pressing keys, or when it last did.
    keys: Mutex<(bool, Option<Instant>)>,
}

impl Control {
    pub fn new(speed: f64) -> Arc<Self> {
        Arc::new(Self {
            interrupt: AtomicBool::new(false),
            speed: AtomicU64::new(speed.to_bits()),
            last_pointer_action: Mutex::new(Instant::now()),
            trail: Mutex::new(Default::default()),
            keys: Mutex::new((false, None)),
        })
    }

    pub fn set_speed(&self, speed: f64) {
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
    }

    fn speed(&self) -> f64 {
        f64::from_bits(self.speed.load(Ordering::Relaxed))
    }

    fn touched(&self) {
        *self.last_pointer_action.lock().unwrap() = Instant::now();
    }

    /// Keys arriving now come from the executor, not from the user.
    pub fn agent_typing(&self) -> bool {
        let keys = self.keys.lock().unwrap();
        keys.0
            || keys
                .1
                .is_some_and(|at| at.elapsed() < Duration::from_millis(300))
    }

    fn set_typing(&self, busy: bool) {
        *self.keys.lock().unwrap() = (busy, Some(Instant::now()));
    }

    fn placed(&self, at: (f64, f64)) {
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
    /// Why a command did not run to its end (`user_input`).
    pub code: Option<&'static str>,
    pub error: Option<String>,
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
        if let Some(error) = &self.error {
            result["error"] = json!(error);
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

/// Move the pointer along a straight line at the configured speed.
fn glide(input: &mut Input, control: &Control, x: f64, y: f64) -> Result<bool> {
    let (x0, y0) = input.position();
    let distance = ((x - x0).powi(2) + (y - y0).powi(2)).sqrt();
    let steps = ((distance / control.speed() * 100.0).ceil() as u32).clamp(1, 150);
    for step in 1..=steps {
        if control.interrupted() {
            return Ok(false);
        }
        // Ease out: fast start, soft landing.
        let t = 1.0 - (1.0 - step as f64 / steps as f64).powi(2);
        control.touched();
        let at = (x0 + (x - x0) * t, y0 + (y - y0) * t);
        control.placed(at);
        input.warp(at.0, at.1)?;
        if step < steps {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    control.touched();
    Ok(true)
}

fn execute(
    input: &mut Input,
    paster: &Paster,
    control: &Control,
    command: &Value,
) -> Result<&'static str> {
    let kind = command["type"].as_str().unwrap_or("");
    match kind {
        "computer.move" => {
            let (cx, cy) = input.position();
            let x = coordinate(&command["x"], cx).ok_or_else(|| anyhow!("move without x"))?;
            let y = coordinate(&command["y"], cy).ok_or_else(|| anyhow!("move without y"))?;
            if !glide(input, control, x, y)? {
                return Ok("interrupted");
            }
        }
        "computer.click" => {
            control.touched();
            let button = command["button"].as_str().unwrap_or("left");
            let count = command["count"]
                .as_u64()
                .or_else(|| command["clicks"].as_u64())
                .unwrap_or(1) as u32;
            input.click(button, count)?;
        }
        "computer.drag" => {
            control.touched();
            input.button_down(command["button"].as_str().unwrap_or("left"))?;
        }
        "computer.press" => {
            let keysym = if let Some(key) = command["key"].as_str() {
                keysym_for_key(key).ok_or_else(|| anyhow!("unknown key {key}"))?
            } else if let Some(c) = command["character"].as_str().and_then(|s| s.chars().next()) {
                keysym_for_char(c)
            } else {
                return Err(anyhow!("press without key or character"));
            };
            input.press(keysym)?;
        }
        "computer.hold" => {
            let key = command["key"]
                .as_str()
                .ok_or_else(|| anyhow!("hold without key"))?;
            let keysym = keysym_for_key(key).ok_or_else(|| anyhow!("unknown key {key}"))?;
            input.hold(keysym)?;
        }
        "computer.release" => input.release_all()?,
        "computer.text" => {
            let text = command["text"]
                .as_str()
                .ok_or_else(|| anyhow!("text without text"))?;
            if input.can_type(text) {
                input.type_text(text)?;
            } else {
                // Characters outside the layout: paste through the portal's
                // clipboard.
                paster.set_text(text)?;
                std::thread::sleep(Duration::from_millis(50));
                input.chord(&["ctrl", "v"])?;
            }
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
            input.scroll(dx, dy)?;
        }
        "computer.sleep" => {
            let ms = command["ms"].as_f64().unwrap_or(0.0).clamp(0.0, 10_000.0) as u64;
            if !pause(control, Duration::from_millis(ms)) {
                return Ok("interrupted");
            }
        }
        // Drawn by the overlay, not by the input devices.
        "computer.label" | "computer.box" | "computer.line" | "computer.rect" | "computer.fill"
        | "computer.clear" => {}
        "computer.stop" | "computer.hangup" => {}
        "computer.hotkey" => return Err(anyhow!("no symbolic hotkeys on this platform")),
        other => return Err(anyhow!("unsupported command {other}")),
    }
    Ok("succeeded")
}

/// Executor thread: takes jobs until the sender is dropped, and keeps the
/// libei connection serviced in between.
/// The executor of a desktop that shares its screen but takes no input:
/// waits and stops work, moving the pointer only moves the highlight the
/// overlay shows, everything else fails with the reason.
pub fn run_view(control: Arc<Control>, jobs: Receiver<Job>, reports: Sender<Report>) {
    while let Ok(job) = jobs.recv() {
        let (status, error) = match job.command["type"].as_str().unwrap_or("") {
            _ if control.interrupted() => ("interrupted", None),
            "computer.sleep" => {
                let ms = job.command["ms"]
                    .as_f64()
                    .unwrap_or(0.0)
                    .clamp(0.0, 60_000.0);
                if pause(&control, Duration::from_millis(ms as u64)) {
                    ("succeeded", None)
                } else {
                    ("interrupted", None)
                }
            }
            "computer.stop" | "computer.move" => ("succeeded", None),
            _ => (
                "failed",
                Some(
                    "This desktop does not let Skydive click or type; ask the user to do it."
                        .to_string(),
                ),
            ),
        };
        let report = Report {
            command_id: job.command_id,
            status,
            code: (status == "interrupted").then_some("user_input"),
            error,
            timestamp_ms: now_ms(),
            held_modifiers: Vec::new(),
        };
        if reports.send(report).is_err() {
            break;
        }
    }
}

pub fn run(
    eis_fd: OwnedFd,
    paster: Paster,
    extent: (u32, u32),
    control: Arc<Control>,
    jobs: Receiver<Job>,
    reports: Sender<Report>,
) -> Result<()> {
    let mut input = Input::connect(eis_fd, extent)?;
    loop {
        let job = match jobs.recv_timeout(Duration::from_millis(50)) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                input.pump(Duration::ZERO)?;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let (status, error) = if control.interrupted() {
            ("interrupted", None)
        } else {
            let keys = !matches!(
                job.command["type"].as_str().unwrap_or(""),
                "computer.move"
                    | "computer.click"
                    | "computer.drag"
                    | "computer.scroll"
                    | "computer.sleep"
                    | "computer.stop"
            );
            if keys {
                control.set_typing(true);
            }
            let outcome = execute(&mut input, &paster, &control, &job.command);
            if keys {
                control.set_typing(false);
            }
            match outcome {
                Ok(status) => (status, None),
                Err(err) => ("failed", Some(err.to_string())),
            }
        };
        if status == "interrupted" {
            // The user has the machine: let go of everything the model held.
            let _ = input.release_all();
        }
        if let Some(error) = &error {
            eprintln!("executor: {} failed: {error}", job.command["type"]);
        }
        let report = Report {
            command_id: job.command_id,
            status,
            code: (status == "interrupted").then_some("user_input"),
            error,
            timestamp_ms: now_ms(),
            held_modifiers: input.held_modifiers(),
        };
        if reports.send(report).is_err() {
            break;
        }
    }
    let _ = input.release_all();
    Ok(())
}
