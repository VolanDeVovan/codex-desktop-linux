//! The messages of the data channel, typed.
//!
//! Everything the helper understands of the server's JSON is read here, and
//! everything it sends is built here. Shapes marked "seen" were taken from
//! live sessions; nothing is read from a field that was never observed.

use std::time::Duration;

use serde_json::{Value, json};

use crate::abs_capture_time::unix_ms_of_ntp_ms;
use crate::hands::{Action, Coord, Report, ReviewEnd, Status};
use crate::ink;
use crate::input::{Button, keysym_for_key, typing::keysym_for_char};

/// What the offer says this client can do beyond the base commands.
pub const COMMAND_EXTENSIONS: [&str; 2] = ["confirm", "hangup"];
/// The drawing the offer asks for, as macOS does: ink, which the server
/// grants as `style_profile: ink`.
pub const DRAWING: [&str; 2] = ["ink", "annotations.clear"];

/// The longest pause and the longest review the helper will sit through.
const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// The longest text the server takes in one input (macOS: "Skydive input
/// must contain 1 to 8192 UTF-8 bytes.").
pub const LONGEST_INPUT: usize = 8192;

fn point(value: &Value) -> Option<(f64, f64)> {
    let list = value.as_array()?;
    Some((list.first()?.as_f64()?, list.get(1)?.as_f64()?))
}

/// One command of the model's, ready to be carried out.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// For the hands.
    Act(Action),
    /// Ink on the desktop, or `annotations.clear`, in picture pixels.
    Ink(ink::Op),
    /// The model wants a closer look (`computer.inspect`).
    Inspect,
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
    /// A whole command. `now_ms` is the clock of the results' timestamps,
    /// which `computer.wait` counts in.
    pub fn parse(command: &Value, now_ms: u64) -> Command {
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
            // A pause until a time of the results' clock (macOS's table:
            // `wait {timestamp}`). A time from another clock is refused
            // rather than slept on.
            "computer.wait" => match command["timestamp"].as_f64() {
                Some(at)
                    if at >= 0.0 && at <= (now_ms + LONGEST_WAIT.as_millis() as u64) as f64 =>
                {
                    let ms = (at - now_ms as f64).max(0.0);
                    Command::Act(Action::Sleep(Duration::from_secs_f64(ms / 1000.0)))
                }
                _ => INVALID,
            },
            "computer.stop" => Command::Stop,
            "computer.hangup" => Command::Hangup,
            "computer.inspect" => Command::Inspect,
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
            // Seen: see `ink`.
            "computer.ink" | "computer.annotations.clear" => {
                ink::Op::from_command(command).map_or_else(Command::Refused, Command::Ink)
            }
            _ => Command::Refused("unsupported_command"),
        }
    }
}

/// One update of a `computer.commands` batch.
#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    /// A command starts to stream in (`begin`), with what it has so far
    /// where the server previews it.
    Begin {
        id: String,
        preview: Option<ink::Op>,
    },
    /// More of a streaming command (`delta`): the field and what is added
    /// to it.
    Append {
        id: String,
        field: String,
        more: Value,
    },
    /// A whole command. `seen_ms` is when the frame the model based it on
    /// was captured (Unix ms).
    Ready {
        id: String,
        command: Command,
        seen_ms: Option<u64>,
    },
    /// The server took back a command that was streaming.
    Cancelled { id: String },
}

impl Update {
    fn parse(update: &Value, now_ms: u64) -> Option<Update> {
        let id = update["command_id"].as_str()?.to_string();
        Some(match update["op"].as_str()? {
            "begin" => Update::Begin {
                id,
                preview: ink::Op::preview(&update["preview"]),
            },
            "delta" => Update::Append {
                id,
                field: update["field"].as_str()?.to_string(),
                more: update["append"].clone(),
            },
            "ready" => Update::Ready {
                id,
                command: Command::parse(&update["command"], now_ms),
                seen_ms: update["input_video_capture_ntp_ms"]
                    .as_u64()
                    .map(unix_ms_of_ntp_ms),
            },
            "cancelled" => Update::Cancelled { id },
            _ => return None,
        })
    }
}

/// How a server-side safety check came out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Safety {
    Allowed,
    Blocked,
    /// The check could not be made; macOS stops the task ("Task stopped for
    /// safety").
    Unavailable,
}

/// What the server says on the data channel.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    /// The session exists and takes requests.
    Created,
    /// The server ended the session, and why: `client_closed`, `expired`,
    /// `protocol_error` or `server_closed`.
    Closed(String),
    /// The model's name for what it is doing.
    Label(String),
    SafetyStarted,
    SafetyFinished {
        outcome: Safety,
        explanation: Option<String>,
    },
    /// An input of ours was taken up.
    Accepted(String),
    Error {
        code: String,
        message: String,
    },
    /// The model is looking closer at the frame captured then (Unix ms).
    InspectStarted(Option<u64>),
    /// A batch of command updates, in order.
    Commands {
        batch: u64,
        updates: Vec<Update>,
    },
    /// Nothing this client acts on.
    Other,
}

impl Incoming {
    pub fn parse(message: &Value, now_ms: u64) -> Incoming {
        let text = |field: &Value| field.as_str().unwrap_or_default().to_string();
        match message["type"].as_str().unwrap_or("") {
            "session.created" => Incoming::Created,
            "session.closed" => Incoming::Closed(text(&message["reason"])),
            "computer.label.updated" => Incoming::Label(text(&message["title"])),
            "computer.safety.started" => Incoming::SafetyStarted,
            "computer.safety.finished" => Incoming::SafetyFinished {
                outcome: match message["outcome"].as_str() {
                    Some("allowed") => Safety::Allowed,
                    Some("unavailable") => Safety::Unavailable,
                    _ => Safety::Blocked,
                },
                explanation: message["explanation"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(str::to_string),
            },
            "input.accepted" => Incoming::Accepted(text(&message["client_event_id"])),
            "error" => Incoming::Error {
                code: message["error"]["code"]
                    .as_str()
                    .unwrap_or("error")
                    .to_string(),
                message: text(&message["error"]["message"]),
            },
            "computer.inspect.started" => Incoming::InspectStarted(
                message["input_video_capture_ntp_ms"]
                    .as_u64()
                    .map(unix_ms_of_ntp_ms),
            ),
            "computer.commands" => Incoming::Commands {
                batch: message["batch_seq"].as_u64().unwrap_or(0),
                updates: message["updates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|update| Update::parse(update, now_ms))
                    .collect(),
            },
            _ => Incoming::Other,
        }
    }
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

/// The results of one batch's commands, in one message as macOS sends
/// them. A failure carries a code word and nothing else: the server
/// rejects free text in any field. An interruption is always the user's
/// (`user_input`); the server takes no other reason. A review that ran its
/// time says so in `output`, which is the only form of a review's success
/// the server accepts. `held` is what is held down after the last of them.
pub fn results(event_id: &str, reports: &[Report], held: &[&'static str]) -> Value {
    let results: Vec<Value> = reports
        .iter()
        .map(|report| {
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
            result
        })
        .collect();
    json!({
        "type": "computer.command.results",
        "event_id": event_id,
        "results": results,
        "held_modifiers": held,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Keysym;

    const NOW: u64 = 1_797_353_881_885;

    fn parse(command: Value) -> Command {
        Command::parse(&command, NOW)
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
        assert_eq!(parse(json!({"type":"computer.inspect"})), Command::Inspect);
    }

    #[test]
    fn a_wait_is_a_sleep_until_a_time_of_the_results_clock() {
        assert_eq!(
            parse(json!({"type":"computer.wait","timestamp": NOW + 1500})),
            Command::Act(Action::Sleep(Duration::from_millis(1500)))
        );
        assert_eq!(
            parse(json!({"type":"computer.wait","timestamp": NOW - 10})),
            Command::Act(Action::Sleep(Duration::ZERO))
        );
        // Further than the longest wait, or no time at all.
        assert_eq!(
            parse(json!({"type":"computer.wait","timestamp": NOW + 600_000})),
            Command::Refused("invalid_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.wait"})),
            Command::Refused("invalid_command")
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
            parse(json!({"type":"computer.ink","tool":"selection","points":["1,2"]})),
            Command::Refused("unsupported_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.ink","tool":"text1","points":["1,2"]})),
            Command::Refused("invalid_command")
        );
        assert_eq!(
            parse(json!({"type":"computer.ink","tool":"pen","points":["1;2"]})),
            Command::Refused("invalid_command")
        );
    }

    #[test]
    fn ink_goes_to_the_ink() {
        // Seen on the sway stand; `ink` reads the fields.
        assert!(matches!(
            parse(json!({"type": "computer.ink", "tool": "pen",
                "points": ["912,579", "928,581"], "color": "red", "size": 4.0})),
            Command::Ink(ink::Op::Stroke(_))
        ));
        assert_eq!(
            parse(json!({"type":"computer.annotations.clear"})),
            Command::Ink(ink::Op::Clear)
        );
        // The original profile is not offered.
        assert_eq!(
            parse(json!({"type":"computer.rect","from":[1,2],"to":[3,4]})),
            Command::Refused("unsupported_command")
        );
    }

    #[test]
    fn a_batch_streams_in_as_begin_delta_and_ready() {
        // Seen, shortened: an ink stroke previewed point by point.
        let batch = json!({"type":"computer.commands","batch_seq":2,"updates":[
            {"op":"begin","command_id":"a","command_type":"computer.ink",
             "input_video_capture_ntp_ms":4006342677998_u64,
             "preview":{"type":"computer.ink","tool":"pen","points":["912,579"],"color":"red","size":4.0}},
            {"op":"delta","command_id":"a","field":"points","append":["928,581"]},
            {"op":"ready","command_id":"a","input_video_capture_ntp_ms":4006342677998_u64,
             "command":{"type":"computer.ink","tool":"pen","points":["912,579","928,581"],"color":"red","size":4.0}},
            {"op":"cancelled","command_id":"b"},
            {"op":"ready","command_id":"c","command":{"type":"computer.stop"}},
        ]});
        let Incoming::Commands { batch: 2, updates } = Incoming::parse(&batch, NOW) else {
            panic!("a batch")
        };
        let Update::Begin {
            preview: Some(mut preview),
            ..
        } = updates[0].clone()
        else {
            panic!("a previewed begin")
        };
        let Update::Append { field, more, .. } = &updates[1] else {
            panic!("a delta")
        };
        assert_eq!(field, "points");
        preview.extend(field, more);
        assert_eq!(
            updates[2],
            Update::Ready {
                id: "a".into(),
                command: Command::Ink(preview),
                seen_ms: Some(1_797_353_877_998),
            }
        );
        assert_eq!(updates[3], Update::Cancelled { id: "b".into() });
        assert_eq!(
            updates[4],
            Update::Ready {
                id: "c".into(),
                command: Command::Stop,
                seen_ms: None
            }
        );
    }

    #[test]
    fn safety_outcomes_keep_their_kind_and_explanation() {
        assert_eq!(
            Incoming::parse(
                &json!({"type":"computer.safety.finished","check_id":"x","outcome":"blocked",
                        "explanation":"Deleting files needs your approval."}),
                NOW
            ),
            Incoming::SafetyFinished {
                outcome: Safety::Blocked,
                explanation: Some("Deleting files needs your approval.".into())
            }
        );
        assert_eq!(
            Incoming::parse(
                &json!({"type":"computer.safety.finished","outcome":"unavailable"}),
                NOW
            ),
            Incoming::SafetyFinished {
                outcome: Safety::Unavailable,
                explanation: None
            }
        );
        assert_eq!(
            Incoming::parse(&json!({"type":"session.closed","reason":"expired"}), NOW),
            Incoming::Closed("expired".into())
        );
    }

    #[test]
    fn results_are_what_the_server_takes() {
        let report = |id: &str, status, review| Report {
            id: id.into(),
            status,
            review,
            why: None,
            at_ms: 7,
            held: vec!["ctrl"],
        };
        let sent = results(
            "evt",
            &[
                report("a", Status::Failed("unknown_key"), None),
                report("b", Status::Interrupted, None),
                report("c", Status::Succeeded, Some(ReviewEnd::Elapsed)),
                report("d", Status::Succeeded, None),
                report("e", Status::Succeeded, Some(ReviewEnd::Continued)),
            ],
            &["ctrl"],
        );
        assert_eq!(
            sent["results"][0],
            json!({"command_id":"a","timestamp":7,"status":"failed","code":"unknown_key"})
        );
        assert_eq!(sent["results"][1]["code"], "user_input");
        assert_eq!(sent["results"][2]["output"], json!({"review":"elapsed"}));
        assert!(sent["results"][3].get("output").is_none());
        assert_eq!(sent["results"][4]["output"], json!({"review":"continued"}));
        assert_eq!(sent["held_modifiers"], json!(["ctrl"]));
    }
}
