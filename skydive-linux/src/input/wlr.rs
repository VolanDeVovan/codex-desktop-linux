//! Input through the compositor's virtual pointer and virtual keyboard
//! (`zwlr_virtual_pointer_v1`, `zwp_virtual_keyboard_v1`), on the hands'
//! Wayland connection.
//!
//! The pointer is bound to the shared output, so absolute motion is in that
//! monitor's own coordinates. The keyboard gets the user's keymap, with
//! characters no layout has on spare keys; it keeps its own xkb state and
//! tells the compositor the modifiers and the layout with every key, so
//! neither the user's layout nor what the compositor remembers matters.

use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

use super::keymap::{Keymap, Spares};
use super::typing::{self, Board, Means, Step};
use super::{Button, Down, Input, Keysym};
use crate::desktop::describe::{Keyboard, Typing};
use crate::desktop::outputs::{SharedOutput, to_panel, turns};

#[derive(Default)]
struct Seen {
    name: Option<String>,
    position: Option<(i32, i32)>,
}

#[derive(Default)]
struct State {
    has_keyboard: bool,
    keymap: Option<(OwnedFd, u32)>,
    outputs: Vec<Seen>,
}

pub struct Wlr {
    queue: EventQueue<State>,
    state: State,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    /// The user's keymap, or the system's default where the compositor gave
    /// none to read.
    base: Keymap,
    /// The compositor did hand out the keymap in `base`.
    read_keymap: bool,
    spares: Spares,
    /// The virtual keyboard's own state: `base` with the spare keys.
    xkb: xkb::State,
    /// The codes of the keys that are down, in the order they went down.
    codes: Vec<u32>,
    down: Down,
    shared: SharedOutput,
    video: (u32, u32),
    start: Instant,
}

impl Wlr {
    /// Take the devices. Blocks for a few round trips.
    pub fn open(connection: &Connection, shared: &SharedOutput, video: (u32, u32)) -> Result<Self> {
        let (globals, mut queue) = registry_queue_init::<State>(connection)?;
        let handle = queue.handle();
        let mut state = State::default();

        let seat: wl_seat::WlSeat = globals
            .bind(&handle, 1..=8, ())
            .context("the compositor has no seat")?;
        let pointers: ZwlrVirtualPointerManagerV1 = globals
            .bind(&handle, 1..=2, ())
            .context("no zwlr_virtual_pointer_manager_v1")?;
        let keyboards: ZwpVirtualKeyboardManagerV1 = globals
            .bind(&handle, 1..=1, ())
            .context("no zwp_virtual_keyboard_manager_v1")?;
        let xdg_outputs: Option<ZxdgOutputManagerV1> = globals.bind(&handle, 1..=3, ()).ok();
        let mut outputs = Vec::new();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let index = outputs.len();
                state.outputs.push(Seen::default());
                let output: wl_output::WlOutput =
                    globals
                        .registry()
                        .bind(global.name, global.version.min(4), &handle, index);
                if let Some(manager) = &xdg_outputs {
                    manager.get_xdg_output(&output, &handle, index);
                }
                outputs.push(output);
            }
        }
        // Seat capabilities and output descriptions, then the keymap of
        // the keyboard the seat turned out to have.
        queue.roundtrip(&mut state)?;
        if state.has_keyboard {
            seat.get_keyboard(&handle, ());
        }
        queue.roundtrip(&mut state)?;
        // The first keymap is the user's; a helper without keyboard focus
        // may get none, and then it brings its own.
        let (base, read_keymap) = match state.keymap.take() {
            Some((fd, size)) => (Keymap::from_fd(fd, size as usize)?, true),
            None => (Keymap::system_default()?, false),
        };

        // The shared output was resolved by the session; here it is only
        // looked up, by its name or else by its place.
        let found = state.outputs.iter().position(|seen| match &shared.name {
            Some(name) => seen.name.as_ref() == Some(name),
            None => seen.position == Some((shared.logical.x as i32, shared.logical.y as i32)),
        });
        let pointer = match found {
            Some(index) if pointers.version() >= 2 => pointers.create_virtual_pointer_with_output(
                Some(&seat),
                Some(&outputs[index]),
                &handle,
                (),
            ),
            // Without an output the compositor maps absolute motion onto
            // its whole layout, which is the shared monitor only when
            // there is no other.
            Some(_) if outputs.len() == 1 => {
                pointers.create_virtual_pointer(Some(&seat), &handle, ())
            }
            Some(_) => {
                bail!("this compositor cannot bind a virtual pointer to one of several outputs")
            }
            None => bail!("the shared output is not among the compositor's outputs"),
        };
        let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());

        let spares = Spares::new();
        let xkb = xkb::State::new(base.xkb());
        let mut input = Self {
            queue,
            state,
            pointer,
            keyboard,
            base,
            read_keymap,
            spares,
            xkb,
            codes: Vec::new(),
            down: Down::default(),
            shared: shared.clone(),
            video,
            start: Instant::now(),
        };
        input.upload()?;
        // A compositor that refuses these protocols to this client answers
        // with a protocol error.
        input
            .queue
            .roundtrip(&mut input.state)
            .context("the compositor refused the virtual pointer and keyboard")?;
        Ok(input)
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn flush(&mut self) -> Result<()> {
        self.queue.flush().context("the Wayland connection broke")
    }

    fn layout(&self) -> u32 {
        self.xkb.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE)
    }

    /// Give the virtual keyboard the user's keymap with the current spare
    /// keys. The new state gets the layout and the locks of the old one, and
    /// the keys that are down are pressed into it again: a modifier put
    /// there as a mask would not be tied to its key, and its release would
    /// not clear it.
    fn upload(&mut self) -> Result<()> {
        let text = self.base.with_spares(self.spares.slots())?;
        let keymap = Keymap::from_text(text.clone())?;
        let mut xkb = xkb::State::new(keymap.xkb());
        xkb.update_mask(
            0,
            0,
            self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
            0,
            0,
            self.layout(),
        );
        for code in &self.codes {
            xkb.update_key(xkb::Keycode::new(code + 8), xkb::KeyDirection::Down);
        }
        let fd = rustix::fs::memfd_create("skydive-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
        let mut file = std::fs::File::from(fd);
        file.write_all(text.as_bytes())?;
        file.write_all(&[0])?;
        self.keyboard.keymap(
            wl_keyboard::KeymapFormat::XkbV1 as u32,
            file.as_fd(),
            text.len() as u32 + 1,
        );
        self.xkb = xkb;
        self.modifiers();
        self.flush()
    }

    /// Tell the compositor the keyboard's modifiers and layout.
    fn modifiers(&self) {
        self.keyboard.modifiers(
            self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.layout(),
        );
    }

    fn set_layout(&mut self, layout: u32) {
        self.xkb.update_mask(
            self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
            0,
            0,
            layout,
        );
        self.modifiers();
    }

    /// One key. The modifiers go out before it, every time: a compositor
    /// that swaps keymaps on its seat (niri) may have forgotten what this
    /// keyboard told it, and the key must be read in this layout.
    fn raw_key(&mut self, code: u32, pressed: bool) {
        self.modifiers();
        self.keyboard.key(self.time(), code, pressed as u32);
        self.xkb.update_key(
            xkb::Keycode::new(code + 8),
            if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            },
        );
        if pressed {
            self.codes.push(code);
        } else if let Some(index) = self.codes.iter().rposition(|held| *held == code) {
            self.codes.remove(index);
        }
        // And after it, for what the key changed.
        self.modifiers();
    }

    fn run(&mut self, steps: Vec<Step>) -> Result<()> {
        for step in steps {
            match step {
                Step::Key(code, pressed) => self.raw_key(code, pressed),
                Step::Group(layout) => self.set_layout(layout),
                // The plan has changed `self.spares` already.
                Step::Upload(_) => self.upload()?,
                Step::Keysym(_) | Step::Paste(_) => {
                    bail!("the virtual keyboard was planned a step it cannot do")
                }
            }
        }
        self.flush()
    }
}

impl Input for Wlr {
    fn ready(&self) -> bool {
        true
    }

    fn keyboard(&self) -> Keyboard {
        Keyboard {
            layouts: self.read_keymap.then(|| self.base.layout_names()),
            typing: Typing::Any,
        }
    }

    fn pointer_to(&mut self, x: f64, y: f64) -> Result<()> {
        let (u, v) = to_panel(
            self.shared.transform,
            (
                x / self.video.0.max(1) as f64,
                y / self.video.1.max(1) as f64,
            ),
        );
        // The extent is the unit of the fractions; the logical size is as
        // fine as the picture gets.
        let logical = (
            self.shared.logical.width as u32,
            self.shared.logical.height as u32,
        );
        let (width, height) = if turns(self.shared.transform) {
            (logical.1, logical.0)
        } else {
            logical
        };
        let scale = |at: f64, extent: u32| {
            (at * extent as f64)
                .round()
                .clamp(0.0, extent.saturating_sub(1) as f64) as u32
        };
        self.pointer.motion_absolute(
            self.time(),
            scale(u, width),
            scale(v, height),
            width,
            height,
        );
        self.pointer.frame();
        self.flush()
    }

    fn button(&mut self, button: Button, pressed: bool) -> Result<()> {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.pointer.button(self.time(), button.code(), state);
        self.pointer.frame();
        self.flush()
    }

    fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        // Axis values are logical pixels. A continuous source is taken as
        // that many pixels; a wheel would be counted in notches.
        let scale = self.shared.logical.width / self.video.0.max(1) as f64;
        self.pointer.axis_source(wl_pointer::AxisSource::Continuous);
        for (axis, value) in [
            (wl_pointer::Axis::HorizontalScroll, dx * scale),
            (wl_pointer::Axis::VerticalScroll, dy * scale),
        ] {
            if value != 0.0 {
                self.pointer.axis(self.time(), axis, value);
            }
        }
        self.pointer.frame();
        self.flush()
    }

    fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()> {
        let steps = if pressed {
            if self.down.holds(keysym) {
                return Ok(());
            }
            let board = Board {
                keymap: &self.base,
                group: self.layout(),
                shift: self.down.shift(),
                caps: self
                    .xkb
                    .mod_name_is_active(xkb::MOD_NAME_CAPS, xkb::STATE_MODS_LOCKED),
                chord: self.down.chord(),
            };
            let mut means = Means {
                groups: true,
                spares: Some(&mut self.spares),
                keysyms: false,
                paste: false,
            };
            let (down, up) = typing::press(&board, &mut means, keysym)?;
            self.down.press(keysym, up);
            down
        } else {
            match self.down.release(keysym) {
                Some(steps) => steps,
                None => return Ok(()),
            }
        };
        self.run(steps)
    }

    fn text(&mut self, text: &str) -> Result<()> {
        let board = Board {
            keymap: &self.base,
            group: self.layout(),
            shift: self.down.shift(),
            caps: self
                .xkb
                .mod_name_is_active(xkb::MOD_NAME_CAPS, xkb::STATE_MODS_LOCKED),
            chord: false,
        };
        let mut means = Means {
            groups: true,
            spares: Some(&mut self.spares),
            keysyms: false,
            paste: false,
        };
        let steps = typing::text(&board, &mut means, text)?;
        self.run(steps)
    }

    fn source(&self) -> Option<BorrowedFd<'_>> {
        None
    }

    fn dispatch(&mut self) -> Result<()> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|err| anyhow!("the compositor ended the virtual input: {err}"))?;
        self.flush()
    }
}

impl Drop for Wlr {
    fn drop(&mut self) {
        self.pointer.destroy();
        self.keyboard.destroy();
        let _ = self.queue.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            state.has_keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Later keymaps may be the virtual keyboard's own coming back.
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
            && state.keymap.is_none()
        {
            state.keymap = Some((fd, size));
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let output = &mut state.outputs[*index];
        match event {
            wl_output::Event::Geometry { x, y, .. } if output.position.is_none() => {
                output.position = Some((x, y))
            }
            wl_output::Event::Name { name } => output.name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalPosition { x, y } = event {
            state.outputs[*index].position = Some((x, y));
        }
    }
}

delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
delegate_noop!(State: ZxdgOutputManagerV1);
