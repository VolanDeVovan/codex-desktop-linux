//! What this desktop offers Skydive, and the portal session that shares a
//! monitor with it.
//!
//! `probe` decides once, from what the session offers and not from which
//! compositor it is: how input gets in (the compositor's virtual pointer
//! and keyboard, or libei through the RemoteDesktop portal) and what the
//! surfaces are made of (layer-shell, or X11 windows under XWayland).
//! Capture is the ScreenCast portal everywhere.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::clipboard::{Clipboard as ClipboardPortal, SetSelectionOptions};
use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{
    CursorMode, IsScreencastSession, Screencast, SelectSourcesOptions, SourceType, Stream,
};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;
use tokio::runtime::Runtime;

use crate::config;

const TEXT_MIME_TYPES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// How input reaches the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputKind {
    /// `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1`.
    Wlr,
    /// libei on a RemoteDesktop portal session.
    Ei,
}

/// What Skydive's surfaces are made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    LayerShell {
        /// The compositor blurs behind surfaces that ask for it.
        blur: bool,
    },
    /// X11 windows under XWayland, where the compositor has no layer-shell.
    X11,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desktop {
    pub input: InputKind,
    pub surfaces: SurfaceKind,
}

/// Why Skydive does not work on this desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported {
    pub reason: String,
    /// What the reason can be shown with, if anything.
    pub surfaces: Option<SurfaceKind>,
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| Runtime::new().expect("tokio runtime"))
}

/// The interfaces the Wayland compositor offers; None outside a Wayland
/// session.
fn wayland_globals() -> Option<Vec<String>> {
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry;
    use wayland_client::{Connection, Dispatch, QueueHandle};

    struct Nothing;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Nothing {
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

    std::env::var_os("WAYLAND_DISPLAY").filter(|display| !display.is_empty())?;
    let connection = Connection::connect_to_env().ok()?;
    let (globals, _queue) = registry_queue_init::<Nothing>(&connection).ok()?;
    Some(
        globals
            .contents()
            .clone_list()
            .into_iter()
            .map(|global| global.interface)
            .collect(),
    )
}

async fn register() -> ashpd::Result<()> {
    ashpd::register_host_app(config::APP_ID.parse()?).await
}

/// Tell the portal who is asking, so its dialogs name Skydive and its
/// permissions are kept under Skydive's ID. Without this the portal derives
/// the ID from the systemd unit, which is a different one for every way
/// the helper can be started. Needs xdg-desktop-portal 1.20 and the
/// desktop file the package installs; without either the helper stays
/// unidentified.
async fn identify() {
    static ONCE: OnceLock<()> = OnceLock::new();
    if ONCE.set(()).is_err() {
        return;
    }
    if let Err(err) = register().await {
        eprintln!(
            "skydive: the portal does not know {}: {err}",
            config::APP_ID
        );
        return;
    }
    // A restarted portal has forgotten the registration.
    runtime().spawn(async {
        let Ok(connection) = ashpd::zbus::Connection::session().await else {
            return;
        };
        let Ok(bus) = ashpd::zbus::fdo::DBusProxy::new(&connection).await else {
            return;
        };
        let Ok(mut owners) = bus
            .receive_name_owner_changed_with_args(&[(0, "org.freedesktop.portal.Desktop")])
            .await
        else {
            return;
        };
        while let Some(change) = owners.next().await {
            if change.args().is_ok_and(|args| args.new_owner().is_some()) {
                let _ = register().await;
            }
        }
    });
}

/// Whether the RemoteDesktop portal is implemented here: its frontend
/// exists on every desktop, a backend behind it does not.
async fn remote_desktop_answers() -> bool {
    let Ok(remote) = RemoteDesktop::new().await else {
        return false;
    };
    match remote.create_session(Default::default()).await {
        Ok(session) => {
            let _ = session.close().await;
            true
        }
        Err(_) => false,
    }
}

async fn screencast_answers() -> bool {
    match Screencast::new().await {
        Ok(screencast) => screencast.available_source_types().await.is_ok(),
        Err(_) => false,
    }
}

/// What the session offers. Run when the helper starts, so a desktop that
/// cannot be supported is named before anything is asked of the user.
pub fn probe() -> Result<Desktop, Unsupported> {
    let globals = wayland_globals();
    let has = |interface: &str| {
        globals
            .as_ref()
            .is_some_and(|globals| globals.iter().any(|global| global == interface))
    };
    let surfaces = if has("zwlr_layer_shell_v1") {
        Some(SurfaceKind::LayerShell {
            blur: has("ext_background_effect_manager_v1") || has("org_kde_kwin_blur_manager"),
        })
    } else if crate::x11::answers() {
        Some(SurfaceKind::X11)
    } else {
        None
    };
    let unsupported = |reason: &str| Unsupported {
        reason: reason.to_string(),
        surfaces,
    };
    if globals.is_none() {
        return Err(unsupported("Skydive needs a Wayland session"));
    }
    let (screencast, remote_desktop) = runtime().block_on(async {
        identify().await;
        (screencast_answers().await, remote_desktop_answers().await)
    });
    if !screencast {
        return Err(unsupported(
            "This desktop has no screen-sharing portal (xdg-desktop-portal ScreenCast)",
        ));
    }
    let input = if has("zwlr_virtual_pointer_manager_v1") && has("zwp_virtual_keyboard_manager_v1")
    {
        InputKind::Wlr
    } else if remote_desktop {
        InputKind::Ei
    } else {
        return Err(unsupported(
            "This desktop gives no way to control the pointer and keyboard",
        ));
    };
    match surfaces {
        Some(surfaces) => Ok(Desktop { input, surfaces }),
        None => Err(unsupported(
            "This desktop has neither layer-shell nor XWayland for Skydive's surfaces",
        )),
    }
}

/// The monitor a session shares, as the portal describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    /// Size in logical pixels.
    pub size: (u32, u32),
    /// Position in the compositor's logical space, where the portal tells.
    pub position: Option<(i32, i32)>,
    /// The name that pairs the stream with an output or a libei region.
    pub mapping_id: Option<String>,
}

/// What a session was given to control the desktop with.
pub enum Access {
    /// Nothing from the portal: the compositor's virtual input protocols.
    Wlr,
    Ei {
        /// The libei socket.
        socket: OwnedFd,
        /// None where the desktop has no Clipboard portal (COSMIC).
        clipboard: Option<Clipboard>,
    },
}

/// The portal session's clipboard: how text the layout cannot type gets in
/// where the compositor has no `ei_text`.
pub struct Clipboard {
    portal: Arc<ClipboardPortal>,
    session: Arc<Session<RemoteDesktop>>,
    text: Arc<Mutex<String>>,
}

impl Clipboard {
    /// Offer `text` as the selection; the compositor fetches it when
    /// something pastes.
    pub fn offer(&self, text: &str) -> Result<()> {
        *self.text.lock().unwrap() = text.to_owned();
        runtime()
            .block_on(self.portal.set_selection(
                &self.session,
                SetSelectionOptions::default().set_mime_types(TEXT_MIME_TYPES),
            ))
            .context("Clipboard.SetSelection")
    }
}

/// Why a session did not get its share.
#[derive(Debug)]
pub enum Refused {
    Declined,
    /// GNOME's dialog was confirmed with "Allow Remote Interaction" off.
    NoRemoteInteraction,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Refused {
    fn from(err: anyhow::Error) -> Self {
        Self::Failed(err)
    }
}

/// One portal session: a shared monitor, and with libei the right to give
/// input. Dropping it ends the share.
pub struct Share {
    /// PipeWire remote with access to the shared monitor.
    pub pipewire: OwnedFd,
    pub node_id: u32,
    pub monitor: Monitor,
    /// The stream reports the pointer position instead of drawing it.
    pub cursor_metadata: bool,
    /// Taken by the input backend.
    pub access: Option<Access>,
    /// Fires when the desktop ends the share (its own indicator, a
    /// restarted portal).
    pub closed: Receiver<()>,
    /// Closes the portal session.
    end: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            end();
        }
    }
}

/// Ask the desktop for a monitor and, with libei, for input; shows the
/// portal dialog unless the stored restore token is still valid.
/// `want_cursor_metadata` asks for the pointer position on each frame
/// where the portal can give it.
pub fn share(input: InputKind, want_cursor_metadata: bool) -> Result<Share, Refused> {
    runtime().block_on(async {
        identify().await;
        match input {
            InputKind::Wlr => share_screen(want_cursor_metadata).await,
            InputKind::Ei => share_screen_and_input(want_cursor_metadata).await,
        }
    })
}

/// Forget which screen was shared: the next session asks again.
pub fn forget() {
    let _ = std::fs::remove_file(config::restore_token());
}

fn stored_token() -> Option<String> {
    std::fs::read_to_string(config::restore_token()).ok()
}

/// Restore tokens are single-use: keep the new one, or none.
fn store_token(token: Option<&str>) -> Result<()> {
    let path = config::restore_token();
    match token {
        Some(token) => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, token)?;
        }
        None => forget(),
    }
    Ok(())
}

async fn cursor_mode(screencast: &Screencast, want_metadata: bool) -> CursorMode {
    let available = screencast
        .available_cursor_modes()
        .await
        .unwrap_or(CursorMode::EMBEDDED);
    if want_metadata && available.contains(CursorMode::METADATA) {
        CursorMode::METADATA
    } else {
        CursorMode::EMBEDDED
    }
}

fn monitor_of(streams: &[Stream]) -> Result<(u32, Monitor)> {
    let stream = streams
        .first()
        .ok_or_else(|| anyhow!("the portal shared no monitor"))?;
    let size = stream
        .size()
        .map(|(w, h)| (w as u32, h as u32))
        .ok_or_else(|| anyhow!("the portal did not report the monitor size"))?;
    Ok((
        stream.pipe_wire_node_id(),
        Monitor {
            size,
            position: stream.position(),
            mapping_id: stream.mapping_id().map(str::to_string),
        },
    ))
}

/// Watch a session until it ends: report the desktop closing it, and
/// give back what closes it from our side.
fn watch<T>(
    session: Arc<Session<T>>,
    keep: impl Send + 'static,
) -> (Receiver<()>, Box<dyn FnOnce() + Send>)
where
    T: ashpd::desktop::SessionPortal + Send + Sync + 'static,
{
    let (closed_tx, closed) = mpsc::channel();
    let (ended_tx, ended) = tokio::sync::oneshot::channel::<()>();
    let watched = session.clone();
    runtime().spawn(async move {
        let Ok(signal) = watched.receive_closed().await else {
            return;
        };
        let mut signal = Box::pin(signal);
        tokio::select! {
            Some(_) = signal.next() => {
                let _ = closed_tx.send(());
            }
            _ = ended => {}
        }
    });
    let end = Box::new(move || {
        let _ = ended_tx.send(());
        let _ = runtime().block_on(session.close());
        drop(keep);
    });
    (closed, end)
}

/// The portal steps of a session, given up when the desktop closes the
/// session under them: a desktop whose screencast fails to start closes it
/// and may never answer `Start`.
async fn until_closed<T, R>(
    session: &Session<T>,
    steps: impl Future<Output = Result<R, Refused>>,
) -> Result<R, Refused>
where
    T: ashpd::desktop::SessionPortal,
{
    let closed = session.receive_closed().await.context("Session.Closed")?;
    let mut closed = Box::pin(closed);
    tokio::select! {
        result = steps => result,
        _ = closed.next() => Err(anyhow!("the desktop closed the screen share").into()),
    }
}

async fn select_monitor(
    screencast: &Screencast,
    session: &Session<impl IsScreencastSession>,
    cursor: CursorMode,
    restore: Option<Option<&str>>,
) -> Result<()> {
    let mut options = SelectSourcesOptions::default()
        .set_cursor_mode(cursor)
        .set_sources(SourceType::MONITOR)
        .set_multiple(false);
    // In a session with RemoteDesktop the choice is remembered by
    // `SelectDevices`, not here.
    if let Some(token) = restore {
        options = options
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token);
    }
    screencast
        .select_sources(session, options)
        .await?
        .response()
        .context("ScreenCast.SelectSources")?;
    Ok(())
}

async fn share_screen(want_cursor_metadata: bool) -> Result<Share, Refused> {
    let screencast = Screencast::new().await.context("ScreenCast portal")?;
    let session = screencast
        .create_session(Default::default())
        .await
        .context("ScreenCast.CreateSession")?;
    let opened = until_closed(&session, async {
        let cursor = cursor_mode(&screencast, want_cursor_metadata).await;
        let token = stored_token();
        select_monitor(&screencast, &session, cursor, Some(token.as_deref())).await?;
        let started = screencast
            .start(&session, None, Default::default())
            .await
            .context("ScreenCast.Start")?
            .response()
            .map_err(|_| Refused::Declined)?;
        store_token(started.restore_token())?;
        let (node_id, monitor) = monitor_of(started.streams())?;
        let pipewire = screencast
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .context("ScreenCast.OpenPipeWireRemote")?;
        Ok::<_, Refused>((pipewire, node_id, monitor, cursor))
    })
    .await;
    let (pipewire, node_id, monitor, cursor) = match opened {
        Ok(opened) => opened,
        Err(refused) => {
            let _ = session.close().await;
            return Err(refused);
        }
    };
    let (closed, end) = watch(Arc::new(session), screencast);
    Ok(Share {
        pipewire,
        node_id,
        monitor,
        cursor_metadata: cursor == CursorMode::METADATA,
        access: Some(Access::Wlr),
        closed,
        end: Some(end),
    })
}

async fn share_screen_and_input(want_cursor_metadata: bool) -> Result<Share, Refused> {
    let remote = RemoteDesktop::new().await.context("RemoteDesktop portal")?;
    let screencast = Screencast::new().await.context("ScreenCast portal")?;
    let session = Arc::new(
        remote
            .create_session(Default::default())
            .await
            .context("RemoteDesktop.CreateSession")?,
    );
    let opened = until_closed(&session, async {
        let token = stored_token();
        remote
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref()),
            )
            .await
            .context("RemoteDesktop.SelectDevices")?
            .response()
            .context("RemoteDesktop.SelectDevices")?;
        let cursor = cursor_mode(&screencast, want_cursor_metadata).await;
        select_monitor(&screencast, &session, cursor, None).await?;
        let clipboard = match ClipboardPortal::new().await {
            Ok(portal) => portal
                .request(&session, Default::default())
                .await
                .is_ok()
                .then_some(portal),
            Err(_) => None,
        };
        let started = remote
            .start(&session, None, Default::default())
            .await
            .context("RemoteDesktop.Start")?
            .response()
            .map_err(|_| Refused::Declined)?;
        if !started
            .devices()
            .contains(DeviceType::KEYBOARD | DeviceType::POINTER)
        {
            // The stored choice would give the same session without a dialog.
            forget();
            return Err(Refused::NoRemoteInteraction);
        }
        store_token(started.restore_token())?;
        let (node_id, monitor) = monitor_of(started.streams())?;
        let pipewire = screencast
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .context("ScreenCast.OpenPipeWireRemote")?;
        let socket = remote
            .connect_to_eis(&session, Default::default())
            .await
            .context("RemoteDesktop.ConnectToEIS")?;
        let clipboard = match clipboard.filter(|_| started.is_clipboard_enabled()) {
            Some(portal) => Some(serve_clipboard(Arc::new(portal), session.clone()).await?),
            None => None,
        };
        Ok::<_, Refused>((pipewire, node_id, monitor, cursor, socket, clipboard))
    })
    .await;
    let (pipewire, node_id, monitor, cursor, socket, clipboard) = match opened {
        Ok(opened) => opened,
        Err(refused) => {
            let _ = session.close().await;
            return Err(refused);
        }
    };
    let (closed, end) = watch(session, (remote, screencast));
    Ok(Share {
        pipewire,
        node_id,
        monitor,
        cursor_metadata: cursor == CursorMode::METADATA,
        access: Some(Access::Ei { socket, clipboard }),
        closed,
        end: Some(end),
    })
}

/// Answer paste requests with the text last offered. Subscribed before
/// returning, so no request is missed.
async fn serve_clipboard(
    portal: Arc<ClipboardPortal>,
    session: Arc<Session<RemoteDesktop>>,
) -> Result<Clipboard> {
    let text = Arc::new(Mutex::new(String::new()));
    let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel();
    {
        let (portal, session, text) = (portal.clone(), session.clone(), text.clone());
        runtime().spawn(async move {
            let mut transfers = match portal.receive_selection_transfer::<RemoteDesktop>().await {
                Ok(stream) => {
                    let _ = subscribed_tx.send(Ok(()));
                    Box::pin(stream)
                }
                Err(err) => {
                    let _ = subscribed_tx.send(Err(err));
                    return;
                }
            };
            while let Some((_, _mime, serial)) = transfers.next().await {
                let bytes = text.lock().unwrap().clone().into_bytes();
                let written = match portal.selection_write(&session, serial).await {
                    Ok(fd) => {
                        let fd: OwnedFd = fd.into();
                        std::fs::File::from(fd).write_all(&bytes).is_ok()
                    }
                    Err(_) => false,
                };
                let _ = portal.selection_write_done(&session, serial, written).await;
            }
        });
    }
    subscribed_rx
        .await
        .context("clipboard task")?
        .context("Clipboard.SelectionTransfer")?;
    Ok(Clipboard {
        portal,
        session,
        text,
    })
}
