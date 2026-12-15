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

use crate::desktop::Rect;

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
    net_startup_id: xproto::Atom,
    utf8_string: xproto::Atom,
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
            net_startup_id: atom("_NET_STARTUP_ID")?,
            utf8_string: atom("UTF8_STRING")?,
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

    /// The monitor of the X screen that is this output of the compositor,
    /// and how many X pixels make one of its logical pixels.
    pub fn monitor_at(&self, logical: &Rect) -> Option<(Area, f64)> {
        self.monitors()
            .into_iter()
            .find_map(|area| Some((area, factor(&area, logical)?)))
    }

    /// The monitor the pointer is on, else the primary one: where the
    /// surfaces go while no screen is shared.
    pub fn pointer_monitor(&self) -> Option<Area> {
        let monitors = self.monitors();
        let pointer = self
            .connection
            .query_pointer(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| (reply.root_x as i32, reply.root_y as i32));
        let under = pointer.and_then(|(x, y)| {
            monitors.iter().copied().find(|area| {
                x >= area.x
                    && x < area.x + area.width as i32
                    && y >= area.y
                    && y < area.y + area.height as i32
            })
        });
        under.or_else(|| monitors.first().copied())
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

    /// Hand a mapped window the activation token of whoever asked for it,
    /// so that the window manager gives it the keyboard instead of marking
    /// it as wanting attention. (Mutter activates a window whose startup ID
    /// is set to a sequence it knows.)
    pub fn activate(&self, window: xproto::Window, token: &str) {
        let _ = self.connection.change_property8(
            PropMode::REPLACE,
            window,
            self.net_startup_id,
            self.utf8_string,
            token.as_bytes(),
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

/// XWayland shows the compositor's outputs either in their logical pixels
/// or scaled up by a whole factor, the same for every output. An X monitor
/// is an output when all four of its numbers are the output's times one such
/// factor.
fn factor(area: &Area, logical: &Rect) -> Option<f64> {
    let factor = (area.width as f64 / logical.width).round();
    let same = |x: i32, logical: f64| x as f64 == (logical * factor).round();
    (factor >= 1.0
        && same(area.x, logical.x)
        && same(area.y, logical.y)
        && same(area.width as i32, logical.width)
        && same(area.height as i32, logical.height))
    .then_some(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_is_found_on_the_x_screen_at_any_whole_scale() {
        let shared = Rect {
            x: 1920.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        assert_eq!(factor(&area(1920, 0, 1920, 1080), &shared), Some(1.0));
        // XWayland at scale 2.
        assert_eq!(factor(&area(3840, 0, 3840, 2160), &shared), Some(2.0));
        // Another output of the same size, and one of the same place.
        assert_eq!(factor(&area(0, 0, 1920, 1080), &shared), None);
        assert_eq!(factor(&area(1920, 0, 1920, 1200), &shared), None);
        // A same-shaped monitor that is not this one scaled.
        assert_eq!(factor(&area(3840, 0, 2880, 1620), &shared), None);
    }
}
