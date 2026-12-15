//! Linux Skydive helper for ChatGPT Community.

mod abs_capture_time;
mod activity;
mod auth;
mod capture;
mod config;
mod control;
mod desktop;
mod executor;
mod input;
mod model;
mod session;
mod ui;
mod x11;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::input::{Button, Input};

const USAGE: &str = "usage:
  codex-skydive-linux run [--background]     the Skydive helper (started by ChatGPT Community)
  codex-skydive-linux toggle|open|hide       show, focus or hide the composer (starts the helper if needed)
  codex-skydive-linux voice                  switch between voice and typing
  codex-skydive-linux stop                   stop the task
  codex-skydive-linux submit TEXT            send a typed request
  codex-skydive-linux settings|status|quit
  codex-skydive-linux instructions           print the description of this desktop
  codex-skydive-linux ui-demo SCENE [SECS]   surfaces with canned state: composer, working, voice, review
  codex-skydive-linux check [STEP]...        what this desktop offers; share a screen and play the steps on it
  codex-skydive-linux eis-hand FD WxH [STEP]...   play the steps on an inherited libei socket
  codex-skydive-linux wlr-hand WxH [STEP]...      play the steps through the virtual pointer and keyboard
steps: click:X,Y key:A+B type:TEXT wait:S";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let verb = args.next().unwrap_or_default();
    match verb.as_str() {
        "run" => run(args.next().as_deref() != Some("--background")),
        "toggle" | "open" => match control::request(&verb) {
            Ok(reply) => {
                println!("{reply}");
                Ok(())
            }
            // Nobody is running: this process becomes the helper.
            Err(_) => run(true),
        },
        "hide" | "voice" | "stop" | "settings" | "status" | "quit" | "clear" | "approve"
        | "cancel" | "nack" | "submit" => {
            let rest: Vec<String> = args.collect();
            let line = if rest.is_empty() {
                verb.clone()
            } else {
                format!("{verb} {}", rest.join(" "))
            };
            match control::request(&line) {
                Ok(reply) => {
                    println!("{reply}");
                    Ok(())
                }
                Err(_) => bail!("Skydive is not running"),
            }
        }
        "instructions" => {
            println!("{}", config::default_instructions());
            Ok(())
        }
        "ui-demo" => {
            let scene = args.next().unwrap_or_else(|| "composer".into());
            let seconds = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);
            ui_demo(&scene, Duration::from_secs(seconds))
        }
        "check" => check(args),
        "eis-hand" => eis_hand(args),
        "wlr-hand" => {
            let extent = args.next().context(USAGE)?;
            hand(desktop::Access::Wlr, &extent, args)
        }
        _ => bail!("{USAGE}"),
    }
}

/// The resident helper: session thread, control socket, settings socket,
/// surfaces.
fn run(show: bool) -> Result<()> {
    let settings = Arc::new(Mutex::new(config::Settings::load()));
    // Keep the generated first-run instructions, so the user edits a file
    // that exists.
    let _ = settings.lock().unwrap().save();
    let desktop = desktop::probe();
    match &desktop {
        Ok(desktop) => eprintln!("skydive: {desktop:?}"),
        Err(why) => eprintln!("skydive: unsupported desktop: {}", why.reason),
    }
    let shared = model::Model::shared(desktop);
    let cmds = session::spawn(shared.clone(), settings.clone());
    let hub = control::Hub::new(shared, settings, cmds);
    let chatgpt = control::chatgpt_socket();
    if let Err(err) = control::serve(hub.clone()) {
        // Another helper has the desktop: hand ChatGPT's socket to it.
        return match chatgpt {
            Some((path, token)) => control::request(&format!("attach {path} {token}")).map(drop),
            None => Err(err),
        };
    }
    if let Some((path, token)) = chatgpt {
        control::connect_chatgpt(hub.clone(), &path, &token, true);
    }
    if show {
        hub.open();
    }
    // The surfaces start once the desktop has something to make them of.
    let outcome = loop {
        let (quit, surfaces) = {
            let model = hub.shared.lock().unwrap();
            (model.quit, model.surfaces())
        };
        match surfaces {
            _ if quit => break Ok(()),
            Some(surfaces) => break ui::run(hub.clone(), surfaces),
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let _ = std::fs::remove_file(config::control_socket());
    leave(&hub)?;
    outcome
}

/// Quit asked the session to close; let it take the pipeline down before
/// the process leaves. Exiting under a running encoder hangs in the
/// drivers' exit handlers, and a hung helper keeps the portal session.
fn leave(hub: &control::Hub) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while hub.shared.lock().unwrap().live() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    // Whatever still hangs after that must not outlive the helper.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(3));
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    });
    Ok(())
}

/// The surfaces with canned state and no session: for looking at them.
fn ui_demo(scene: &str, lifetime: Duration) -> Result<()> {
    use model::{Confirm, Phase, Shape};
    use serde_json::json;
    // The scenes need no portal: only something to draw with.
    let surfaces = match desktop::probe() {
        Ok(desktop) => Some(desktop.surfaces),
        Err(why) => why.surfaces,
    }
    .context("this desktop has neither layer-shell nor an X server")?;
    let shared = model::Model::shared(Ok(desktop::Desktop {
        input: desktop::InputKind::Wlr,
        surfaces,
    }));
    let (cmds, _sink) = std::sync::mpsc::channel();
    let settings = Arc::new(Mutex::new(config::Settings::load()));
    let hub = control::Hub::new(shared.clone(), settings, cmds);
    {
        let mut model = shared.lock().unwrap();
        model.open = true;
        model.focused = scene == "composer";
        if scene != "composer" {
            model.phase = Phase::Working;
            model.title = "Marking up the flyer".into();
            model.agent = Some((610.0, 372.0));
            model.agent_moved = Some(Instant::now());
            model.clicked = Some(Instant::now());
            for command in [
                json!({"type":"computer.box","style":{"stroke":"cyan"},"from":[90,150],"to":[330,230]}),
                json!({"type":"computer.line","style":{"stroke":"orange","width":4.0},"from":[90,330],"to":[330,290]}),
                json!({"type":"computer.rect","style":{"fill":"#32c27660","stroke":"green","width":3.0},"from":[700,150],"to":[930,230]}),
                json!({"type":"computer.fill","style":{"fill":"#a878ff70"},"from":[700,290],"to":[930,370]}),
                json!({"type":"computer.label","at":[110,170],"style":{"color":"white","text_style":"title2"},"text":"Опечатка: FESTVIAL"}),
                json!({"type":"computer.label","at":[720,310],"style":{"color":"yellow","text_style":"headline"},"text":"Doors open after the show starts"}),
                json!({"type":"computer.label","at":[380,470],"style":{"color":"black","text_style":"largetitle"},"text":"Two prices: $10 and $15"}),
            ] {
                model.shapes.extend(Shape::parse(&command));
            }
        }
        match scene {
            "voice" => {
                model.voice = true;
                model.phase = Phase::Ready;
                model.mic_level = 0.6;
            }
            "review" => {
                model.confirm = Some(Confirm {
                    text: "Review: send the message".into(),
                    started: Instant::now(),
                    total: lifetime + Duration::from_secs(5),
                });
            }
            _ => {}
        }
    }
    {
        let shared = shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(lifetime);
            let mut model = shared.lock().unwrap();
            model.quit = true;
            model.touch();
        });
    }
    ui::run(hub, surfaces)
}

/// Play test steps on an input backend, the way a user's hand would.
fn play(input: &mut dyn Input, steps: impl Iterator<Item = String>) -> Result<()> {
    for step in steps {
        let (verb, value) = step.split_once(':').unwrap_or((step.as_str(), ""));
        match verb {
            "click" => {
                let (x, y) = value.split_once(',').context("click:X,Y")?;
                input.move_to(x.parse()?, y.parse()?)?;
                input.pump(Duration::from_millis(150))?;
                executor::click(input, Button::Left, 1)?;
            }
            "key" => executor::chord(input, &value.split('+').collect::<Vec<_>>())?,
            "type" => input.text(value)?,
            "wait" => std::thread::sleep(Duration::from_secs_f64(value.parse()?)),
            _ => bail!("unknown step {step}"),
        }
        input.pump(Duration::from_millis(200))?;
    }
    Ok(())
}

/// Say what this desktop offers, share a monitor and play steps on it:
/// capture and input without the server. Coordinates are the monitor's
/// logical pixels.
fn check(steps: impl Iterator<Item = String>) -> Result<()> {
    let desktop = desktop::probe().map_err(|why| anyhow!("unsupported: {}", why.reason))?;
    println!("desktop: {desktop:?}");
    let mut share = desktop::share(desktop.input, false)
        .map_err(|refused| anyhow!("no screen share: {refused:?}"))?;
    println!(
        "share: node {}, {:?}, cursor metadata {}",
        share.node_id, share.monitor, share.cursor_metadata
    );
    let mut input = input::open(
        share.access.take().context("a fresh share has access")?,
        &share.monitor,
        share.monitor.size,
        executor::INPUT_DEADLINE,
    )?;
    println!("input: ready");
    play(input.as_mut(), steps)?;
    input.pump(Duration::from_millis(300))?;
    println!("steps: played");
    Ok(())
}

/// Test hand for the headless stands: plays steps on a libei socket
/// inherited as file descriptor `FD` (dev/kwin-hand.py gets one from KWin),
/// so a test can answer a portal dialog the way a user would.
fn eis_hand(mut args: impl Iterator<Item = String>) -> Result<()> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (Some(fd), Some(extent)) = (args.next(), args.next()) else {
        bail!("{USAGE}");
    };
    // SAFETY: the caller passed this descriptor to us and nothing else in
    // this process owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd.parse()?) };
    let access = desktop::Access::Ei {
        socket: fd,
        clipboard: None,
    };
    hand(access, &extent, args)
}

/// The steps on a monitor known by its size alone: a stand's test hand,
/// where nothing is shared.
fn hand(access: desktop::Access, extent: &str, steps: impl Iterator<Item = String>) -> Result<()> {
    let (width, height) = extent.split_once('x').context("extent is WxH")?;
    let size = (width.parse()?, height.parse()?);
    let monitor = desktop::Monitor {
        size,
        position: None,
        mapping_id: None,
    };
    let mut input = input::open(access, &monitor, size, executor::INPUT_DEADLINE)?;
    play(input.as_mut(), steps)
}
