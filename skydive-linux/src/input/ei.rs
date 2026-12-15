//! Input through libei, on the socket a RemoteDesktop portal session hands
//! out.
//!
//! The compositor owns the keymap and the layout it is in: characters are
//! typed by key where the current layout has them. The rest goes through
//! `ei_text` where the compositor offers it (KDE Plasma 6.8, COSMIC 1.7),
//! and through the portal session's clipboard and Ctrl+V where it does not
//! (GNOME).

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use reis::{PendingRequestResult, ei};

use super::keymap::{KeyPos, Keymap};
use super::{BorrowedShift, Button, Input, Keysym, keysym_for_char};
use crate::desktop::{Clipboard, Monitor};

const INTERFACES: &[(&str, u32)] = &[
    ("ei_callback", 1),
    ("ei_connection", 1),
    ("ei_seat", 1),
    // Version 2 names the monitor each region belongs to.
    ("ei_device", 2),
    ("ei_pingpong", 1),
    ("ei_keyboard", 1),
    ("ei_pointer_absolute", 1),
    ("ei_button", 1),
    ("ei_scroll", 1),
    ("ei_text", 1),
];

/// A rectangle of the compositor's space an absolute pointer can reach.
#[derive(Clone)]
struct Region {
    /// The portal stream it is the input side of.
    mapping_id: Option<String>,
    origin: (f32, f32),
    size: (f32, f32),
}

#[derive(Default)]
struct DeviceData {
    interfaces: HashMap<String, reis::Object>,
    regions: Vec<Region>,
    /// The mapping id announced for the region that follows.
    next_mapping_id: Option<String>,
    done: bool,
    resumed: bool,
    emulating: bool,
}

impl DeviceData {
    fn interface<T: reis::Interface>(&self) -> Option<T> {
        self.interfaces.get(T::NAME)?.clone().downcast()
    }
}

pub struct EiInput {
    context: ei::Context,
    socket: UnixStream,
    serial: u32,
    sequence: u32,
    start: Instant,
    seats: HashMap<ei::Seat, HashMap<String, u64>>,
    devices: HashMap<ei::Device, DeviceData>,
    keymap: Option<Keymap>,
    /// The layout the compositor's keyboard is in.
    layout: u32,
    shift: BorrowedShift,
    /// Keys that are down, by the keysym they were pressed for.
    down: HashMap<u32, KeyPos>,
    clipboard: Option<Clipboard>,
    /// The portal stream whose monitor the pointer moves on.
    mapping_id: Option<String>,
    /// Size of the video the model's coordinates are in.
    video: (u32, u32),
}

impl EiInput {
    /// Connect and wait, up to `deadline`, until pointer, buttons and
    /// keyboard can be emulated.
    pub fn connect(
        fd: OwnedFd,
        clipboard: Option<Clipboard>,
        monitor: &Monitor,
        video: (u32, u32),
        deadline: Duration,
    ) -> Result<Self> {
        let socket = UnixStream::from(fd);
        let context = ei::Context::new(socket.try_clone()?)?;
        let _ = context.handshake();
        context.flush()?;
        let mut input = Self {
            context,
            socket,
            serial: 0,
            sequence: 0,
            start: Instant::now(),
            seats: HashMap::new(),
            devices: HashMap::new(),
            keymap: None,
            layout: 0,
            shift: BorrowedShift::default(),
            down: HashMap::new(),
            clipboard,
            mapping_id: monitor.mapping_id.clone(),
            video,
        };
        let deadline = Instant::now() + deadline;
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
    fn pump(&mut self, timeout: Duration) -> Result<()> {
        let mut fds = [rustix::event::PollFd::new(
            &self.socket,
            rustix::event::PollFlags::IN,
        )];
        let ts = rustix::event::Timespec {
            tv_sec: timeout.as_secs() as i64,
            tv_nsec: timeout.subsec_nanos() as i64,
        };
        let ready = rustix::event::poll(&mut fds, Some(&ts))?;
        if ready > 0 && self.context.read()? == 0 {
            bail!("libei connection closed");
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
                    handshake.name("Skydive");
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
                        "ei_text",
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
                    ei::device::Event::RegionMappingId { mapping_id } => {
                        data.next_mapping_id = Some(mapping_id);
                    }
                    ei::device::Event::Region {
                        offset_x,
                        offset_y,
                        width,
                        hight,
                        ..
                    } => {
                        let mapping_id = data.next_mapping_id.take();
                        data.regions.push(Region {
                            mapping_id,
                            origin: (offset_x as f32, offset_y as f32),
                            size: (width as f32, hight as f32),
                        });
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
                if let Some(data) = self.devices.get_mut(&device)
                    && data.done
                    && data.resumed
                    && !data.emulating
                {
                    device.start_emulating(serial, self.sequence);
                    self.sequence += 1;
                    data.emulating = true;
                }
            }
            ei::Event::Keyboard(_, request) => match request {
                ei::keyboard::Event::Keymap {
                    size, keymap: fd, ..
                } => match Keymap::from_fd(fd, size as usize) {
                    Ok(keymap) => self.keymap = Some(keymap),
                    Err(err) => eprintln!("skydive: {err:#}"),
                },
                ei::keyboard::Event::Modifiers { group, .. } => self.layout = group,
                _ => {}
            },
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

    fn keymap(&self) -> Result<&Keymap> {
        self.keymap
            .as_ref()
            .ok_or_else(|| anyhow!("the compositor sent no keymap"))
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

    /// The point of the video on the shared monitor's region.
    fn to_region(&self, x: f64, y: f64) -> Result<(ei::Device, ei::PointerAbsolute, f32, f32)> {
        let (device, pointer) = self
            .find::<ei::PointerAbsolute>()
            .ok_or_else(|| anyhow!("no absolute pointer"))?;
        let regions = &self.devices[&device].regions;
        let region = self
            .mapping_id
            .as_ref()
            .and_then(|id| {
                regions
                    .iter()
                    .find(|region| region.mapping_id.as_ref() == Some(id))
            })
            .or(regions.first())
            .ok_or_else(|| anyhow!("absolute pointer without a region"))?;
        let x = (x / self.video.0 as f64).clamp(0.0, 1.0) as f32;
        let y = (y / self.video.1 as f64).clamp(0.0, 1.0) as f32;
        Ok((
            device,
            pointer,
            region.origin.0 + x * (region.size.0 - 1.0).max(0.0),
            region.origin.1 + y * (region.size.1 - 1.0).max(0.0),
        ))
    }

    /// A character the current layout cannot type, where the compositor
    /// has `ei_text`: sent by keysym, so it travels with the keys and
    /// arrives in order. (`ei_text.utf8` does not: KWin hands it to the
    /// application's input method, and Qt applies committed text ahead of
    /// key events still in its queue.)
    fn send_keysym(&mut self, device: &ei::Device, text: &ei::Text, keysym: Keysym) -> Result<()> {
        for state in [
            ei::keyboard::KeyState::Press,
            ei::keyboard::KeyState::Released,
        ] {
            text.keysym(keysym.raw(), state);
            self.frame(device)?;
        }
        Ok(())
    }

    /// Text for a desktop without `ei_text`: the portal session's
    /// clipboard and Ctrl+V.
    fn paste(&mut self, text: &str) -> Result<()> {
        let clipboard = self.clipboard.as_ref().ok_or_else(|| {
            anyhow!(
                "this desktop offers neither ei_text nor a clipboard: only text the keyboard \
                 layout has can be typed"
            )
        })?;
        clipboard.offer(text)?;
        self.pump(Duration::from_millis(50))?;
        for (keysym, pressed) in [
            (Keysym::Control_L, true),
            (Keysym::v, true),
            (Keysym::v, false),
            (Keysym::Control_L, false),
        ] {
            self.key(keysym, pressed)?;
        }
        Ok(())
    }
}

impl Input for EiInput {
    fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let (device, pointer, x, y) = self.to_region(x, y)?;
        pointer.motion_absolute(x, y);
        self.frame(&device)
    }

    fn button(&mut self, button: Button, pressed: bool) -> Result<()> {
        let (device, buttons) = self
            .find::<ei::Button>()
            .ok_or_else(|| anyhow!("no button device"))?;
        buttons.button(
            button.code(),
            if pressed {
                ei::button::ButtonState::Press
            } else {
                ei::button::ButtonState::Released
            },
        );
        self.frame(&device)
    }

    fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        let (device, scroll) = self
            .find::<ei::Scroll>()
            .ok_or_else(|| anyhow!("no scroll device"))?;
        scroll.scroll(dx as f32, dy as f32);
        self.frame(&device)
    }

    fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()> {
        let keymap = self.keymap()?;
        let pos = if pressed {
            // A key of another layout still works as a shortcut: desktops
            // match those by key, not by what the current layout prints.
            let pos = keymap
                .locate_in(keysym, self.layout)
                .or_else(|| keymap.locate(keysym))
                .ok_or_else(|| {
                    anyhow!(
                        "{} is not in the keyboard layout",
                        xkbcommon::xkb::keysym_get_name(keysym)
                    )
                })?;
            self.down.insert(keysym.raw(), pos);
            pos
        } else {
            match self.down.remove(&keysym.raw()) {
                Some(pos) => pos,
                None => return Ok(()),
            }
        };
        let shift = self.keymap()?.locate(Keysym::Shift_L).map(|pos| pos.code);
        for (code, pressed) in self.shift.events(pos, shift, pressed) {
            self.send_key(code, pressed)?;
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<()> {
        let typeable = |input: &Self, character: char| {
            input.keymap.as_ref().is_some_and(|keymap| {
                keymap
                    .locate_in(keysym_for_char(character), input.layout)
                    .is_some()
            })
        };
        if text.chars().all(|character| typeable(self, character)) {
            for character in text.chars() {
                let keysym = keysym_for_char(character);
                self.key(keysym, true)?;
                self.key(keysym, false)?;
            }
            return Ok(());
        }
        let Some((device, by_keysym)) = self.find::<ei::Text>() else {
            // One paste for the whole text: a paste is answered later than
            // keys typed after it, so the two cannot be mixed in order.
            return self.paste(text);
        };
        for character in text.chars() {
            let keysym = keysym_for_char(character);
            if typeable(self, character) {
                self.key(keysym, true)?;
                self.key(keysym, false)?;
            } else {
                self.send_keysym(&device, &by_keysym, keysym)?;
            }
        }
        Ok(())
    }

    fn pump(&mut self, timeout: Duration) -> Result<()> {
        EiInput::pump(self, timeout)
    }
}
