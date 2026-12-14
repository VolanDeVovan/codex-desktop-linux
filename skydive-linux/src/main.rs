//! Linux Skydive helper for ChatGPT Community.

mod abs_capture_time;
mod auth;
mod ei;
mod executor;
mod overlay_proto;
mod portal;
mod probe;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};

const USAGE: &str = "usage:
  codex-skydive-linux overlay-proto
  codex-skydive-linux portal-check
  codex-skydive-linux probe [--platform NAME] [--say TEXT] [--seconds N] [--out DIR] [--screen] [--execute]";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("overlay-proto") => {
            overlay_proto::run();
            Ok(())
        }
        Some("portal-check") => portal_check(),
        Some("probe") => {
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
