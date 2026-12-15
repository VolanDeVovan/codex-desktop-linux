//! Tools for the headless stands in `dev/`: the surfaces with canned state,
//! and the helper's own hands playing test steps. Not part of the product.

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use skydive::desktop::outputs::shared_output;
use skydive::desktop::{Bus, Route, ScreenShare, SharedOutput, survey};
use skydive::hands::{Action, Coord, FromHands, Hands, Setup, Status, ToHands};
use skydive::input::{Button, keysym_for_key};
use skydive::session::protocol::Command;
use skydive::state::{Phase, Review, State};
use skydive::ui;

const USAGE: &str = "usage:
  skydive-stand ui-demo SCENE [SECS]        surfaces with canned state: composer, working, voice, review
  skydive-stand check [STEP]...             what this desktop offers; share a screen and play the steps on it
  skydive-stand kwin-hand [STEP]...         play the steps on KWin's own libei socket (a stand without permission checks)
  skydive-stand wlr-hand [STEP]...          play the steps through the virtual pointer and keyboard
steps: click:X,Y key:A+B type:TEXT wait:S (coordinates in the first monitor's logical pixels)";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("ui-demo") => {
            let scene = args.next().unwrap_or_else(|| "composer".into());
            let seconds = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);
            ui_demo(&scene, Duration::from_secs(seconds))
        }
        Some("check") => check(args.collect()),
        Some("kwin-hand") => {
            // KWin takes the socket back when the one who asked for it
            // leaves the bus.
            let (_bus, eis) = runtime()?.block_on(kwin_eis())?;
            play(
                Setup {
                    route: Route::Portal,
                    eis: Some(eis),
                    ..on_first_monitor()?
                },
                args.collect(),
            )
        }
        Some("wlr-hand") => play(on_first_monitor()?, args.collect()),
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

/// Hands for the first monitor, with the picture the size of the monitor:
/// a step's coordinates are the monitor's logical pixels.
fn on_first_monitor() -> Result<Setup> {
    let output = runtime()?
        .block_on(survey(None))
        .wayland
        .and_then(|wayland| wayland.outputs.into_iter().next())
        .context("the compositor names no output")?;
    Ok(Setup {
        route: Route::Wlr,
        video: (output.logical.width as u32, output.logical.height as u32),
        shared: SharedOutput {
            name: output.name,
            logical: output.logical,
            transform: output.transform,
            mapping_id: None,
        },
        eis: None,
        clipboard: None,
        speed: 4000.0,
        sees_pointer: false,
    })
}

/// The actions of one test step.
fn actions(step: &str) -> Result<Vec<Action>> {
    let (verb, value) = step.split_once(':').unwrap_or((step, ""));
    Ok(match verb {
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
    let (tell, messages) = channel();
    let hands = Hands::start(setup, move |message| {
        let _ = tell.send(message);
    })?;
    match next(&messages, Duration::from_secs(5))? {
        FromHands::Ready(keyboard) => println!("input: ready, {keyboard:?}"),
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
                    FromHands::Done(report) if report.id == id => {
                        if report.status != Status::Succeeded {
                            bail!("{step}: {:?}", report.status);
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
    Ok(())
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
            video: share.stream.size,
            eis: share.eis.take(),
            clipboard: share.clipboard.take(),
            speed: 4000.0,
            sees_pointer: false,
        };
        // The hands block; the portal session's tasks stay on this thread.
        let (done, played) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = done.send(play(setup, steps));
        });
        played.await?
    })
}

/// The surfaces with canned state and no session: for looking at them.
fn ui_demo(scene: &str, lifetime: Duration) -> Result<()> {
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
    if scene != "composer" {
        state.phase = Phase::Working;
        state.title = "Marking up the flyer".into();
        state.pointer = Some(((610.0, 372.0), now));
        state.clicked = Some(now);
        for command in [
            json!({"type":"computer.box","style":{"stroke":"cyan"},"from":[90,150],"to":[330,230]}),
            json!({"type":"computer.line","style":{"stroke":"orange","width":4.0},"from":[90,330],"to":[330,290]}),
            json!({"type":"computer.rect","style":{"fill":"#32c27660","stroke":"green","width":3.0},"from":[700,150],"to":[930,230]}),
            json!({"type":"computer.fill","style":{"fill":"#a878ff70"},"from":[700,290],"to":[930,370]}),
            json!({"type":"computer.label","at":[110,170],"style":{"color":"white","text_style":"title2"},"text":"Опечатка: FESTVIAL"}),
            json!({"type":"computer.label","at":[720,310],"style":{"color":"yellow","text_style":"headline"},"text":"Doors open after the show starts"}),
            json!({"type":"computer.label","at":[380,470],"style":{"color":"black","text_style":"largetitle"},"text":"Two prices: $10 and $15"}),
        ] {
            if let Command::Draw(shape) = Command::parse(&command) {
                state.shapes.push(shape);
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
            });
        }
        _ => {}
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
