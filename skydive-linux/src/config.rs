//! Paths, the helper's settings and the description of this desktop that
//! seeds the custom instructions.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Result, bail};
use serde_json::{Value, json};

/// Who Skydive is to the desktop: the portal's application ID, the
/// Wayland `app_id`, the X11 `WM_CLASS` and the name of the desktop file
/// the package installs.
pub const APP_ID: &str = "io.github.volandevovan.CodexSkydiveLinux";
/// The name of the helper's own directories; ChatGPT Community reads the
/// settings and the log there.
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

/// The portal's token for sharing the same screen again without a dialog.
pub fn restore_token() -> PathBuf {
    state_dir().join("portal-restore-token")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub instructions: String,
    pub open_with_voice: bool,
    pub mouse_speed: String,
    pub start_with_chatgpt: bool,
}

impl Settings {
    fn path() -> PathBuf {
        config_dir().join("settings.json")
    }

    /// Stored settings; a first run gets instructions describing this
    /// desktop.
    pub fn load() -> Self {
        let stored: Value = std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            instructions: stored["instructions"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(default_instructions),
            open_with_voice: stored["open_with_voice"].as_bool().unwrap_or(false),
            mouse_speed: stored["mouse_speed"]
                .as_str()
                .filter(|v| ["deliberate", "balanced", "fast"].contains(v))
                .unwrap_or("balanced")
                .to_string(),
            start_with_chatgpt: stored["start_with_chatgpt"].as_bool().unwrap_or(true),
        }
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(config_dir())?;
        let value = json!({
            "instructions": self.instructions,
            "open_with_voice": self.open_with_voice,
            "mouse_speed": self.mouse_speed,
            "start_with_chatgpt": self.start_with_chatgpt,
        });
        std::fs::write(Self::path(), serde_json::to_string_pretty(&value)? + "\n")?;
        Ok(())
    }

    /// Pointer speed in video pixels per second.
    pub fn pointer_speed(&self) -> f64 {
        match self.mouse_speed.as_str() {
            "deliberate" => 700.0,
            "fast" => 4000.0,
            _ => 1800.0,
        }
    }

    /// The settings as the page in ChatGPT renders them: the macOS settings
    /// socket's `sections` of `controls`.
    pub fn sections(&self) -> Value {
        let toggle = |on: bool| if on { "true" } else { "false" };
        json!([
            {
                "title": "Skydive",
                "controls": [
                    {
                        "id": "customInstructions", "label": "Custom instructions", "kind": "text",
                        "value": self.instructions, "enabled": true,
                        "hint": "Describe your desktop for the model: compositor, shortcuts, apps, preferences. Sent at the start of every session.",
                        "maximum": INSTRUCTIONS_LIMIT,
                    },
                    {
                        "id": "describeDesktop", "label": "Describe this desktop", "kind": "action",
                        "value": "Regenerate", "enabled": true,
                        "hint": "Replaces the instructions with a fresh description of the detected environment.",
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
                        "id": "shortcuts", "label": "Shortcuts", "kind": "info",
                        "value": "codex-skydive-linux toggle · codex-skydive-linux stop", "enabled": true,
                        "hint": "Bind these commands to keys in your compositor.",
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

    /// Apply one control change from the settings page.
    pub fn apply(&mut self, id: &str, value: &str) -> Result<()> {
        match id {
            "customInstructions" => {
                if value.len() > INSTRUCTIONS_LIMIT {
                    bail!("Custom instructions exceed {INSTRUCTIONS_LIMIT} bytes.");
                }
                self.instructions = value.to_string();
            }
            "describeDesktop" => self.instructions = default_instructions(),
            "openWithVoice" => self.open_with_voice = value == "true",
            "startWithChatGPT" => self.start_with_chatgpt = value == "true",
            "mouseSpeed" => {
                if !["deliberate", "balanced", "fast"].contains(&value) {
                    bail!("This setting does not accept that value.");
                }
                self.mouse_speed = value.to_string();
            }
            "forgetScreenShare" => {
                crate::desktop::forget();
                return Ok(());
            }
            _ => bail!("This setting is no longer available."),
        }
        self.save()
    }
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|text| !text.is_empty())
}

/// The compositor's name, as far as the environment tells.
pub fn compositor() -> String {
    if std::env::var_os("NIRI_SOCKET").is_some() {
        "niri".into()
    } else if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        "Hyprland".into()
    } else if std::env::var_os("SWAYSOCK").is_some() {
        "sway".into()
    } else {
        std::env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "an unknown Wayland compositor".into())
    }
}

fn keyboard_layouts(compositor: &str) -> Option<String> {
    let names: Vec<String> = match compositor {
        "niri" => {
            let reply: Value =
                serde_json::from_str(&output("niri", &["msg", "-j", "keyboard-layouts"])?).ok()?;
            reply["names"]
                .as_array()?
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect()
        }
        "sway" => {
            let reply: Value =
                serde_json::from_str(&output("swaymsg", &["-t", "get_inputs", "-r"])?).ok()?;
            reply
                .as_array()?
                .iter()
                .find_map(|input| input["xkb_layout_names"].as_array())?
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect()
        }
        _ => output("localectl", &["status"])?
            .lines()
            .find_map(|line| line.trim().strip_prefix("X11 Layout:"))
            .map(|list| list.split(',').map(|l| l.trim().to_string()).collect())?,
    };
    (!names.is_empty()).then(|| names.join(", "))
}

/// niri's config files, the main one first.
fn niri_config() -> String {
    let dir = xdg("XDG_CONFIG_HOME", ".config").join("niri");
    let mut text = std::fs::read_to_string(dir.join("config.kdl")).unwrap_or_default();
    let mut pending = vec![dir];
    let mut depth = 0;
    while let (Some(dir), true) = (pending.pop(), depth < 8) {
        depth += 1;
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "kdl")
                && path.file_name().is_some_and(|name| name != "config.kdl")
            {
                text.push('\n');
                text.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    text
}

/// `Mod+T { spawn "kitty"; }` → `Mod+T: spawn "kitty"`.
fn niri_binds(config: &str) -> Vec<String> {
    let mut binds = Vec::new();
    for line in config.lines() {
        let line = line.trim();
        let Some((keys, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if !(keys.starts_with("Mod+") || keys.starts_with("Super+") || keys.starts_with("Alt+"))
            && !keys.starts_with("Ctrl+")
        {
            continue;
        }
        let (Some(open), Some(close)) = (rest.find('{'), rest.rfind('}')) else {
            continue;
        };
        if open >= close {
            continue;
        }
        let action = rest[open + 1..close].trim().trim_end_matches(';').trim();
        if !action.is_empty()
            && !binds
                .iter()
                .any(|b: &String| b.starts_with(&format!("{keys}:")))
        {
            binds.push(format!("{keys}: {action}"));
        }
    }
    binds.truncate(60);
    binds
}

/// niri up to 26.04 matches its own key bindings against physical
/// keyboards only: a bind pressed through a virtual keyboard does nothing.
fn niri_ignores_virtual_binds(version: &str) -> bool {
    // "niri 26.04 (commit)".
    let mut parts = version
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .split('.')
        .map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(year), Some(month)) => (year, month) <= (26, 4),
        _ => false,
    }
}

/// A first description of this desktop for the model. The user edits it in
/// the settings.
pub fn default_instructions() -> String {
    let compositor = compositor();
    let mut lines = vec![format!(
        "This is a Linux desktop (Wayland), not Windows. Compositor: {compositor}."
    )];
    lines.push(
        "The `win` key is Super, the compositor's modifier; it does not open a Start menu. \
         There is no taskbar and no Windows shortcuts such as win+r or win+e."
            .into(),
    );
    match compositor.as_str() {
        "niri" => {
            lines.push(
                "niri is a scrollable tiling compositor: windows are columns on an endless \
                 horizontal strip, workspaces are stacked vertically. Mod below means Super (`win`)."
                    .into(),
            );
            let config = niri_config();
            if let Some(option) = config
                .split(|c: char| c.is_whitespace() || c == '"' || c == ',')
                .find(|word| word.starts_with("grp:"))
            {
                lines.push(format!("Keyboard layout switch: xkb option {option}."));
            }
            let binds = niri_binds(&config);
            if output("niri", &["--version"]).is_some_and(|v| niri_ignores_virtual_binds(&v)) {
                lines.push(
                    "This niri version does not run its own key bindings for keys you press: \
                     Mod shortcuts do nothing. Use the pointer and the applications' own \
                     shortcuts, and ask the user to press a compositor shortcut when one is needed."
                        .into(),
                );
            } else if !binds.is_empty() {
                lines.push("Key bindings:".into());
                lines.extend(binds.into_iter().map(|bind| format!("- {bind}")));
            }
        }
        "sway" | "Hyprland" => lines.push(format!(
            "{compositor} is a tiling compositor driven by Super (`win`) shortcuts from its config."
        )),
        _ => {}
    }
    if let Some(layouts) = keyboard_layouts(&compositor) {
        lines.push(format!("Keyboard layouts: {layouts}."));
    }
    if let Some(terminal) = std::env::var("TERMINAL").ok().filter(|v| !v.is_empty()) {
        lines.push(format!("Terminal: {terminal}."));
    }
    if let Some(browser) = output("xdg-settings", &["get", "default-web-browser"]) {
        lines.push(format!(
            "Default browser: {}.",
            browser.trim_end_matches(".desktop")
        ));
    }
    lines
        .push("Shortcuts in applications use Ctrl (ctrl+c, ctrl+v, ctrl+t), as on Windows.".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn niri_binds_are_listed_once() {
        let config = r#"
binds {
    Mod+T hotkey-overlay-title="Terminal" { spawn "kitty"; }
    Mod+D { spawn "fuzzel"; }
    Mod+T { spawn "other"; }
    XF86AudioMute { spawn "wpctl"; }
}"#;
        assert_eq!(
            niri_binds(config),
            vec!["Mod+T: spawn \"kitty\"", "Mod+D: spawn \"fuzzel\""]
        );
    }

    #[test]
    fn old_niri_is_known_to_ignore_virtual_binds() {
        assert!(niri_ignores_virtual_binds("niri 26.04 (ad837d7)"));
        assert!(niri_ignores_virtual_binds("niri 25.11 (v25.11)"));
        assert!(!niri_ignores_virtual_binds("niri 26.07 (abc)"));
        assert!(!niri_ignores_virtual_binds("niri unstable"));
    }

    #[test]
    fn the_application_id_is_one_the_portal_takes() {
        assert!(APP_ID.parse::<ashpd::AppID>().is_ok());
    }

    #[test]
    fn settings_reject_unknown_controls_and_long_text() {
        let mut settings = Settings {
            instructions: String::new(),
            open_with_voice: false,
            mouse_speed: "balanced".into(),
            start_with_chatgpt: true,
        };
        assert!(settings.apply("nope", "1").is_err());
        assert!(settings.apply("mouseSpeed", "warp").is_err());
        let long = "x".repeat(INSTRUCTIONS_LIMIT + 1);
        assert!(settings.apply("customInstructions", &long).is_err());
        assert_eq!(
            settings.sections()[0]["controls"][0]["id"],
            "customInstructions"
        );
    }
}
