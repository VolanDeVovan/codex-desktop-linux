//! The user's hand on the keyboard or the pointer, as the seat's idle
//! notifier tells it (`ext_idle_notifier_v1`).
//!
//! The compositor says `resumed` when the seat gets any input and `idled`
//! when it has had none for the timeout. The agent's own input counts too,
//! so: input while the executor gave none for a moment is the user's, and
//! a seat that does not go idle after the executor's last event is being
//! used by somebody else.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{
    self, ExtIdleNotificationV1,
};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

use crate::executor::Control;

/// No input for this long and the seat counts as idle.
const IDLE_AFTER: Duration = Duration::from_millis(200);
/// How long after the executor's last event input still counts as its own:
/// the idle timeout and the time an event takes through the compositor.
const AGENT_ECHO: Duration = Duration::from_millis(450);
/// How often a hand that stays on the machine is reported.
const REPORT_EVERY: Duration = Duration::from_millis(150);

#[derive(Default)]
struct Seat {
    /// The seat has had input since it last idled.
    active: bool,
    /// A `resumed` not looked at yet.
    resumed: bool,
}

/// Stops watching when dropped.
pub struct Watch(Arc<AtomicBool>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Call `report` whenever the user gives input. None where the compositor
/// has no idle notifier (GNOME).
pub fn watch(control: Arc<Control>, report: impl Fn() + Send + 'static) -> Option<Watch> {
    let connection = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Seat>(&connection).ok()?;
    let handle = queue.handle();
    let notifier: ExtIdleNotifierV1 = globals.bind(&handle, 1..=2, ()).ok()?;
    let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
    let timeout = IDLE_AFTER.as_millis() as u32;
    // Version 2 ignores idle inhibitors: a playing video does not make the
    // seat look busy. With version 1 only the moment input starts is safe
    // to read.
    let level = notifier.version() >= 2;
    if level {
        notifier.get_input_idle_notification(timeout, &seat, &handle, ());
    } else {
        notifier.get_idle_notification(timeout, &seat, &handle, ());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::Builder::new()
        .name("skydive-activity".into())
        .spawn(move || {
            let mut seat = Seat {
                // Nothing is known until the first event.
                active: false,
                resumed: false,
            };
            let mut reported = Instant::now() - REPORT_EVERY;
            while !stopped.load(Ordering::Relaxed) {
                if let Err(err) = pump(&mut queue, &mut seat, Duration::from_millis(50)) {
                    eprintln!("skydive: the idle notifier stopped: {err:#}");
                    return;
                }
                let agent_quiet = control.since_injection() > AGENT_ECHO;
                let users = std::mem::take(&mut seat.resumed) || (level && seat.active);
                if users && agent_quiet && reported.elapsed() >= REPORT_EVERY {
                    reported = Instant::now();
                    report();
                }
            }
        })
        .ok()?;
    Some(Watch(stop))
}

fn pump(
    queue: &mut wayland_client::EventQueue<Seat>,
    seat: &mut Seat,
    timeout: Duration,
) -> Result<()> {
    queue.flush().context("flush")?;
    if let Some(guard) = queue.prepare_read() {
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
            guard.read().context("read")?;
        }
    }
    queue.dispatch_pending(seat).context("dispatch")?;
    Ok(())
}

impl Dispatch<ExtIdleNotificationV1, ()> for Seat {
    fn event(
        seat: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => seat.active = false,
            ext_idle_notification_v1::Event::Resumed => {
                seat.active = true;
                seat.resumed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Seat {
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

delegate_noop!(Seat: ignore wl_seat::WlSeat);
delegate_noop!(Seat: ExtIdleNotifierV1);
