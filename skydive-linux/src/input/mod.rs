//! Pointer and keyboard input: one trait, two backends.
//!
//! `ei` talks libei on the socket of a RemoteDesktop portal session; `wlr`
//! drives the compositor's virtual pointer and virtual keyboard. Which one a
//! session gets is the route it opened. Everything is in video pixels: the
//! backend knows the shared output and does the rest. What a click, a glide
//! or a held key is, is decided by the hands.

pub mod ei;
pub mod keymap;
pub mod typing;
pub mod wlr;

use std::os::fd::BorrowedFd;

use anyhow::Result;
use xkbcommon::xkb;
pub use xkbcommon::xkb::Keysym;

use crate::desktop::describe::Keyboard;
use typing::Step;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "middle" => Some(Self::Middle),
            _ => None,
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
    /// The devices are there and take input. A backend may need a moment
    /// after it is opened; `dispatch` moves it along.
    fn ready(&self) -> bool;
    /// The keymap in use and how text gets in. Meaningful once ready.
    fn keyboard(&self) -> Keyboard;
    /// Pointer to a point of the shared output, in video pixels.
    fn pointer_to(&mut self, x: f64, y: f64) -> Result<()>;
    fn button(&mut self, button: Button, pressed: bool) -> Result<()>;
    /// Scroll by video pixels, positive down and right; the backend scales
    /// to the desktop's.
    fn scroll(&mut self, dx: f64, dy: f64) -> Result<()>;
    /// One key by what it produces.
    fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()>;
    /// Any text, by the typing plan; keys typed by key are `key_gap`
    /// apart.
    fn text(&mut self, text: &str, key_gap: std::time::Duration) -> Result<()>;
    /// The descriptor of the backend's own connection, for the hands' loop.
    /// None when it lives on the hands' Wayland connection.
    fn source(&self) -> Option<BorrowedFd<'_>>;
    /// Take in what arrived. An error means the devices are gone.
    fn dispatch(&mut self) -> Result<()>;
    /// What the keyboard holds and what it last told the compositor.
    fn state(&self) -> KeyboardState;
}

/// The keyboard as the debug panel shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyboardState {
    /// The keys down, by keysym name, oldest first.
    pub held: Vec<String>,
    /// The last word to the compositor about modifiers and layout, or what
    /// the compositor said they are, in words.
    pub told: String,
}

/// Why a command cannot be done, as the server takes it: a `failed` result
/// carries a code word and nothing else (free text in any field is rejected
/// as an invalid event). The word tells the model what went wrong; the
/// detail stays in the helper's log.
#[derive(Debug)]
pub struct Refusal(pub &'static str);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refusal {}

pub fn refused(code: &'static str, detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(Refusal(code)).context(detail.to_string())
}

/// The code of a failure: the one it was refused with, or macOS's
/// `execution_failed` for the backend's own.
pub fn code_of(err: &anyhow::Error) -> &'static str {
    err.downcast_ref::<Refusal>()
        .map_or("execution_failed", |refusal| refusal.0)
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
        (Some(c), None) => Some(typing::keysym_for_char(c)),
        _ => None,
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

/// The keys a backend holds down for the model, by the keysym each was
/// pressed for, with the steps that let go of it.
#[derive(Default)]
struct Down(Vec<(Keysym, Vec<Step>)>);

impl Down {
    fn holds(&self, keysym: Keysym) -> bool {
        self.0.iter().any(|(held, _)| *held == keysym)
    }

    fn shift(&self) -> bool {
        self.0
            .iter()
            .any(|(keysym, _)| matches!(*keysym, Keysym::Shift_L | Keysym::Shift_R))
    }

    /// Ctrl, Alt or Super is down.
    fn chord(&self) -> bool {
        self.0
            .iter()
            .any(|(keysym, _)| modifier_name(*keysym).is_some_and(|name| name != "shift"))
    }

    fn press(&mut self, keysym: Keysym, release: Vec<Step>) {
        self.0.push((keysym, release));
    }

    /// The names of the keys down, oldest first.
    fn names(&self) -> Vec<String> {
        self.0
            .iter()
            .map(|(keysym, _)| xkb::keysym_get_name(*keysym))
            .collect()
    }

    fn release(&mut self, keysym: Keysym) -> Option<Vec<Step>> {
        let index = self.0.iter().rposition(|(held, _)| *held == keysym)?;
        Some(self.0.remove(index).1)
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
    fn what_is_down_knows_a_chord_from_a_shifted_key() {
        let mut down = Down::default();
        down.press(Keysym::Shift_L, vec![Step::Key(42, false)]);
        assert!(down.shift() && !down.chord());
        down.press(Keysym::Control_L, vec![Step::Key(29, false)]);
        assert!(down.chord());
        assert_eq!(
            down.release(Keysym::Control_L),
            Some(vec![Step::Key(29, false)])
        );
        assert_eq!(down.release(Keysym::Control_L), None);
        assert!(down.holds(Keysym::Shift_L));
    }
}
