//! The messages of the data channel, typed.
//!
//! Everything the helper understands of the server's JSON is read here, and
//! everything it sends is built here. Shapes marked "seen" were taken from
//! live sessions; nothing is read from a field that was never observed.

use std::time::Duration;

use serde_json::{Value, json};

use crate::hands::{Action, Coord, Report, ReviewEnd, Status};
use crate::ink;
use crate::input::{Button, keysym_for_key, typing::keysym_for_char};

/// What the offer says this client can do beyond the base commands.
pub const COMMAND_EXTENSIONS: [&str; 2] = ["confirm", "hangup"];

/// The longest pause and the longest review the helper will sit through.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

fn point(value: &Value) -> Option<(f64, f64)> {
    let list = value.as_array()?;
    Some((list.first()?.as_f64()?, list.get(1)?.as_f64()?))
}

/// One command of the model's, ready to be carried out.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// For the hands.
    Act(Action),
    /// Ink on the desktop, or `annotations.clear`.
    Ink(ink::Op),
    /// The model is done with this turn.
    Stop,
    /// The model ends the session.
    Hangup,
    /// A risky click is coming: put the pointer there and give the user
    /// this long to stop it.
    Review {
        at: (f64, f64),
        wait: Duration,
        action: String,
    },
    /// The model takes its review back.
    ReviewCancel,
    /// Not something this client does; the code goes back as the result.
    Refused(&'static str),
}

fn coord(value: &Value) -> Option<Coord> {
    value["absolute"]
        .as_f64()
        .map(Coord::Absolute)
        .or_else(|| value["relative"].as_f64().map(Coord::Relative))
}

fn wait(value: &Value) -> Option<Duration> {
    let ms = value.as_f64().filter(|ms| *ms >= 0.0)?;
    Some(Duration::from_secs_f64(ms / 1000.0).min(LONGEST_WAIT))
}

impl Command {
    pub fn parse(command: &Value) -> Command {
        const INVALID: Command = Command::Refused("invalid_command");
        let button = || match command["button"].as_str() {
            Some(name) => Button::named(name),
            None => Some(Button::Left),
        };
        let key = || match command["key"].as_str() {
            Some(name) => keysym_for_key(name).ok_or(Command::Refused("unknown_key")),
            None => Err(INVALID),
        };
        match command["type"].as_str().unwrap_or("") {
            // Seen: {x: {absolute}, y: {absolute}}.
            "computer.move" => match (coord(&command["x"]), coord(&command["y"])) {
                (Some(x), Some(y)) => Command::Act(Action::Move { x, y }),
                _ => INVALID,
            },
            // Seen: {button: "left" | "right"}. A double click is two of
            // these in one batch.
            "computer.click" => button().map_or(INVALID, |b| Command::Act(Action::Click(b))),
            "computer.drag" => button().map_or(INVALID, |b| Command::Act(Action::Drag(b))),
            // Seen: {character: "w"} and {key: "enter"}.
            "computer.press" => {
                match command["character"].as_str().and_then(|s| s.chars().next()) {
                    Some(character) => Command::Act(Action::Press(keysym_for_char(character))),
                    None => {
                        key().map_or_else(|refused| refused, |k| Command::Act(Action::Press(k)))
                    }
                }
            }
            // Seen: {key: "ctrl"}.
            "computer.hold" => {
                key().map_or_else(|refused| refused, |k| Command::Act(Action::Hold(k)))
            }
            "computer.release" => Command::Act(Action::Release),
            "computer.text" => match command["text"].as_str() {
                Some(text) => Command::Act(Action::Text(text.to_string())),
                None => INVALID,
            },
            // Seen: {dx: 0, dy: -600}, {dx: 100, dy: 0}.
            "computer.scroll" => match (command["dx"].as_f64(), command["dy"].as_f64()) {
                (None, None) => INVALID,
                (dx, dy) => Command::Act(Action::Scroll {
                    dx: dx.unwrap_or(0.0),
                    dy: dy.unwrap_or(0.0),
                }),
            },
            "computer.sleep" => {
                wait(&command["ms"]).map_or(INVALID, |ms| Command::Act(Action::Sleep(ms)))
            }
            "computer.stop" => Command::Stop,
            "computer.hangup" => Command::Hangup,
            // Seen: {at: [256.0, 370.0], ms: 10000.0, action: "discard document"}.
            "computer.confirm" => match (point(&command["at"]), wait(&command["ms"])) {
                (Some(at), Some(wait)) => Command::Review {
                    at,
                    wait,
                    action: command["action"].as_str().unwrap_or_default().to_string(),
                },
                _ => INVALID,
            },
            "computer.confirm.cancel" => Command::ReviewCancel,
            // The ink profile; the shapes are assumed, see `ink`.
            "computer.ink" | "computer.text1" | "computer.annotations.clear" => {
                ink::Op::from_command(command).map_or(INVALID, Command::Ink)
            }
            _ => Command::Refused("unsupported_command"),
        }
    }
}

/// What the server says on the data channel.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    /// The session exists and takes requests.
    Created,
    /// The server ended the session.
    Closed,
    /// The model's name for what it is doing.
    Label(String),
    SafetyStarted,
    SafetyFinished {
        allowed: bool,
    },
    /// A request was taken up.
    Accepted,
    Error(String),
    /// Commands that are complete, in order, each with the capture time
    /// (Unix ms) of the picture the model planned it on.
    Commands(Vec<(String, Command, Option<u64>)>),
    /// Nothing this client acts on.
    Other,
}

impl Incoming {
    pub fn parse(message: &Value) -> Incoming {
        match message["type"].as_str().unwrap_or("") {
            "session.created" => Incoming::Created,
            "session.closed" => Incoming::Closed,
            "computer.label.updated" => {
                Incoming::Label(message["title"].as_str().unwrap_or_default().to_string())
            }
            "computer.safety.started" => Incoming::SafetyStarted,
            "computer.safety.finished" => Incoming::SafetyFinished {
                allowed: message["outcome"].as_str() == Some("allowed"),
            },
            "input.accepted" => Incoming::Accepted,
            "error" => Incoming::Error(format!(
                "{}: {}",
                message["error"]["code"].as_str().unwrap_or("error"),
                message["error"]["message"].as_str().unwrap_or_default()
            )),
            // A command streams in as `begin`, `delta`s and `ready`; only a
            // ready one is whole.
            "computer.commands" => Incoming::Commands(
                message["updates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|update| update["op"] == "ready")
                    .filter_map(|update| {
                        Some((
                            update["command_id"].as_str()?.to_string(),
                            Command::parse(&update["command"]),
                            update["input_video_capture_ntp_ms"].as_u64().map(unix_ms),
                        ))
                    })
                    .collect(),
            ),
            _ => Incoming::Other,
        }
    }
}

/// Milliseconds since the NTP epoch (1900), as `abs-capture-time` sends
/// capture times and the server gives them back, to Unix milliseconds.
fn unix_ms(ntp_ms: u64) -> u64 {
    const NTP_UNIX_OFFSET_MS: u64 = 2_208_988_800_000;
    ntp_ms.saturating_sub(NTP_UNIX_OFFSET_MS)
}

/// A typed request from the user.
pub fn request(event_id: &str, text: &str) -> Value {
    json!({
        "type": "input.text.append",
        "event_id": event_id,
        "submission_id": event_id,
        "source": "typed",
        "text": text,
    })
}

pub fn close(event_id: &str) -> Value {
    json!({ "type": "session.close", "event_id": event_id })
}

/// The result of one command. A failure carries a code word and nothing
/// else: the server rejects free text in any field. An interruption is
/// always the user's (`user_input`); the server takes no other reason. A
/// review that ran its time says so in `output`, which is the only form of
/// a review's success the server accepts.
pub fn result(event_id: &str, report: &Report) -> Value {
    let mut result = json!({
        "command_id": report.id,
        "timestamp": report.at_ms,
        "status": match report.status {
            Status::Succeeded => "succeeded",
            Status::Failed(_) => "failed",
            Status::Interrupted => "interrupted",
        },
    });
    match report.status {
        Status::Failed(code) => result["code"] = json!(code),
        Status::Interrupted => result["code"] = json!("user_input"),
        Status::Succeeded => {
            if let Some(end) = report.review {
                result["output"] = json!({ "review": match end {
                    ReviewEnd::Elapsed => "elapsed",
                    ReviewEnd::Continued => "continued",
                }});
            }
        }
    }
    json!({
        "type": "computer.command.results",
        "event_id": event_id,
        "results": [result],
        "held_modifiers": report.held,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Keysym;

    fn parse(command: Value) -> Command {
        Command::parse(&command)
    }

    #[test]
    fn the_commands_seen_in_live_sessions() {
        assert_eq!(
            parse(json!({"type":"computer.move","x":{"absolute":512},"y":{"absolute":300.5}})),
            Command::Act(Action::Move {
                x: Coord::Absolute(512.0),
                y: Coord::Absolute(300.5)
            })
        );
        assert_eq!(
            parse(json!({"type":"computer.click","button":"right"})),
            Command::Act(Action::Click(Button::Right))
        );
        assert_eq!(
            parse(json!({"type":"computer.hold","key":"ctrl"})),
            Command::Act(Action::Hold(Keysym::Control_L))
        );
        assert_eq!(
            parse(json!({"type":"computer.press","character":"w"})),
            Command::Act(Action::Press(Keysym::w))
        );
        assert_eq!(
            parse(json!({"type":"computer.press","key":"enter"})),
            Command::Act(Action::Press(Keysym::Return))
        );
        assert_eq!(
            parse(json!({"type":"computer.release"})),
            Command::Act(Action::Release)
        );
        assert_eq!(
            parse(json!({"type":"computer.scroll","dy":-600,"dx":0})),
            Command::Act(Action::Scroll {
                dx: 0.0,
                dy: -600.0
            })
        );
        assert_eq!(
            parse(
                json!({"type":"computer.confirm","at":[256.0,370.0],"ms":10000.0,"action":"discard document"})
            ),
            Command::Review {
                at: (256.0, 370.0),
                wait: Duration::from_secs(10),
                action: "discard document".into()
            }
        );
        assert_eq!(
            parse(json!({"type":"computer.confirm.cancel"})),
            Command::ReviewCancel
        );
    }

    #[test]
    fn what_is_not_understood_is_refused_with_a_code() {
        assert_eq!(
            parse(json!({"type":"computer.hotkey","name":"spotlight"})),
            Command::Refused("unsupported_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.hold","key":"hyper"})),
            Command::Refused("unknown_key")
        );
        assert_eq!(
            parse(json!({"type":"computer.move","x":500,"y":20})),
            Command::Refused("invalid_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.click","button":"side"})),
            Command::Refused("invalid_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.confirm","ms":5000})),
            Command::Refused("invalid_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.text1","at":[1,2]})),
            Command::Refused("invalid_command")
        );
    }

    #[test]
    fn ink_commands_go_to_the_ink() {
        assert!(matches!(
            parse(json!({"type":"computer.ink","style":"pen","points":[[1,2],[3,4]]})),
            Command::Ink(ink::Op::Stroke(_))
        ));
        assert_eq!(
            parse(json!({"type":"computer.annotations.clear"})),
            Command::Ink(ink::Op::Clear)
        );
        assert_eq!(
            parse(json!({"type":"computer.ink","points":[]})),
            Command::Refused("invalid_command")
        );
        // The original profile is gone.
        assert_eq!(
            parse(json!({"type":"computer.rect","from":[1,2],"to":[3,4]})),
            Command::Refused("unsupported_command")
        );
    }

    #[test]
    fn only_whole_commands_come_out_of_a_batch() {
        let batch = json!({"type":"computer.commands","batch_seq":3,"updates":[
            {"op":"begin","command_id":"a","command_type":"computer.text"},
            {"op":"delta","command_id":"a","field":"text","append":"hel"},
            {"op":"ready","command_id":"a","command":{"type":"computer.text","text":"hello"}},
            {"op":"cancelled","command_id":"b"},
            {"op":"ready","command_id":"c","input_video_capture_ntp_ms":3974000000000_u64,
             "command":{"type":"computer.stop"}},
        ]});
        assert_eq!(
            Incoming::parse(&batch),
            Incoming::Commands(vec![
                ("a".into(), Command::Act(Action::Text("hello".into())), None),
                (
                    "c".into(),
                    Command::Stop,
                    Some(3974000000000 - 2208988800000)
                ),
            ])
        );
        assert_eq!(
            Incoming::parse(
                &json!({"type":"computer.safety.finished","check_id":"x","outcome":"blocked"})
            ),
            Incoming::SafetyFinished { allowed: false }
        );
    }

    #[test]
    fn results_are_what_the_server_takes() {
        let report = |status, review| Report {
            id: "cmd".into(),
            status,
            review,
            why: None,
            at_ms: 7,
            held: vec!["ctrl"],
        };
        let sent = result("evt", &report(Status::Failed("unknown_key"), None));
        assert_eq!(
            sent["results"][0],
            json!({"command_id":"cmd","timestamp":7,"status":"failed","code":"unknown_key"})
        );
        assert_eq!(sent["held_modifiers"], json!(["ctrl"]));
        assert_eq!(
            result("evt", &report(Status::Interrupted, None))["results"][0]["code"],
            "user_input"
        );
        assert_eq!(
            result("evt", &report(Status::Succeeded, Some(ReviewEnd::Elapsed)))["results"][0]["output"],
            json!({"review":"elapsed"})
        );
        assert_eq!(
            result(
                "evt",
                &report(Status::Succeeded, Some(ReviewEnd::Continued))
            )["results"][0]["output"],
            json!({"review":"continued"})
        );
        assert!(
            result("evt", &report(Status::Succeeded, None))["results"][0]
                .get("output")
                .is_none()
        );
    }
}
