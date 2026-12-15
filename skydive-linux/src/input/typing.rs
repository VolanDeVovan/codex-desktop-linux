//! From a keysym or a text to what a keyboard has to do: the one typing
//! plan, shared by both backends and tested without a compositor.
//!
//! A plan is a list of steps. Which steps it may use depends on what the
//! backend can do (`Means`): the virtual keyboard carries its own keymap, so
//! it can change layout and put any character on a spare key; libei presses
//! keys of the compositor's keymap, and reaches the rest by keysym where the
//! compositor has `ei_text`, else through the clipboard.

use xkbcommon::xkb::Keysym;

use super::keymap::{KeyPos, Keymap, Spares};
use super::{Refusal, refused};

/// One thing for a backend to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// A key by its evdev code, down or up.
    Key(u32, bool),
    /// Put the keyboard into this layout.
    Group(u32),
    /// Give the spare keys these characters.
    Upload(Vec<(u32, Option<char>)>),
    /// A character by keysym, pressed and released (`ei_text`).
    Keysym(Keysym),
    /// This text through the clipboard: the runner offers it, pastes it
    /// and waits until it was taken before the next step.
    Paste(String),
}

/// The keyboard the plan is made for, at this moment.
pub struct Board<'a> {
    pub keymap: &'a Keymap,
    /// The layout the keyboard is in.
    pub group: u32,
    /// Shift is down already.
    pub shift: bool,
    /// Caps Lock is on.
    pub caps: bool,
    /// Ctrl, Alt or Super is down: the next key is a shortcut, matched by
    /// its place on the keyboard and not by what it prints.
    pub chord: bool,
}

/// What the backend can do beyond pressing keys of the current layout.
pub struct Means<'a> {
    /// Switch between the layouts of its keymap.
    pub groups: bool,
    /// Redefine spare keys.
    pub spares: Option<&'a mut Spares>,
    /// Send a character by keysym.
    pub keysyms: bool,
    /// Offer text on a clipboard.
    pub paste: bool,
}

/// The keysym a character is typed with. The model's line breaks arrive as
/// U+2029, and a line break in a text field is the Return key.
pub fn keysym_for_char(character: char) -> Keysym {
    match character {
        '\n' | '\r' | '\u{2028}' | '\u{2029}' => Keysym::Return,
        '\t' => Keysym::Tab,
        character => Keysym::from_char(character),
    }
}

fn character_of(keysym: Keysym) -> Option<char> {
    keysym
        .key_char()
        .filter(|character| !character.is_control())
}

/// Whether Shift has to be down for the key at `pos` to give `keysym`. Caps
/// Lock turns the letters around and leaves the rest alone.
fn wants_shift(pos: KeyPos, keysym: Keysym, caps: bool) -> bool {
    let letter = keysym
        .key_char()
        .is_some_and(|c| c.is_alphabetic() && (c.is_lowercase() || c.is_uppercase()));
    if caps && letter {
        !pos.shift
    } else {
        pos.shift
    }
}

fn shift_code(keymap: &Keymap) -> Result<u32, anyhow::Error> {
    keymap
        .locate(Keysym::Shift_L)
        .map(|pos| pos.code)
        .ok_or_else(|| refused("unknown_key", "the keymap has no Shift"))
}

/// Where and how a keysym can be produced.
enum Way {
    /// A key, after switching to this layout when it is another one.
    Key(KeyPos, Option<u32>),
    Keysym,
    Paste(char),
}

fn way(
    board: &Board,
    group: u32,
    means: &mut Means,
    keysym: Keysym,
) -> Result<(Way, Option<Step>), anyhow::Error> {
    if let Some(pos) = board.keymap.locate_in(keysym, group) {
        return Ok((Way::Key(pos, None), None));
    }
    let character = character_of(keysym);
    if let Some(pos) = board.keymap.locate(keysym) {
        if means.groups {
            return Ok((Way::Key(pos, Some(pos.group)), None));
        }
        // Desktops match shortcuts by key, so the key of another layout is
        // the right one for a chord, and the wrong one for a character.
        if board.chord || character.is_none() {
            return Ok((Way::Key(pos, None), None));
        }
    }
    if let (Some(character), Some(spares)) = (character, means.spares.as_deref_mut()) {
        let upload = spares
            .assign(&[character])
            .then(|| Step::Upload(spares.slots().to_vec()));
        let code = spares
            .key_for(character)
            .ok_or_else(|| refused("unknown_key", "no spare key left"))?;
        let pos = KeyPos {
            code,
            shift: false,
            group,
        };
        return Ok((Way::Key(pos, None), upload));
    }
    match character {
        Some(_) if means.keysyms => Ok((Way::Keysym, None)),
        Some(character) if means.paste => Ok((Way::Paste(character), None)),
        _ => Err(refused(
            "unknown_key",
            format!(
                "{} is not on this keyboard",
                xkbcommon::xkb::keysym_get_name(keysym)
            ),
        )),
    }
}

/// Ctrl+V by the places of those keys, or Ctrl+Shift+V (terminals).
pub fn paste_keys(keymap: &Keymap, shift: bool) -> Result<Vec<Step>, anyhow::Error> {
    let key = |keysym| {
        keymap
            .locate(keysym)
            .map(|pos| pos.code)
            .ok_or_else(|| refused("untypeable_text", "the keymap has no Ctrl+V"))
    };
    let (control, v) = (key(Keysym::Control_L)?, key(Keysym::v)?);
    let shift = shift.then(|| key(Keysym::Shift_L)).transpose()?;
    let mut steps = vec![Step::Key(control, true)];
    steps.extend(shift.map(|code| Step::Key(code, true)));
    steps.extend([Step::Key(v, true), Step::Key(v, false)]);
    steps.extend(shift.map(|code| Step::Key(code, false)));
    steps.push(Step::Key(control, false));
    Ok(steps)
}

/// One key going down, and what lets go of it later. Shift is borrowed for
/// a keysym of the shifted level only when it is not down already, and is
/// given back with the key.
pub fn press(
    board: &Board,
    means: &mut Means,
    keysym: Keysym,
) -> Result<(Vec<Step>, Vec<Step>), anyhow::Error> {
    let (way, upload) = way(board, board.group, means, keysym)?;
    let mut down: Vec<Step> = upload.into_iter().collect();
    let mut up = Vec::new();
    match way {
        Way::Key(pos, group) => {
            down.extend(group.map(Step::Group));
            if wants_shift(pos, keysym, board.caps) && !board.shift {
                let shift = shift_code(board.keymap)?;
                down.push(Step::Key(shift, true));
                up.push(Step::Key(shift, false));
            }
            down.push(Step::Key(pos.code, true));
            up.insert(0, Step::Key(pos.code, false));
        }
        Way::Keysym => down.push(Step::Keysym(keysym)),
        Way::Paste(character) => down.push(Step::Paste(character.to_string())),
    }
    Ok((down, up))
}

/// A whole text, typed.
pub fn text(board: &Board, means: &mut Means, text: &str) -> Result<Vec<Step>, anyhow::Error> {
    let characters: Vec<char> = text.chars().collect();
    let in_layout = |character: &char| {
        board
            .keymap
            .locate_in(keysym_for_char(*character), board.group)
            .is_some()
    };
    // Where the clipboard is the only way for some of the text, the
    // layout types what it has and the clipboard takes the runs it lacks,
    // one paste each: the runner waits for each paste to be taken before
    // the keys after it.
    if !means.groups
        && means.spares.is_none()
        && !means.keysyms
        && !characters.iter().all(in_layout)
    {
        if !means.paste {
            return Err(refused(
                "untypeable_text",
                "the text has characters the keyboard layout lacks, and this desktop offers \
                 neither ei_text nor a clipboard",
            ));
        }
        let mut steps = Vec::new();
        let mut run = String::new();
        for character in characters {
            let character = match character {
                '\u{2028}' | '\u{2029}' => '\n',
                character => character,
            };
            if in_layout(&character) {
                if !run.is_empty() {
                    steps.push(Step::Paste(std::mem::take(&mut run)));
                }
                let (down, up) = press(board, means, keysym_for_char(character))?;
                steps.extend(down);
                steps.extend(up);
            } else {
                run.push(character);
            }
        }
        if !run.is_empty() {
            steps.push(Step::Paste(run));
        }
        return Ok(steps);
    }

    let mut steps = Vec::new();
    let mut group = board.group;
    for (index, character) in characters.iter().enumerate() {
        let keysym = keysym_for_char(*character);
        // Everything the rest of the text needs and no layout has, as far
        // as the spare keys go: one keymap for all of it.
        if board.keymap.locate(keysym).is_none()
            && let Some(spares) = means.spares.as_deref_mut()
            && spares.key_for(*character).is_none()
        {
            let mut wanted = Vec::new();
            for character in &characters[index..] {
                if !wanted.contains(character)
                    && board.keymap.locate(keysym_for_char(*character)).is_none()
                {
                    wanted.push(*character);
                    if wanted.len() == spares.slots().len() {
                        break;
                    }
                }
            }
            if spares.assign(&wanted) {
                steps.push(Step::Upload(spares.slots().to_vec()));
            }
        }
        // Text is never a chord: a character of another layout is not typed
        // by that layout's key unless the keyboard can be put into it.
        let typed = Board {
            keymap: board.keymap,
            group,
            shift: board.shift,
            caps: board.caps,
            chord: false,
        };
        let (way, upload) = way(&typed, group, means, keysym).map_err(|err| {
            if err.downcast_ref::<Refusal>().is_some() {
                refused("untypeable_text", format!("{err:#}"))
            } else {
                err
            }
        })?;
        steps.extend(upload);
        match way {
            Way::Key(pos, switch) => {
                if let Some(to) = switch {
                    steps.push(Step::Group(to));
                    group = to;
                }
                let shift = (wants_shift(pos, keysym, board.caps) && !board.shift)
                    .then(|| shift_code(board.keymap))
                    .transpose()?;
                steps.extend(shift.map(|code| Step::Key(code, true)));
                steps.push(Step::Key(pos.code, true));
                steps.push(Step::Key(pos.code, false));
                steps.extend(shift.map(|code| Step::Key(code, false)));
            }
            Way::Keysym => steps.push(Step::Keysym(keysym)),
            Way::Paste(_) => unreachable!("a text that needs the clipboard is planned above"),
        }
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::Step::{Group, Key, Paste, Upload};
    use super::*;
    use crate::input::code_of;

    const SHIFT: u32 = 42;
    const CTRL: u32 = 29;
    const A: u32 = 30;
    const V: u32 = 47;
    const SEMICOLON: u32 = 39;

    fn board(keymap: &Keymap, group: u32) -> Board<'_> {
        Board {
            keymap,
            group,
            shift: false,
            caps: false,
            chord: false,
        }
    }

    fn keys_only() -> Means<'static> {
        Means {
            groups: false,
            spares: None,
            keysyms: false,
            paste: false,
        }
    }

    fn sym(character: char) -> Keysym {
        Keysym::from_char(character)
    }

    #[test]
    fn shift_is_borrowed_only_when_it_is_not_down() {
        let keymap = Keymap::named("us");
        let (down, up) = press(&board(&keymap, 0), &mut keys_only(), sym('A')).unwrap();
        assert_eq!(down, vec![Key(SHIFT, true), Key(A, true)]);
        assert_eq!(up, vec![Key(A, false), Key(SHIFT, false)]);

        // The model holds Shift itself: the client sees one press of it.
        let held = Board {
            shift: true,
            ..board(&keymap, 0)
        };
        let (down, up) = press(&held, &mut keys_only(), sym('A')).unwrap();
        assert_eq!(down, vec![Key(A, true)]);
        assert_eq!(up, vec![Key(A, false)]);

        let (down, up) = press(&board(&keymap, 0), &mut keys_only(), sym('a')).unwrap();
        assert_eq!((down, up), (vec![Key(A, true)], vec![Key(A, false)]));
    }

    #[test]
    fn caps_lock_turns_the_letters_around() {
        let keymap = Keymap::named("us");
        let caps = Board {
            caps: true,
            ..board(&keymap, 0)
        };
        assert_eq!(
            text(&caps, &mut keys_only(), "aB1").unwrap(),
            vec![
                Key(SHIFT, true),
                Key(A, true),
                Key(A, false),
                Key(SHIFT, false),
                Key(48, true),
                Key(48, false),
                Key(2, true),
                Key(2, false),
            ]
        );
    }

    #[test]
    fn a_line_break_from_the_model_is_the_return_key() {
        let keymap = Keymap::named("us");
        assert_eq!(
            text(&board(&keymap, 0), &mut keys_only(), "a\u{2029}a\n").unwrap(),
            vec![
                Key(A, true),
                Key(A, false),
                Key(28, true),
                Key(28, false),
                Key(A, true),
                Key(A, false),
                Key(28, true),
                Key(28, false),
            ]
        );
    }

    #[test]
    fn a_keyboard_with_its_own_keymap_changes_layout_and_uses_spare_keys() {
        let keymap = Keymap::named("us,ru");
        let mut spares = Spares::new(&keymap);
        let mut means = Means {
            groups: true,
            spares: Some(&mut spares),
            keysyms: false,
            paste: false,
        };
        let steps = text(&board(&keymap, 0), &mut means, "aж✓a").unwrap();
        let spare = spares.slots()[0].0;
        assert_eq!(steps[..2], [Key(A, true), Key(A, false)]);
        assert_eq!(
            steps[2..5],
            [Group(1), Key(SEMICOLON, true), Key(SEMICOLON, false)]
        );
        assert!(matches!(&steps[5], Upload(slots) if slots[0] == (spare, Some('✓'))));
        assert_eq!(steps[6..8], [Key(spare, true), Key(spare, false)]);
        // Back to the first layout for a character only it has.
        assert_eq!(steps[8..], [Group(0), Key(A, true), Key(A, false)]);

        // The same character again needs no new keymap.
        let mut means = Means {
            groups: true,
            spares: Some(&mut spares),
            keysyms: false,
            paste: false,
        };
        assert_eq!(
            text(&board(&keymap, 0), &mut means, "✓").unwrap(),
            vec![Key(spare, true), Key(spare, false)]
        );
    }

    #[test]
    fn libei_types_the_layout_by_key_and_the_rest_by_keysym() {
        let keymap = Keymap::named("us,ru");
        let mut means = Means {
            keysyms: true,
            paste: true,
            ..keys_only()
        };
        assert_eq!(
            text(&board(&keymap, 0), &mut means, "aж").unwrap(),
            vec![Key(A, true), Key(A, false), Step::Keysym(sym('ж'))]
        );
        // In the Russian layout the same key types the letter.
        assert_eq!(
            text(&board(&keymap, 1), &mut means, "ж").unwrap(),
            vec![Key(SEMICOLON, true), Key(SEMICOLON, false)]
        );
    }

    #[test]
    fn without_ei_text_only_what_the_layout_lacks_is_pasted() {
        let keymap = Keymap::named("us");
        let mut means = Means {
            paste: true,
            ..keys_only()
        };
        let enter = keymap.locate(Keysym::Return).unwrap().code;
        assert_eq!(
            text(&board(&keymap, 0), &mut means, "да\u{2029}a✓").unwrap(),
            vec![
                Paste("да".into()),
                Key(enter, true),
                Key(enter, false),
                Key(A, true),
                Key(A, false),
                Paste("✓".into()),
            ]
        );
        assert_eq!(
            paste_keys(&keymap, false).unwrap(),
            vec![
                Key(CTRL, true),
                Key(V, true),
                Key(V, false),
                Key(CTRL, false)
            ]
        );
        // What the layout has is typed, clipboard or not.
        assert_eq!(
            text(&board(&keymap, 0), &mut means, "a").unwrap(),
            vec![Key(A, true), Key(A, false)]
        );
        let err = text(&board(&keymap, 0), &mut keys_only(), "да").unwrap_err();
        assert_eq!(code_of(&err), "untypeable_text");
    }

    #[test]
    fn a_shortcut_is_matched_by_the_place_of_its_key() {
        let keymap = Keymap::named("us,ru");
        // Ctrl+ж with the Russian letter asked for while the keyboard is in
        // the first layout: the key where ж is.
        let chord = Board {
            chord: true,
            ..board(&keymap, 0)
        };
        let (down, _) = press(&chord, &mut keys_only(), sym('ж')).unwrap();
        assert_eq!(down, vec![Key(SEMICOLON, true)]);
        // Alone it is a character, and that key would type a semicolon.
        let err = press(&board(&keymap, 0), &mut keys_only(), sym('ж')).unwrap_err();
        assert_eq!(code_of(&err), "unknown_key");
        let mut means = Means {
            keysyms: true,
            ..keys_only()
        };
        let (down, up) = press(&board(&keymap, 0), &mut means, sym('ж')).unwrap();
        assert_eq!((down, up), (vec![Step::Keysym(sym('ж'))], vec![]));
        // A key that prints nothing is the same key in every layout.
        let (down, _) = press(&board(&keymap, 1), &mut keys_only(), Keysym::Return).unwrap();
        assert_eq!(down, vec![Key(28, true)]);
    }
}
