//! Finding keys in an xkb keymap, and the copy of a keymap that carries
//! characters no layout has on spare keys.

use std::collections::HashMap;
use std::os::fd::OwnedFd;

use anyhow::{Result, anyhow};
use xkbcommon::xkb;

/// Where a keysym sits: evdev keycode, whether Shift produces it, and the
/// layout (xkb group) it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPos {
    pub code: u32,
    pub shift: bool,
    pub group: u32,
}

pub struct Keymap {
    xkb: xkb::Keymap,
    /// Per layout: keysym → key, the plain level before the shifted one.
    layouts: Vec<HashMap<u32, KeyPos>>,
}

fn context() -> xkb::Context {
    xkb::Context::new(xkb::CONTEXT_NO_FLAGS)
}

impl Keymap {
    fn index(xkb: xkb::Keymap) -> Self {
        let shift = 1 << xkb.mod_get_index(xkb::MOD_NAME_SHIFT);
        let mut state = xkb::State::new(&xkb);
        let mut layouts = Vec::new();
        for group in 0..xkb.num_layouts().max(1) {
            let mut keys = HashMap::new();
            for shifted in [false, true] {
                state.update_mask(if shifted { shift } else { 0 }, 0, 0, 0, 0, group);
                for code in xkb.min_keycode().raw()..=xkb.max_keycode().raw() {
                    let sym = state.key_get_one_sym(xkb::Keycode::new(code)).raw();
                    // Keycodes below 8 have no evdev code.
                    if sym != 0 && code >= 8 {
                        keys.entry(sym).or_insert(KeyPos {
                            code: code - 8,
                            shift: shifted,
                            group,
                        });
                    }
                }
            }
            layouts.push(keys);
        }
        Self { xkb, layouts }
    }

    /// The keymap a compositor hands out (`wl_keyboard.keymap`,
    /// `ei_keyboard.keymap`).
    pub fn from_fd(fd: OwnedFd, size: usize) -> Result<Self> {
        // SAFETY: the descriptor is a keymap file of `size` bytes that the
        // compositor made for mapping; xkbcommon maps it read-only.
        let xkb = unsafe {
            xkb::Keymap::new_from_fd(
                &context(),
                fd,
                size,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        match xkb {
            Ok(Some(xkb)) => Ok(Self::index(xkb)),
            Ok(None) => Err(anyhow!("the compositor's keymap does not compile")),
            Err(err) => Err(anyhow!("reading the compositor's keymap: {err}")),
        }
    }

    pub fn from_text(text: String) -> Result<Self> {
        xkb::Keymap::new_from_string(
            &context(),
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .map(Self::index)
        .ok_or_else(|| anyhow!("the keymap does not compile"))
    }

    /// The system's default layout, for a seat that has no keyboard to ask.
    pub fn system_default() -> Result<Self> {
        xkb::Keymap::new_from_names(
            &context(),
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .map(Self::index)
        .ok_or_else(|| anyhow!("no default xkb keymap on this system"))
    }

    pub fn xkb(&self) -> &xkb::Keymap {
        &self.xkb
    }

    /// The names of the layouts, in group order ("English (US)").
    pub fn layout_names(&self) -> Vec<String> {
        self.xkb.layouts().map(str::to_string).collect()
    }

    /// The bit of a modifier in the masks compositors send (`xkb::MOD_NAME_CAPS`).
    pub fn modifier_mask(&self, name: &str) -> u32 {
        match self.xkb.mod_get_index(name) {
            xkb::MOD_INVALID => 0,
            index => 1 << index,
        }
    }

    /// A keymap by layout names ("us,ru"), for tests.
    #[cfg(test)]
    pub fn named(layouts: &str) -> Self {
        xkb::Keymap::new_from_names(
            &context(),
            "evdev",
            "pc105",
            layouts,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .map(Self::index)
        .expect("xkb data for the test layouts")
    }

    /// The key for `keysym` in one layout.
    pub fn locate_in(&self, keysym: xkb::Keysym, group: u32) -> Option<KeyPos> {
        self.layouts
            .get(group as usize)?
            .get(&keysym.raw())
            .copied()
    }

    /// The key for `keysym` in any layout, the first layout first.
    pub fn locate(&self, keysym: xkb::Keysym) -> Option<KeyPos> {
        self.layouts
            .iter()
            .find_map(|keys| keys.get(&keysym.raw()).copied())
    }

    /// This keymap with `spares` redefined to type one character each (or
    /// nothing): the text to upload for a virtual keyboard.
    pub fn with_spares(&self, spares: &[(u32, Option<char>)]) -> Result<String> {
        let mut keycodes = String::new();
        let mut symbols = String::new();
        for (code, character) in spares {
            let keycode = code + 8;
            let name = match self.xkb.key_get_name(xkb::Keycode::new(keycode)) {
                Some(name) => name.to_string(),
                None => {
                    let name = format!("S{code:03}");
                    keycodes.push_str(&format!("\t<{name}> = {keycode};\n"));
                    name
                }
            };
            // By number: the keysym a character is looked up by is not
            // always its Unicode one (U+2713 is `checkmark`, 0xaf3).
            let symbol = match character {
                Some(character) => format!("0x{:x}", xkb::Keysym::from_char(*character).raw()),
                None => "VoidSymbol".to_string(),
            };
            symbols.push_str(&format!("\treplace key <{name}> {{ [ {symbol} ] }};\n"));
        }
        let text = self.xkb.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        // xkbcommon writes each section's closing brace at the start of a
        // line; the symbols section is the last one before the keymap's own.
        let keymap_end = text
            .rfind("\n};")
            .ok_or_else(|| anyhow!("unexpected keymap text"))?;
        let symbols_end = text[..keymap_end]
            .rfind("\n};")
            .ok_or_else(|| anyhow!("unexpected keymap text"))?;
        let keycodes_start = text
            .find("xkb_keycodes")
            .ok_or_else(|| anyhow!("unexpected keymap text"))?;
        let keycodes_end = keycodes_start
            + text[keycodes_start..]
                .find("\n};")
                .ok_or_else(|| anyhow!("unexpected keymap text"))?;
        let mut extended = String::with_capacity(text.len() + keycodes.len() + symbols.len());
        extended.push_str(&text[..keycodes_end + 1]);
        extended.push_str(&keycodes);
        extended.push_str(&text[keycodes_end + 1..symbols_end + 1]);
        extended.push_str(&symbols);
        extended.push_str(&text[symbols_end + 1..]);
        Ok(extended)
    }
}

/// Keys no keyboard in front of the user is likely to have and Chromium
/// still has a DOM code for (it drops events from keycodes it does not
/// know): the Japanese and Korean language keys, then F13–F24. evdev codes.
/// Only those the user's keymap can spare are used: see
/// `Keymap::spare_keys`.
pub const SPARE_KEYS: [u32; 22] = [
    89, 124, 122, 123, 90, 91, 85, 92, 94, 93, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192,
    193, 194,
];

/// The keysyms of the Japanese and Korean language keys: of no use with
/// other layouts.
const LANGUAGE_KEYSYMS: [u32; 8] = [
    0xff22, // Muhenkan
    0xff23, // Henkan_Mode
    0xff25, // Hiragana
    0xff26, // Katakana
    0xff27, // Hiragana_Katakana
    0xff2a, // Zenkaku_Hankaku
    0xff31, // Hangul
    0xff34, // Hangul_Hanja
];

/// A Japanese or Korean language key (Hangul, Henkan, …).
pub fn is_language_key(sym: xkb::Keysym) -> bool {
    LANGUAGE_KEYSYMS.contains(&sym.raw())
}

impl Keymap {
    /// The spare keys this keymap can lend to the virtual keyboard. While
    /// the virtual keyboard's keymap is the seat's (niri), every keyboard
    /// on the seat is read through it: a key redefined there no longer
    /// gives what the user's keymap has on it. F20 is `XF86AudioMicMute`
    /// and F13–F23 carry other desktop keys, which a mouse button may be
    /// set to send; so a key is lent only if the keymap leaves it empty,
    /// or has a language key on it and no Japanese or Korean layout.
    pub fn spare_keys(&self) -> Vec<u32> {
        let names = self.layout_names();
        let languages = !names
            .iter()
            .any(|name| name.contains("Japanese") || name.contains("Korean"));
        SPARE_KEYS
            .iter()
            .copied()
            .filter(|code| {
                let key = xkb::Keycode::new(code + 8);
                (0..self.xkb.num_layouts_for_key(key)).all(|layout| {
                    (0..self.xkb.num_levels_for_key(key, layout)).all(|level| {
                        self.xkb
                            .key_get_syms_by_level(key, layout, level)
                            .iter()
                            .all(|sym| languages && is_language_key(*sym))
                    })
                })
            })
            .collect()
    }
}

/// Which character each spare key types at the moment.
pub struct Spares {
    slots: Vec<(u32, Option<char>)>,
}

impl Spares {
    /// The spare keys `keymap` can lend.
    pub fn new(keymap: &Keymap) -> Self {
        Self {
            slots: keymap
                .spare_keys()
                .into_iter()
                .map(|code| (code, None))
                .collect(),
        }
    }

    pub fn slots(&self) -> &[(u32, Option<char>)] {
        &self.slots
    }

    pub fn key_for(&self, character: char) -> Option<u32> {
        self.slots
            .iter()
            .find(|(_, held)| *held == Some(character))
            .map(|(code, _)| *code)
    }

    /// Put `wanted` on the spare keys, as many as fit, keeping the ones
    /// already there. True when the assignment changed.
    pub fn assign(&mut self, wanted: &[char]) -> bool {
        let wanted: Vec<char> = wanted.iter().copied().take(self.slots.len()).collect();
        let mut missing: Vec<char> = wanted
            .iter()
            .copied()
            .filter(|character| self.key_for(*character).is_none())
            .collect();
        if missing.is_empty() {
            return false;
        }
        for slot in &mut self.slots {
            if slot.1.is_some_and(|held| wanted.contains(&held)) {
                continue;
            }
            match missing.pop() {
                Some(character) => slot.1 = Some(character),
                None => break,
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layouts(names: &str) -> Keymap {
        Keymap::named(names)
    }

    fn sym(character: char) -> xkb::Keysym {
        xkb::Keysym::from_char(character)
    }

    #[test]
    fn finds_keys_by_layout_and_shift() {
        let keymap = layouts("us,ru");
        assert_eq!(
            keymap.locate(sym('a')),
            Some(KeyPos {
                code: 30,
                shift: false,
                group: 0
            })
        );
        assert_eq!(
            keymap.locate(sym('A')),
            Some(KeyPos {
                code: 30,
                shift: true,
                group: 0
            })
        );
        // Cyrillic ef shares the key of Latin a, in the second layout.
        assert_eq!(
            keymap.locate(sym('ф')),
            Some(KeyPos {
                code: 30,
                shift: false,
                group: 1
            })
        );
        assert_eq!(keymap.locate_in(sym('ф'), 0), None);
        assert_eq!(keymap.locate(sym('✓')), None);
        assert_eq!(
            keymap.locate(xkb::Keysym::Return).map(|pos| pos.code),
            Some(28)
        );
    }

    #[test]
    fn spare_keys_type_what_no_layout_has() {
        let keymap = layouts("us");
        let mut spares = Spares::new(&keymap);
        assert!(spares.assign(&['✓', '日']));
        assert!(!spares.assign(&['日']));
        let extended = Keymap::from_text(keymap.with_spares(spares.slots()).unwrap()).unwrap();
        let code = spares.key_for('✓').unwrap();
        assert_eq!(
            extended.locate(sym('✓')),
            Some(KeyPos {
                code,
                shift: false,
                group: 0
            })
        );
        // The rest of the keymap is the user's own.
        assert_eq!(extended.locate(sym('a')), keymap.locate(sym('a')));
        // A spare key without a character types nothing.
        assert!(extended.locate(xkb::Keysym::VoidSymbol).is_some());
    }

    #[test]
    fn a_whole_phrase_fits_on_the_spare_keys() {
        let keymap = Keymap::system_default().unwrap();
        let mut spares = Spares::new(&keymap);
        // Nine keys are spare in a keymap without Japanese or Korean.
        let wanted: Vec<char> = "Прив✓日本ü".chars().collect();
        assert!(wanted.len() <= spares.slots().len());
        assert!(spares.assign(&wanted));
        let text = keymap.with_spares(spares.slots()).unwrap();
        let extended = Keymap::from_text(text.clone()).unwrap();
        for character in wanted {
            let code = spares.key_for(character).unwrap();
            assert_eq!(
                extended.locate(sym(character)).map(|pos| pos.code),
                Some(code),
                "{character} in\n{}",
                text.lines()
                    .filter(|line| line.contains("replace"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
    }

    #[test]
    fn spare_keys_leave_the_users_desktop_keys_alone() {
        let keymap = layouts("us,ru");
        let spares = keymap.spare_keys();
        // F20 is XF86AudioMicMute, F13 XF86Tools, F21 XF86TouchpadToggle.
        for taken in [190, 183, 191] {
            assert!(!spares.contains(&taken), "{taken} in {spares:?}");
        }
        // RO and Yen are empty; the language keys are of no use here.
        assert!(spares.contains(&89) && spares.contains(&124));
        assert!(spares.contains(&122), "Hangul in {spares:?}");
        // A Japanese layout keeps its language keys.
        let japanese = layouts("jp").spare_keys();
        assert!(!japanese.contains(&92), "Henkan in {japanese:?}");
    }

    #[test]
    fn spare_assignment_keeps_what_the_text_still_needs() {
        let mut spares = Spares::new(&layouts("us"));
        let first: Vec<char> = ('а'..='я').take(spares.slots().len()).collect();
        assert_eq!(first.len(), spares.slots().len());
        assert!(spares.assign(&first));
        let key = spares.key_for('б').unwrap();
        assert!(spares.assign(&['б', 'ю']));
        assert_eq!(spares.key_for('б'), Some(key));
        assert!(spares.key_for('ю').is_some());
    }
}
