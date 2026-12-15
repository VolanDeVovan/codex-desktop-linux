//! The live Skydive session: screen and microphone up over WebRTC, the
//! model's commands down the data channel, results back.
//!
//! One thread owns it. It sleeps until the user asks for something, runs one
//! connection until the task is stopped or the model hangs up, and reports
//! everything the surfaces show through the shared model.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use serde_json::{Value, json};

use crate::config::{self, Settings};
use crate::desktop::{self, InputKind, Refused, Share};
use crate::model::{Cmd, Confirm, Phase, Shape, Shared, Step};
use crate::{activity, auth, capture, executor};

const SIGNALING_URL: &str = "https://chatgpt.com/realtime/sd";
const CLIENT_VERSION: &str = "26.1213.1002518";
/// Width of the video the model sees; the height follows the monitor.
const VIDEO_WIDTH: u32 = 1024;
/// How long commands stay blocked after the user touched the machine.
const QUIET_PERIOD: Duration = Duration::from_millis(700);
/// How long the desktop may take from granting the share to its first
/// picture. `pipewiresrc` itself waits without a limit.
const SCREEN_DEADLINE: Duration = Duration::from_secs(8);
/// How long the server may take from the offer to an open data channel.
const CONNECTION_DEADLINE: Duration = Duration::from_secs(20);

enum Event {
    OfferReady(String),
    FirstFrame,
    InputReady(Result<()>),
    ChannelOpen,
    Message(String),
    ChannelClosed,
    /// The user's hand is on the pointer or the keyboard.
    UserActivity,
}

/// Why a session ended badly: the words for the status pill, and the cause
/// for the log.
struct Failure {
    words: &'static str,
    cause: anyhow::Error,
}

/// Name a failure in the user's words.
fn failed(words: &'static str) -> impl FnOnce(anyhow::Error) -> Failure {
    move |cause| Failure { words, cause }
}

const NO_CONVERSATION: &str = "The conversation ended";
const NO_CONNECTION: &str = "Couldn’t connect to Skydive";
const NO_SHARE: &str = "Couldn’t start screen sharing";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn event_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("evt_{nanos:x}")
}

fn video_size(monitor: (u32, u32)) -> (u32, u32) {
    let height =
        (VIDEO_WIDTH as f64 * monitor.1 as f64 / monitor.0 as f64 / 2.0).round() as u32 * 2;
    (VIDEO_WIDTH, height)
}

/// The text the model gets at the start of a session.
pub fn context(video: (u32, u32), instructions: &str) -> String {
    let mut text = format!(
        "Screen {}×{}.\n\
         This is a Linux desktop ({}); the keyboard profile is the Windows one: `win` is the Super key.\n\
         Skydive's own surfaces are in the picture. The pills at the top centre of the screen are \
         its controls for the user, not part of the desktop: a click on them fails with the code \
         `{}`. Your drawings and the halo around the pointer are in the picture too; they do not take clicks.\n",
        video.0,
        video.1,
        config::compositor(),
        executor::OWN_CONTROLS
    );
    text.push_str("Default save folder: \"~/Documents/Skydive\"");
    let instructions = instructions.trim();
    if !instructions.is_empty() {
        text.push_str("\nUser's custom instructions:\n");
        text.push_str(instructions);
    }
    text
}

/// Start the session thread; it lives as long as the returned sender.
pub fn spawn(shared: Shared, settings: Arc<Mutex<Settings>>) -> Sender<Cmd> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("skydive-session".into())
        .spawn(move || idle(rx, shared, settings))
        .expect("session thread");
    tx
}

fn idle(cmds: Receiver<Cmd>, shared: Shared, settings: Arc<Mutex<Settings>>) {
    if let Err(err) = gst::init().and_then(|_| {
        crate::abs_capture_time::register()
            .map_err(|e| gst::glib::Error::new(gst::CoreError::Failed, &e.to_string()))
    }) {
        eprintln!("skydive: GStreamer is unavailable: {err}");
    }
    while let Ok(cmd) = cmds.recv() {
        let request = match cmd {
            Cmd::Submit(text) => Some(text),
            Cmd::Voice(true) => None,
            Cmd::ClearDrawings => {
                let mut model = shared.lock().unwrap();
                model.shapes.clear();
                model.touch();
                continue;
            }
            _ => continue,
        };
        let input = {
            let mut model = shared.lock().unwrap();
            let Ok(desktop) = model.desktop.clone() else {
                continue;
            };
            model.phase = Phase::Starting(Step::Permission);
            model.title.clear();
            model.notice = None;
            model.touch();
            desktop.input
        };
        let outcome = Live::run(request, &cmds, &shared, &settings, input);
        let mut model = shared.lock().unwrap();
        model.phase = match outcome {
            Ok(()) => Phase::Idle,
            Err(failure) => {
                eprintln!("skydive: {}: {:#}", failure.words, failure.cause);
                Phase::Error(failure.words.to_string())
            }
        };
        model.voice = false;
        model.mic_level = 0.0;
        model.title.clear();
        model.confirm = None;
        model.safety_check = false;
        model.agent = None;
        model.monitor = None;
        // Drawings stay until the user clears them or hides Skydive.
        model.touch();
    }
}

/// How far the start of a session has come. Every stage but the last has a
/// deadline: nothing below it gives up by itself.
enum Stage {
    Screen { deadline: Instant },
    Input { deadline: Instant },
    Connection { deadline: Instant },
    Running,
}

struct Live<'a> {
    shared: &'a Shared,
    channel: gst_webrtc::WebRTCDataChannel,
    pipeline: gst::Pipeline,
    log: File,
    started: Instant,
    control: Arc<executor::Control>,
    jobs: Sender<executor::Job>,
    video: (u32, u32),
    /// Video pixels per logical pixel of the shared monitor.
    scale: f32,
    /// Commands held back while a safety check or a review is pending.
    held: VecDeque<executor::Job>,
    /// A review: the command to answer and the click to make on approval.
    review: Option<(String, Option<(f64, f64)>)>,
    quiet_until: Option<Instant>,
    composer_had_focus: bool,
    mic: Option<(gst::Element, gst::Pad)>,
    closing: Option<Instant>,
    pending_request: Option<String>,
    created: bool,
}

impl<'a> Live<'a> {
    fn run(
        request: Option<String>,
        cmds: &Receiver<Cmd>,
        shared: &'a Shared,
        settings: &Arc<Mutex<Settings>>,
        input: InputKind,
    ) -> Result<(), Failure> {
        let mut log = session_log().map_err(failed(NO_CONVERSATION))?;
        let (instructions, speed, voice) = {
            let settings = settings.lock().unwrap();
            (
                settings.instructions.clone(),
                settings.pointer_speed(),
                shared.lock().unwrap().voice,
            )
        };

        let credentials = auth::credentials()
            .map_err(failed("Couldn’t read your ChatGPT account"))?
            .ok_or_else(|| anyhow!("Codex is not signed in with ChatGPT"))
            .map_err(failed("Sign in to ChatGPT to continue"))?;

        // Permission: the user is reading the desktop's dialog, for as
        // long as it takes.
        let mut share = desktop::share(input, capture::reads_cursor_position()).map_err(
            |refused| match refused {
                Refused::Declined => failed("Screen sharing was declined")(anyhow!(
                    "the portal dialog was dismissed"
                )),
                Refused::NoRemoteInteraction => failed("Turn on Allow Remote Interaction")(
                    anyhow!("the desktop shared the screen without pointer and keyboard"),
                ),
                Refused::Failed(err) => failed(NO_SHARE)(err),
            },
        )?;
        let video = video_size(share.monitor.size);
        {
            let mut model = shared.lock().unwrap();
            model.video = video;
            model.monitor = Some(share.monitor.clone());
            model.phase = Phase::Starting(Step::Screen);
            model.touch();
        }

        let (tx, rx) = mpsc::channel::<Event>();
        let control = executor::Control::new(speed, video);
        let (pipeline, rtc) = build_pipeline(&share, video, &control, &tx)?;
        let channel = (|| -> Result<_> {
            pipeline.set_state(gst::State::Ready)?;
            let channel = rtc
                .emit_by_name::<Option<gst_webrtc::WebRTCDataChannel>>(
                    "create-data-channel",
                    &[
                        &"",
                        &gst::Structure::builder("config")
                            .field("negotiated", true)
                            .field("id", 0i32)
                            .field("ordered", true)
                            .build(),
                    ],
                )
                .ok_or_else(|| anyhow!("webrtcbin refused the data channel"))?;
            let tx1 = tx.clone();
            channel.connect_on_open(move |_| {
                let _ = tx1.send(Event::ChannelOpen);
            });
            let tx2 = tx.clone();
            channel.connect_on_message_string(move |_, text| {
                if let Some(text) = text {
                    let _ = tx2.send(Event::Message(text.to_string()));
                }
            });
            let tx3 = tx.clone();
            channel.connect_on_close(move |_| {
                let _ = tx3.send(Event::ChannelClosed);
            });
            connect_offer(&rtc, tx.clone());
            pipeline.set_state(gst::State::Playing)?;
            send_only_video(&rtc);
            Ok(channel)
        })()
        .map_err(failed(NO_SHARE))?;

        let (jobs, job_rx) = mpsc::channel::<executor::Job>();
        let (report_tx, reports) = mpsc::channel::<executor::Report>();
        // The executor starts once there is a picture.
        let mut executor = Some((
            share.access.take().expect("a fresh share"),
            job_rx,
            report_tx,
        ));

        let mut live = Live {
            shared,
            channel,
            pipeline: pipeline.clone(),
            log: log
                .try_clone()
                .map_err(|err| failed(NO_CONVERSATION)(err.into()))?,
            started: Instant::now(),
            control: control.clone(),
            jobs,
            video,
            scale: video.0 as f32 / share.monitor.size.0.max(1) as f32,
            held: VecDeque::new(),
            review: None,
            quiet_until: None,
            composer_had_focus: false,
            mic: None,
            closing: None,
            pending_request: request,
            created: false,
        };
        if voice {
            live.set_voice(true);
        }

        let bus = pipeline.bus().unwrap();
        let mut stage = Stage::Screen {
            deadline: Instant::now() + SCREEN_DEADLINE,
        };
        let (mut first_frame, mut input_ready, mut offer, mut opened) = (false, None, None, false);
        let mut hand_watch = None;
        let result = (|| -> Result<(), Failure> {
            loop {
                while let Some(message) = bus.pop() {
                    match message.view() {
                        gst::MessageView::Error(err) => {
                            if live.closing.is_some() {
                                // The server tears SCTP down right after session.closed.
                                return Ok(());
                            }
                            let cause =
                                anyhow!("pipeline error: {} ({:?})", err.error(), err.debug());
                            return Err(failed(match stage {
                                Stage::Running => NO_CONVERSATION,
                                _ => NO_SHARE,
                            })(cause));
                        }
                        gst::MessageView::Element(element) => live.level(element),
                        _ => {}
                    }
                }
                match rx.recv_timeout(Duration::from_millis(30)) {
                    Ok(Event::OfferReady(sdp)) => offer = Some(sdp),
                    Ok(Event::FirstFrame) => first_frame = true,
                    Ok(Event::InputReady(ready)) => input_ready = Some(ready),
                    Ok(Event::ChannelOpen) => opened = true,
                    Ok(Event::Message(text)) => {
                        if live.message(&text).map_err(failed(NO_CONNECTION))? {
                            return Ok(());
                        }
                    }
                    Ok(Event::ChannelClosed) => return Ok(()),
                    Ok(Event::UserActivity) => live.user_activity(),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(err) => return Err(failed(NO_CONVERSATION)(err.into())),
                }
                while let Ok(report) = reports.try_recv() {
                    // The click of an approved review has no command of its own.
                    if report.command_id.is_empty() {
                        continue;
                    }
                    live.send(json!({
                        "type": "computer.command.results",
                        "event_id": event_id(),
                        "results": [report.to_result()],
                        "held_modifiers": report.held_modifiers,
                    }));
                }
                while let Ok(cmd) = cmds.try_recv() {
                    match cmd {
                        Cmd::Submit(text) => live.submit(text),
                        Cmd::Voice(on) => live.set_voice(on),
                        Cmd::Stop => live.close(),
                        Cmd::Confirm(approved) => live.finish_review(approved),
                        Cmd::UserActivity => live.user_activity(),
                        Cmd::ClearDrawings => {
                            let mut model = shared.lock().unwrap();
                            model.shapes.clear();
                            model.touch();
                        }
                        Cmd::SettingsChanged => {
                            live.control
                                .set_speed(settings.lock().unwrap().pointer_speed());
                        }
                    }
                }
                // The desktop took the share back: its own indicator, a
                // restarted portal.
                if share.closed.try_recv().is_ok() && live.closing.is_none() {
                    return Err(failed("Screen sharing was stopped")(anyhow!(
                        "the portal session was closed"
                    )));
                }
                let now = Instant::now();
                match stage {
                    // Stopped before there was a conversation to close.
                    Stage::Screen { .. } | Stage::Input { .. } | Stage::Connection { .. }
                        if live.closing.is_some() && !opened =>
                    {
                        return Ok(());
                    }
                    Stage::Screen { .. } if first_frame => {
                        let (access, job_rx, report_tx) = executor.take().expect("one executor");
                        let (monitor, control, ready) =
                            (share.monitor.clone(), control.clone(), tx.clone());
                        std::thread::Builder::new()
                            .name("skydive-executor".into())
                            .spawn(move || {
                                executor::run(
                                    access,
                                    monitor,
                                    video,
                                    control,
                                    job_rx,
                                    report_tx,
                                    move |result| {
                                        let _ = ready.send(Event::InputReady(result));
                                    },
                                )
                            })
                            .map_err(|err| failed(NO_CONVERSATION)(err.into()))?;
                        stage = Stage::Input {
                            // The backend has the deadline; this one is for
                            // a backend that hangs.
                            deadline: now + executor::INPUT_DEADLINE + Duration::from_secs(2),
                        };
                        live.step(Step::Input);
                    }
                    Stage::Screen { deadline } if now > deadline => {
                        return Err(failed(
                            "The desktop granted screen sharing but sent no picture",
                        )(anyhow!(
                            "no frame from the screen share in {} s",
                            SCREEN_DEADLINE.as_secs()
                        )));
                    }
                    Stage::Input { deadline } => match input_ready.take() {
                        Some(Ok(())) => {
                            let activity = tx.clone();
                            hand_watch = activity::watch(control.clone(), move || {
                                let _ = activity.send(Event::UserActivity);
                            });
                            stage = Stage::Connection {
                                deadline: now + CONNECTION_DEADLINE,
                            };
                            live.step(Step::Connection);
                        }
                        Some(Err(err)) => {
                            return Err(failed("Couldn’t take control of pointer and keyboard")(
                                err,
                            ));
                        }
                        None if now > deadline => {
                            return Err(failed("Couldn’t take control of pointer and keyboard")(
                                anyhow!("the input backend did not answer"),
                            ));
                        }
                        None => {}
                    },
                    // The server hears of the session only now, with a
                    // picture and a hand to offer.
                    Stage::Connection { .. } if offer.is_some() => {
                        let sdp = offer.take().unwrap();
                        let answer = (|| -> Result<_> {
                            writeln!(log, "{}", json!({ "dir": "offer", "sdp": sdp }))?;
                            let body = offer_body(&sdp, &context(video, &instructions));
                            let answer = signal(&credentials, &body, &mut log)?;
                            let sdp = gst_sdp::SDPMessage::parse_buffer(answer.as_bytes())
                                .map_err(|_| anyhow!("realtime/sd: the answer is not valid SDP"))?;
                            Ok(gst_webrtc::WebRTCSessionDescription::new(
                                gst_webrtc::WebRTCSDPType::Answer,
                                sdp,
                            ))
                        })()
                        .map_err(failed(NO_CONNECTION))?;
                        rtc.emit_by_name::<()>(
                            "set-remote-description",
                            &[&answer, &None::<gst::Promise>],
                        );
                        stage = Stage::Connection {
                            deadline: Instant::now() + CONNECTION_DEADLINE,
                        };
                    }
                    Stage::Connection { .. } if opened => stage = Stage::Running,
                    Stage::Connection { deadline } if now > deadline => {
                        return Err(failed(NO_CONNECTION)(anyhow!(
                            "realtime/sd: the data channel did not open"
                        )));
                    }
                    _ => {}
                }
                live.tick();
                if let Some(since) = live.closing
                    && since.elapsed() > Duration::from_millis(1500)
                {
                    return Ok(());
                }
            }
        })();

        drop(hand_watch);
        live.control.interrupt.store(true, Ordering::Relaxed);
        drop(live);
        pipeline.send_event(gst::event::Eos::new());
        std::thread::sleep(Duration::from_millis(200));
        let _ = pipeline.set_state(gst::State::Null);
        drop(share);
        result
    }

    /// The start of the session reached its next step.
    fn step(&mut self, step: Step) {
        let mut model = self.shared.lock().unwrap();
        if matches!(model.phase, Phase::Starting(_)) {
            model.phase = Phase::Starting(step);
            model.touch();
        }
    }

    fn send(&mut self, message: Value) {
        let _ = self.channel.send_string_full(Some(&message.to_string()));
        let _ = writeln!(
            self.log,
            "{}",
            json!({ "dir": "out", "at_ms": self.started.elapsed().as_millis() as u64, "msg": message })
        );
    }

    fn result(&mut self, command_id: &str, status: &str) {
        let mut result =
            json!({ "command_id": command_id, "status": status, "timestamp": now_ms() });
        if status == "interrupted" {
            result["code"] = json!("user_input");
        }
        self.send(json!({
            "type": "computer.command.results",
            "event_id": event_id(),
            "results": [result],
            "held_modifiers": [],
        }));
    }

    fn submit(&mut self, text: String) {
        if !self.created {
            self.pending_request = Some(text);
            return;
        }
        let id = event_id();
        self.send(json!({
            "type": "input.text.append",
            "event_id": id,
            "submission_id": id,
            "source": "typed",
            "text": text,
        }));
        let mut model = self.shared.lock().unwrap();
        model.phase = Phase::Working;
        model.touch();
    }

    fn close(&mut self) {
        if self.closing.is_none() {
            self.closing = Some(Instant::now());
            self.control.interrupt.store(true, Ordering::Relaxed);
            self.send(json!({ "type": "session.close", "event_id": event_id() }));
        }
    }

    /// The user's hand is on the machine: hold commands for the quiet
    /// period. The model learns it from the `interrupted` / `user_input`
    /// results; the server rejects `computer.input.nack` on this profile.
    fn user_activity(&mut self) {
        self.quiet_until = Some(Instant::now() + QUIET_PERIOD);
        self.control.interrupt.store(true, Ordering::Relaxed);
        for job in std::mem::take(&mut self.held) {
            self.result(&job.command_id, "interrupted");
        }
    }

    fn tick(&mut self) {
        let (focused, open, phase) = {
            let model = self.shared.lock().unwrap();
            self.control.set_own_surfaces(
                model
                    .pills
                    .iter()
                    .map(|pill| pill.scaled(self.scale))
                    .collect(),
            );
            (model.focused, model.open, model.phase.clone())
        };
        // Typing into the composer is the user's hand too: the model's keys
        // would land in the composer.
        if focused && !self.composer_had_focus {
            self.user_activity();
        }
        self.composer_had_focus = focused;
        if focused {
            self.quiet_until = Some(Instant::now() + Duration::from_millis(200));
        }
        if self
            .quiet_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.quiet_until = None;
            if self.closing.is_none() {
                self.control.interrupt.store(false, Ordering::Relaxed);
            }
        }
        // A review runs out: the action goes ahead.
        let expired = self
            .shared
            .lock()
            .unwrap()
            .confirm
            .as_ref()
            .is_some_and(|confirm| confirm.started.elapsed() >= confirm.total);
        if expired {
            self.finish_review(true);
        }
        // Nothing to do and nobody watching: end the session.
        if !open && phase == Phase::Ready && !self.shared.lock().unwrap().voice {
            self.close();
        }
    }

    fn level(&mut self, element: &gst::message::Element) {
        let Some(structure) = element.structure() else {
            return;
        };
        if structure.name() != "level" {
            return;
        }
        let Ok(rms) = structure.get::<gst::glib::ValueArray>("rms") else {
            return;
        };
        let db = rms
            .iter()
            .filter_map(|value| value.get::<f64>().ok())
            .fold(-100.0, f64::max);
        // -50 dB is silence, -10 dB is loud speech.
        let level = ((db + 50.0) / 40.0).clamp(0.0, 1.0) as f32;
        let mut model = self.shared.lock().unwrap();
        model.mic_level = model.mic_level * 0.5 + level * 0.5;
    }

    fn set_voice(&mut self, on: bool) {
        if on == self.mic.is_some() {
            return;
        }
        let Some(mixer) = self.pipeline.by_name("mix") else {
            return;
        };
        if on {
            match add_microphone(&self.pipeline, &mixer) {
                Ok(mic) => {
                    self.mic = Some(mic);
                    cue(true);
                }
                Err(err) => {
                    eprintln!("skydive: microphone: {err:#}");
                    let mut model = self.shared.lock().unwrap();
                    model.voice = false;
                    model.notify("Voice unavailable");
                }
            }
        } else if let Some((bin, pad)) = self.mic.take() {
            if let Some(src) = bin.static_pad("src") {
                let _ = src.unlink(&pad);
            }
            let _ = bin.set_state(gst::State::Null);
            let _ = self.pipeline.remove(&bin);
            mixer.release_request_pad(&pad);
            cue(false);
            let mut model = self.shared.lock().unwrap();
            model.mic_level = 0.0;
            model.touch();
        }
    }

    fn forward(&mut self, job: executor::Job) {
        if self.quiet_until.is_some() {
            self.result(&job.command_id, "interrupted");
        } else if self.review.is_some() || self.shared.lock().unwrap().safety_check {
            self.held.push_back(job);
        } else {
            let _ = self.jobs.send(job);
        }
    }

    fn release_held(&mut self) {
        if self.review.is_some() || self.shared.lock().unwrap().safety_check {
            return;
        }
        for job in std::mem::take(&mut self.held) {
            let _ = self.jobs.send(job);
        }
    }

    fn finish_review(&mut self, approved: bool) {
        let Some((command_id, target)) = self.review.take() else {
            return;
        };
        {
            let mut model = self.shared.lock().unwrap();
            model.confirm = None;
            model.touch();
        }
        if approved {
            if let Some((x, y)) = target {
                for command in [
                    json!({ "type": "computer.move", "x": { "absolute": x }, "y": { "absolute": y } }),
                    json!({ "type": "computer.click", "button": "left" }),
                ] {
                    let _ = self.jobs.send(executor::Job {
                        command_id: String::new(),
                        command,
                    });
                }
            }
            self.result(&command_id, "succeeded");
            self.release_held();
        } else {
            self.result(&command_id, "interrupted");
            for job in std::mem::take(&mut self.held) {
                self.result(&job.command_id, "interrupted");
            }
        }
    }

    /// One data-channel message; true when the session is over.
    fn message(&mut self, text: &str) -> Result<bool> {
        let parsed: Value = serde_json::from_str(text).unwrap_or_default();
        writeln!(
            self.log,
            "{}",
            json!({ "dir": "in", "at_ms": self.started.elapsed().as_millis() as u64, "msg": parsed })
        )?;
        match parsed["type"].as_str().unwrap_or("") {
            "session.created" => {
                self.created = true;
                {
                    let mut model = self.shared.lock().unwrap();
                    model.phase = Phase::Ready;
                    model.touch();
                }
                if let Some(text) = self.pending_request.take() {
                    self.submit(text);
                }
            }
            "session.closed" => return Ok(true),
            "computer.label.updated" => {
                let mut model = self.shared.lock().unwrap();
                model.title = parsed["title"].as_str().unwrap_or("").to_string();
                model.touch();
            }
            "computer.safety.started" => {
                let mut model = self.shared.lock().unwrap();
                model.safety_check = true;
                model.touch();
            }
            "computer.safety.finished" => {
                let outcome = parsed["outcome"].as_str().unwrap_or("allowed").to_string();
                {
                    let mut model = self.shared.lock().unwrap();
                    model.safety_check = false;
                    if outcome != "allowed" {
                        model.notify("Action blocked by auto-review");
                    }
                    model.touch();
                }
                if outcome == "allowed" {
                    self.release_held();
                } else {
                    for job in std::mem::take(&mut self.held) {
                        self.result(&job.command_id, "interrupted");
                    }
                }
            }
            "input.accepted" => {
                let mut model = self.shared.lock().unwrap();
                if model.phase == Phase::Ready {
                    model.phase = Phase::Working;
                    model.touch();
                }
            }
            "error" => {
                let message = parsed["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                eprintln!("skydive: server error: {message}");
                if !self.created {
                    bail!("realtime/sd: {message}");
                }
            }
            "computer.commands" => {
                for update in parsed["updates"].as_array().into_iter().flatten() {
                    if update["op"] == "ready" {
                        self.command(
                            update["command_id"].as_str().unwrap_or("").to_string(),
                            update["command"].clone(),
                        );
                    }
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn command(&mut self, command_id: String, command: Value) {
        let kind = command["type"].as_str().unwrap_or("").to_string();
        if let Some(shape) = Shape::parse(&command) {
            let mut model = self.shared.lock().unwrap();
            model.shapes.push(shape);
            model.phase = Phase::Working;
            model.touch();
            drop(model);
            self.result(&command_id, "succeeded");
            return;
        }
        match kind.as_str() {
            "computer.clear" => {
                {
                    let mut model = self.shared.lock().unwrap();
                    model.shapes.clear();
                    model.touch();
                }
                self.result(&command_id, "succeeded");
            }
            "computer.stop" => {
                {
                    let mut model = self.shared.lock().unwrap();
                    model.phase = Phase::Ready;
                    model.touch();
                }
                self.forward(executor::Job {
                    command_id,
                    command,
                });
            }
            "computer.hangup" => {
                self.result(&command_id, "succeeded");
                self.close();
            }
            "computer.confirm" | "computer.confirm.cancel" => {
                if kind.ends_with("cancel") || command["cancel"].as_bool() == Some(true) {
                    self.finish_review(false);
                    self.result(&command_id, "succeeded");
                    return;
                }
                let ms = ["ms", "milliseconds", "duration_ms"]
                    .iter()
                    .find_map(|field| command[*field].as_f64())
                    .unwrap_or(5000.0)
                    .clamp(500.0, 60_000.0);
                let coordinate = |axis: &str, index: usize| {
                    command[axis]["absolute"]
                        .as_f64()
                        .or_else(|| command[axis].as_f64())
                        .or_else(|| command["at"][index].as_f64())
                };
                let target = coordinate("x", 0).zip(coordinate("y", 1));
                self.review = Some((command_id, target));
                let mut model = self.shared.lock().unwrap();
                model.confirm = Some(Confirm {
                    text: command["text"]
                        .as_str()
                        .unwrap_or("Review this action")
                        .to_string(),
                    started: Instant::now(),
                    total: Duration::from_millis(ms as u64),
                });
                if let Some((x, y)) = target {
                    model.agent = Some((x as f32, y as f32));
                    model.agent_moved = Some(Instant::now());
                }
                model.touch();
            }
            _ => {
                {
                    let mut model = self.shared.lock().unwrap();
                    model.phase = Phase::Working;
                    match kind.as_str() {
                        "computer.move" => {
                            let at = |axis: &str, current: f32| {
                                command[axis]["absolute"]
                                    .as_f64()
                                    .map(|v| v as f32)
                                    .or_else(|| {
                                        command[axis]["relative"]
                                            .as_f64()
                                            .map(|v| current + v as f32)
                                    })
                                    .unwrap_or(current)
                            };
                            let (x0, y0) = model
                                .agent
                                .unwrap_or((self.video.0 as f32 / 2.0, self.video.1 as f32 / 2.0));
                            model.agent = Some((at("x", x0), at("y", y0)));
                            model.agent_moved = Some(Instant::now());
                        }
                        "computer.click" | "computer.drag" => model.clicked = Some(Instant::now()),
                        _ => {}
                    }
                    model.touch();
                }
                self.forward(executor::Job {
                    command_id,
                    command,
                });
            }
        }
    }
}

/// A short tone when voice turns on (rising) or off (falling).
fn cue(on: bool) {
    if std::env::var_os("SKYDIVE_NO_SOUND").is_some() {
        return;
    }
    let (first, second) = if on { (660, 880) } else { (880, 660) };
    std::thread::spawn(move || {
        for freq in [first, second] {
            let Ok(pipeline) = gst::parse::launch(&format!(
                "audiotestsrc num-buffers=4 samplesperbuffer=1024 freq={freq} volume=0.08 \
                 ! audioconvert ! pulsesink"
            )) else {
                return;
            };
            if pipeline.set_state(gst::State::Playing).is_err() {
                let _ = pipeline.set_state(gst::State::Null);
                return;
            }
            std::thread::sleep(Duration::from_millis(110));
            let _ = pipeline.set_state(gst::State::Null);
        }
    });
}

/// The microphone as a bin linked into the audio mixer.
fn add_microphone(
    pipeline: &gst::Pipeline,
    mixer: &gst::Element,
) -> Result<(gst::Element, gst::Pad)> {
    let source = std::env::var("SKYDIVE_MIC_SRC").unwrap_or_else(|_| "pulsesrc".into());
    let bin = gst::parse::bin_from_description(
        &format!(
            "{source} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
             ! level name=miclevel interval=60000000 post-messages=true ! queue"
        ),
        true,
    )
    .context("building the microphone branch")?
    .upcast::<gst::Element>();
    pipeline.add(&bin)?;
    let pad = mixer
        .request_pad_simple("sink_%u")
        .ok_or_else(|| anyhow!("the audio mixer has no free input"))?;
    bin.static_pad("src")
        .ok_or_else(|| anyhow!("microphone branch without output"))?
        .link(&pad)
        .map_err(|err| anyhow!("linking the microphone: {err:?}"))?;
    if bin.sync_state_with_parent().is_err() {
        let _ = bin.set_state(gst::State::Null);
        let _ = pipeline.remove(&bin);
        mixer.release_request_pad(&pad);
        bail!("the microphone did not start");
    }
    Ok((bin, pad))
}

fn audio_sink() -> String {
    if let Ok(sink) = std::env::var("SKYDIVE_AUDIO_SINK") {
        return sink;
    }
    let usable = gst::ElementFactory::make("pulsesink")
        .build()
        .is_ok_and(|sink| {
            let ok = sink.set_state(gst::State::Ready).is_ok();
            let _ = sink.set_state(gst::State::Null);
            ok
        });
    if usable {
        "pulsesink".into()
    } else {
        "fakesink".into()
    }
}

fn build_pipeline(
    share: &Share,
    video: (u32, u32),
    control: &Arc<executor::Control>,
    events: &Sender<Event>,
) -> Result<(gst::Pipeline, gst::Element), Failure> {
    // The server's decoder takes NVENC's stream. x264enc drew a keyframe
    // request every second and no model turn, so software encoding is not
    // offered; VA-API is the choice for Intel and AMD.
    let encoder = match std::env::var("SKYDIVE_VENC") {
        Ok(encoder) => encoder,
        Err(_) if gst::ElementFactory::find("nvh264enc").is_some() => {
            "video/x-raw,format=NV12 ! nvh264enc preset=low-latency-hq gop-size=60 bframes=0 zerolatency=true".into()
        }
        Err(_) if gst::ElementFactory::find("vah264enc").is_some() => {
            "video/x-raw,format=NV12 ! vah264enc key-int-max=60 b-frames=0 target-usage=7".into()
        }
        Err(_) => {
            return Err(failed("No hardware video encoder")(anyhow!(
                "GStreamer has neither nvh264enc nor vah264enc"
            )));
        }
    };
    let screen = capture::branch(share, video).map_err(failed(NO_SHARE))?;
    let abs_capture_time = crate::abs_capture_time::URI;
    let description = format!(
        "webrtcbin name=rtc bundle-policy=max-bundle \
         audiotestsrc is-live=true wave=silence ! audio/x-raw,rate=48000,channels=2 ! mix. \
         audiomixer name=mix ! audioconvert ! audioresample \
           ! audio/x-raw,rate=48000,channels=2 ! opusenc ! rtpopuspay pt=111 \
           ! application/x-rtp,media=audio,encoding-name=OPUS,payload=111 ! rtc. \
         {screen} ! videoconvert ! {encoder} \
           ! video/x-h264,profile=constrained-baseline ! rtph264pay config-interval=-1 pt=102 aggregate-mode=zero-latency \
           ! application/x-rtp,media=video,encoding-name=H264,payload=102,clock-rate=90000,packetization-mode=(string)1,extmap-1=(string){abs_capture_time} \
           ! rtc."
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|err| failed(NO_SHARE)(err.into()))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| failed(NO_SHARE)(anyhow!("not a pipeline")))?;
    let rtc = pipeline.by_name("rtc").unwrap();
    let events = Mutex::new(events.clone());
    capture::watch(&pipeline, share, video.0, control.clone(), move |signal| {
        let _ = events.lock().unwrap().send(match signal {
            capture::Signal::FirstFrame => Event::FirstFrame,
            capture::Signal::UserPointer => Event::UserActivity,
        });
    });

    // The model's voice, when it has one.
    let sink = audio_sink();
    let pipeline_weak = pipeline.downgrade();
    rtc.connect_pad_added(move |_, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        if pad.direction() != gst::PadDirection::Src {
            return;
        }
        let caps = pad
            .current_caps()
            .map(|c| c.to_string())
            .unwrap_or_default();
        let description = if caps.contains("OPUS") {
            format!("rtpopusdepay ! opusdec ! audioconvert ! audioresample ! {sink}")
        } else {
            "fakesink".to_string()
        };
        let Ok(bin) = gst::parse::bin_from_description(&description, true) else {
            return;
        };
        let bin = bin.upcast::<gst::Element>();
        if pipeline.add(&bin).is_ok() && bin.sync_state_with_parent().is_ok() {
            let _ = pad.link(&bin.static_pad("sink").unwrap());
        }
    });
    Ok((pipeline, rtc))
}

/// The session's record of what went over the data channel.
fn session_log() -> Result<File> {
    let dir = config::state_dir().join("sessions");
    std::fs::create_dir_all(&dir)?;
    Ok(File::create(
        dir.join(format!("{}.jsonl", now_ms() / 1000)),
    )?)
}

/// Offer once negotiation is needed; hand it over after ICE gathering (no
/// trickle: the server answers one HTTP request).
fn connect_offer(rtc: &gst::Element, tx: Sender<Event>) {
    rtc.connect("on-negotiation-needed", false, move |values| {
        let rtc = values[0].get::<gst::Element>().unwrap();
        let rtc_inner = rtc.clone();
        let tx = tx.clone();
        let promise = gst::Promise::with_change_func(move |reply| {
            let offer = reply
                .ok()
                .flatten()
                .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok());
            let Some(offer) = offer else {
                return;
            };
            rtc_inner.emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
            let rtc_wait = rtc_inner.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    let state = rtc_wait
                        .property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state");
                    if state == gst_webrtc::WebRTCICEGatheringState::Complete {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if let Some(local) = rtc_wait
                    .property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
                {
                    let _ = tx.send(Event::OfferReady(local.sdp().as_text().unwrap()));
                }
            });
        });
        rtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
        None
    });
}

/// The screen goes one way.
fn send_only_video(rtc: &gst::Element) {
    for index in 0.. {
        let Some(transceiver) = rtc
            .emit_by_name::<Option<gst_webrtc::WebRTCRTPTransceiver>>("get-transceiver", &[&index])
        else {
            break;
        };
        let kind: gst_webrtc::WebRTCKind = transceiver.property("kind");
        if kind == gst_webrtc::WebRTCKind::Video {
            transceiver.set_property(
                "direction",
                gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly,
            );
        }
    }
}

fn offer_body(offer: &str, context: &str) -> Value {
    json!({
        "session": {
            "type": "skydive",
            "context": context,
            "frame_telemetry": true,
            "input": [],
            "computer": {
                // The server knows macos and windows; windows gives Ctrl
                // shortcuts and `win` for Super.
                "platform": "windows",
                "reasoning_effort": "xhigh",
                "inspect": false,
                "previews": ["label_text"],
                "timing": { "sleep_mode": "relative", "client_action_freshness": true, "client_monotonic": true },
                "command_extensions": ["confirm", "hangup"],
            },
        },
        "transport": { "type": "webrtc", "sdp": offer, "dcid": 0 },
    })
}

/// POST the offer to `realtime/sd` and return the SDP answer.
fn signal(credentials: &auth::Credentials, body: &Value, log: &mut File) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let response = client
        .post(SIGNALING_URL)
        .bearer_auth(&credentials.access_token)
        .header("ChatGPT-Account-ID", &credentials.account_id)
        .header("OAI-Client-Version", CLIENT_VERSION)
        .header("User-Agent", "Skydive/1.0 (Linux) SkydiveEvents/1")
        .json(body)
        .send()
        .context("POST realtime/sd")?;
    let status = response.status();
    let text = response.text()?;
    writeln!(
        log,
        "{}",
        json!({ "dir": "answer", "status": status.as_u16(), "body": text })
    )?;
    if !status.is_success() {
        bail!(
            "realtime/sd rejected the offer: {status}: {}",
            text.chars().take(300).collect::<String>()
        );
    }
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(value["transport"]["sdp"]
        .as_str()
        .or_else(|| value["sdp"].as_str())
        .map(str::to_string)
        .unwrap_or(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_names_skydives_surfaces_and_carries_custom_instructions() {
        let text = context((1024, 640), "  Mod+T opens a terminal.\n");
        assert!(text.starts_with("Screen 1024×640.\n"));
        assert!(text.contains("pills at the top centre"));
        assert!(text.ends_with("User's custom instructions:\nMod+T opens a terminal."));
        assert!(!context((1024, 640), "  ").contains("custom instructions"));
    }

    #[test]
    fn video_keeps_the_monitor_aspect() {
        assert_eq!(video_size((1920, 1200)), (1024, 640));
        assert_eq!(video_size((3840, 2160)), (1024, 576));
    }
}
