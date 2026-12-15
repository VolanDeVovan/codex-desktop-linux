//! Who the helper is, where its files are, and its settings.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::desktop::Route;

/// Who Skydive is to the desktop: the portal's application ID, the
/// Wayland `app_id`, the X11 `WM_CLASS` and the name of the desktop file
/// the package installs.
pub const APP_ID: &str = "io.github.volandevovan.CodexSkydiveLinux";
/// The name of the helper's own directories; ChatGPT Community reads the
/// settings there.
const DIR_NAME: &str = "codex-skydive-linux";
/// The server's limit for custom instructions.
pub const INSTRUCTIONS_LIMIT: usize = 32_768;

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join(DIR_NAME)
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join(DIR_NAME)
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(DIR_NAME)
}

pub fn control_socket() -> PathBuf {
    runtime_dir().join("control.sock")
}

/// The portal's tokens for sharing the same screen again without a dialog:
/// one per route, because a token belongs to the kind of session that
/// earned it. A token is spent by the session it is given to.
pub mod restore {
    use super::*;

    fn path(route: Route) -> PathBuf {
        state_dir().join(format!("restore-token-{}", route.name()))
    }

    pub fn token(route: Route) -> Option<String> {
        std::fs::read_to_string(path(route))
            .ok()
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
    }

    /// Keep the token of the session that just started, or forget the spent
    /// one when the desktop gave none.
    pub fn keep(route: Route, token: Option<&str>) {
        match token {
            Some(token) => {
                let _ = std::fs::create_dir_all(state_dir());
                let _ = std::fs::write(path(route), token);
            }
            None => forget(route),
        }
    }

    pub fn forget(route: Route) {
        let _ = std::fs::remove_file(path(route));
    }
}

const SPEEDS: [&str; 3] = ["deliberate", "balanced", "fast"];

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// The user's own words for the model. Nothing is written here for them.
    pub instructions: String,
    pub open_with_voice: bool,
    pub mouse_speed: String,
    pub start_with_chatgpt: bool,
    /// Keep a record of each session's messages for looking into a task
    /// afterwards.
    pub save_task_recordings: bool,
    /// A panel on the overlay that lists what the model sends and what
    /// came of it, for looking into a task while it runs.
    pub debug_overlay: bool,
    /// Skydive's global shortcuts as the desktop bound them, in words
    /// (not stored: the desktop keeps them).
    pub shortcuts: Option<String>,
}

/// What a change from the settings page asks of the helper.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// A setting has a new value.
    Setting,
    /// Forget which screen was shared.
    ForgetScreenShare,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            instructions: String::new(),
            open_with_voice: false,
            mouse_speed: "balanced".into(),
            start_with_chatgpt: true,
            save_task_recordings: false,
            debug_overlay: false,
            shortcuts: None,
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let stored: Value = std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let default = Self::default();
        Self {
            instructions: stored["instructions"]
                .as_str()
                .map_or(default.instructions, str::to_string),
            open_with_voice: stored["open_with_voice"]
                .as_bool()
                .unwrap_or(default.open_with_voice),
            mouse_speed: stored["mouse_speed"]
                .as_str()
                .filter(|speed| SPEEDS.contains(speed))
                .map_or(default.mouse_speed, str::to_string),
            start_with_chatgpt: stored["start_with_chatgpt"]
                .as_bool()
                .unwrap_or(default.start_with_chatgpt),
            save_task_recordings: stored["save_task_recordings"]
                .as_bool()
                .unwrap_or(default.save_task_recordings),
            debug_overlay: stored["debug_overlay"]
                .as_bool()
                .unwrap_or(default.debug_overlay),
            shortcuts: None,
        }
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(config_dir())?;
        let value = json!({
            "instructions": self.instructions,
            "open_with_voice": self.open_with_voice,
            "mouse_speed": self.mouse_speed,
            "start_with_chatgpt": self.start_with_chatgpt,
            "save_task_recordings": self.save_task_recordings,
            "debug_overlay": self.debug_overlay,
        });
        std::fs::write(Self::path(), serde_json::to_string_pretty(&value)? + "\n")?;
        Ok(())
    }

    /// How the hands move, click and type.
    pub fn pace(&self) -> crate::hands::Pace {
        crate::hands::Pace::named(&self.mouse_speed)
    }

    /// The settings as the page in ChatGPT renders them: the macOS settings
    /// socket's `sections` of `controls`.
    pub fn sections(&self) -> Value {
        let toggle = |on: bool| if on { "true" } else { "false" };
        let (shortcuts, shortcuts_hint) = match &self.shortcuts {
            Some(keys) => (
                keys.as_str(),
                "Your desktop keeps these: change them in its keyboard shortcut settings.",
            ),
            None => (
                "codex-skydive-linux toggle · stop · continue",
                "This desktop has no global shortcuts portal: bind these commands to keys in its settings (macOS uses Ctrl+Space to open and Ctrl+Shift+Period to stop).",
            ),
        };
        json!([
            {
                "title": "Skydive",
                "controls": [
                    {
                        "id": "customInstructions", "label": "Custom instructions", "kind": "text",
                        "value": self.instructions, "enabled": true,
                        "hint": "Anything the model should know or prefer: your apps, your shortcuts, how you like things done. Sent at the start of every session.",
                        "maximum": INSTRUCTIONS_LIMIT,
                    },
                    {
                        "id": "openWithVoice", "label": "Open with voice", "kind": "toggle",
                        "value": toggle(self.open_with_voice), "enabled": true,
                        "hint": "Start listening when Skydive opens.",
                    },
                    {
                        "id": "mouseSpeed", "label": "Mouse speed", "kind": "choice",
                        "value": self.mouse_speed, "enabled": true,
                        "choices": [
                            { "value": "deliberate", "label": "Deliberate" },
                            { "value": "balanced", "label": "Balanced" },
                            { "value": "fast", "label": "Fast" },
                        ],
                    },
                    {
                        "id": "startWithChatGPT", "label": "Start with ChatGPT", "kind": "toggle",
                        "value": toggle(self.start_with_chatgpt), "enabled": true,
                        "hint": "Keep Skydive ready in the background while ChatGPT runs.",
                    },
                    {
                        "id": "saveTaskRecordings", "label": "Save task recordings", "kind": "toggle",
                        "value": toggle(self.save_task_recordings), "enabled": true,
                        "hint": "Keep a record of the last 20 sessions on this computer: what the model was told and what it did.",
                    },
                    {
                        "id": "debugOverlay", "label": "Debug overlay", "kind": "toggle",
                        "value": toggle(self.debug_overlay), "enabled": true,
                        "hint": "Show on screen what the model sends: every move, click, key and text, what came of it, and what the server says. The model sees the panel too.",
                    },
                    {
                        "id": "shortcuts", "label": "Shortcuts", "kind": "info",
                        "value": shortcuts, "enabled": true,
                        "hint": shortcuts_hint,
                    },
                    {
                        "id": "forgetScreenShare", "label": "Screen sharing choice", "kind": "action",
                        "value": "Forget", "enabled": true,
                        "hint": "Ask again which screen to share.",
                    },
                ],
            },
        ])
    }

    /// Take one control change from the settings page. Storing it is the
    /// caller's.
    pub fn apply(&mut self, id: &str, value: &str) -> Result<Change> {
        match id {
            "customInstructions" => {
                if value.len() > INSTRUCTIONS_LIMIT {
                    bail!("Custom instructions exceed {INSTRUCTIONS_LIMIT} bytes.");
                }
                self.instructions = value.to_string();
            }
            "openWithVoice" => self.open_with_voice = value == "true",
            "startWithChatGPT" => self.start_with_chatgpt = value == "true",
            "saveTaskRecordings" => self.save_task_recordings = value == "true",
            "debugOverlay" => self.debug_overlay = value == "true",
            "mouseSpeed" => {
                if !SPEEDS.contains(&value) {
                    bail!("This setting does not accept that value.");
                }
                self.mouse_speed = value.to_string();
            }
            "forgetScreenShare" => return Ok(Change::ForgetScreenShare),
            _ => bail!("Skydive has no setting called {id}"),
        }
        Ok(Change::Setting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_application_id_is_one_the_portal_takes() {
        assert!(APP_ID.parse::<ashpd::AppID>().is_ok());
    }

    #[test]
    fn settings_reject_unknown_controls_and_long_text() {
        let mut settings = Settings::default();
        assert!(settings.apply("nope", "1").is_err());
        assert!(settings.apply("mouseSpeed", "warp").is_err());
        let long = "x".repeat(INSTRUCTIONS_LIMIT + 1);
        assert!(settings.apply("customInstructions", &long).is_err());
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn a_first_run_has_no_instructions_and_keeps_no_recordings() {
        let settings = Settings::default();
        assert!(settings.instructions.is_empty());
        assert!(!settings.save_task_recordings);
        assert!(!settings.debug_overlay);
        let ids: Vec<_> = settings.sections()[0]["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|control| control["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            ids,
            [
                "customInstructions",
                "openWithVoice",
                "mouseSpeed",
                "startWithChatGPT",
                "saveTaskRecordings",
                "debugOverlay",
                "shortcuts",
                "forgetScreenShare",
            ]
        );
    }

    #[test]
    fn changes_are_told_apart() {
        let mut settings = Settings::default();
        assert_eq!(
            settings.apply("mouseSpeed", "fast").unwrap(),
            Change::Setting
        );
        assert_eq!(settings.pace(), crate::hands::Pace::Fast);
        assert_eq!(
            settings.apply("forgetScreenShare", "").unwrap(),
            Change::ForgetScreenShare
        );
    }
}
