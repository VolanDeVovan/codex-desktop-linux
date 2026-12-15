//! One xdg-desktop-portal session that both shares a monitor (ScreenCast)
//! and accepts input (RemoteDesktop): one permission dialog, then a restore
//! token so later sessions start without it. The same session owns the
//! clipboard, which is how text outside the keyboard layout gets in.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::clipboard::{Clipboard, RequestClipboardOptions, SetSelectionOptions};
use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
pub use ashpd::desktop::screencast::CursorMode;
use ashpd::desktop::screencast::{Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use futures_util::StreamExt;

const TEXT_MIME_TYPES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

pub struct DesktopSession {
    // Dropping the session closes it; keep the proxies and the runtime that
    // drives them alive with it.
    _remote: RemoteDesktop,
    _session: Arc<Session<RemoteDesktop>>,
    runtime: Arc<tokio::runtime::Runtime>,
    /// None where the desktop has RemoteDesktop but no Clipboard portal
    /// (COSMIC): text the layout cannot type is then refused.
    clipboard: Option<Arc<Clipboard>>,
    clipboard_text: Arc<Mutex<String>>,
    /// PipeWire remote with access to the shared monitor.
    pub pipewire_fd: OwnedFd,
    pub node_id: u32,
    /// Monitor size in logical pixels, as the portal reports it.
    pub size: (u32, u32),
    /// libei socket for input.
    pub eis_fd: OwnedFd,
}

/// The desktop has no RemoteDesktop portal (niri, sway): the screen can be
/// shared, input cannot be given.
#[derive(Debug)]
pub struct NoRemoteDesktop(String);

impl std::fmt::Display for NoRemoteDesktop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no RemoteDesktop portal on this desktop: {}", self.0)
    }
}

impl std::error::Error for NoRemoteDesktop {}

/// A ScreenCast-only portal session: Skydive looks, the user acts.
pub struct ViewSession {
    _screencast: Screencast,
    _session: Session<Screencast>,
    _runtime: Arc<tokio::runtime::Runtime>,
    pub pipewire_fd: OwnedFd,
    pub node_id: u32,
    pub size: (u32, u32),
}

/// What the desktop lets Skydive do.
pub enum Desktop {
    /// Screen and input.
    Control(DesktopSession),
    /// Screen only.
    View(ViewSession),
}

/// Open the full session, or the view-only one where the desktop has no
/// RemoteDesktop portal.
pub fn open_any(cursor: CursorMode) -> Result<Desktop> {
    let forced = std::env::var_os("SKYDIVE_VIEW_ONLY").is_some();
    if !forced {
        match open_with(cursor) {
            Ok(session) => return Ok(Desktop::Control(session)),
            Err(err) if err.downcast_ref::<NoRemoteDesktop>().is_some() => {
                eprintln!("skydive: {err}; sharing the screen without input");
            }
            Err(err) => return Err(err),
        }
    }
    let runtime = Arc::new(tokio::runtime::Runtime::new()?);
    runtime
        .clone()
        .block_on(open_view(runtime))
        .map(Desktop::View)
}

async fn open_view(runtime: Arc<tokio::runtime::Runtime>) -> Result<ViewSession> {
    let token_file = token_path().with_file_name("portal-restore-token-view");
    let token = std::fs::read_to_string(&token_file).ok();
    let screencast = Screencast::new()
        .await
        .context("no ScreenCast portal on this desktop")?;
    let session = screencast
        .create_session(CreateSessionOptions::default())
        .await
        .context("ScreenCast.CreateSession")?;
    screencast
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                // The user's own pointer belongs in the picture.
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?
        .response()
        .context("ScreenCast.SelectSources")?;
    let selected = screencast
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("the user declined screen sharing")?;
    if let Some(new_token) = selected.restore_token() {
        if let Some(dir) = token_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&token_file, new_token)?;
    }
    let stream = selected
        .streams()
        .first()
        .ok_or_else(|| anyhow!("the portal shared no monitor"))?;
    let node_id = stream.pipe_wire_node_id();
    let size = stream
        .size()
        .map(|(w, h)| (w as u32, h as u32))
        .ok_or_else(|| anyhow!("the portal did not report the monitor size"))?;
    let pipewire_fd = screencast
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("ScreenCast.OpenPipeWireRemote")?;
    Ok(ViewSession {
        _screencast: screencast,
        _session: session,
        _runtime: runtime,
        pipewire_fd,
        node_id,
        size,
    })
}

fn token_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
        });
    base.join("codex-skydive-linux/portal-restore-token")
}

/// Puts text on the clipboard of the portal session; cheap to clone and
/// usable from any thread.
#[derive(Clone)]
pub struct Paster {
    runtime: Arc<tokio::runtime::Runtime>,
    session: Arc<Session<RemoteDesktop>>,
    clipboard: Option<Arc<Clipboard>>,
    text: Arc<Mutex<String>>,
}

impl Paster {
    /// Offer `text` as the clipboard selection; the compositor fetches it
    /// when something pastes.
    pub fn set_text(&self, text: &str) -> Result<()> {
        let clipboard = self.clipboard.as_ref().ok_or_else(|| {
            anyhow!("this desktop has no Clipboard portal: only text the keyboard layout has can be typed")
        })?;
        *self.text.lock().unwrap() = text.to_owned();
        self.runtime
            .block_on(clipboard.set_selection(
                &self.session,
                SetSelectionOptions::default().set_mime_types(TEXT_MIME_TYPES),
            ))
            .context("Clipboard.SetSelection")
    }
}

impl DesktopSession {
    pub fn paster(&self) -> Paster {
        Paster {
            runtime: self.runtime.clone(),
            session: self._session.clone(),
            clipboard: self.clipboard.clone(),
            text: self.clipboard_text.clone(),
        }
    }
}

/// Open the session; shows the portal dialog unless a stored restore token
/// is still valid.
pub fn open() -> Result<DesktopSession> {
    open_with(CursorMode::EMBEDDED)
}

/// `CursorMode::METADATA` keeps the cursor out of the frames and reports
/// its position with each buffer: the caller draws it and can tell when
/// the user moves the pointer.
pub fn open_with(cursor: CursorMode) -> Result<DesktopSession> {
    let runtime = Arc::new(tokio::runtime::Runtime::new()?);
    runtime.clone().block_on(open_async(runtime, cursor))
}

async fn open_async(
    runtime: Arc<tokio::runtime::Runtime>,
    cursor: CursorMode,
) -> Result<DesktopSession> {
    let token_file = token_path();
    let token = std::fs::read_to_string(&token_file).ok();

    let remote = RemoteDesktop::new()
        .await
        .map_err(|err| NoRemoteDesktop(err.to_string()))?;
    let screencast = Screencast::new()
        .await
        .context("no ScreenCast portal on this desktop")?;
    let clipboard = Clipboard::new().await.ok();
    let session = remote
        .create_session(CreateSessionOptions::default())
        .await
        .map_err(|err| NoRemoteDesktop(err.to_string()))?;

    remote
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?
        .response()
        .context("RemoteDesktop.SelectDevices")?;
    screencast
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false),
        )
        .await?
        .response()
        .context("ScreenCast.SelectSources")?;

    let clipboard = match clipboard {
        Some(clipboard) => clipboard
            .request(&session, RequestClipboardOptions::default())
            .await
            .is_ok()
            .then_some(clipboard),
        None => None,
    };

    let selected = remote
        .start(&session, None, StartOptions::default())
        .await?
        .response()
        .context("the user declined screen sharing and remote control")?;

    let clipboard = clipboard.filter(|_| selected.is_clipboard_enabled());
    if clipboard.is_none() {
        eprintln!(
            "skydive: no clipboard from the portal; text outside the keyboard layout cannot be entered"
        );
    }
    if let Some(new_token) = selected.restore_token() {
        if let Some(dir) = token_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&token_file, new_token)?;
    }
    let stream = selected
        .streams()
        .first()
        .ok_or_else(|| anyhow!("the portal shared no monitor"))?;
    let node_id = stream.pipe_wire_node_id();
    let size = stream
        .size()
        .map(|(w, h)| (w as u32, h as u32))
        .ok_or_else(|| anyhow!("the portal did not report the monitor size"))?;

    let pipewire_fd = screencast
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("ScreenCast.OpenPipeWireRemote")?;
    let eis_fd = remote
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await
        .context("RemoteDesktop.ConnectToEIS")?;

    // Answer paste requests with the current text. Subscribed before
    // returning, so no request is missed.
    let clipboard = clipboard.map(Arc::new);
    let clipboard_text = Arc::new(Mutex::new(String::new()));
    let session = Arc::new(session);
    let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel();
    if let Some(clipboard) = clipboard.clone() {
        let text = clipboard_text.clone();
        let session = session.clone();
        runtime.spawn(async move {
            let transfers = clipboard
                .receive_selection_transfer::<RemoteDesktop>()
                .await;
            let mut transfers = match transfers {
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
                let ok = match clipboard.selection_write(&session, serial).await {
                    Ok(fd) => {
                        let fd: OwnedFd = fd.into();
                        std::fs::File::from(fd).write_all(&bytes).is_ok()
                    }
                    Err(_) => false,
                };
                let _ = clipboard.selection_write_done(&session, serial, ok).await;
            }
        });
    } else {
        let _ = subscribed_tx.send(Ok(()));
    }
    subscribed_rx
        .await?
        .context("Clipboard.SelectionTransfer")?;

    Ok(DesktopSession {
        _remote: remote,
        _session: session,
        runtime,
        clipboard,
        clipboard_text,
        pipewire_fd,
        node_id,
        size,
        eis_fd,
    })
}
