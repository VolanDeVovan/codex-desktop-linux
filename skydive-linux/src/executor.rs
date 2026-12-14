//! Runs `computer.*` commands from the model through libei, one at a time,
//! and reports each result.

use std::os::fd::OwnedFd;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::ei::{EiInput as Input, keysym_for_char, keysym_for_key};
use crate::portal::Paster;

pub struct Job {
    pub command_id: String,
    pub command: Value,
}

pub struct Report {
    pub command_id: String,
    pub status: &'static str,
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

fn execute(input: &mut Input, paster: &Paster, command: &Value) -> Result<&'static str> {
    let kind = command["type"].as_str().unwrap_or("");
    match kind {
        "computer.move" => {
            let (cx, cy) = input.position();
            let x = coordinate(&command["x"], cx).ok_or_else(|| anyhow!("move without x"))?;
            let y = coordinate(&command["y"], cy).ok_or_else(|| anyhow!("move without y"))?;
            input.move_to(x, y)?;
        }
        "computer.click" => {
            let button = command["button"].as_str().unwrap_or("left");
            let count = command["count"]
                .as_u64()
                .or_else(|| command["clicks"].as_u64())
                .unwrap_or(1) as u32;
            input.click(button, count)?;
        }
        "computer.drag" => {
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
            let ms = command["ms"].as_u64().unwrap_or(0).min(10_000);
            std::thread::sleep(Duration::from_millis(ms));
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
pub fn run(
    eis_fd: OwnedFd,
    paster: Paster,
    extent: (u32, u32),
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
        let (status, error) = match execute(&mut input, &paster, &job.command) {
            Ok(status) => (status, None),
            Err(err) => ("failed", Some(err.to_string())),
        };
        if let Some(error) = &error {
            eprintln!("executor: {} failed: {error}", job.command["type"]);
        }
        let report = Report {
            command_id: job.command_id,
            status,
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
