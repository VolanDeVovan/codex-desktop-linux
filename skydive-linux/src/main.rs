//! Linux Skydive helper for ChatGPT Community.

mod auth;
mod executor;
mod overlay_proto;
mod probe;
mod wl;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};

const USAGE: &str = "usage:
  codex-skydive-linux overlay-proto
  codex-skydive-linux probe [--platform NAME] [--say TEXT] [--seconds N] [--out DIR] [--screen] [--execute]";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("overlay-proto") => {
            overlay_proto::run();
            Ok(())
        }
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
