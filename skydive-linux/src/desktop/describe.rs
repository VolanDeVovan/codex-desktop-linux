//! What a session's context tells the model about this desktop.
//!
//! Built for every session from what that session found: the size of the
//! picture, the input route it got and what that route can type, the
//! layouts of the keymap in use. The user's own instructions follow it and
//! are the only part anyone edits.

use super::survey::Route;
use crate::hands::{OWN_CONTROLS, POINTER_UNKNOWN};

/// How text outside the keyboard's layouts gets in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Typing {
    /// Text in any language straight into the field (an input method),
    /// keys of the layouts where a window takes no input method.
    Fields,
    /// The compositor takes characters by keysym (`ei_text`).
    Keysyms,
    /// Through the clipboard and Ctrl+V.
    Paste,
    /// Not at all: only what the layouts have.
    Layouts,
}

/// What the hands found when they took the devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keyboard {
    /// The layouts of the keymap in use; None when the compositor gave the
    /// helper no keymap to read.
    pub layouts: Option<Vec<String>>,
    pub typing: Typing,
}

pub struct Facts<'a> {
    /// The picture's size, and the sharper one `inspect` gives where the
    /// client offers it.
    pub picture: (u32, u32),
    pub inspect: Option<(u32, u32)>,
    /// The size, in picture pixels, of 20-point text on this monitor.
    pub text_size: f64,
    /// `XDG_CURRENT_DESKTOP`.
    pub desktop: Option<&'a str>,
    pub route: Route,
    pub keyboard: &'a Keyboard,
    /// The stream reports where the pointer is.
    pub sees_pointer: bool,
    /// The user's custom instructions.
    pub instructions: &'a str,
    /// The debug panel is on the overlay.
    pub debug_panel: bool,
    /// The desktop leaves Skydive's own surfaces out of the picture.
    pub own_hidden: bool,
}

/// The longest context the server takes.
pub const LONGEST_CONTEXT: usize = 32_768;

/// A number as Swift prints a Double that holds a whole one: without the
/// point.
fn number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

/// The text the model gets at the start of a session. The first lines and
/// the last are macOS's own.
pub fn context(facts: &Facts) -> String {
    let (width, height) = facts.picture;
    let mut lines = vec![match facts.inspect {
        Some((iw, ih)) => format!("Screen {width}×{height}, inspect {iw}×{ih}."),
        None => format!("Screen {width}×{height}."),
    }];
    lines.push(format!("Default text1 SIZE={}", number(facts.text_size)));
    lines.push(format!(
        "This is a Linux desktop ({}), not Windows; the keyboard profile is the Windows one: \
         `win` is the Super key. Shortcuts in applications use Ctrl (ctrl+c, ctrl+v, ctrl+t).",
        facts
            .desktop
            .filter(|name| !name.is_empty())
            .unwrap_or("Wayland")
    ));
    lines.push(if facts.own_hidden {
        format!(
            "Skydive's own surfaces are left out of the picture. Its pills at the top centre of \
             the screen are there for the user though: a click there fails with the code \
             `{OWN_CONTROLS}`. Your drawings and the halo around the pointer are hidden from you \
             too."
        )
    } else {
        format!(
            "Skydive's own surfaces are in the picture. The pills at the top centre of the \
             screen are its controls for the user, not part of the desktop: a click on them \
             fails with the code `{OWN_CONTROLS}`. Your drawings and the halo around the pointer \
             are in the picture too; they do not take clicks."
        )
    });
    if facts.debug_panel && !facts.own_hidden {
        lines.push(
            "A debug panel of Skydive's sits in the bottom-right corner of the screen and lists \
             your commands for the user. It is not part of the desktop and not for you: ignore \
             it; clicks go through it to whatever is under it."
                .to_string(),
        );
    }
    if !facts.sees_pointer {
        lines.push(format!(
            "After the user has touched the mouse or the keyboard the pointer may be anywhere: \
             a click before your next move fails with the code `{POINTER_UNKNOWN}`."
        ));
    }
    if let Some(layouts) = facts.keyboard.layouts.as_ref().filter(|l| !l.is_empty()) {
        lines.push(format!("Keyboard layouts: {}.", layouts.join(", ")));
    }
    lines.push(
        match facts.keyboard.typing {
            Typing::Fields => {
                "Text in any language goes straight into the text field; in X11 windows only \
                 characters of the keyboard layouts can be typed."
            }
            Typing::Keysyms => {
                "Text outside the current keyboard layout is typed too, character by character."
            }
            Typing::Paste => {
                "Text outside the current keyboard layout is pasted with ctrl+v: it replaces the \
                 clipboard, and does not arrive in applications that paste with another shortcut \
                 (terminals)."
            }
            Typing::Layouts => {
                "Only characters of the keyboard layouts can be typed; other text fails."
            }
        }
        .to_string(),
    );
    if facts.route == Route::Wlr {
        lines.push(
            "Keys are pressed on a virtual keyboard. The compositor may keep its own shortcuts \
             (those with `win`) for physical keyboards: when one does nothing, use the pointer."
                .to_string(),
        );
    }
    lines.push("Default save folder: \"~/Documents/Skydive\"".to_string());
    let mut text = lines.join("\n");
    let instructions = facts.instructions.trim();
    if !instructions.is_empty() {
        text.push_str("\n\nUser's custom instructions:\n");
        text.push_str(instructions);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(keyboard: &'a Keyboard, route: Route, instructions: &'a str) -> Facts<'a> {
        Facts {
            picture: (1024, 640),
            inspect: Some((1126, 704)),
            text_size: 14.2,
            desktop: Some("niri"),
            route,
            keyboard,
            sees_pointer: true,
            instructions,
            debug_panel: false,
            own_hidden: false,
        }
    }

    #[test]
    fn the_context_names_skydives_surfaces_and_carries_the_users_text() {
        let keyboard = Keyboard {
            layouts: Some(vec!["English (US)".into(), "Russian".into()]),
            typing: Typing::Fields,
        };
        let text = context(&facts(&keyboard, Route::Wlr, "  Mod+T opens a terminal.\n"));
        assert!(text.starts_with("Screen 1024×640, inspect 1126×704.\nDefault text1 SIZE=14.2\n"));
        assert!(text.contains("Linux desktop (niri)"));
        assert!(text.contains("pills at the top centre"));
        assert!(text.contains("Keyboard layouts: English (US), Russian."));
        assert!(text.contains("virtual keyboard"));
        assert!(text.ends_with("User's custom instructions:\nMod+T opens a terminal."));
        assert!(!text.contains(POINTER_UNKNOWN));
        assert!(!text.contains("debug panel"));
    }

    #[test]
    fn the_context_says_only_what_this_session_knows() {
        let keyboard = Keyboard {
            layouts: None,
            typing: Typing::Paste,
        };
        let mut facts = facts(&keyboard, Route::Portal, "  ");
        facts.sees_pointer = false;
        facts.desktop = None;
        let text = context(&facts);
        assert!(text.contains("Linux desktop (Wayland)"));
        assert!(!text.contains("Keyboard layouts"));
        assert!(!text.contains("virtual keyboard"));
        assert!(!text.contains("custom instructions"));
        assert!(text.contains("pasted with ctrl+v"));
        assert!(text.contains(POINTER_UNKNOWN));
        facts.debug_panel = true;
        assert!(context(&facts).contains("debug panel"));
        // KWin leaves the surfaces out: the panel is not the model's to see.
        facts.own_hidden = true;
        let text = context(&facts);
        assert!(text.contains("left out of the picture"));
        assert!(text.contains(OWN_CONTROLS));
        assert!(!text.contains("debug panel"));
    }
}
