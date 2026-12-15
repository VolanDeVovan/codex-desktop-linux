//! What the user can do with Skydive, and the two sockets that reach it:
//! the control socket of the `codex-skydive-linux` CLI, and the settings
//! socket ChatGPT serves (the macOS protocol: a token line, then JSON lines).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::config::{self, Settings};
use crate::desktop;
use crate::model::{Cmd, Phase, Shared, Step};

pub struct Hub {
    pub shared: Shared,
    pub settings: Arc<Mutex<Settings>>,
    cmds: Sender<Cmd>,
    chatgpt: Mutex<Option<UnixStream>>,
}

impl Hub {
    pub fn new(shared: Shared, settings: Arc<Mutex<Settings>>, cmds: Sender<Cmd>) -> Arc<Self> {
        Arc::new(Self {
            shared,
            settings,
            cmds,
            chatgpt: Mutex::new(None),
        })
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.cmds.send(cmd);
    }

    /// Why Skydive cannot work on this desktop, if it cannot. Looks again
    /// first: a portal may have come up since the helper started.
    fn unsupported(&self) -> Option<String> {
        if self.shared.lock().unwrap().desktop.is_ok() {
            return None;
        }
        let desktop = desktop::probe();
        let mut model = self.shared.lock().unwrap();
        model.desktop = desktop;
        model.touch();
        model.unsupported().map(str::to_string)
    }

    /// Show the composer and give it the keyboard; on a desktop Skydive
    /// cannot work on, show the reason instead.
    pub fn open(&self) {
        if self.unsupported().is_some() {
            let mut model = self.shared.lock().unwrap();
            model.open = true;
            model.focused = false;
            model.touch();
            return;
        }
        let with_voice = self.settings.lock().unwrap().open_with_voice;
        let mut model = self.shared.lock().unwrap();
        let was_open = model.open;
        model.open = true;
        if matches!(model.phase, Phase::Error(_)) {
            model.phase = Phase::Idle;
        }
        if with_voice && !was_open && !model.voice {
            model.voice = true;
            model.focused = false;
            model.touch();
            drop(model);
            self.send(Cmd::Voice(true));
            return;
        }
        model.focused = !model.voice;
        model.touch();
    }

    pub fn hide(&self) {
        let mut model = self.shared.lock().unwrap();
        model.open = false;
        model.focused = false;
        if !model.live() {
            model.shapes.clear();
        }
        let voice = std::mem::take(&mut model.voice);
        model.touch();
        drop(model);
        if voice {
            self.send(Cmd::Voice(false));
        }
    }

    /// The `Open Skydive` shortcut: open, focus, or hide.
    pub fn toggle(&self) {
        let (open, focused, voice, unsupported) = {
            let model = self.shared.lock().unwrap();
            (
                model.open,
                model.focused,
                model.voice,
                model.desktop.is_err(),
            )
        };
        if open && (focused || voice || unsupported) {
            self.hide();
        } else {
            self.open();
        }
    }

    /// Leave the keyboard to the applications; the composer stays visible
    /// while a session runs.
    pub fn unfocus(&self) {
        let mut model = self.shared.lock().unwrap();
        model.focused = false;
        if !model.live() {
            model.open = false;
        }
        model.touch();
    }

    pub fn set_voice(&self, on: bool) {
        if on && self.unsupported().is_some() {
            return self.open();
        }
        let mut model = self.shared.lock().unwrap();
        if model.voice == on {
            return;
        }
        model.voice = on;
        model.open = true;
        model.focused = !on;
        model.touch();
        drop(model);
        self.send(Cmd::Voice(on));
    }

    pub fn toggle_voice(&self) {
        let on = !self.shared.lock().unwrap().voice;
        self.set_voice(on);
    }

    pub fn submit(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.unsupported().is_some() {
            return self.open();
        }
        {
            let mut model = self.shared.lock().unwrap();
            model.open = true;
            model.focused = false;
            if !model.live() {
                model.phase = Phase::Starting(Step::Permission);
            }
            model.touch();
        }
        self.send(Cmd::Submit(text.to_string()));
    }

    pub fn stop(&self) {
        self.send(Cmd::Stop);
        let mut model = self.shared.lock().unwrap();
        if matches!(model.phase, Phase::Error(_)) {
            model.phase = Phase::Idle;
        }
        model.touch();
    }

    pub fn open_settings(&self) -> bool {
        self.tell_chatgpt("open-settings")
    }

    fn tell_chatgpt(&self, line: &str) -> bool {
        match self.chatgpt.lock().unwrap().as_mut() {
            Some(stream) => writeln!(stream, "{line}").is_ok(),
            None => false,
        }
    }

    fn status(&self) -> Value {
        let model = self.shared.lock().unwrap();
        json!({
            "open": model.open,
            "focused": model.focused,
            "voice": model.voice,
            "phase": format!("{:?}", model.phase),
            "status": model.status(),
            "unsupported": model.unsupported(),
            "desktop": model.desktop.as_ref().ok().map(|desktop| format!("{desktop:?}")),
            "monitor": model.monitor.as_ref().map(|monitor| format!("{monitor:?}")),
            "pills": model.pills.iter().map(|pill| json!([pill.x, pill.y, pill.width, pill.height])).collect::<Vec<_>>(),
            "drawings": model.shapes.len(),
            "video": [model.video.0, model.video.1],
            "chatgpt": self.chatgpt.lock().unwrap().is_some(),
        })
    }

    /// One line from the CLI.
    fn command(&self, line: &str) -> String {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        match verb {
            "toggle" => self.toggle(),
            "open" => self.open(),
            "hide" => self.hide(),
            "voice" => self.toggle_voice(),
            "stop" => self.stop(),
            "submit" => self.submit(rest),
            "clear" => self.send(Cmd::ClearDrawings),
            "approve" => self.send(Cmd::Confirm(true)),
            "cancel" => self.send(Cmd::Confirm(false)),
            "nack" => self.send(Cmd::UserActivity),
            "settings" => {
                if !self.open_settings() {
                    return format!(
                        "ChatGPT Community is not running; the settings file is {}",
                        config::config_dir().join("settings.json").display()
                    );
                }
            }
            "status" => return self.status().to_string(),
            "quit" => {
                self.stop();
                let mut model = self.shared.lock().unwrap();
                model.quit = true;
                model.touch();
            }
            _ => return format!("unknown command {verb}"),
        }
        match self.shared.lock().unwrap().unsupported() {
            Some(reason) => format!("unsupported: {reason}"),
            None => "ok".into(),
        }
    }
}

/// Serve the CLI. Fails when another helper already owns the socket.
pub fn serve(hub: Arc<Hub>) -> Result<()> {
    let path = config::control_socket();
    std::fs::create_dir_all(config::runtime_dir())?;
    if UnixStream::connect(&path).is_ok() {
        anyhow::bail!("Skydive is already running");
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).context("binding the control socket")?;
    std::thread::Builder::new()
        .name("skydive-control".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_ok() {
                    // ChatGPT started while this helper was already up.
                    if let Some(rest) = line.trim().strip_prefix("attach ") {
                        if let Some((path, token)) = rest.rsplit_once(' ') {
                            connect_chatgpt(hub.clone(), path, token, false);
                        }
                        let _ = writeln!(&stream, "ok");
                        continue;
                    }
                    let reply = hub.command(line.trim());
                    let _ = writeln!(&stream, "{reply}");
                }
            }
        })?;
    Ok(())
}

/// Send one command to the running helper.
pub fn request(line: &str) -> Result<String> {
    let mut stream = UnixStream::connect(config::control_socket())?;
    // Opening may wait for the desktop's portals to answer.
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    writeln!(stream, "{line}")?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(reply.trim().to_string())
}

/// The launcher state line of the macOS protocol.
fn launcher_state(hub: &Hub) -> String {
    let model = hub.shared.lock().unwrap();
    json!({
        "sequence": -1,
        "visible": model.open,
        "working": model.busy(),
        "settingsReady": true,
        "canReopen": true,
    })
    .to_string()
}

/// Answer one settings request from ChatGPT.
pub fn settings_reply(hub: &Hub, request: &Value) -> Option<Value> {
    let sequence = request["sequence"].as_i64()?;
    if sequence <= 0 {
        if request["stop"].as_bool() == Some(true) {
            hub.stop();
        } else if request["open"].as_bool() == Some(true) {
            hub.open();
        } else if request["toggle"].as_bool() == Some(true) {
            hub.toggle();
        } else if request["hide"].as_bool() == Some(true) {
            hub.hide();
        }
        return None;
    }
    let mut settings = hub.settings.lock().unwrap();
    if let Some(id) = request["id"].as_str() {
        let value = match &request["value"] {
            Value::String(text) => text.clone(),
            Value::Bool(flag) => flag.to_string(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if let Err(err) = settings.apply(id, &value) {
            return Some(json!({ "sequence": sequence, "error": err.to_string() }));
        }
        hub.send(Cmd::SettingsChanged);
    } else if request["refresh"].as_bool() == Some(true) {
        *settings = Settings::load();
    }
    Some(json!({ "sequence": sequence, "sections": settings.sections() }))
}

/// The settings socket ChatGPT passed to this process, if it started it.
pub fn chatgpt_socket() -> Option<(String, String)> {
    Some((
        std::env::var("SKYDIVE_SETTINGS_SOCKET").ok()?,
        std::env::var("SKYDIVE_SETTINGS_TOKEN").ok()?,
    ))
}

/// Connect to ChatGPT's settings socket. A helper ChatGPT started (`owned`)
/// goes away with it.
pub fn connect_chatgpt(hub: Arc<Hub>, path: &str, token: &str, owned: bool) {
    let Ok(mut stream) = UnixStream::connect(path) else {
        eprintln!("skydive: no settings socket at {path}");
        return;
    };
    if writeln!(stream, "{token}").is_err() {
        return;
    }
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    *hub.chatgpt.lock().unwrap() = stream.try_clone().ok();
    // Launcher state, whenever it changes.
    {
        let hub = hub.clone();
        std::thread::spawn(move || {
            let mut last = String::new();
            loop {
                let state = launcher_state(&hub);
                if state != last {
                    if !hub.tell_chatgpt(&state) {
                        return;
                    }
                    last = state;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        });
    }
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(reply) = settings_reply(&hub, &request)
                && writeln!(stream, "{reply}").is_err()
            {
                break;
            }
        }
        *hub.chatgpt.lock().unwrap() = None;
        if owned {
            let mut model = hub.shared.lock().unwrap();
            model.quit = true;
            model.touch();
        }
    });
}
