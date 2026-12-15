//! Pointer and keyboard input: one trait, two backends.
//!
//! `wlr` drives the compositor's virtual pointer and virtual keyboard
//! (niri, sway, Hyprland, river, Wayfire, labwc); `ei` talks libei on the
//! socket of a RemoteDesktop portal session (GNOME, KDE, COSMIC). Which one
//! a desktop gets is decided once, in `desktop::probe`. Clicks, chords,
//! holds and glides are composed from these calls in the executor.

mod ei;
mod keymap;
mod wlr;

use std::time::Duration;

use anyhow::Result;
use xkbcommon::xkb;
pub use xkbcommon::xkb::Keysym;

use crate::desktop::{Access, Monitor};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn named(name: &str) -> Self {
        match name {
            "right" => Self::Right,
            "middle" => Self::Middle,
            _ => Self::Left,
        }
    }

    /// The evdev button code.
    fn code(self) -> u32 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
        }
    }
}

pub trait Input {
    /// Pointer to a point of the shared monitor, in video pixels.
    fn move_to(&mut self, x: f64, y: f64) -> Result<()>;
    fn button(&mut self, button: Button, pressed: bool) -> Result<()>;
    fn scroll(&mut self, dx: f64, dy: f64) -> Result<()>;
    /// One key by what it produces. Shift is added and taken back when the
    /// keysym sits on a shifted level.
    fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()>;
    /// Any text. The backend types what its keymap has and uses its own
    /// route for the rest.
    fn text(&mut self, text: &str) -> Result<()>;
    /// Service the connection between commands.
    fn pump(&mut self, timeout: Duration) -> Result<()>;
}

/// Open the backend for what the desktop gave this session and wait, up to
/// `deadline`, until it can move the pointer and press keys.
pub fn open(
    access: Access,
    monitor: &Monitor,
    video: (u32, u32),
    deadline: Duration,
) -> Result<Box<dyn Input>> {
    Ok(match access {
        Access::Wlr => Box::new(wlr::WlrInput::connect(monitor, video)?),
        Access::Ei { socket, clipboard } => Box::new(ei::EiInput::connect(
            socket, clipboard, monitor, video, deadline,
        )?),
    })
}

/// Keysym for a key name from the model ("ctrl", "f5", "a").
pub fn keysym_for_key(name: &str) -> Option<Keysym> {
    let lower = name.to_ascii_lowercase();
    let named = match lower.as_str() {
        "ctrl" | "control" => "Control_L",
        "alt" | "option" => "Alt_L",
        "shift" => "Shift_L",
        "win" | "super" | "cmd" | "meta" => "Super_L",
        "enter" | "return" => "Return",
        "escape" | "esc" => "Escape",
        "tab" => "Tab",
        "backspace" => "BackSpace",
        "delete" => "Delete",
        "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" => "Prior",
        "pagedown" => "Next",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "space" => "space",
        _ => "",
    };
    if !named.is_empty() {
        return Some(xkb::keysym_from_name(named, xkb::KEYSYM_NO_FLAGS));
    }
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
        && (1..=24).contains(&n)
    {
        return Some(xkb::keysym_from_name(
            &format!("F{n}"),
            xkb::KEYSYM_NO_FLAGS,
        ));
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(keysym_for_char(c)),
        _ => None,
    }
}

pub fn keysym_for_char(c: char) -> Keysym {
    match c {
        '\n' => Keysym::Return,
        '\t' => Keysym::Tab,
        c => Keysym::from_char(c),
    }
}

/// `held_modifiers` names. The server takes the macOS names on every
/// platform profile ("alt" and "win" are rejected), so Alt is `option` and
/// Super is `cmd`.
pub fn modifier_name(keysym: Keysym) -> Option<&'static str> {
    match keysym {
        Keysym::Control_L | Keysym::Control_R => Some("ctrl"),
        Keysym::Alt_L | Keysym::Alt_R => Some("option"),
        Keysym::Shift_L | Keysym::Shift_R => Some("shift"),
        Keysym::Super_L | Keysym::Super_R => Some("cmd"),
        _ => None,
    }
}

/// Shift pressed on behalf of a key whose keysym sits on the shifted
/// level, so that it is released with that key.
#[derive(Default)]
struct BorrowedShift {
    /// The key that borrowed Shift.
    for_key: Option<u32>,
}

impl BorrowedShift {
    /// The raw key events for one `Input::key` call: (evdev code, pressed).
    fn events(
        &mut self,
        pos: keymap::KeyPos,
        shift_code: Option<u32>,
        pressed: bool,
    ) -> Vec<(u32, bool)> {
        let mut events = Vec::with_capacity(2);
        match (pressed, shift_code) {
            (true, Some(shift)) if pos.shift && self.for_key.is_none() => {
                self.for_key = Some(pos.code);
                events.push((shift, true));
                events.push((pos.code, true));
            }
            (false, Some(shift)) if self.for_key == Some(pos.code) => {
                self.for_key = None;
                events.push((pos.code, false));
                events.push((shift, false));
            }
            _ => events.push((pos.code, pressed)),
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_from_the_model() {
        assert_eq!(keysym_for_key("ctrl"), Some(Keysym::Control_L));
        assert_eq!(keysym_for_key("Enter"), Some(Keysym::Return));
        assert_eq!(keysym_for_key("win"), Some(Keysym::Super_L));
        assert_eq!(keysym_for_key("F5"), Some(Keysym::F5));
        assert_eq!(keysym_for_key("ж"), Some(Keysym::from_char('ж')));
        assert_eq!(keysym_for_key("nonsense"), None);
        assert_eq!(modifier_name(Keysym::Super_L), Some("cmd"));
        assert_eq!(modifier_name(Keysym::a), None);
    }

    #[test]
    fn shift_is_borrowed_for_the_length_of_the_key() {
        let mut shift = BorrowedShift::default();
        let upper = keymap::KeyPos {
            code: 30,
            shift: true,
            group: 0,
        };
        assert_eq!(
            shift.events(upper, Some(42), true),
            vec![(42, true), (30, true)]
        );
        assert_eq!(
            shift.events(upper, Some(42), false),
            vec![(30, false), (42, false)]
        );
        let lower = keymap::KeyPos {
            code: 31,
            shift: false,
            group: 0,
        };
        assert_eq!(shift.events(lower, Some(42), true), vec![(31, true)]);
    }
}
