//! Input through libei (the socket the RemoteDesktop portal hands out).
//!
//! The compositor owns the keymap: characters are found in it by keysym
//! (base or shift level). The model's coordinates are in the video space
//! (`extent`) and get mapped onto the absolute-pointer region.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use reis::{PendingRequestResult, ei};
use xkbcommon::xkb;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

const INTERFACES: &[(&str, u32)] = &[
    ("ei_callback", 1),
    ("ei_connection", 1),
    ("ei_seat", 1),
    ("ei_device", 1),
    ("ei_pingpong", 1),
    ("ei_keyboard", 1),
    ("ei_pointer_absolute", 1),
    ("ei_button", 1),
    ("ei_scroll", 1),
];

#[derive(Default)]
struct DeviceData {
    interfaces: HashMap<String, reis::Object>,
    region: Option<(f32, f32, f32, f32)>,
    done: bool,
    resumed: bool,
    emulating: bool,
}

impl DeviceData {
    fn interface<T: reis::Interface>(&self) -> Option<T> {
        self.interfaces.get(T::NAME)?.clone().downcast()
    }
}

/// A key the model can press: keycode (evdev) and whether shift is needed.
#[derive(Clone, Copy)]
struct KeyPos {
    code: u32,
    shift: bool,
}

pub struct EiInput {
    context: ei::Context,
    _socket: UnixStream,
    serial: u32,
    sequence: u32,
    start: Instant,
    seats: HashMap<ei::Seat, HashMap<String, u64>>,
    devices: HashMap<ei::Device, DeviceData>,
    keymap: Option<xkb::Keymap>,
    key_cache: HashMap<u32, Option<KeyPos>>,
    extent: (u32, u32),
    position: (f64, f64),
    held_keys: Vec<(u32, &'static str)>,
    held_buttons: Vec<u32>,
}

fn keysym_name(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => "Control_L",
        "alt" => "Alt_L",
        "shift" => "Shift_L",
        "win" | "super" | "cmd" | "meta" => "Super_L",
        "enter" | "return" => "Return",
        "escape" | "esc" => "Escape",
        "tab" => "Tab",
        "backspace" => "BackSpace",
        "delete" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pageup" => "Prior",
        "pagedown" => "Next",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "space" => "space",
        _ => return None,
    })
}

/// `held_modifiers` names. The server takes the macOS names on every
/// platform profile ("alt" and "win" are rejected), so Alt is `option` and
/// Super is `cmd`.
fn modifier_name(keysym: xkb::Keysym) -> Option<&'static str> {
    match keysym {
        xkb::Keysym::Control_L | xkb::Keysym::Control_R => Some("ctrl"),
        xkb::Keysym::Alt_L | xkb::Keysym::Alt_R => Some("option"),
        xkb::Keysym::Shift_L | xkb::Keysym::Shift_R => Some("shift"),
        xkb::Keysym::Super_L | xkb::Keysym::Super_R => Some("cmd"),
        _ => None,
    }
}

/// Keysym for a key name from the model ("ctrl", "f5", "a").
pub fn keysym_for_key(name: &str) -> Option<xkb::Keysym> {
    if let Some(sym) = keysym_name(name) {
        return Some(xkb::keysym_from_name(sym, xkb::KEYSYM_NO_FLAGS));
    }
    let lower = name.to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        if (1..=24).contains(&n) {
            return Some(xkb::keysym_from_name(
                &format!("F{n}"),
                xkb::KEYSYM_NO_FLAGS,
            ));
        }
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(keysym_for_char(c)),
        _ => None,
    }
}

pub fn keysym_for_char(c: char) -> xkb::Keysym {
    match c {
        '\n' => xkb::Keysym::Return,
        '\t' => xkb::Keysym::Tab,
        c => xkb::Keysym::from_char(c),
    }
}

impl EiInput {
    /// Connect and wait until pointer, buttons and keyboard can be emulated.
    pub fn connect(fd: OwnedFd, extent: (u32, u32)) -> Result<Self> {
        let socket = UnixStream::from(fd);
        let context = ei::Context::new(socket.try_clone()?)?;
        let _ = context.handshake();
        context.flush()?;
        let mut input = Self {
            context,
            _socket: socket,
            serial: 0,
            sequence: 0,
            start: Instant::now(),
            seats: HashMap::new(),
            devices: HashMap::new(),
            keymap: None,
            key_cache: HashMap::new(),
            extent,
            position: (extent.0 as f64 / 2.0, extent.1 as f64 / 2.0),
            held_keys: Vec::new(),
            held_buttons: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !input.ready() {
            if Instant::now() > deadline {
                bail!("libei devices did not become ready");
            }
            input.pump(Duration::from_millis(50))?;
        }
        Ok(input)
    }

    fn ready(&self) -> bool {
        self.find::<ei::PointerAbsolute>().is_some()
            && self.find::<ei::Button>().is_some()
            && self.find::<ei::Keyboard>().is_some()
            && self.keymap.is_some()
    }

    /// The emulating device that offers interface `T`.
    fn find<T: reis::Interface>(&self) -> Option<(ei::Device, T)> {
        self.devices.iter().find_map(|(device, data)| {
            if !data.emulating {
                return None;
            }
            data.interface::<T>().map(|i| (device.clone(), i))
        })
    }

    /// Read and handle server events for up to `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<()> {
        let mut fds = [rustix::event::PollFd::new(
            &self._socket,
            rustix::event::PollFlags::IN,
        )];
        let ts = rustix::event::Timespec {
            tv_sec: timeout.as_secs() as i64,
            tv_nsec: timeout.subsec_nanos() as i64,
        };
        let ready = rustix::event::poll(&mut fds, Some(&ts))?;
        if ready > 0 {
            if self.context.read()? == 0 {
                bail!("libei connection closed");
            }
        }
        while let Some(result) = self.context.pending_event() {
            match result {
                PendingRequestResult::Request(event) => self.handle(event),
                PendingRequestResult::ParseError(msg) => bail!("libei parse error: {msg}"),
                PendingRequestResult::InvalidObject(_) => {}
            }
        }
        self.context.flush()?;
        Ok(())
    }

    fn handle(&mut self, event: ei::Event) {
        match event {
            ei::Event::Handshake(handshake, request) => match request {
                ei::handshake::Event::HandshakeVersion { .. } => {
                    handshake.handshake_version(1);
                    handshake.name("codex-skydive-linux");
                    handshake.context_type(ei::handshake::ContextType::Sender);
                    for (interface, version) in INTERFACES {
                        handshake.interface_version(interface, *version);
                    }
                    handshake.finish();
                }
                ei::handshake::Event::Connection { serial, .. } => self.serial = serial,
                _ => {}
            },
            ei::Event::Connection(_, request) => match request {
                ei::connection::Event::Seat { seat } => {
                    self.seats.insert(seat, HashMap::new());
                }
                ei::connection::Event::Ping { ping } => ping.done(0),
                _ => {}
            },
            ei::Event::Seat(seat, request) => match request {
                ei::seat::Event::Capability { mask, interface } => {
                    self.seats.entry(seat).or_default().insert(interface, mask);
                }
                ei::seat::Event::Done => {
                    let caps = self.seats.get(&seat).cloned().unwrap_or_default();
                    let mask = [
                        "ei_keyboard",
                        "ei_pointer_absolute",
                        "ei_button",
                        "ei_scroll",
                    ]
                    .iter()
                    .filter_map(|i| caps.get(*i))
                    .fold(0, |acc, m| acc | m);
                    seat.bind(mask);
                }
                ei::seat::Event::Device { device } => {
                    self.devices.insert(device, DeviceData::default());
                }
                _ => {}
            },
            ei::Event::Device(device, request) => {
                let serial = self.serial;
                let Some(data) = self.devices.get_mut(&device) else {
                    return;
                };
                match request {
                    ei::device::Event::Interface { object } => {
                        data.interfaces
                            .insert(object.interface().to_owned(), object);
                    }
                    ei::device::Event::Region {
                        offset_x,
                        offset_y,
                        width,
                        hight,
                        ..
                    } => {
                        if data.region.is_none() {
                            data.region = Some((
                                offset_x as f32,
                                offset_y as f32,
                                width as f32,
                                hight as f32,
                            ));
                        }
                    }
                    ei::device::Event::Done => data.done = true,
                    ei::device::Event::Resumed { serial: s } => {
                        self.serial = s;
                        data.resumed = true;
                    }
                    ei::device::Event::Paused { serial: s } => {
                        self.serial = s;
                        data.resumed = false;
                        data.emulating = false;
                    }
                    ei::device::Event::Destroyed { .. } => {
                        self.devices.remove(&device);
                        return;
                    }
                    _ => {}
                }
                let serial = self.serial.max(serial);
                if let Some(data) = self.devices.get_mut(&device) {
                    if data.done && data.resumed && !data.emulating {
                        device.start_emulating(serial, self.sequence);
                        self.sequence += 1;
                        data.emulating = true;
                    }
                }
            }
            ei::Event::Keyboard(
                _,
                ei::keyboard::Event::Keymap {
                    size, keymap: fd, ..
                },
            ) => {
                let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                if let Ok(Some(keymap)) = unsafe {
                    xkb::Keymap::new_from_fd(
                        &context,
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                } {
                    self.keymap = Some(keymap);
                    self.key_cache.clear();
                }
            }
            _ => {}
        }
    }

    fn timestamp(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    fn frame(&mut self, device: &ei::Device) -> Result<()> {
        device.frame(self.serial, self.timestamp());
        self.context.flush()?;
        // Keep up with pings and pauses between events.
        self.pump(Duration::ZERO)
    }

    fn key_pos(&mut self, keysym: xkb::Keysym) -> Option<KeyPos> {
        if let Some(found) = self.key_cache.get(&keysym.raw()) {
            return *found;
        }
        let keymap = self.keymap.as_ref()?;
        let mut found = None;
        'search: for level in 0..=1 {
            for code in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
                let syms = keymap.key_get_syms_by_level(xkb::Keycode::new(code), 0, level);
                if syms.contains(&keysym) {
                    found = Some(KeyPos {
                        code: code - 8,
                        shift: level == 1,
                    });
                    break 'search;
                }
            }
        }
        self.key_cache.insert(keysym.raw(), found);
        found
    }

    fn send_key(&mut self, code: u32, pressed: bool) -> Result<()> {
        let (device, keyboard) = self
            .find::<ei::Keyboard>()
            .ok_or_else(|| anyhow!("no keyboard device"))?;
        keyboard.key(
            code,
            if pressed {
                ei::keyboard::KeyState::Press
            } else {
                ei::keyboard::KeyState::Released
            },
        );
        self.frame(&device)
    }

    fn shift_code(&mut self) -> Result<u32> {
        self.key_pos(xkb::Keysym::Shift_L)
            .map(|p| p.code)
            .ok_or_else(|| anyhow!("keymap has no Shift"))
    }

    /// Press and release one key; `keysym` must exist in the keymap.
    pub fn press(&mut self, keysym: xkb::Keysym) -> Result<()> {
        let pos = self.key_pos(keysym).ok_or_else(|| {
            anyhow!(
                "{} is not in the keyboard layout",
                keysym.name().unwrap_or_default()
            )
        })?;
        let shift = if pos.shift {
            Some(self.shift_code()?)
        } else {
            None
        };
        if let Some(shift) = shift {
            self.send_key(shift, true)?;
        }
        self.send_key(pos.code, true)?;
        self.send_key(pos.code, false)?;
        if let Some(shift) = shift {
            self.send_key(shift, false)?;
        }
        Ok(())
    }

    pub fn hold(&mut self, keysym: xkb::Keysym) -> Result<()> {
        let pos = self.key_pos(keysym).ok_or_else(|| {
            anyhow!(
                "{} is not in the keyboard layout",
                keysym.name().unwrap_or_default()
            )
        })?;
        if self.held_keys.iter().any(|(c, _)| *c == pos.code) {
            return Ok(());
        }
        self.send_key(pos.code, true)?;
        self.held_keys
            .push((pos.code, modifier_name(keysym).unwrap_or("")));
        Ok(())
    }

    /// Whether every character of `text` is in the keyboard layout.
    pub fn can_type(&mut self, text: &str) -> bool {
        text.chars()
            .all(|c| self.key_pos(keysym_for_char(c)).is_some())
    }

    /// Press keys named like the model names them ("ctrl", "v") together.
    pub fn chord(&mut self, keys: &[&str]) -> Result<()> {
        let mut codes = Vec::new();
        for key in keys {
            let keysym = keysym_for_key(key).ok_or_else(|| anyhow!("unknown key {key}"))?;
            let pos = self
                .key_pos(keysym)
                .ok_or_else(|| anyhow!("{key} is not in the keyboard layout"))?;
            codes.push(pos.code);
        }
        for code in &codes {
            self.send_key(*code, true)?;
        }
        for code in codes.iter().rev() {
            self.send_key(*code, false)?;
        }
        Ok(())
    }

    /// Type text; every character must exist in the layout.
    pub fn type_text(&mut self, text: &str) -> Result<()> {
        let missing: String = text
            .chars()
            .filter(|c| self.key_pos(keysym_for_char(*c)).is_none())
            .collect();
        if !missing.is_empty() {
            bail!("not in the keyboard layout: {missing:?}");
        }
        for c in text.chars() {
            self.press(keysym_for_char(c))?;
        }
        Ok(())
    }

    fn to_region(&self, x: f64, y: f64) -> Result<(f32, f32)> {
        let (device, _) = self
            .find::<ei::PointerAbsolute>()
            .ok_or_else(|| anyhow!("no absolute pointer"))?;
        let (ox, oy, w, h) = self.devices[&device]
            .region
            .ok_or_else(|| anyhow!("absolute pointer without a region"))?;
        Ok((
            ox + (x as f32 / self.extent.0 as f32) * w,
            oy + (y as f32 / self.extent.1 as f32) * h,
        ))
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let x = x.clamp(0.0, self.extent.0 as f64 - 1.0);
        let y = y.clamp(0.0, self.extent.1 as f64 - 1.0);
        // While a button is held, glide so drags register in between.
        let steps = if self.held_buttons.is_empty() { 1 } else { 12 };
        let (x0, y0) = self.position;
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let (rx, ry) = self.to_region(x0 + (x - x0) * t, y0 + (y - y0) * t)?;
            let (device, pointer) = self.find::<ei::PointerAbsolute>().unwrap();
            pointer.motion_absolute(rx, ry);
            self.frame(&device)?;
            if steps > 1 {
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        self.position = (x, y);
        Ok(())
    }

    /// One motion event to the point, with no glide of its own.
    pub fn warp(&mut self, x: f64, y: f64) -> Result<()> {
        let x = x.clamp(0.0, self.extent.0 as f64 - 1.0);
        let y = y.clamp(0.0, self.extent.1 as f64 - 1.0);
        let (rx, ry) = self.to_region(x, y)?;
        let (device, pointer) = self.find::<ei::PointerAbsolute>().unwrap();
        pointer.motion_absolute(rx, ry);
        self.frame(&device)?;
        self.position = (x, y);
        Ok(())
    }

    pub fn position(&self) -> (f64, f64) {
        self.position
    }

    fn button_code(name: &str) -> u32 {
        match name {
            "right" => BTN_RIGHT,
            "middle" => BTN_MIDDLE,
            _ => BTN_LEFT,
        }
    }

    fn send_button(&mut self, code: u32, pressed: bool) -> Result<()> {
        let (device, button) = self
            .find::<ei::Button>()
            .ok_or_else(|| anyhow!("no button device"))?;
        button.button(
            code,
            if pressed {
                ei::button::ButtonState::Press
            } else {
                ei::button::ButtonState::Released
            },
        );
        self.frame(&device)
    }

    pub fn click(&mut self, button: &str, count: u32) -> Result<()> {
        let code = Self::button_code(button);
        for _ in 0..count.max(1) {
            self.send_button(code, true)?;
            std::thread::sleep(Duration::from_millis(30));
            self.send_button(code, false)?;
            std::thread::sleep(Duration::from_millis(60));
        }
        Ok(())
    }

    pub fn button_down(&mut self, button: &str) -> Result<()> {
        let code = Self::button_code(button);
        if !self.held_buttons.contains(&code) {
            self.send_button(code, true)?;
            self.held_buttons.push(code);
        }
        Ok(())
    }

    pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        let (device, scroll) = self
            .find::<ei::Scroll>()
            .ok_or_else(|| anyhow!("no scroll device"))?;
        scroll.scroll(dx as f32, dy as f32);
        self.frame(&device)
    }

    pub fn release_all(&mut self) -> Result<()> {
        for code in std::mem::take(&mut self.held_buttons) {
            self.send_button(code, false)?;
        }
        for (code, _) in std::mem::take(&mut self.held_keys).into_iter().rev() {
            self.send_key(code, false)?;
        }
        Ok(())
    }

    pub fn held_modifiers(&self) -> Vec<&'static str> {
        self.held_keys
            .iter()
            .filter_map(|(_, m)| (!m.is_empty()).then_some(*m))
            .collect()
    }
}
