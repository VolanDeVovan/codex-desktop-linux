//! Wayland side of the helper: screen capture through wlr-screencopy and
//! input through wlr-virtual-pointer and zwp-virtual-keyboard.
//!
//! Each part owns its own connection, so capture and input can run on
//! separate threads without sharing an event queue.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsFd;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use memmap2::MmapMut;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

fn memfd(name: &str, size: usize) -> Result<File> {
    let fd = rustix::fs::memfd_create(name, rustix::fs::MemfdFlags::CLOEXEC)?;
    let file = File::from(fd);
    file.set_len(size as u64)?;
    Ok(file)
}

// ---------------------------------------------------------------------------
// Capture

/// One captured frame in shared memory layout.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// GStreamer raw video format name for these bytes.
    pub gst_format: &'static str,
    pub data: Vec<u8>,
}

#[derive(Default)]
struct CaptureState {
    buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    buffer_done: bool,
    ready: bool,
    failed: bool,
    y_invert: bool,
}

pub struct Capturer {
    queue: EventQueue<CaptureState>,
    state: CaptureState,
    qh: QueueHandle<CaptureState>,
    manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    shm: wl_shm::WlShm,
    output: wl_output::WlOutput,
    manager_version: u32,
    pool: Option<ShmBuffer>,
}

struct ShmBuffer {
    _file: File,
    map: MmapMut,
    _pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    key: (wl_shm::Format, u32, u32, u32),
}

impl Capturer {
    /// Capture the first output of the compositor in `WAYLAND_DISPLAY`.
    pub fn connect() -> Result<Self> {
        let conn = Connection::connect_to_env().context("connecting to Wayland")?;
        let (globals, mut queue) = registry_queue_init::<CaptureState>(&conn)?;
        let qh = queue.handle();
        let manager_version = globals
            .contents()
            .with_list(|list| {
                list.iter()
                    .find(|g| g.interface == "zwlr_screencopy_manager_v1")
                    .map(|g| g.version)
            })
            .ok_or_else(|| anyhow!("compositor has no wlr-screencopy"))?
            .min(3);
        let manager = globals.bind(&qh, manager_version..=manager_version, ())?;
        let shm = globals.bind(&qh, 1..=1, ())?;
        let output = globals.bind(&qh, 1..=4, ())?;
        let mut state = CaptureState::default();
        queue.roundtrip(&mut state)?;
        Ok(Self {
            queue,
            state,
            qh,
            manager,
            shm,
            output,
            manager_version,
            pool: None,
        })
    }

    pub fn capture(&mut self) -> Result<Frame> {
        self.state = CaptureState::default();
        let frame = self.manager.capture_output(1, &self.output, &self.qh, ());
        // Wait for the buffer description (and buffer_done on v3).
        while self.state.buffer.is_none()
            || (self.manager_version >= 3 && !self.state.buffer_done)
        {
            if self.state.failed {
                frame.destroy();
                bail!("screencopy failed before the buffer was known");
            }
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        let key = self.state.buffer.unwrap();
        let (format, width, height, stride) = key;
        if self.pool.as_ref().map(|p| p.key) != Some(key) {
            let size = (stride * height) as usize;
            let file = memfd("skydive-capture", size)?;
            let map = unsafe { MmapMut::map_mut(&file)? };
            let pool = self.shm.create_pool(file.as_fd(), size as i32, &self.qh, ());
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride as i32,
                format,
                &self.qh,
                (),
            );
            self.pool = Some(ShmBuffer {
                _file: file,
                map,
                _pool: pool,
                buffer,
                key,
            });
        }
        let pool = self.pool.as_ref().unwrap();
        frame.copy(&pool.buffer);
        while !self.state.ready {
            if self.state.failed {
                frame.destroy();
                bail!("screencopy failed");
            }
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        frame.destroy();
        let gst_format = match format {
            wl_shm::Format::Xrgb8888 => "BGRx",
            wl_shm::Format::Argb8888 => "BGRA",
            wl_shm::Format::Xbgr8888 => "RGBx",
            wl_shm::Format::Abgr8888 => "RGBA",
            other => bail!("unsupported screencopy format {other:?}"),
        };
        let mut data = pool.map.to_vec();
        if self.state.y_invert {
            let row = stride as usize;
            let rows: Vec<Vec<u8>> = data.chunks(row).map(<[u8]>::to_vec).collect();
            data = rows.into_iter().rev().flatten().collect();
        }
        Ok(Frame {
            width,
            height,
            stride,
            gst_format,
            data,
        })
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for CaptureState {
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

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        match event {
            Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => state.buffer = Some((format, width, height, stride)),
            Event::BufferDone => state.buffer_done = true,
            Event::Flags {
                flags: WEnum::Value(flags),
            } => {
                state.y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            Event::Ready { .. } => state.ready = true,
            Event::Failed => state.failed = true,
            _ => {}
        }
    }
}

delegate_noop!(CaptureState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore wl_buffer::WlBuffer);
delegate_noop!(CaptureState: ignore wl_output::WlOutput);

// ---------------------------------------------------------------------------
// Input

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Modifier masks in the order the "complete" xkb types define them.
const MOD_SHIFT: u32 = 1;
const MOD_CONTROL: u32 = 4;
const MOD_ALT: u32 = 8;
const MOD_SUPER: u32 = 64;

/// The model's key names (Windows profile) and their X keysyms.
const NAMED_KEYS: &[(&str, &str)] = &[
    ("ctrl", "Control_L"),
    ("alt", "Alt_L"),
    ("shift", "Shift_L"),
    ("win", "Super_L"),
    ("cmd", "Super_L"),
    ("enter", "Return"),
    ("return", "Return"),
    ("escape", "Escape"),
    ("esc", "Escape"),
    ("tab", "Tab"),
    ("backspace", "BackSpace"),
    ("delete", "Delete"),
    ("home", "Home"),
    ("end", "End"),
    ("pageup", "Prior"),
    ("pagedown", "Next"),
    ("left", "Left"),
    ("right", "Right"),
    ("up", "Up"),
    ("down", "Down"),
    ("space", "space"),
];

fn modifier_of(keysym: &str) -> u32 {
    match keysym {
        "Control_L" => MOD_CONTROL,
        "Alt_L" => MOD_ALT,
        "Shift_L" => MOD_SHIFT,
        "Super_L" => MOD_SUPER,
        _ => 0,
    }
}

/// Keysym name for a key the model names, or for a single character.
pub fn keysym_for_key(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if let Some((_, sym)) = NAMED_KEYS.iter().find(|(n, _)| *n == lower) {
        return Some((*sym).to_string());
    }
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        if (1..=24).contains(&n) {
            return Some(format!("F{n}"));
        }
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(keysym_for_char(c)),
        _ => None,
    }
}

pub fn keysym_for_char(c: char) -> String {
    match c {
        '\n' => "Return".into(),
        '\t' => "Tab".into(),
        ' ' => "space".into(),
        c => format!("U{:04X}", c as u32),
    }
}

#[derive(Default)]
struct InputState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for InputState {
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

delegate_noop!(InputState: ignore wl_seat::WlSeat);
delegate_noop!(InputState: ignore wl_output::WlOutput);
delegate_noop!(InputState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(InputState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(InputState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(InputState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

pub struct Input {
    conn: Connection,
    queue: EventQueue<InputState>,
    state: InputState,
    pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    start: Instant,
    /// Coordinate space of the model: the size of the video it sees.
    extent: (u32, u32),
    position: (f64, f64),
    keysyms: Vec<String>,
    keycodes: HashMap<String, u32>,
    held_keys: Vec<u32>,
    held_buttons: Vec<u32>,
    modifiers: u32,
}

impl Input {
    pub fn connect(extent: (u32, u32)) -> Result<Self> {
        let conn = Connection::connect_to_env().context("connecting to Wayland")?;
        let (globals, mut queue) = registry_queue_init::<InputState>(&conn)?;
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ())?;
        let output: wl_output::WlOutput = globals.bind(&qh, 1..=4, ())?;
        let pointer_manager: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 2..=2, ())
            .context("compositor has no wlr-virtual-pointer v2")?;
        let keyboard_manager: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 =
            globals
                .bind(&qh, 1..=1, ())
                .context("compositor has no virtual-keyboard")?;
        let pointer =
            pointer_manager.create_virtual_pointer_with_output(Some(&seat), Some(&output), &qh, ());
        let keyboard = keyboard_manager.create_virtual_keyboard(&seat, &qh, ());
        let mut state = InputState;
        queue.roundtrip(&mut state)?;
        let mut input = Self {
            conn,
            queue,
            state,
            pointer,
            keyboard,
            start: Instant::now(),
            extent,
            position: (extent.0 as f64 / 2.0, extent.1 as f64 / 2.0),
            keysyms: Vec::new(),
            keycodes: HashMap::new(),
            held_keys: Vec::new(),
            held_buttons: Vec::new(),
            modifiers: 0,
        };
        let named: Vec<String> = NAMED_KEYS.iter().map(|(_, s)| s.to_string()).collect();
        for sym in named {
            input.intern(&sym);
        }
        input.upload_keymap()?;
        Ok(input)
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn flush(&mut self) -> Result<()> {
        self.conn.flush()?;
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    /// Index of a keysym in the keymap, adding it if new. Returns whether the
    /// keymap changed.
    fn intern(&mut self, keysym: &str) -> bool {
        if self.keycodes.contains_key(keysym) {
            return false;
        }
        if self.keysyms.len() >= 240 {
            // Keep the named keys, drop typed characters.
            self.keysyms.truncate(NAMED_KEYS.len());
            self.keycodes.retain(|_, code| (*code as usize) < NAMED_KEYS.len());
        }
        self.keycodes
            .insert(keysym.to_string(), self.keysyms.len() as u32);
        self.keysyms.push(keysym.to_string());
        true
    }

    fn upload_keymap(&mut self) -> Result<()> {
        let mut keycodes = String::new();
        let mut symbols = String::new();
        let mut modmap = String::new();
        for (index, sym) in self.keysyms.iter().enumerate() {
            let code = index + 9;
            keycodes.push_str(&format!("    <I{code}> = {code};\n"));
            symbols.push_str(&format!("    key <I{code}> {{ [ {sym} ] }};\n"));
            let group = match sym.as_str() {
                "Control_L" => Some("Control"),
                "Alt_L" => Some("Mod1"),
                "Shift_L" => Some("Shift"),
                "Super_L" => Some("Mod4"),
                _ => None,
            };
            if let Some(group) = group {
                modmap.push_str(&format!("    modifier_map {group} {{ <I{code}> }};\n"));
            }
        }
        let keymap = format!(
            "xkb_keymap {{\n  xkb_keycodes \"skydive\" {{\n    minimum = 8;\n    maximum = 255;\n{keycodes}  }};\n  xkb_types \"skydive\" {{ include \"complete\" }};\n  xkb_compatibility \"skydive\" {{ include \"complete\" }};\n  xkb_symbols \"skydive\" {{\n{symbols}{modmap}  }};\n}};\n"
        );
        let mut bytes = keymap.into_bytes();
        bytes.push(0);
        let file = memfd("skydive-keymap", bytes.len())?;
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        map.copy_from_slice(&bytes);
        self.keyboard
            .keymap(1 /* XKB_V1 */, file.as_fd(), bytes.len() as u32);
        self.flush()
    }

    fn keycode(&mut self, keysym: &str) -> Result<u32> {
        if self.intern(keysym) {
            self.upload_keymap()?;
        }
        Ok(self.keycodes[keysym] + 1) // evdev code = xkb code - 8
    }

    fn key(&mut self, keysym: &str, pressed: bool) -> Result<()> {
        let code = self.keycode(keysym)?;
        let time = self.time();
        self.keyboard.key(time, code, if pressed { 1 } else { 0 });
        let modifier = modifier_of(keysym);
        if modifier != 0 {
            if pressed {
                self.modifiers |= modifier;
            } else {
                self.modifiers &= !modifier;
            }
            self.keyboard.modifiers(self.modifiers, 0, 0, 0);
        }
        self.flush()
    }

    /// Press and release one key (named or a single character).
    pub fn press(&mut self, keysym: &str) -> Result<()> {
        self.key(keysym, true)?;
        self.key(keysym, false)
    }

    /// Hold a key until `release_all`.
    pub fn hold(&mut self, keysym: &str) -> Result<()> {
        let code = self.keycode(keysym)?;
        if !self.held_keys.contains(&code) {
            self.key(keysym, true)?;
            self.held_keys.push(code);
        }
        Ok(())
    }

    pub fn type_text(&mut self, text: &str) -> Result<()> {
        for c in text.chars() {
            self.press(&keysym_for_char(c))?;
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        Ok(())
    }

    fn button_code(name: &str) -> u32 {
        match name {
            "right" => BTN_RIGHT,
            "middle" => BTN_MIDDLE,
            _ => BTN_LEFT,
        }
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let x = x.clamp(0.0, self.extent.0 as f64 - 1.0);
        let y = y.clamp(0.0, self.extent.1 as f64 - 1.0);
        // While a button is held, glide so drags register in between.
        let steps = if self.held_buttons.is_empty() { 1 } else { 12 };
        let (x0, y0) = self.position;
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let (px, py) = (x0 + (x - x0) * t, y0 + (y - y0) * t);
            let time = self.time();
            self.pointer.motion_absolute(
                time,
                px.round() as u32,
                py.round() as u32,
                self.extent.0,
                self.extent.1,
            );
            self.pointer.frame();
            self.flush()?;
            if steps > 1 {
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
        }
        self.position = (x, y);
        Ok(())
    }

    pub fn position(&self) -> (f64, f64) {
        self.position
    }

    pub fn click(&mut self, button: &str, count: u32) -> Result<()> {
        let code = Self::button_code(button);
        for _ in 0..count.max(1) {
            let time = self.time();
            self.pointer.button(time, code, wayland_client::protocol::wl_pointer::ButtonState::Pressed);
            self.pointer.frame();
            self.flush()?;
            std::thread::sleep(std::time::Duration::from_millis(30));
            let time = self.time();
            self.pointer.button(time, code, wayland_client::protocol::wl_pointer::ButtonState::Released);
            self.pointer.frame();
            self.flush()?;
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
        Ok(())
    }

    /// Press a mouse button and keep it down (start of a drag).
    pub fn button_down(&mut self, button: &str) -> Result<()> {
        let code = Self::button_code(button);
        if !self.held_buttons.contains(&code) {
            let time = self.time();
            self.pointer.button(time, code, wayland_client::protocol::wl_pointer::ButtonState::Pressed);
            self.pointer.frame();
            self.held_buttons.push(code);
            self.flush()?;
        }
        Ok(())
    }

    pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        use wayland_client::protocol::wl_pointer::Axis;
        let time = self.time();
        if dy != 0.0 {
            self.pointer.axis(time, Axis::VerticalScroll, dy);
        }
        if dx != 0.0 {
            self.pointer.axis(time, Axis::HorizontalScroll, dx);
        }
        self.pointer.frame();
        self.flush()
    }

    /// Release every held key and button.
    pub fn release_all(&mut self) -> Result<()> {
        for code in std::mem::take(&mut self.held_buttons) {
            let time = self.time();
            self.pointer.button(time, code, wayland_client::protocol::wl_pointer::ButtonState::Released);
            self.pointer.frame();
        }
        let held = std::mem::take(&mut self.held_keys);
        for code in held.into_iter().rev() {
            let sym = self.keysyms[(code - 1) as usize].clone();
            self.key(&sym, false)?;
        }
        self.flush()
    }

    /// Names of modifiers currently held, for `held_modifiers`.
    pub fn held_modifiers(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for (mask, name) in [
            (MOD_CONTROL, "ctrl"),
            (MOD_ALT, "alt"),
            (MOD_SHIFT, "shift"),
            (MOD_SUPER, "win"),
        ] {
            if self.modifiers & mask != 0 {
                out.push(name);
            }
        }
        out
    }
}
