//! Linux Skydive helper for ChatGPT Community.

mod auth;
mod overlay_proto;
mod probe;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};

const USAGE: &str = "usage:
  codex-skydive-linux overlay-proto
  codex-skydive-linux probe [--platform NAME] [--say TEXT] [--seconds N] [--out DIR]";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("overlay-proto") => {
            overlay_proto::run();
            Ok(())
        }
        Some("probe") => {
            let mut options = probe::Options {
                platform: "linux".to_string(),
                say: None,
                duration: Duration::from_secs(15),
                out_dir: PathBuf::from("probe-out"),
            };
            while let Some(flag) = args.next() {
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
