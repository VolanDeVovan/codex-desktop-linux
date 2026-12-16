//! The replay harness's test client: one fullscreen window on a stand's
//! monitor that keeps the screen busy and writes down, as JSON lines on
//! stdout, everything the seat gives it: where the pointer is (in the
//! monitor's logical pixels, which are the hands' display points), its
//! buttons and wheel, and the keys and text it receives. Not part of the
//! product.
//!
//!     skydive-probe [OUTPUT] [--still] [--ime]
//!
//! OUTPUT names the monitor to fill (the shared one); without it the
//! compositor picks. `--still` draws once and stops: a still screen, where
//! the stream sends a frame only now and then. Otherwise a square moves
//! every frame, so frames flow while the hands work, as on a busy desktop.
//! `--ime` asks for text through text-input-v3 as well (the route's input
//! method then types into it; without it the keyboard does).
//!
//! Lines: `{"t":UNIX_MS,"ev":"ready","w":..,"h":..,"output":..}`,
//! `motion` (x, y), `button` (button, down, x, y), `axis` (axis, value),
//! `key` (sym, utf8, down, mods), `commit` (text, from text-input-v3),
//! `enter`/`leave` (pointer or keyboard).

use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};

use anyhow::{Context, Result, bail};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use rustix::io::pwrite;
use serde_json::{Value, json};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry,
    wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use xkbcommon::xkb;

fn now_ms() -> u64 {
    skydive::clock::unix_ms_now()
}

fn say(mut line: Value) {
    line["t"] = json!(now_ms());
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// A shared-memory frame the size of the window.
struct Frame {
    buffer: wl_buffer::WlBuffer,
    file: OwnedFd,
    width: i32,
    busy: bool,
    /// The tick whose square it shows.
    drawn: Option<u32>,
}

#[derive(Default)]
struct Probe {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    text_inputs: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
    surface: Option<wl_surface::WlSurface>,
    cursor: Option<wl_surface::WlSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    size: (i32, i32),
    configured: bool,
    frames: Vec<Frame>,
    tick: u32,
    /// A frame is due and waits for a buffer.
    waiting: bool,
    still: bool,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    at: (f64, f64),
    xkb: Option<(xkb::Keymap, xkb::State)>,
    mods: u32,
    output_name: Option<String>,
    closed: bool,
}

const SQUARE: i32 = 96;
const BACKGROUND: u32 = 0xff20_3040;

fn shm_buffer(
    shm: &wl_shm::WlShm,
    (width, height): (i32, i32),
    qh: &QueueHandle<Probe>,
    fill: u32,
) -> Result<(wl_buffer::WlBuffer, OwnedFd)> {
    let stride = width * 4;
    let len = (stride * height) as usize;
    let fd: OwnedFd = memfd_create("skydive-probe", MemfdFlags::CLOEXEC)?;
    ftruncate(&fd, len as u64)?;
    let row: Vec<u8> = fill.to_le_bytes().repeat(width as usize);
    for y in 0..height {
        pwrite(&fd, &row, (y * stride) as u64)?;
    }
    let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok((buffer, fd))
}

impl Probe {
    /// Draw the next frame: the background once, then a square that moves
    /// along a line, damaging only where it was and is.
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let (Some(surface), Some(shm)) = (self.surface.clone(), self.shm.clone()) else {
            return Ok(());
        };
        let (width, height) = self.size;
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        if self.frames.is_empty() {
            for _ in 0..2 {
                let (buffer, file) = shm_buffer(&shm, self.size, qh, BACKGROUND)?;
                self.frames.push(Frame {
                    buffer,
                    file,
                    width,
                    busy: false,
                    drawn: None,
                });
            }
        }
        let Some(index) = self.frames.iter().position(|frame| !frame.busy) else {
            // Both are with the compositor: the next release draws.
            self.waiting = true;
            return Ok(());
        };
        self.waiting = false;
        let span = (width - SQUARE).max(1);
        let place = |tick: u32| -> (i32, i32) {
            let x = (tick as i32 * 7) % span;
            (x, (height - SQUARE) / 2)
        };
        let tick = self.tick;
        let frame = &mut self.frames[index];
        // Clear the square this buffer showed last and draw this tick's.
        let paint = |frame: &Frame, at: (i32, i32), colour: u32| -> Result<()> {
            let (x0, x1) = (at.0.max(0), (at.0 + SQUARE).min(width));
            if x1 <= x0 {
                return Ok(());
            }
            let row: Vec<u8> = colour.to_le_bytes().repeat((x1 - x0) as usize);
            for y in at.1.max(0)..(at.1 + SQUARE).min(height) {
                pwrite(&frame.file, &row, ((y * frame.width + x0) * 4) as u64)?;
            }
            Ok(())
        };
        let before = frame.drawn.map(place);
        if let Some(at) = before {
            paint(frame, at, BACKGROUND)?;
        }
        paint(
            frame,
            place(tick),
            0xff00_0000 | ((tick * 40) & 0xff) << 16 | 0xc0 << 8 | 0x40,
        )?;
        frame.drawn = Some(tick);
        frame.busy = true;
        surface.attach(Some(&frame.buffer), 0, 0);
        match before {
            None => surface.damage_buffer(0, 0, width, height),
            Some((x, y)) => {
                surface.damage_buffer(x, y, SQUARE, SQUARE);
                let (x, y) = place(tick);
                surface.damage_buffer(x, y, SQUARE, SQUARE);
            }
        }
        if !self.still {
            surface.frame(qh, ());
        }
        surface.commit();
        self.tick = self.tick.wrapping_add(1);
        Ok(())
    }

    /// A small square pointer of the probe's own: a client that sets none
    /// may have no pointer drawn, and a stream no pointer reported.
    fn cursor(&mut self, qh: &QueueHandle<Self>) -> Result<wl_surface::WlSurface> {
        if let Some(cursor) = &self.cursor {
            return Ok(cursor.clone());
        }
        let (Some(compositor), Some(shm)) = (&self.compositor, &self.shm) else {
            bail!("no compositor");
        };
        let surface = compositor.create_surface(qh, ());
        let (buffer, file) = shm_buffer(shm, (16, 16), qh, 0)?;
        for y in 0..16i32 {
            let row: Vec<u8> = (0..16i32)
                .flat_map(|x| if x + y < 16 { 0xffff_ffffu32 } else { 0 }.to_le_bytes())
                .collect();
            pwrite(&file, &row, (y * 64) as u64)?;
        }
        std::mem::forget(file);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 16, 16);
        surface.commit();
        self.cursor = Some(surface.clone());
        Ok(surface)
    }
}

fn main() -> Result<()> {
    let mut output_name = None;
    let mut still = false;
    let mut ime = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--still" => still = true,
            "--ime" => ime = true,
            name if !name.starts_with('-') => output_name = Some(name.to_string()),
            _ => bail!("usage: skydive-probe [OUTPUT] [--still] [--ime]"),
        }
    }
    let connection = Connection::connect_to_env().context("no Wayland display")?;
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut probe = Probe {
        still,
        output_name: output_name.clone(),
        ..Probe::default()
    };
    // Globals, then the outputs' names.
    queue.roundtrip(&mut probe)?;
    queue.roundtrip(&mut probe)?;
    let (Some(compositor), Some(wm)) = (probe.compositor.clone(), probe.wm.clone()) else {
        bail!("the compositor lacks wl_compositor or xdg_wm_base");
    };
    let output = match &output_name {
        Some(name) => Some(
            probe
                .outputs
                .iter()
                .find(|(_, seen)| seen.as_deref() == Some(name))
                .map(|(output, _)| output.clone())
                .with_context(|| format!("no output {name}"))?,
        ),
        None => None,
    };
    let surface = compositor.create_surface(&qh, ());
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title("skydive-probe".into());
    toplevel.set_app_id("skydive-probe".into());
    toplevel.set_fullscreen(output.as_ref());
    surface.commit();
    probe.surface = Some(surface);
    probe.toplevel = Some(toplevel);
    // The pointer and keyboard come with the seat's capabilities, which a
    // stand without devices gains only when the hands make theirs.
    if ime && let (Some(seat), Some(manager)) = (&probe.seat, &probe.text_inputs) {
        probe.text_input = Some(manager.get_text_input(seat, &qh, ()));
    }
    while !probe.closed {
        queue.blocking_dispatch(&mut probe)?;
    }
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        probe: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" => {
                probe.compositor = Some(registry.bind(name, version.min(4), qh, ()));
            }
            "wl_shm" => probe.shm = Some(registry.bind(name, 1, qh, ())),
            "xdg_wm_base" => probe.wm = Some(registry.bind(name, 1, qh, ())),
            "wl_seat" if probe.seat.is_none() => {
                probe.seat = Some(registry.bind(name, version.min(5), qh, ()));
            }
            "wl_output" if version >= 4 => {
                let index = probe.outputs.len();
                let output = registry.bind(name, 4, qh, index);
                probe.outputs.push((output, None));
            }
            "zwp_text_input_manager_v3" => {
                probe.text_inputs = Some(registry.bind(name, 1, qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            probe.outputs[*index].1 = Some(name);
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Probe {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Probe {
    fn event(
        probe: &mut Self,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            let fresh = !probe.configured;
            probe.configured = true;
            if fresh {
                say(json!({"ev":"ready","w":probe.size.0,"h":probe.size.1,
                    "output":probe.output_name}));
                if let Err(err) = probe.draw(qh) {
                    eprintln!("skydive-probe: {err:#}");
                    probe.closed = true;
                }
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                if probe.configured && (width, height) != probe.size {
                    // A new size: new frames.
                    probe.frames.clear();
                    probe.tick = 0;
                    say(json!({"ev":"resized","w":width,"h":height}));
                }
                probe.size = (width, height);
            }
            xdg_toplevel::Event::Configure { .. } if probe.size == (0, 0) => {
                probe.size = (1280, 720);
            }
            xdg_toplevel::Event::Close => probe.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Err(err) = probe.draw(qh)
        {
            eprintln!("skydive-probe: {err:#}");
            probe.closed = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Probe {
    fn event(
        probe: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(frame) = probe
                .frames
                .iter_mut()
                .find(|frame| &frame.buffer == buffer)
        {
            frame.busy = false;
            if probe.waiting
                && let Err(err) = probe.draw(qh)
            {
                eprintln!("skydive-probe: {err:#}");
                probe.closed = true;
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    fn event(
        probe: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        let pointer = capabilities.contains(wl_seat::Capability::Pointer);
        match (&probe.pointer, pointer) {
            (None, true) => probe.pointer = Some(seat.get_pointer(qh, ())),
            (Some(old), false) => {
                old.release();
                probe.pointer = None;
            }
            _ => {}
        }
        let keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
        match (&probe.keyboard, keyboard) {
            (None, true) => probe.keyboard = Some(seat.get_keyboard(qh, ())),
            (Some(old), false) => {
                old.release();
                probe.keyboard = None;
            }
            _ => {}
        }
        say(json!({"ev":"seat","pointer":pointer,"keyboard":keyboard}));
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Probe {
    fn event(
        probe: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                if let Ok(cursor) = probe.cursor(qh) {
                    pointer.set_cursor(serial, Some(&cursor), 0, 0);
                }
                probe.at = (surface_x, surface_y);
                say(json!({"ev":"enter","of":"pointer","x":surface_x,"y":surface_y}));
            }
            wl_pointer::Event::Leave { .. } => say(json!({"ev":"leave","of":"pointer"})),
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                probe.at = (surface_x, surface_y);
                say(json!({"ev":"motion","x":surface_x,"y":surface_y}));
            }
            wl_pointer::Event::Button { button, state, .. } => say(json!({
                "ev":"button","button":button,
                "down": matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed)),
                "x":probe.at.0,"y":probe.at.1,
            })),
            wl_pointer::Event::Axis { axis, value, .. } => say(json!({
                "ev":"axis","axis": match axis {
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => "x",
                    _ => "y",
                },
                "value":value,
            })),
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                // SAFETY: the compositor's keymap file of that size.
                let keymap = unsafe {
                    xkb::Keymap::new_from_fd(
                        &context,
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                };
                if let Ok(Some(keymap)) = keymap {
                    let state = xkb::State::new(&keymap);
                    probe.xkb = Some((keymap, state));
                }
            }
            wl_keyboard::Event::Enter { .. } => {
                say(json!({"ev":"enter","of":"keyboard"}));
                if let Some(text_input) = &probe.text_input {
                    text_input.enable();
                    text_input.set_content_type(
                        zwp_text_input_v3::ContentHint::None,
                        zwp_text_input_v3::ContentPurpose::Normal,
                    );
                    text_input.commit();
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                say(json!({"ev":"leave","of":"keyboard"}));
                if let Some(text_input) = &probe.text_input {
                    text_input.disable();
                    text_input.commit();
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                probe.mods = mods_depressed | mods_latched;
                if let Some((_, state)) = &mut probe.xkb {
                    state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                }
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                let down = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                let (sym, utf8) = match &probe.xkb {
                    Some((_, xkb_state)) => {
                        let code = xkb::Keycode::new(key + 8);
                        (
                            xkb::keysym_get_name(xkb_state.key_get_one_sym(code)),
                            xkb_state.key_get_utf8(code),
                        )
                    }
                    None => (String::new(), String::new()),
                };
                say(
                    json!({"ev":"key","code":key,"sym":sym,"utf8":utf8,"down":down,
                    "mods":probe.mods}),
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for Probe {
    fn event(
        _: &mut Self,
        _: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_text_input_v3::Event::CommitString { text: Some(text) } = event {
            say(json!({"ev":"commit","text":text}));
        }
    }
}

delegate_noop!(Probe: ignore wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore wl_surface::WlSurface);
delegate_noop!(Probe: ignore wl_shm::WlShm);
delegate_noop!(Probe: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);
