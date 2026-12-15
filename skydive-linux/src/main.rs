//! Linux Skydive helper for ChatGPT Community.

mod abs_capture_time;
mod auth;
mod config;
mod control;
mod ei;
mod executor;
mod model;
mod portal;
mod probe;
mod session;
mod ui;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

const USAGE: &str = "usage:
  codex-skydive-linux run [--background]     the Skydive helper (started by ChatGPT Community)
  codex-skydive-linux toggle|open|hide       show, focus or hide the composer (starts the helper if needed)
  codex-skydive-linux voice                  switch between voice and typing
  codex-skydive-linux stop                   stop the task
  codex-skydive-linux submit TEXT            send a typed request
  codex-skydive-linux settings|status|quit
  codex-skydive-linux instructions           print the description of this desktop
  codex-skydive-linux ui-demo SCENE [SECS]   surfaces with canned state: composer, working, voice, review
  codex-skydive-linux portal-check
  codex-skydive-linux eis-hand FD WxH [click:X,Y key:A+B type:TEXT wait:S]...   test input on an EIS socket
  codex-skydive-linux probe [--platform NAME] [--say TEXT] [--seconds N] [--out DIR] [--screen] [--execute]";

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
        "portal-check" => portal_check(),
        "eis-hand" => eis_hand(args),
        "probe" => {
            let mut options = probe::Options {
                platform: "windows".to_string(),
                say: None,
                duration: Duration::from_secs(15),
                out_dir: PathBuf::from("probe-out"),
                screen: false,
                execute: false,
            };
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--screen" => {
                        options.screen = true;
                        continue;
                    }
                    "--execute" => {
                        options.execute = true;
                        continue;
                    }
                    _ => {}
                }
                let value = args.next();
                match (flag.as_str(), value) {
                    ("--platform", Some(v)) => options.platform = v,
                    ("--say", Some(v)) => options.say = Some(v),
                    ("--seconds", Some(v)) => options.duration = Duration::from_secs(v.parse()?),
                    ("--out", Some(v)) => options.out_dir = PathBuf::from(v),
                    _ => bail!("{USAGE}"),
                }
            }
            probe::run(options)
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
    let shared = model::Model::shared();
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
    ui::run(hub.clone());
    let _ = std::fs::remove_file(config::control_socket());
    leave(&hub)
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
    let shared = model::Model::shared();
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
    ui::run(hub);
    Ok(())
}

/// Open the portal session, move the pointer across the shared monitor and
/// type a word: proves capture and input without the server.
fn portal_check() -> Result<()> {
    let desktop = portal::open()?;
    println!(
        "portal: node {} size {}x{}",
        desktop.node_id, desktop.size.0, desktop.size.1
    );
    let mut input = ei::EiInput::connect(desktop.eis_fd.try_clone()?, desktop.size)?;
    for (x, y) in [
        (100.0, 100.0),
        (desktop.size.0 as f64 / 2.0, desktop.size.1 as f64 / 2.0),
    ] {
        input.move_to(x, y)?;
        std::thread::sleep(Duration::from_millis(200));
    }
    input.type_text("12*7=")?;
    // Text outside the layout goes through the clipboard.
    desktop.paster().set_text("Привет, ü ✓")?;
    println!("portal: clipboard set");
    input.pump(Duration::from_millis(300))?;
    println!("portal: input sent");
    Ok(())
}

/// Test hand for the headless stands: plays clicks and keys on an EIS
/// socket inherited as file descriptor `FD` (dev/kwin-hand.py gets one from
/// KWin), so a test can answer a portal dialog the way a user would.
fn eis_hand(mut args: impl Iterator<Item = String>) -> Result<()> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (Some(fd), Some(extent)) = (args.next(), args.next()) else {
        bail!("{USAGE}");
    };
    let (width, height) = extent
        .split_once('x')
        .ok_or_else(|| anyhow::anyhow!("extent is WxH"))?;
    // SAFETY: the caller passed this descriptor to us and nothing else in
    // this process owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd.parse()?) };
    let mut input = ei::EiInput::connect(fd, (width.parse()?, height.parse()?))?;
    for step in args {
        let (verb, value) = step.split_once(':').unwrap_or((step.as_str(), ""));
        match verb {
            "click" => {
                let (x, y) = value
                    .split_once(',')
                    .ok_or_else(|| anyhow::anyhow!("click:X,Y"))?;
                input.move_to(x.parse()?, y.parse()?)?;
                input.pump(Duration::from_millis(150))?;
                input.click("left", 1)?;
            }
            "key" => input.chord(&value.split('+').collect::<Vec<_>>())?,
            "type" => input.type_text(value)?,
            "wait" => std::thread::sleep(Duration::from_secs_f64(value.parse()?)),
            _ => bail!("unknown step {step}"),
        }
        input.pump(Duration::from_millis(200))?;
    }
    Ok(())
}
