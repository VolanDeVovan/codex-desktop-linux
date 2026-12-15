//! What GPUI's X11 windows need on top of what GPUI does, for a desktop
//! without layer-shell (GNOME, through XWayland): an overlay that lets
//! clicks through, windows that stay above the applications, and a place
//! on the monitor of our choosing.

use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, PropMode,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::desktop::Monitor;

/// A rectangle of the X screen, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// An X server answers on `DISPLAY`. On GNOME this starts XWayland.
pub fn answers() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty())
        && x11rb::connect(None).is_ok()
}

pub struct X11 {
    connection: RustConnection,
    root: xproto::Window,
    net_wm_state: xproto::Atom,
    net_wm_state_above: xproto::Atom,
    net_wm_state_skip_taskbar: xproto::Atom,
    net_wm_state_skip_pager: xproto::Atom,
}

impl X11 {
    pub fn connect() -> Result<Self> {
        let (connection, screen) = x11rb::connect(None).context("connecting to the X server")?;
        let root = connection.setup().roots[screen].root;
        let atom = |name: &str| -> Result<xproto::Atom> {
            Ok(connection
                .intern_atom(false, name.as_bytes())?
                .reply()?
                .atom)
        };
        Ok(Self {
            net_wm_state: atom("_NET_WM_STATE")?,
            net_wm_state_above: atom("_NET_WM_STATE_ABOVE")?,
            net_wm_state_skip_taskbar: atom("_NET_WM_STATE_SKIP_TASKBAR")?,
            net_wm_state_skip_pager: atom("_NET_WM_STATE_SKIP_PAGER")?,
            connection,
            root,
        })
    }

    /// The monitors of the X screen, the primary one first.
    fn monitors(&self) -> Vec<Area> {
        let Ok(Ok(reply)) = self
            .connection
            .randr_get_monitors(self.root, true)
            .map(|cookie| cookie.reply())
        else {
            return Vec::new();
        };
        let mut monitors: Vec<_> = reply.monitors.iter().collect();
        monitors.sort_by_key(|monitor| !monitor.primary);
        monitors
            .into_iter()
            .map(|monitor| Area {
                x: monitor.x as i32,
                y: monitor.y as i32,
                width: monitor.width as u32,
                height: monitor.height as u32,
            })
            .collect()
    }

    /// Where the surfaces go on the X screen, and whether that is the
    /// monitor a session shares: that monitor, else the primary one.
    pub fn monitor(&self, shared: Option<&Monitor>) -> Option<(Area, bool)> {
        let monitors = self.monitors();
        let found = shared.and_then(|shared| {
            monitors
                .iter()
                .copied()
                .find(|area| same_monitor(area, shared))
        });
        match found {
            Some(area) => Some((area, true)),
            None => Some((*monitors.first()?, shared.is_some() && monitors.len() == 1)),
        }
    }

    /// Move and size a window.
    pub fn place(&self, window: xproto::Window, area: Area) {
        let _ = self.connection.configure_window(
            window,
            &ConfigureWindowAux::new()
                .x(area.x)
                .y(area.y)
                .width(area.width)
                .height(area.height),
        );
        let _ = self.connection.flush();
    }

    /// Give the window an empty input shape: every click goes to what is
    /// under it.
    pub fn click_through(&self, window: xproto::Window) {
        let _ = self.connection.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            xproto::ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        );
        let _ = self.connection.flush();
    }

    /// Keep a managed window above the applications and out of the task
    /// lists. The window is mapped already, so the window manager is asked,
    /// and the property is set for one that reads it only at map time.
    pub fn keep_above(&self, window: xproto::Window) {
        let states = [
            self.net_wm_state_above,
            self.net_wm_state_skip_taskbar,
            self.net_wm_state_skip_pager,
        ];
        let _ = self.connection.change_property32(
            PropMode::REPLACE,
            window,
            self.net_wm_state,
            AtomEnum::ATOM,
            &states,
        );
        for pair in [&states[..1], &states[1..]] {
            // _NET_WM_STATE_ADD, up to two states, from a normal application.
            let data = [1, pair[0], pair.get(1).copied().unwrap_or(0), 1, 0];
            let _ = self.connection.send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ClientMessageEvent::new(32, window, self.net_wm_state, data),
            );
        }
        let _ = self.connection.flush();
    }
}

/// XWayland may scale the X screen against the compositor's logical space,
/// so compare shapes, not numbers: same aspect, same relative position.
fn same_monitor(area: &Area, shared: &Monitor) -> bool {
    let (width, height) = (shared.size.0 as i64, shared.size.1 as i64);
    let same_shape = area.width as i64 * height == area.height as i64 * width;
    let same_place = shared.position.is_none_or(|(x, y)| {
        area.x as i64 * width == x as i64 * area.width as i64
            && area.y as i64 * height == y as i64 * area.height as i64
    });
    same_shape && same_place
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_monitor_is_matched_by_shape_and_place() {
        let shared = Monitor {
            size: (1920, 1080),
            position: Some((1920, 0)),
            mapping_id: None,
        };
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        assert!(same_monitor(&area(1920, 0, 1920, 1080), &shared));
        // XWayland at scale 2.
        assert!(same_monitor(&area(3840, 0, 3840, 2160), &shared));
        assert!(!same_monitor(&area(0, 0, 1920, 1080), &shared));
        assert!(!same_monitor(&area(1920, 0, 1920, 1200), &shared));
    }
}
