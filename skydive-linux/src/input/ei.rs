//! Input through libei, on the socket a RemoteDesktop portal session hands
//! out.
//!
//! The compositor owns the keymap, the layout it is in and the locks:
//! characters are typed by key where the current layout has them. The rest
//! goes through `ei_text` where the compositor offers it (KDE Plasma,
//! COSMIC), and through the portal session's clipboard and Ctrl+V where it
//! does not (GNOME). Seats, devices, regions and keymaps are kept by
//! `reis::event`; this file only chooses among them.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use reis::handshake::EiHandshaker;
use reis::{PendingRequestResult, ei};
use xkbcommon::xkb;

use super::keymap::Keymap;
use super::typing::{self, Board, Means, Step};
use super::{Button, Down, Input, Keysym};
use crate::desktop::describe::{Keyboard, Typing};
use crate::desktop::outputs::SharedOutput;
use crate::desktop::portal::Clipboard;

/// One device of the seat, in the order the compositor announced it.
struct Device {
    device: reis::event::Device,
    /// Resumed, and told that this client emulates on it.
    emulating: bool,
}

enum Link {
    /// Versions and the connection object are being agreed.
    Handshake(EiHandshaker<'static>),
    Up(Box<EiEventConverter>),
}

pub struct Ei {
    context: ei::Context,
    socket: UnixStream,
    link: Link,
    devices: Vec<Device>,
    sequence: u32,
    start: Instant,
    keymap: Option<Keymap>,
    /// The layout and the locked modifiers of the compositor's keyboard.
    group: u32,
    locked: u32,
    down: Down,
    clipboard: Option<Clipboard>,
    shared: SharedOutput,
    video: (u32, u32),
    /// The pointer's region for the shared output was found.
    placed: bool,
}

impl Ei {
    /// Start talking on the socket. The devices come later, through
    /// `dispatch`; `ready` tells when.
    pub fn open(
        socket: OwnedFd,
        clipboard: Option<Clipboard>,
        shared: &SharedOutput,
        video: (u32, u32),
    ) -> Result<Self> {
        let socket = UnixStream::from(socket);
        socket.set_nonblocking(true)?;
        let context = ei::Context::new(socket.try_clone()?)?;
        Ok(Self {
            context,
            socket,
            link: Link::Handshake(EiHandshaker::new(
                "Skydive",
                ei::handshake::ContextType::Sender,
            )),
            devices: Vec::new(),
            sequence: 0,
            start: Instant::now(),
            keymap: None,
            group: 0,
            locked: 0,
            down: Down::default(),
            clipboard,
            shared: shared.clone(),
            video,
            placed: false,
        })
    }

    /// The first emulating device, in the compositor's order, that offers
    /// interface `T`.
    fn find<T: ei::Interface>(&self) -> Option<(&reis::event::Device, T)> {
        self.devices
            .iter()
            .filter(|device| device.emulating)
            .find_map(|device| device.device.interface::<T>().map(|i| (&device.device, i)))
    }

    fn serial(&self) -> u32 {
        match &self.link {
            Link::Up(converter) => converter.connection().serial(),
            Link::Handshake(_) => 0,
        }
    }

    fn event(&mut self, event: EiEvent) -> Result<()> {
        match event {
            EiEvent::SeatAdded(added) => added.seat.bind_capabilities(
                DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll
                    | DeviceCapability::Keyboard
                    | DeviceCapability::Text,
            ),
            EiEvent::DeviceAdded(added) => {
                if self.keymap.is_none()
                    && let Some(keymap) = added.device.keymap()
                {
                    let fd = keymap.fd.try_clone().context("the compositor's keymap")?;
                    self.keymap = Some(Keymap::from_fd(fd, keymap.size as usize)?);
                }
                self.devices.push(Device {
                    device: added.device,
                    emulating: false,
                });
            }
            EiEvent::DeviceRemoved(removed) => self
                .devices
                .retain(|device| device.device != removed.device),
            EiEvent::DeviceResumed(resumed) => {
                resumed
                    .device
                    .device()
                    .start_emulating(resumed.serial, self.sequence);
                self.sequence += 1;
                if let Some(device) = self
                    .devices
                    .iter_mut()
                    .find(|device| device.device == resumed.device)
                {
                    device.emulating = true;
                }
            }
            EiEvent::DevicePaused(paused) => {
                if let Some(device) = self
                    .devices
                    .iter_mut()
                    .find(|device| device.device == paused.device)
                {
                    device.emulating = false;
                }
            }
            EiEvent::KeyboardModifiers(modifiers) => {
                self.group = modifiers.group;
                self.locked = modifiers.locked;
            }
            EiEvent::Disconnected(gone) => bail!(
                "the desktop took the devices back: {:?} {}",
                gone.reason,
                gone.explanation.unwrap_or_default()
            ),
            _ => {}
        }
        Ok(())
    }

    fn frame(&self, device: &reis::event::Device) -> Result<()> {
        device
            .device()
            .frame(self.serial(), self.start.elapsed().as_micros() as u64);
        self.context.flush().context("the libei connection broke")?;
        Ok(())
    }

    fn send_key(&self, code: u32, pressed: bool) -> Result<()> {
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
        self.frame(device)
    }

    /// A character by keysym, so that it travels with the keys and arrives
    /// in order. (`ei_text.utf8` does not: KWin hands it to the
    /// application's input method, and Qt applies committed text ahead of
    /// key events still in its queue.)
    fn send_keysym(&self, keysym: Keysym) -> Result<()> {
        let (device, text) = self
            .find::<ei::Text>()
            .ok_or_else(|| anyhow!("no text device"))?;
        for state in [
            ei::keyboard::KeyState::Press,
            ei::keyboard::KeyState::Released,
        ] {
            text.keysym(keysym.raw(), state);
            self.frame(device)?;
        }
        Ok(())
    }

    fn plan<T>(
        &self,
        chord: bool,
        make: impl FnOnce(&Board, &mut Means) -> Result<T>,
    ) -> Result<T> {
        let keymap = self
            .keymap
            .as_ref()
            .ok_or_else(|| anyhow!("the compositor sent no keymap"))?;
        let board = Board {
            keymap,
            group: self.group,
            shift: self.down.shift(),
            caps: self.locked & keymap.modifier_mask(xkb::MOD_NAME_CAPS) != 0,
            chord,
        };
        let mut means = Means {
            groups: false,
            spares: None,
            keysyms: self.find::<ei::Text>().is_some(),
            paste: self.clipboard.is_some(),
        };
        make(&board, &mut means)
    }

    fn run(&self, steps: Vec<Step>) -> Result<()> {
        for step in steps {
            match step {
                Step::Key(code, pressed) => self.send_key(code, pressed)?,
                Step::Keysym(keysym) => self.send_keysym(keysym)?,
                Step::Paste(text) => self
                    .clipboard
                    .as_ref()
                    .ok_or_else(|| anyhow!("no clipboard in this session"))?
                    .offer(&text)?,
                Step::Group(_) | Step::Upload(_) => {
                    bail!("libei was planned a step it cannot do")
                }
            }
        }
        Ok(())
    }

    /// The region of the absolute pointer that is the shared output: the
    /// one the portal's stream names, else the one at the output's place.
    fn region(&self, device: &reis::event::Device) -> Result<(f64, f64, f64, f64)> {
        let regions = device.regions();
        let named = self.shared.mapping_id.as_ref().and_then(|id| {
            regions
                .iter()
                .find(|region| region.mapping_id.as_ref() == Some(id))
        });
        let logical = &self.shared.logical;
        let placed = || {
            regions.iter().find(|region| {
                (
                    region.x as f64,
                    region.y as f64,
                    region.width as f64,
                    region.height as f64,
                ) == (logical.x, logical.y, logical.width, logical.height)
            })
        };
        let region = named
            .or_else(placed)
            .ok_or_else(|| anyhow!("no libei region is the shared screen"))?;
        Ok((
            region.x as f64,
            region.y as f64,
            region.width as f64,
            region.height as f64,
        ))
    }
}

impl Input for Ei {
    fn ready(&self) -> bool {
        self.find::<ei::PointerAbsolute>().is_some()
            && self.find::<ei::Button>().is_some()
            && self.find::<ei::Keyboard>().is_some()
            && self.keymap.is_some()
    }

    fn keyboard(&self) -> Keyboard {
        Keyboard {
            layouts: self.keymap.as_ref().map(Keymap::layout_names),
            typing: if self.find::<ei::Text>().is_some() {
                Typing::Keysyms
            } else if self.clipboard.is_some() {
                Typing::Paste
            } else {
                Typing::Layouts
            },
        }
    }

    fn pointer_to(&mut self, x: f64, y: f64) -> Result<()> {
        let (device, pointer) = self
            .find::<ei::PointerAbsolute>()
            .ok_or_else(|| anyhow!("no absolute pointer"))?;
        let (left, top, width, height) = self.region(device)?;
        let u = (x / self.video.0.max(1) as f64).clamp(0.0, 1.0);
        let v = (y / self.video.1.max(1) as f64).clamp(0.0, 1.0);
        pointer.motion_absolute(
            (left + u * (width - 1.0).max(0.0)) as f32,
            (top + v * (height - 1.0).max(0.0)) as f32,
        );
        self.frame(device)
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
        self.frame(device)
    }

    fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        let (device, scroll) = self
            .find::<ei::Scroll>()
            .ok_or_else(|| anyhow!("no scroll device"))?;
        // libei scrolls in logical pixels.
        let scale = self.shared.logical.width / self.video.0.max(1) as f64;
        scroll.scroll((dx * scale) as f32, (dy * scale) as f32);
        self.frame(device)
    }

    fn key(&mut self, keysym: Keysym, pressed: bool) -> Result<()> {
        let steps = if pressed {
            if self.down.holds(keysym) {
                return Ok(());
            }
            let (down, up) = self.plan(self.down.chord(), |board, means| {
                typing::press(board, means, keysym)
            })?;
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
        let steps = self.plan(false, |board, means| typing::text(board, means, text))?;
        self.run(steps)
    }

    fn source(&self) -> Option<BorrowedFd<'_>> {
        Some(self.socket.as_fd())
    }

    fn dispatch(&mut self) -> Result<()> {
        // Nothing to read is no error here: reis reports it as zero bytes.
        match self.context.read() {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                bail!("the desktop closed the libei connection")
            }
            Err(err) => return Err(err).context("the libei connection broke"),
        }
        while let Some(pending) = self.context.pending_event() {
            let event = match pending {
                PendingRequestResult::Request(event) => event,
                PendingRequestResult::ParseError(err) => bail!("libei parse error: {err}"),
                PendingRequestResult::InvalidObject(_) => continue,
            };
            match &mut self.link {
                Link::Handshake(handshaker) => {
                    if let Some(answer) = handshaker
                        .handle_event(event)
                        .map_err(|err| anyhow!("libei handshake: {err}"))?
                    {
                        self.link =
                            Link::Up(Box::new(EiEventConverter::new(&self.context, answer)));
                    }
                }
                Link::Up(converter) => {
                    converter
                        .handle_event(event)
                        .map_err(|err| anyhow!("libei: {err}"))?;
                    let mut events = Vec::new();
                    while let Some(event) = converter.next_event() {
                        events.push(event);
                    }
                    for event in events {
                        self.event(event)?;
                    }
                }
            }
        }
        self.context.flush().context("the libei connection broke")?;
        // Devices that cannot reach the shared screen are no devices: say so
        // once, when they have all arrived, and not on every move.
        if !self.placed
            && self.ready()
            && let Some((device, _)) = self.find::<ei::PointerAbsolute>()
        {
            self.region(device)?;
            self.placed = true;
        }
        Ok(())
    }
}
