//! The model's commands, from `computer.commands` to their results, with
//! macOS's semantics.
//!
//! - Batches come in order: `batch_seq` starts at 1 and goes up by one;
//!   anything else is a protocol error.
//! - A `ready` command is decoded and checked first (`failed/
//!   invalid_command` with a `client.error`), then queued. Commands run in
//!   order, one at a time; each gets one result as soon as it ends.
//! - Before it runs, a command planned on a picture the screen no longer
//!   shows is `skipped/stale_context`: there is no picture yet, the display
//!   changed and its first new frame has not gone out (the fence), or the
//!   user's hand came after the frame it was planned on.
//! - A review (`confirm`) runs beside the queue: while it counts down
//!   other commands are refused, and once it elapsed it is pending until
//!   the model clicks or presses (or cancels it).
//! - A safety check holds the queue until it finishes.
//! - Ink answers at once; an inspection answers when the server says it
//!   looked (`computer.inspect.started`), or fails after 3 s.
//!
//! The executor owns no device: it says what to do as [`Effect`]s, which
//! the session carries out, and takes back what the hands and the media
//! report. That keeps every rule here testable on its own.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::clock::{self, Seconds};
use crate::hands::{Action, Coord};
use crate::ink::{Frame, Ink};
use crate::picture::Picture;
use crate::server::wire::{
    self, Command, Failure, Field, Interruption, Invalid, Malformed, Op, Outcome, Record,
    ReviewEnd, Safety, Skip, Update,
};

/// How long the server has to look at an inspection frame.
const INSPECTION_DEADLINE: Duration = Duration::from_secs(3);
const REVIEW_RUNNING: &str = "The review is still in progress. Check the next picture.";
const REVIEW_PENDING: &str = "A review is pending. Click or press a key when ready, or use \
     confirm cancel to dismiss it.";

/// What the session is to do for the executor.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// An event for the server.
    Send(Value),
    /// A command for the hands; its `Done` comes back to [`Executor::done`].
    Hands(String, Action),
    /// The running review is called off.
    CancelReview,
    /// Send frames at this size until `InspectDone`.
    Inspect((u32, u32)),
    InspectDone,
    /// The model ended its turn (`computer.stop`).
    TurnEnded,
    /// The model ended the session (`computer.hangup`).
    Hangup,
    /// A command began, for the debug panel: its id and words.
    Began(String, String),
    /// A command ended, for the debug panel and the log.
    Ended(String, Outcome),
    /// Why a command was refused or skipped, for the log.
    Note(String),
}

/// A command waiting its turn.
#[derive(Clone, Debug)]
struct Queued {
    id: String,
    command: Command,
    capture_ntp: Option<u64>,
    ready_at: Instant,
    /// The picture it was decoded against.
    picture: Picture,
}

/// A command with the hands.
#[derive(Clone, Debug)]
struct Running {
    id: String,
    capture_ntp: Option<u64>,
    ready_at: Instant,
    started: Instant,
}

#[derive(Clone, Debug, PartialEq)]
enum Review {
    None,
    /// The hands glide to the target and count down: the command's id
    /// and the model's name for the action.
    Running(String, String),
    /// It elapsed or the user let it go: the model's next click or press
    /// is the action.
    Pending,
}

#[derive(Clone, Debug)]
struct Inspection {
    id: String,
    started: Seconds,
    /// The capture time of the picture the model asked on: the server's
    /// look at any later frame is this inspection's.
    asked_on: Option<u64>,
    deadline: Instant,
}

pub struct Executor {
    next_batch: u64,
    /// The picture the model sees; None before the first frame.
    picture: Option<Picture>,
    /// The display changed: its first new frame has not gone out.
    fenced: bool,
    /// When the first frame of the current picture was captured (NTP ms).
    generation_ntp: u64,
    /// When the user's hand last came (NTP ms).
    user_ntp: Option<u64>,
    /// The composer has the keyboard.
    focused: bool,
    queue: VecDeque<Queued>,
    running: Option<Running>,
    review: Review,
    inspection: Option<Inspection>,
    /// A safety check under way: its id and since when.
    safety: Option<(String, Instant)>,
    /// What the hands hold, by the server's names.
    held: Vec<&'static str>,
}

impl Default for Executor {
    fn default() -> Self {
        Self {
            next_batch: 1,
            picture: None,
            fenced: false,
            generation_ntp: 0,
            user_ntp: None,
            focused: false,
            queue: VecDeque::new(),
            running: None,
            review: Review::None,
            inspection: None,
            safety: None,
            held: Vec::new(),
        }
    }
}

fn frame(picture: &Picture) -> Frame {
    Frame {
        picture: picture.size,
        points: picture.display.points,
    }
}

impl Executor {
    /// The picture the model sees now.
    pub fn picture(&self) -> Option<Picture> {
        self.picture
    }

    /// A command runs or waits, a review or an inspection is under way:
    /// the model's turn is not done.
    pub fn busy(&self) -> bool {
        self.running.is_some()
            || !self.queue.is_empty()
            || matches!(self.review, Review::Running(..))
            || self.inspection.is_some()
    }

    /// The id of the review the hands count down, for the status pill.
    pub fn reviewing(&self) -> Option<&str> {
        match &self.review {
            Review::Running(id, _) => Some(id),
            _ => None,
        }
    }

    /// The model's name for the review with this id.
    pub fn review_action(&self, id: &str) -> Option<String> {
        match &self.review {
            Review::Running(running, action) if running == id => Some(action.clone()),
            _ => None,
        }
    }

    /// When `tick` wants to be called.
    pub fn deadline(&self) -> Option<Instant> {
        self.inspection
            .as_ref()
            .map(|inspection| inspection.deadline)
    }

    // --------------------------------------------------------- results

    fn finish(&mut self, id: &str, outcome: Outcome, out: &mut Vec<Effect>) {
        let (_, message) = wire::result(id, &outcome, &self.held);
        out.push(Effect::Send(message));
        if outcome == Outcome::Failed(Failure::InvalidCommand) {
            out.push(Effect::Send(wire::client_error(
                Some(id),
                Some(wire::INVALID_COMMAND),
            )));
        }
        out.push(Effect::Ended(id.to_string(), outcome));
    }

    fn refuse(&mut self, id: &str, why: &str, out: &mut Vec<Effect>) {
        out.push(Effect::Note(format!("{id}: {why}")));
        self.finish(id, Outcome::Failed(Failure::InvalidCommand), out);
    }

    fn telemetry(
        &self,
        id: &str,
        capture_ntp: Option<u64>,
        ready_at: Instant,
        started: Instant,
        out: &mut Vec<Effect>,
    ) {
        let now = Instant::now();
        let ready_ntp =
            clock::ntp_ms_now().saturating_sub(now.duration_since(ready_at).as_millis() as u64);
        out.push(Effect::Send(wire::telemetry(&[Record::Command {
            command_id: id.to_string(),
            capture_ntp_ms: capture_ntp,
            capture_to_ready_ms: capture_ntp.map(|capture| ready_ntp.saturating_sub(capture)),
            ready_to_start_ms: Some(started.saturating_duration_since(ready_at).as_millis() as u64),
            execution_ms: Some(now.saturating_duration_since(started).as_millis() as u64),
        }])));
    }

    // ---------------------------------------------------------- inbound

    /// One `computer.commands` batch.
    pub fn commands(
        &mut self,
        batch: u64,
        updates: Vec<Update>,
        ink: &mut Ink,
    ) -> Result<Vec<Effect>, Malformed> {
        if batch != self.next_batch {
            return Err(Malformed(format!(
                "Expected Skydive command batch {}, received {batch}",
                self.next_batch
            )));
        }
        self.next_batch += 1;
        let mut out = Vec::new();
        let now = Instant::now();
        for Update { command_id, op } in updates {
            match op {
                Op::Begin {
                    command_type,
                    preview,
                } => {
                    if let (Some("computer.ink"), Some(preview), Some(picture)) =
                        (command_type.as_deref(), preview, self.picture)
                        && let Err(why) =
                            ink.preview_begin(&command_id, &preview, frame(&picture), now)
                    {
                        out.push(Effect::Note(format!("{command_id}: {why}")));
                    }
                }
                Op::Delta { field, append } => {
                    // Text is typed at `ready` (streaming typing is off).
                    if let (Field::Points | Field::Text, Some(picture)) = (field, self.picture)
                        && let Err(why) =
                            ink.preview_delta(&command_id, field, &append, frame(&picture), now)
                    {
                        out.push(Effect::Note(format!("{command_id}: {why}")));
                    }
                }
                Op::Cancelled => ink.preview_cancel(&command_id),
                Op::Ready {
                    capture_ntp_ms,
                    command,
                } => self.ready(command_id, capture_ntp_ms, &command, now, ink, &mut out),
            }
        }
        self.pump(ink, &mut out);
        Ok(out)
    }

    fn ready(
        &mut self,
        id: String,
        capture_ntp: Option<u64>,
        command: &Value,
        ready_at: Instant,
        ink: &mut Ink,
        out: &mut Vec<Effect>,
    ) {
        let Some(picture) = self.picture else {
            ink.preview_cancel(&id);
            out.push(Effect::Note(format!(
                "{id}: Skipped command without a current display picture."
            )));
            self.finish(&id, Outcome::Skipped(Skip::StaleContext), out);
            return;
        };
        match Command::decode(command, picture.size, Seconds::now()) {
            Ok(command) => self.queue.push_back(Queued {
                id,
                command,
                capture_ntp,
                ready_at,
                picture,
            }),
            Err(Invalid(why)) => {
                ink.preview_cancel(&id);
                self.refuse(&id, &why, out);
            }
        }
    }

    /// Run what can run now.
    fn pump(&mut self, ink: &mut Ink, out: &mut Vec<Effect>) {
        while self.running.is_none() && self.safety.is_none() {
            let Some(queued) = self.queue.pop_front() else {
                break;
            };
            self.run(queued, ink, out);
        }
    }

    /// Whether a command was planned on a picture the screen no longer
    /// shows.
    fn stale(&self, queued: &Queued) -> Option<&'static str> {
        if self.fenced || Some(queued.picture) != self.picture {
            return Some("Released held input while waiting for a new display frame.");
        }
        let capture = queued.capture_ntp?;
        if capture < self.generation_ntp {
            return Some("Skipped Skydive command: stale display.");
        }
        if self.user_ntp.is_some_and(|user| capture < user) {
            return Some("Skipped Skydive command: stale input context.");
        }
        None
    }

    fn run(&mut self, queued: Queued, ink: &mut Ink, out: &mut Vec<Effect>) {
        let Queued {
            id,
            command,
            capture_ntp,
            ready_at,
            picture,
        } = queued.clone();
        let ends_turn = matches!(command, Command::Stop | Command::Hangup);
        if !ends_turn {
            if let Some(why) = self.stale(&queued) {
                ink.preview_cancel(&id);
                out.push(Effect::Note(format!("{id}: {why}")));
                self.finish(&id, Outcome::Skipped(Skip::StaleContext), out);
                return;
            }
            if self.focused {
                ink.preview_cancel(&id);
                out.push(Effect::Note(format!(
                    "{id}: Commands interrupted for launcher steering."
                )));
                self.finish(&id, Outcome::Interrupted(Interruption::UserInput), out);
                return;
            }
        }
        // The review gate.
        let needs_hands = matches!(
            command,
            Command::Move { .. }
                | Command::Click(_)
                | Command::Drag(_)
                | Command::Press(_)
                | Command::Hold(_)
                | Command::Release
                | Command::Text(_)
                | Command::Scroll { .. }
                | Command::Sleep(_)
                | Command::Wait(_)
                | Command::Confirm { .. }
        );
        match (&self.review, &command) {
            (Review::Running(..), _) if needs_hands => {
                return self.refuse(&id, REVIEW_RUNNING, out);
            }
            (
                Review::Pending,
                Command::Move { .. }
                | Command::Drag(_)
                | Command::Hold(_)
                | Command::Text(_)
                | Command::Scroll { .. }
                | Command::Confirm { .. },
            ) => return self.refuse(&id, REVIEW_PENDING, out),
            // The approved action: it consumes the review.
            (Review::Pending, Command::Click(_) | Command::Press(_)) => self.review = Review::None,
            _ => {}
        }
        out.push(Effect::Began(id.clone(), command.kind().to_string()));
        let started = Instant::now();
        let at = Seconds::of(started);
        let succeeded = Outcome::Succeeded { at, review: None };
        let to_points = |x: f64, y: f64| picture.to_points((x, y));
        let action = match command {
            Command::Ink(value) => {
                let outcome = match ink.apply(&id, &value, frame(&picture), started) {
                    Ok(()) => succeeded,
                    Err(why) => {
                        out.push(Effect::Note(format!("{id}: {why}")));
                        Outcome::Failed(Failure::InvalidCommand)
                    }
                };
                return self.finish(&id, outcome, out);
            }
            Command::ClearAnnotations => {
                ink.clear();
                return self.finish(&id, succeeded, out);
            }
            Command::Inspect => {
                let outcome = if self.inspection.is_some() {
                    Outcome::Skipped(Skip::InspectionPending)
                } else if let Some(size) = picture.inspect {
                    self.inspection = Some(Inspection {
                        id: id.clone(),
                        started: at,
                        asked_on: capture_ntp,
                        deadline: started + INSPECTION_DEADLINE,
                    });
                    out.push(Effect::Inspect(size));
                    return;
                } else {
                    Outcome::Skipped(Skip::NoMoreDetail)
                };
                return self.finish(&id, outcome, out);
            }
            Command::Stop => {
                self.end_inspection(Outcome::Failed(Failure::TurnEnded), out);
                self.finish(&id, succeeded, out);
                out.push(Effect::TurnEnded);
                return;
            }
            Command::Hangup => {
                self.finish(&id, succeeded, out);
                out.push(Effect::Hangup);
                return;
            }
            Command::ConfirmCancel => {
                match self.review {
                    Review::Running(..) => out.push(Effect::CancelReview),
                    Review::Pending => self.review = Review::None,
                    Review::None => {}
                }
                return self.finish(&id, succeeded, out);
            }
            Command::Confirm { at, wait, action } => {
                let (x, y) = to_points(at.0, at.1);
                self.review = Review::Running(id.clone(), action);
                out.push(Effect::Hands(id, Action::Review { at: (x, y), wait }));
                return;
            }
            Command::Move { x, y } => {
                let (sx, sy) = picture.scale();
                let coord = |axis, scale: f64| match axis {
                    wire::Axis::Absolute(at) => Coord::Absolute(at as f64 * scale),
                    wire::Axis::Relative(by) => Coord::Relative(by as f64 * scale),
                };
                Action::Move {
                    x: coord(x, sx),
                    y: coord(y, sy),
                }
            }
            Command::Click(button) => Action::Click(button),
            Command::Drag(button) => Action::Drag(button),
            Command::Press(key) => Action::Press(key),
            Command::Hold(key) => Action::Hold(key),
            Command::Release => Action::Release,
            Command::Text(text) => Action::Text(text),
            Command::Scroll { dx, dy } => Action::Scroll { dx, dy },
            Command::Sleep(duration) => Action::Sleep(duration),
            Command::Wait(until) => Action::Wait(until),
        };
        self.running = Some(Running {
            id: id.clone(),
            capture_ntp,
            ready_at,
            started,
        });
        out.push(Effect::Hands(id, action));
    }

    fn end_inspection(&mut self, outcome: Outcome, out: &mut Vec<Effect>) {
        if let Some(inspection) = self.inspection.take() {
            out.push(Effect::InspectDone);
            self.finish(&inspection.id, outcome, out);
        }
    }

    /// The hands finished a command.
    pub fn done(
        &mut self,
        id: &str,
        outcome: Outcome,
        held: Vec<&'static str>,
        ink: &mut Ink,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        self.held = held;
        if self.reviewing() == Some(id) {
            self.review = match outcome {
                Outcome::Succeeded {
                    review: Some(ReviewEnd::Elapsed | ReviewEnd::Continued),
                    ..
                } => Review::Pending,
                _ => Review::None,
            };
            self.finish(id, outcome, &mut out);
        } else if let Some(running) = self.running.take_if(|running| running.id == id) {
            self.finish(id, outcome, &mut out);
            self.telemetry(
                id,
                running.capture_ntp,
                running.ready_at,
                running.started,
                &mut out,
            );
        } else {
            out.push(Effect::Note(format!(
                "{id}: a result for no running command"
            )));
        }
        self.pump(ink, &mut out);
        out
    }

    /// The user's hand: commands planned before it are stale, and a
    /// pending review is gone. (The hands cut what they were doing.)
    pub fn user_input(&mut self, ntp_ms: u64, ink: &mut Ink) -> Vec<Effect> {
        let mut out = Vec::new();
        self.user_ntp = Some(ntp_ms);
        if self.review == Review::Pending {
            self.review = Review::None;
        }
        self.pump(ink, &mut out);
        out
    }

    /// The composer took the keyboard or gave it back. While it has it,
    /// every command is `interrupted/user_input` (the hands cut the
    /// running one).
    pub fn focus(&mut self, focused: bool, ink: &mut Ink) -> Vec<Effect> {
        self.focused = focused;
        let mut out = Vec::new();
        self.pump(ink, &mut out);
        out
    }

    /// The first frame of a picture went out: the fence lifts. A new size
    /// starts a new generation; commands planned before are stale.
    pub fn picture_sent(
        &mut self,
        picture: Picture,
        capture_ntp: u64,
        ink: &mut Ink,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        if self.picture != Some(picture) {
            self.generation_ntp = capture_ntp;
        }
        self.picture = Some(picture);
        self.fenced = false;
        self.pump(ink, &mut out);
        out
    }

    /// The display changed under the session: until a frame of it goes
    /// out, commands are stale; an inspection under way is pointless; the
    /// ink tools start over.
    pub fn display_changed(&mut self, ink: &mut Ink) -> Vec<Effect> {
        let mut out = Vec::new();
        self.fenced = true;
        self.end_inspection(Outcome::Failed(Failure::StaleContext), &mut out);
        ink.reset();
        self.pump(ink, &mut out);
        out
    }

    /// The server looked at the frame captured then.
    pub fn inspect_started(&mut self, capture_ntp: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        let ours = self.inspection.as_ref().is_some_and(|inspection| {
            inspection
                .asked_on
                .is_none_or(|asked_on| capture_ntp >= asked_on)
        });
        if ours && let Some(inspection) = &self.inspection {
            let at = inspection.started;
            self.end_inspection(Outcome::Succeeded { at, review: None }, &mut out);
        }
        out
    }

    /// The clock passed a deadline.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        let mut out = Vec::new();
        if self
            .inspection
            .as_ref()
            .is_some_and(|inspection| inspection.deadline <= now)
        {
            self.end_inspection(Outcome::Failed(Failure::InspectionTimeout), &mut out);
        }
        out
    }

    pub fn safety_started(&mut self, check_id: String) {
        self.safety = Some((check_id, Instant::now()));
    }

    /// A safety check ended: allowed, the held commands run; otherwise
    /// they are dropped as stale.
    pub fn safety_finished(
        &mut self,
        check_id: &str,
        outcome: Safety,
        ink: &mut Ink,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some((id, since)) = self.safety.take_if(|(id, _)| id == check_id) else {
            return out;
        };
        out.push(Effect::Send(wire::telemetry(&[Record::Guardian {
            check_id: id,
            client_wait_ms: since.elapsed().as_millis() as u64,
        }])));
        if outcome != Safety::Allowed {
            for queued in std::mem::take(&mut self.queue) {
                self.finish(&queued.id, Outcome::Skipped(Skip::StaleContext), &mut out);
            }
        }
        self.pump(ink, &mut out);
        out
    }

    /// The session ends: what waits is answered, so that nothing is left
    /// without a result while the channel is still open.
    pub fn end(&mut self) -> Vec<Effect> {
        let mut out = Vec::new();
        self.end_inspection(Outcome::Failed(Failure::TurnEnded), &mut out);
        for queued in std::mem::take(&mut self.queue) {
            self.finish(
                &queued.id,
                Outcome::Interrupted(Interruption::UserInput),
                &mut out,
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::Display;
    use serde_json::json;

    fn picture() -> Picture {
        Picture::of(Display {
            pixels: (1920, 1080),
            points: (1920.0, 1080.0),
        })
    }

    fn ready(id: &str, command: Value, capture: Option<u64>) -> Update {
        Update {
            command_id: id.into(),
            op: Op::Ready {
                capture_ntp_ms: capture,
                command,
            },
        }
    }

    fn running() -> (Executor, Ink) {
        let mut executor = Executor::default();
        let mut ink = Ink::default();
        executor.picture_sent(picture(), 1000, &mut ink);
        (executor, ink)
    }

    /// The results in the effects: (id, status, code).
    fn results(effects: &[Effect]) -> Vec<(String, String, Option<String>)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Send(message) if message["type"] == "computer.command.results" => {
                    let result = &message["results"][0];
                    Some((
                        result["command_id"].as_str()?.to_string(),
                        result["status"].as_str()?.to_string(),
                        result["code"].as_str().map(str::to_string),
                    ))
                }
                _ => None,
            })
            .collect()
    }

    fn hands(effects: &[Effect]) -> Vec<(String, Action)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Hands(id, action) => Some((id.clone(), action.clone())),
                _ => None,
            })
            .collect()
    }

    fn result(id: &str, status: &str, code: Option<&str>) -> (String, String, Option<String>) {
        (id.into(), status.into(), code.map(str::to_string))
    }

    #[test]
    fn batches_must_come_in_order() {
        let (mut executor, mut ink) = running();
        assert!(executor.commands(1, vec![], &mut ink).is_ok());
        let err = executor.commands(3, vec![], &mut ink).unwrap_err();
        assert_eq!(err.0, "Expected Skydive command batch 2, received 3");
    }

    #[test]
    fn commands_run_one_at_a_time_and_answer_one_by_one() {
        let (mut executor, mut ink) = running();
        let out = executor
            .commands(
                1,
                vec![
                    ready(
                        "a",
                        json!({"type":"computer.move","x":{"absolute":512},"y":{"absolute":288}}),
                        Some(2000),
                    ),
                    ready(
                        "b",
                        json!({"type":"computer.click","button":"left"}),
                        Some(2000),
                    ),
                ],
                &mut ink,
            )
            .unwrap();
        // The move goes to the hands in display points; the click waits.
        assert_eq!(
            hands(&out),
            vec![(
                "a".into(),
                Action::Move {
                    x: Coord::Absolute(960.0),
                    y: Coord::Absolute(540.0)
                }
            )]
        );
        assert!(results(&out).is_empty());
        let out = executor.done(
            "a",
            Outcome::Succeeded {
                at: Seconds(1.0),
                review: None,
            },
            vec![],
            &mut ink,
        );
        assert_eq!(results(&out), vec![result("a", "succeeded", None)]);
        assert_eq!(hands(&out)[0].0, "b");
        // Command telemetry goes beside the result.
        assert!(out.iter().any(|effect| matches!(effect,
            Effect::Send(message) if message["type"] == "telemetry.report")));
    }

    #[test]
    fn invalid_commands_fail_with_a_client_error() {
        let (mut executor, mut ink) = running();
        let out = executor
            .commands(
                1,
                vec![ready(
                    "a",
                    json!({"type":"computer.hotkey","name":"spotlight"}),
                    None,
                )],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("a", "failed", Some("invalid_command"))]
        );
        assert!(out.iter().any(|effect| matches!(effect,
            Effect::Send(message) if message["type"] == "client.error"
                && message["command_id"] == "a"
                && message["message"] == "Invalid Skydive command.")));
    }

    #[test]
    fn stale_commands_are_skipped() {
        // No picture yet.
        let mut executor = Executor::default();
        let mut ink = Ink::default();
        let out = executor
            .commands(
                1,
                vec![ready("a", json!({"type":"computer.release"}), None)],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("a", "skipped", Some("stale_context"))]
        );
        // Planned before the user's hand.
        let (mut executor, mut ink) = running();
        executor.user_input(5000, &mut ink);
        let out = executor
            .commands(
                1,
                vec![
                    ready("a", json!({"type":"computer.release"}), Some(4000)),
                    ready("b", json!({"type":"computer.release"}), Some(6000)),
                ],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("a", "skipped", Some("stale_context"))]
        );
        assert_eq!(hands(&out)[0].0, "b");
        // Behind the display fence, an inspection under way fails stale.
        let (mut executor, mut ink) = running();
        executor
            .commands(
                1,
                vec![ready("i", json!({"type":"computer.inspect"}), None)],
                &mut ink,
            )
            .unwrap();
        let out = executor.display_changed(&mut ink);
        assert_eq!(
            results(&out),
            vec![result("i", "failed", Some("stale_context"))]
        );
        let out = executor
            .commands(
                2,
                vec![ready("a", json!({"type":"computer.release"}), None)],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("a", "skipped", Some("stale_context"))]
        );
    }

    #[test]
    fn validation_comes_before_the_stale_check() {
        let (mut executor, mut ink) = running();
        executor.user_input(5000, &mut ink);
        let out = executor
            .commands(
                1,
                vec![ready(
                    "a",
                    json!({"type":"computer.press","character":" "}),
                    Some(4000),
                )],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("a", "failed", Some("invalid_command"))]
        );
    }

    #[test]
    fn a_review_gates_the_queue() {
        let (mut executor, mut ink) = running();
        let out = executor
            .commands(
                1,
                vec![
                    ready(
                        "r",
                        json!({"type":"computer.confirm","at":[512,288],"ms":3000,"action":"send"}),
                        None,
                    ),
                    ready(
                        "m",
                        json!({"type":"computer.move","x":{"absolute":1},"y":{"absolute":1}}),
                        None,
                    ),
                ],
                &mut ink,
            )
            .unwrap();
        assert_eq!(hands(&out)[0].0, "r");
        assert_eq!(
            results(&out),
            vec![result("m", "failed", Some("invalid_command"))]
        );
        let out = executor.done(
            "r",
            Outcome::Succeeded {
                at: Seconds(1.0),
                review: Some(ReviewEnd::Elapsed),
            },
            vec![],
            &mut ink,
        );
        assert_eq!(results(&out), vec![result("r", "succeeded", None)]);
        // Pending: a move is refused, a click is the action.
        let out = executor
            .commands(
                2,
                vec![
                    ready(
                        "m2",
                        json!({"type":"computer.move","x":{"absolute":1},"y":{"absolute":1}}),
                        None,
                    ),
                    ready("c", json!({"type":"computer.click","button":"left"}), None),
                ],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("m2", "failed", Some("invalid_command"))]
        );
        assert_eq!(hands(&out)[0].0, "c");
    }

    #[test]
    fn a_cancelled_review_is_called_off_in_the_hands() {
        let (mut executor, mut ink) = running();
        executor
            .commands(
                1,
                vec![ready(
                    "r",
                    json!({"type":"computer.confirm","at":[5,5],"ms":3000,"action":"send"}),
                    None,
                )],
                &mut ink,
            )
            .unwrap();
        let out = executor
            .commands(
                2,
                vec![ready("x", json!({"type":"computer.confirm.cancel"}), None)],
                &mut ink,
            )
            .unwrap();
        assert!(out.contains(&Effect::CancelReview));
        assert_eq!(results(&out), vec![result("x", "succeeded", None)]);
        let out = executor.done(
            "r",
            Outcome::Interrupted(Interruption::ReviewCancelled),
            vec![],
            &mut ink,
        );
        assert_eq!(
            results(&out),
            vec![result("r", "interrupted", Some("review_cancelled"))]
        );
    }

    #[test]
    fn an_inspection_answers_when_the_server_looked() {
        let (mut executor, mut ink) = running();
        let out = executor
            .commands(
                1,
                vec![
                    ready("i", json!({"type":"computer.inspect"}), Some(5000)),
                    ready("j", json!({"type":"computer.inspect"}), None),
                ],
                &mut ink,
            )
            .unwrap();
        assert!(out.contains(&Effect::Inspect((1504, 846))));
        assert_eq!(
            results(&out),
            vec![result("j", "skipped", Some("inspection_pending"))]
        );
        // A look at a frame older than the one asked on is another's.
        assert!(executor.inspect_started(4000).is_empty());
        let out = executor.inspect_started(5200);
        assert!(out.contains(&Effect::InspectDone));
        assert_eq!(results(&out), vec![result("i", "succeeded", None)]);
        // Again, and nobody looks: it times out.
        executor
            .commands(
                2,
                vec![ready("k", json!({"type":"computer.inspect"}), None)],
                &mut ink,
            )
            .unwrap();
        let out = executor.tick(Instant::now() + INSPECTION_DEADLINE);
        assert_eq!(
            results(&out),
            vec![result("k", "failed", Some("inspection_timeout"))]
        );
    }

    #[test]
    fn no_inspect_size_is_no_more_detail() {
        let mut executor = Executor::default();
        let mut ink = Ink::default();
        let small = Picture::of(Display {
            pixels: (1024, 768),
            points: (1024.0, 768.0),
        });
        executor.picture_sent(small, 1, &mut ink);
        let out = executor
            .commands(
                1,
                vec![ready("i", json!({"type":"computer.inspect"}), None)],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("i", "skipped", Some("no_more_detail"))]
        );
    }

    #[test]
    fn the_composer_focus_interrupts_and_a_safety_check_holds() {
        let (mut executor, mut ink) = running();
        executor.focus(true, &mut ink);
        let out = executor
            .commands(
                1,
                vec![ready("a", json!({"type":"computer.release"}), None)],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![result("a", "interrupted", Some("user_input"))]
        );
        executor.focus(false, &mut ink);
        executor.safety_started("c1".into());
        let out = executor
            .commands(
                2,
                vec![ready("b", json!({"type":"computer.release"}), None)],
                &mut ink,
            )
            .unwrap();
        assert!(hands(&out).is_empty());
        let out = executor.safety_finished("c1", Safety::Allowed, &mut ink);
        assert_eq!(hands(&out)[0].0, "b");
        assert!(out.iter().any(|effect| matches!(effect,
            Effect::Send(message) if message["records"][0]["type"] == "guardian")));
    }

    #[test]
    fn stop_ends_the_turn_and_ink_answers_at_once() {
        let (mut executor, mut ink) = running();
        let out = executor
            .commands(
                1,
                vec![
                    ready(
                        "p",
                        json!({"type":"computer.ink","tool":"pen","points":["10,10","20,20"]}),
                        None,
                    ),
                    ready(
                        "q",
                        json!({"type":"computer.ink","tool":"pen","points":["99999,1"]}),
                        None,
                    ),
                    ready("s", json!({"type":"computer.stop"}), None),
                ],
                &mut ink,
            )
            .unwrap();
        assert_eq!(
            results(&out),
            vec![
                result("p", "succeeded", None),
                result("q", "failed", Some("invalid_command")),
                result("s", "succeeded", None),
            ]
        );
        assert!(out.contains(&Effect::TurnEnded));
        assert!(!ink.is_empty());
    }
}
