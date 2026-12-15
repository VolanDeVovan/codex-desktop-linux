//! Input through the compositor's virtual pointer and virtual keyboard
//! (`zwlr_virtual_pointer_v1`, `zwp_virtual_keyboard_v1`), on a Wayland
//! connection of its own.
//!
//! The pointer is bound to the output the portal shares, so absolute
//! motion is in that monitor's own coordinates. The keyboard gets the
//! user's keymap, with characters no layout has on spare keys; it keeps its
//! own xkb state and tells the compositor the modifiers and the layout of
//! every key it presses, so the user's own layout does not matter.

use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::Transform;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

use super::keymap::{KeyPos, Keymap, SPARE_KEYS, Spares};
use super::{BorrowedShift, Button, Input, Keysym, keysym_for_char};
use crate::desktop::Monitor;

/// One wheel notch, in the axis units compositors expect.
const WHEEL_NOTCH: f64 = 15.0;

#[derive(Default)]
struct Output {
    name: Option<String>,
    /// Position and size in the compositor's logical space.
    position: (i32, i32),
    size: Option<(i32, i32)>,
    mode: (i32, i32),
    scale: i32,
    transform: Option<Transform>,
}

impl Output {
    fn logical_size(&self) -> (i32, i32) {
        self.size.unwrap_or_else(|| {
            let size = (
                self.mode.0 / self.scale.max(1),
                self.mode.1 / self.scale.max(1),
            );
            if self.transform.is_some_and(turns) {
                (size.1, size.0)
            } else {
                size
            }
        })
    }
}

/// Whether a transform swaps width and height.
fn turns(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    )
}

/// A point of the picture, as fractions of its width and height, in the
/// output's own untransformed space. Compositors take the absolute motion
/// of a pointer bound to an output there, the way they take a touchscreen's,
/// and apply the output's transform themselves (wlroots `wlr_cursor`, niri
/// `compute_absolute_location`).
fn to_panel(transform: Transform, (u, v): (f64, f64)) -> (f64, f64) {
    match transform {
        Transform::_90 => (v, 1.0 - u),
        Transform::_180 => (1.0 - u, 1.0 - v),
        Transform::_270 => (1.0 - v, u),
        Transform::Flipped => (1.0 - u, v),
        Transform::Flipped90 => (v, u),
        Transform::Flipped180 => (u, 1.0 - v),
        Transform::Flipped270 => (1.0 - v, 1.0 - u),
        _ => (u, v),
    }
}

#[derive(Default)]
struct State {
    has_keyboard: bool,
    keymap: Option<(OwnedFd, u32)>,
    outputs: Vec<Output>,
}

pub struct WlrInput {
    queue: EventQueue<State>,
    state: State,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    /// The user's keymap.
    base: Keymap,
    spares: Spares,
    /// What the virtual keyboard has: the user's keymap with the spare keys.
    active: Keymap,
    xkb: xkb::State,
    /// The modifiers and layout last sent.
    sent: Option<(u32, u32, u32, u32)>,
    shift: BorrowedShift,
    /// Keys that are down, by the keysym they were pressed for.
    down: HashMap<u32, KeyPos>,
    /// The shared monitor in logical pixels: the extent of absolute motion.
    extent: (u32, u32),
    /// The transform of the output the pointer is bound to.
    transform: Transform,
    video: (u32, u32),
    start: Instant,
}

/// The output the portal shares: by connector name, then by place and
/// size, then the only one there is.
fn shared_output(outputs: &[Output], monitor: &Monitor) -> Option<usize> {
    let size = (monitor.size.0 as i32, monitor.size.1 as i32);
    monitor
        .mapping_id
        .as_ref()
        .and_then(|id| outputs.iter().position(|o| o.name.as_ref() == Some(id)))
        .or_else(|| {
            let position = monitor.position?;
            outputs
                .iter()
                .position(|o| o.position == position && o.logical_size() == size)
        })
        .or_else(|| {
            let mut same_size = outputs
                .iter()
                .enumerate()
                .filter(|(_, o)| o.logical_size() == size);
            match (same_size.next(), same_size.next()) {
                (Some((index, _)), None) => Some(index),
                _ => None,
            }
        })
        .or((outputs.len() == 1).then_some(0))
}

impl WlrInput {
    pub fn connect(monitor: &Monitor, video: (u32, u32)) -> Result<Self> {
        let connection =
            Connection::connect_to_env().context("connecting to the Wayland compositor")?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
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
                state.outputs.push(Output::default());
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
        let base = match state.keymap.take() {
            Some((fd, size)) => Keymap::from_fd(fd, size as usize)?,
            None => Keymap::system_default()?,
        };

        let output = shared_output(&state.outputs, monitor);
        let (pointer, transform) = match output {
            Some(index) if pointers.version() >= 2 => (
                pointers.create_virtual_pointer_with_output(
                    Some(&seat),
                    Some(&outputs[index]),
                    &handle,
                    (),
                ),
                state.outputs[index].transform.unwrap_or(Transform::Normal),
            ),
            // Without an output the compositor maps absolute motion onto
            // its whole layout, which is the shared monitor only when
            // there is no other.
            _ if outputs.len() <= 1 => (
                pointers.create_virtual_pointer(Some(&seat), &handle, ()),
                Transform::Normal,
            ),
            _ => bail!("cannot tell which output the shared monitor is"),
        };
        let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());

        let spares = Spares::new();
        let active = Keymap::from_text(base.with_spares(spares.slots())?)?;
        let xkb = xkb::State::new(active.xkb());
        let mut input = Self {
            queue,
            state,
            pointer,
            keyboard,
            base,
            spares,
            active,
            xkb,
            sent: None,
            shift: BorrowedShift::default(),
            down: HashMap::new(),
            extent: monitor.size,
            transform,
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

    /// Give the virtual keyboard the user's keymap with the current spare
    /// keys, keeping the modifiers and the layout it is in.
    fn upload(&mut self) -> Result<()> {
        let text = self.base.with_spares(self.spares.slots())?;
        let active = Keymap::from_text(text.clone())?;
        let mut xkb = xkb::State::new(active.xkb());
        xkb.update_mask(
            self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
            0,
            0,
            self.xkb.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
        let fd = rustix::fs::memfd_create("skydive-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
        let mut file = std::fs::File::from(fd);
        file.write_all(text.as_bytes())?;
        file.write_all(&[0])?;
        self.keyboard.keymap(
            wl_keyboard::KeymapFormat::XkbV1 as u32,
            file.as_fd(),
            text.len() as u32 + 1,
        );
        self.active = active;
        self.xkb = xkb;
        self.sent = None;
        self.sync_modifiers();
        self.flush()
    }

    fn layout(&self) -> u32 {
        self.xkb.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE)
    }

    /// Tell the compositor the keyboard's modifiers and layout when they
    /// changed.
    fn sync_modifiers(&mut self) {
        let now = (
            self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.layout(),
        );
        if self.sent != Some(now) {
            self.keyboard.modifiers(now.0, now.1, now.2, now.3);
            self.sent = Some(now);
        }
    }

    fn set_layout(&mut self, layout: u32) {
        if self.layout() != layout {
            self.xkb.update_mask(
                self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
                self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
                self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
                0,
                0,
                layout,
            );
            self.sync_modifiers();
        }
    }

    fn raw_key(&mut self, code: u32, pressed: bool) {
        self.keyboard.key(self.time(), code, pressed as u32);
        self.xkb.update_key(
            xkb::Keycode::new(code + 8),
            if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            },
        );
        self.sync_modifiers();
    }

    /// The key for a keysym: in the layout the keyboard is in, else in
    /// another of the user's layouts, else on a spare key.
    fn locate(&self, keysym: Keysym) -> Option<KeyPos> {
        self.active
            .locate_in(keysym, self.layout())
            .or_else(|| self.active.locate(keysym))
    }

    /// Put characters no layout has on the spare keys.
    fn spare(&mut self, wanted: &[char]) -> Result<()> {
        if self.spares.assign(wanted) {
            self.upload()?;
        }
        Ok(())
    }
}

impl Input for WlrInput {
    fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let (u, v) = to_panel(
            self.transform,
            (
                x / self.video.0.max(1) as f64,
                y / self.video.1.max(1) as f64,
            ),
        );
        let (width, height) = if turns(self.transform) {
            (self.extent.1, self.extent.0)
        } else {
            self.extent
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
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        for (axis, value) in [
            (wl_pointer::Axis::HorizontalScroll, dx),
            (wl_pointer::Axis::VerticalScroll, dy),
        ] {
            if value != 0.0 {
                self.pointer.axis_discrete(
                    self.time(),
                    axis,
                    value,
                    (value / WHEEL_NOTCH).round() as i32,
                );
            }
        }
        self.pointer.frame();
        self.flush()
    }

    fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()> {
        let pos = if pressed {
            let pos = match self.locate(keysym) {
                Some(pos) => pos,
                None => {
                    let character = char::from_u32(xkb::keysym_to_utf32(keysym))
                        .filter(|character| *character != '\0')
                        .ok_or_else(|| {
                            anyhow!("{} is not on this keyboard", xkb::keysym_get_name(keysym))
                        })?;
                    self.spare(&[character])?;
                    self.locate(keysym)
                        .ok_or_else(|| anyhow!("the keymap did not take {character:?}"))?
                }
            };
            self.set_layout(pos.group);
            self.down.insert(keysym.raw(), pos);
            pos
        } else {
            match self.down.remove(&keysym.raw()) {
                Some(pos) => pos,
                None => return Ok(()),
            }
        };
        let shift = self.active.locate(Keysym::Shift_L).map(|pos| pos.code);
        for (code, pressed) in self.shift.events(pos, shift, pressed) {
            self.raw_key(code, pressed);
        }
        self.flush()
    }

    fn text(&mut self, text: &str) -> Result<()> {
        let characters: Vec<char> = text.chars().collect();
        for (index, character) in characters.iter().enumerate() {
            let keysym = keysym_for_char(*character);
            if self.locate(keysym).is_none() {
                // Everything the rest of the text needs and no layout has,
                // as far as the spare keys go: one keymap for all of it.
                let mut wanted = Vec::new();
                for character in &characters[index..] {
                    if !wanted.contains(character)
                        && self.base.locate(keysym_for_char(*character)).is_none()
                    {
                        wanted.push(*character);
                        if wanted.len() == SPARE_KEYS.len() {
                            break;
                        }
                    }
                }
                self.spare(&wanted)?;
            }
            self.key(keysym, true)?;
            self.key(keysym, false)?;
        }
        Ok(())
    }

    fn pump(&mut self, timeout: Duration) -> Result<()> {
        self.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut fds = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            let timeout = rustix::event::Timespec {
                tv_sec: timeout.as_secs() as i64,
                tv_nsec: timeout.subsec_nanos() as i64,
            };
            if rustix::event::poll(&mut fds, Some(&timeout))? > 0 {
                guard.read().context("the Wayland connection broke")?;
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .context("the compositor ended the virtual input")?;
        Ok(())
    }
}

impl Drop for WlrInput {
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
        // The first keymap is the user's; later ones may be the virtual
        // keyboard's own coming back.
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
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                output.position = (x, y);
                output.transform = transform.into_result().ok();
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => output.mode = (width, height),
            wl_output::Event::Scale { factor } => output.scale = factor,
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
        let output = &mut state.outputs[*index];
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.size = Some((width, height))
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
delegate_noop!(State: ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, position: (i32, i32), size: (i32, i32)) -> Output {
        Output {
            name: Some(name.into()),
            position,
            size: Some(size),
            mode: size,
            scale: 1,
            transform: None,
        }
    }

    #[test]
    fn a_turned_output_takes_the_pointer_in_its_own_space() {
        // The top left of the picture, on a panel turned a quarter: its
        // bottom left corner.
        assert_eq!(to_panel(Transform::_90, (0.0, 0.0)), (0.0, 1.0));
        assert_eq!(to_panel(Transform::_270, (0.0, 0.0)), (1.0, 0.0));
        assert_eq!(to_panel(Transform::Flipped180, (0.25, 0.1)), (0.25, 0.9));
        assert_eq!(to_panel(Transform::Normal, (0.25, 0.1)), (0.25, 0.1));
        let turned = Output {
            mode: (2560, 1440),
            scale: 1,
            transform: Some(Transform::_90),
            ..Default::default()
        };
        assert_eq!(turned.logical_size(), (1440, 2560));
    }

    #[test]
    fn the_shared_output_is_found_by_name_then_place_then_size() {
        let outputs = [
            output("DP-1", (0, 0), (2560, 1440)),
            output("DP-2", (2560, 0), (2560, 1440)),
            output("HDMI-A-1", (5120, 0), (1920, 1080)),
        ];
        let monitor = |mapping_id: Option<&str>, position, size| Monitor {
            size,
            position,
            mapping_id: mapping_id.map(str::to_string),
        };
        assert_eq!(
            shared_output(&outputs, &monitor(Some("DP-2"), None, (2560, 1440))),
            Some(1)
        );
        assert_eq!(
            shared_output(&outputs, &monitor(None, Some((2560, 0)), (2560, 1440))),
            Some(1)
        );
        assert_eq!(
            shared_output(&outputs, &monitor(None, None, (1920, 1080))),
            Some(2)
        );
        // Two outputs of that size and nothing else to tell them apart.
        assert_eq!(
            shared_output(&outputs, &monitor(None, None, (2560, 1440))),
            None
        );
        assert_eq!(
            shared_output(&outputs[..1], &monitor(None, None, (1280, 720))),
            Some(0)
        );
    }
}
