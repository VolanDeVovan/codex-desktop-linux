//! Tools for the headless stands in `dev/`: the surfaces with canned state,
//! and the helper's own hands playing test steps. Not part of the product.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use skydive::desktop::exclude::hide_from_capture;
use skydive::desktop::outputs::shared_output;
use skydive::desktop::{Bus, Route, ScreenShare, SharedOutput, survey};
use skydive::hands::{Action, Coord, FromHands, Hands, Pace, Setup, ToHands};
use skydive::input::{Button, KeyboardState, keysym_for_key};
use skydive::issue::{Issue, Kind};
use skydive::picture::{Display, Picture};
use skydive::server::wire::Outcome;
use skydive::state::{DebugKind, DebugMark, Phase, Review, State};
use skydive::takeover::Tuning;
use skydive::ui;

const USAGE: &str = "usage:
  skydive-stand ui-demo SCENE [SECS] [OUTPUT]  surfaces with canned state: composer, working, voice,
                                            review, issue, debug,
                                            drawings (the model at rest: each drawing has its ×);
                                            with OUTPUT, as a session that shares that monitor has them
  skydive-stand check [STEP]...             what this desktop offers; share a screen and play the steps on it
  skydive-stand picture FILE [STEP]...      share a screen, play the steps on it,
                                            and save the picture the model would get of it
  skydive-stand kwin-hand [STEP]...         play the steps on KWin's own libei socket (a stand without permission checks)
  skydive-stand wlr-hand [STEP]...          play the steps through the virtual pointer and keyboard
steps: on:OUTPUT (first; the hands' monitor, else the first one) move:X,Y click:X,Y key:A+B hold:KEY release type:TEXT wait:S
       (coordinates in the monitor's logical pixels)";

fn main() -> Result<()> {
    // SAFETY: the first thing the process does, before any thread.
    unsafe { skydive::media::capture::gl_without_display() };
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("ui-demo") => {
            let scene = args.next().unwrap_or_else(|| "composer".into());
            let seconds = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);
            ui_demo(&scene, Duration::from_secs(seconds), args.next().as_deref())
        }
        Some("check") => check(args.collect()),
        Some("picture") => {
            let file = args.next().context("picture FILE")?;
            picture(&file, args.collect())
        }
        Some("kwin-hand") => {
            // KWin takes the socket back when the one who asked for it
            // leaves the bus.
            let (_bus, eis) = runtime()?.block_on(kwin_eis())?;
            let (setup, steps) = on_monitor(args.collect())?;
            play(
                Setup {
                    route: Route::Portal,
                    eis: Some(eis),
                    ..setup
                },
                steps,
            )
        }
        Some("wlr-hand") => {
            let (setup, steps) = on_monitor(args.collect())?;
            play(setup, steps)
        }
        _ => bail!("{USAGE}"),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// A libei socket from KWin itself, the way its portal backend gets one:
/// a test's own hand, for answering the portal's dialog.
async fn kwin_eis() -> Result<(Bus, OwnedFd)> {
    /// Keyboard and pointer, the portal's device type bits.
    const DEVICES: i32 = 3;
    let bus = Bus::session().await?;
    let reply = bus
        .connection()
        .call_method(
            Some("org.kde.KWin"),
            "/org/kde/KWin/EIS/RemoteDesktop",
            Some("org.kde.KWin.EIS.RemoteDesktop"),
            "connectToEIS",
            &(DEVICES,),
        )
        .await
        .context("KWin's connectToEIS")?;
    let (fd, _cookie): (ashpd::zbus::OwnedFd, i32) = reply.body().deserialize()?;
    Ok((bus, fd.into()))
}

/// One of the compositor's monitors as a session's shared output: the one
/// of that name, else the first.
fn monitor(name: Option<&str>) -> Result<SharedOutput> {
    let outputs = runtime()?
        .block_on(survey(None))
        .wayland
        .map(|wayland| wayland.outputs)
        .unwrap_or_default();
    let output = match name {
        Some(name) => outputs
            .into_iter()
            .find(|output| output.name.as_deref() == Some(name))
            .with_context(|| format!("the compositor has no output {name}"))?,
        None => outputs
            .into_iter()
            .next()
            .context("the compositor names no output")?,
    };
    Ok(SharedOutput {
        name: output.name,
        logical: output.logical,
        transform: output.transform,
        mapping_id: None,
    })
}

/// Hands for the monitor the steps begin with (`on:OUTPUT`), else the first
/// one, with the picture the size of the monitor: a step's coordinates are
/// the monitor's logical pixels. Returns the steps that are left.
fn on_monitor(mut steps: Vec<String>) -> Result<(Setup, Vec<String>)> {
    let name = steps
        .first()
        .and_then(|step| step.strip_prefix("on:"))
        .map(str::to_string);
    if name.is_some() {
        steps.remove(0);
    }
    let shared = monitor(name.as_deref())?;
    let setup = Setup {
        route: Route::Wlr,
        shared,
        eis: None,
        clipboard: None,
        pace: Pace::Fast,
        sees_pointer: false,
        user_move: Tuning::default().user_move,
    };
    Ok((setup, steps))
}

/// The actions of one test step.
fn actions(step: &str) -> Result<Vec<Action>> {
    let (verb, value) = step.split_once(':').unwrap_or((step, ""));
    Ok(match verb {
        "move" => {
            let (x, y) = value.split_once(',').context("move:X,Y")?;
            vec![Action::Move {
                x: Coord::Absolute(x.parse()?),
                y: Coord::Absolute(y.parse()?),
            }]
        }
        "click" => {
            let (x, y) = value.split_once(',').context("click:X,Y")?;
            vec![
                Action::Move {
                    x: Coord::Absolute(x.parse()?),
                    y: Coord::Absolute(y.parse()?),
                },
                Action::Sleep(Duration::from_millis(150)),
                Action::Click(Button::Left),
            ]
        }
        "key" => {
            let mut keys = value
                .split('+')
                .map(|name| keysym_for_key(name).ok_or_else(|| anyhow!("unknown key {name}")))
                .collect::<Result<Vec<_>>>()?;
            let last = keys.pop().context("key:A+B")?;
            let mut actions: Vec<Action> = keys.into_iter().map(Action::Hold).collect();
            actions.extend([Action::Press(last), Action::Release]);
            actions
        }
        "hold" => vec![Action::Hold(
            keysym_for_key(value).ok_or_else(|| anyhow!("unknown key {value}"))?,
        )],
        "release" => vec![Action::Release],
        "type" => vec![Action::Text(value.to_string())],
        "wait" => vec![Action::Sleep(Duration::from_secs_f64(value.parse()?))],
        _ => bail!("unknown step {step}"),
    })
}

fn next(messages: &Receiver<FromHands>, within: Duration) -> Result<FromHands> {
    messages
        .recv_timeout(within)
        .map_err(|_| anyhow!("the hands did not answer"))
}

/// Play test steps with the helper's hands, the way a session would.
fn play(setup: Setup, steps: Vec<String>) -> Result<()> {
    play_then(setup, steps, || Ok(()))
}

/// Play test steps, and do one more thing while the hands still have their
/// devices: a compositor shows a pointer only for as long as there is one.
fn play_then(setup: Setup, steps: Vec<String>, then: impl FnOnce() -> Result<()>) -> Result<()> {
    let (tell, messages) = channel();
    let hands = Hands::start(setup, move |message| {
        let _ = tell.send(message);
    })?;
    match next(&messages, Duration::from_secs(5))? {
        FromHands::Ready { keyboard, seat } => {
            println!("input: ready, {keyboard:?}; the user's input is seen by {seat:?}")
        }
        FromHands::Lost(why) => bail!("no input: {why}"),
        _ => bail!("the hands did not say they were ready"),
    }
    // Nothing of Skydive's is on a stand's screen.
    hands.send(ToHands::Guard(Vec::new()));
    for (index, step) in steps.iter().enumerate() {
        for (part, action) in actions(step)?.into_iter().enumerate() {
            let id = format!("{index}.{part}");
            hands.send(ToHands::Run(id.clone(), action));
            loop {
                match next(&messages, Duration::from_secs(70))? {
                    FromHands::Done {
                        id: done, outcome, ..
                    } if done == id => {
                        if !matches!(outcome, Outcome::Succeeded { .. }) {
                            bail!("{step}: {outcome:?}");
                        }
                        break;
                    }
                    FromHands::Lost(why) => bail!("{step}: the devices are gone: {why}"),
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("steps: played");
    then()
}

/// Say what this desktop offers, share a monitor on the plan's first route
/// and play steps on it: capture and input without the server.
fn check(steps: Vec<String>) -> Result<()> {
    let runtime = runtime()?;
    runtime.block_on(async {
        let bus = Bus::session().await?;
        let survey = survey(Some(&bus)).await;
        println!("{}", survey.report());
        let plan = survey
            .plan()
            .map_err(|unsupported| anyhow!("unsupported: {}", unsupported.reason))?;
        let route = plan.routes[0];
        let mut share = ScreenShare::open(&bus, route, false, None)
            .await
            .map_err(|refused| anyhow!("no screen share: {refused:?}"))?;
        let outputs = survey.wayland.map(|w| w.outputs).unwrap_or_default();
        let shared = shared_output(&share.stream, &outputs)
            .ok_or_else(|| anyhow!("no output matches {:?}", share.stream))?;
        println!("share: {:?}\nshared output: {shared:?}", share.stream);
        let setup = Setup {
            route,
            shared,
            eis: share.eis.take(),
            clipboard: share.clipboard.take(),
            pace: Pace::Fast,
            sees_pointer: false,
            user_move: Tuning::default().user_move,
        };
        // The hands block; the portal session's tasks stay on this thread.
        let (done, played) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = done.send(play(setup, steps));
        });
        played.await?
    })
}

/// Share a monitor the way a session does, play the steps on it, and save
/// the picture the model would get of it: what the capture and the input
/// make of one monitor, without the service.
fn picture(file: &str, steps: Vec<String>) -> Result<()> {
    use gstreamer as gst;
    use gstreamer::prelude::*;

    gst::init()?;
    let runtime = runtime()?;
    runtime.block_on(async {
        let bus = Bus::session().await?;
        let survey = survey(Some(&bus)).await;
        let plan = survey
            .plan()
            .map_err(|unsupported| anyhow!("unsupported: {}", unsupported.reason))?;
        let route = plan.routes[0];
        // The pointer drawn by the compositor: it is in the picture.
        let mut share = ScreenShare::open(&bus, route, false, None)
            .await
            .map_err(|refused| anyhow!("no screen share: {refused:?}"))?;
        let outputs = survey.wayland.map(|w| w.outputs).unwrap_or_default();
        let shared = shared_output(&share.stream, &outputs)
            .ok_or_else(|| anyhow!("no output matches {:?}", share.stream))?;
        let picture = Picture::of(Display {
            pixels: share.stream.size,
            points: (shared.logical.width, shared.logical.height),
        });
        println!(
            "share: {:?}\nshared output: {shared:?}\npicture: {}",
            share.stream,
            picture.header()
        );
        let setup = Setup {
            route,
            shared,
            eis: share.eis.take(),
            clipboard: share.clipboard.take(),
            pace: Pace::Fast,
            sees_pointer: false,
            user_move: Tuning::default().user_move,
        };
        let screen = skydive::media::capture::branch(
            share.pipewire.as_fd(),
            &share.stream,
            picture.size,
            None,
            skydive::media::capture::scaler(),
        );
        let file = file.to_string();
        let save = move || {
            let pipeline = gst::parse::launch(&format!(
                "{screen} ! videoconvert ! pngenc snapshot=true ! filesink location=\"{file}\""
            ))?;
            let source = pipeline
                .downcast_ref::<gst::Bin>()
                .and_then(|bin| bin.by_name(skydive::media::capture::SOURCE))
                .and_then(|source| source.static_pad("src"))
                .context("the picture's capture")?;
            skydive::media::capture::mend_short_dmabufs(&source);
            pipeline.set_state(gst::State::Playing)?;
            let message = pipeline
                .bus()
                .context("the pipeline has no bus")?
                .timed_pop_filtered(
                    gst::ClockTime::from_seconds(15),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                );
            pipeline.set_state(gst::State::Null)?;
            match message.as_ref().map(|message| message.view()) {
                Some(gst::MessageView::Eos(_)) => {
                    println!("picture: saved to {file}");
                    Ok(())
                }
                Some(gst::MessageView::Error(error)) => bail!("the picture: {}", error.error()),
                _ => bail!("the screen share sent no picture"),
            }
        };
        // The hands block; the portal session's tasks stay on this thread,
        // and the share stays open until the picture is taken.
        let (done, played) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = done.send(play_then(setup, steps, save));
        });
        played.await?
    })
}

/// The surfaces with canned state and no session: for looking at them.
/// With an output, they are what a session that shares it shows: on that
/// monitor, with the drawings placed by its picture.
fn ui_demo(scene: &str, lifetime: Duration, output: Option<&str>) -> Result<()> {
    let surfaces = runtime()?
        .block_on(survey(None))
        .surfaces()
        .context("this desktop has neither layer-shell nor an X server")?;
    let now = Instant::now();
    let mut state = State {
        surfaces: Some(surfaces),
        open: true,
        focused: scene == "composer",
        ..State::default()
    };
    if let Some(name) = output {
        let shared = monitor(Some(name))?;
        state.display = (shared.logical.width as f64, shared.logical.height as f64);
        state.shared = Some(shared);
    }
    if scene != "composer" {
        state.phase = Phase::Working;
        state.title = "Marking up the flyer".into();
        state.pointer = Some(((610.0, 372.0), now));
        state.clicked = Some(now);
        // Ink as the server sends it: a circle round the typo, a marker
        // over the dates, a correction, an erased stroke, and text.
        let circle: Vec<String> = (0..=48)
            .map(|i| {
                let a = i as f64 / 48.0 * std::f64::consts::TAU;
                format!(
                    "{:.0},{:.0}",
                    210.0 + 130.0 * a.cos(),
                    190.0 + 46.0 * a.sin()
                )
            })
            .collect();
        for command in [
            json!({"type":"computer.ink","tool":"bg","gesture":"move","points":["700,300"]}),
            json!({"type":"computer.ink","tool":"bg","gesture":"down","color":"#ffd60a66",
                "size":36.0,"points":[]}),
            json!({"type":"computer.ink","tool":"bg","gesture":"move","points":["930,300"]}),
            json!({"type":"computer.ink","tool":"bg","gesture":"lift","points":[]}),
            json!({"type":"computer.ink","tool":"pen","color":"red","size":4.0,"points":circle}),
            json!({"type":"computer.ink","tool":"pen5","color":"orange",
                "points":["90,330","180,300","330,290"]}),
            json!({"type":"computer.ink","tool":"eraser","size":30.0,
                "points":["180,270","180,330"]}),
            json!({"type":"computer.ink","tool":"text1","points":["110,250"],"color":"red",
                "size":22.0,"text":"Опечатка: FESTVIAL"}),
            json!({"type":"computer.ink","tool":"text1","points":["700,320"],"color":"white",
                "text":"Doors open after the show starts"}),
            json!({"type":"computer.ink","tool":"pen3","color":"cyan",
                "points":["380,500","640,500"]}),
            json!({"type":"computer.ink","tool":"text1","points":["380,460"],"color":"cyan",
                "size":26.0,"text":"Two prices: $10 and $15"}),
        ] {
            let frame = skydive::ink::Frame {
                picture: Picture::of(Display {
                    pixels: (state.display.0 as u32, state.display.1 as u32),
                    points: state.display,
                })
                .size,
                points: state.display,
            };
            if let Err(error) = state.ink.apply("demo", &command, frame, now) {
                eprintln!("demo ink {command}: {error}");
            }
        }
    }
    match scene {
        "voice" => {
            state.voice = true;
            state.phase = Phase::Ready;
            state.mic_level = 0.6;
        }
        "review" => {
            state.review = Some(Review {
                action: "send the message".into(),
                until: now + lifetime,
                frozen: false,
            });
            state.continue_keys = Some("Ctrl+Shift+Return".into());
        }
        "issue" => {
            let mut issue =
                Issue::new(Kind::Disconnected).detail("The Transceiver data channel closed.");
            issue.unsent = Some("Fix the typo on the flyer".into());
            state.fail(issue);
        }
        "drawings" => {
            state.phase = Phase::Idle;
            state.pointer = None;
        }
        "debug" => {
            state.debug = true;
            state.keys = Some(KeyboardState {
                held: vec!["ctrl".into()],
                told: "mods Control, layout English (US); keymap: the user's".into(),
            });
            state.log.add(
                DebugKind::User,
                "you moved the pointer (seen at 412, 300): the model's action stopped",
            );
            state.log.command("c1", "click left");
            state
                .log
                .mark("c1", DebugMark::Ended("interrupted", Some("user_input")));
        }
        _ => {}
    }
    // As the helper does: out of captures where the desktop allows it.
    match runtime()?.block_on(async { hide_from_capture(&Bus::session().await?).await }) {
        Ok(hidden) => println!("hidden from captures: {hidden}"),
        Err(err) => println!("hidden from captures: no: {err:#}"),
    }
    let (publish, snapshots) = tokio::sync::watch::channel(Arc::new(state.snapshot(now)));
    // A review counts down by the clock; the others stand still.
    std::thread::spawn(move || {
        while now.elapsed() < lifetime {
            std::thread::sleep(Duration::from_millis(250));
            let _ = publish.send(Arc::new(state.snapshot(Instant::now())));
        }
    });
    ui::run(surfaces, snapshots, |action| println!("{action:?}"))
}
