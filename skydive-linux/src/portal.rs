//! One xdg-desktop-portal session that both shares a monitor (ScreenCast)
//! and accepts input (RemoteDesktop): one permission dialog, then a restore
//! token so later sessions start without it.

use std::os::fd::OwnedFd;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};

pub struct DesktopSession {
    // Dropping the session closes it; keep the proxies alive with it.
    _remote: RemoteDesktop,
    _session: Session<RemoteDesktop>,
    /// PipeWire remote with access to the shared monitor.
    pub pipewire_fd: OwnedFd,
    pub node_id: u32,
    /// Monitor size in logical pixels, as the portal reports it.
    pub size: (u32, u32),
    /// libei socket for input.
    pub eis_fd: OwnedFd,
}

fn token_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
        });
    base.join("codex-skydive-linux/portal-restore-token")
}

pub async fn open() -> Result<DesktopSession> {
    let token_file = token_path();
    let token = std::fs::read_to_string(&token_file).ok();

    let remote = RemoteDesktop::new()
        .await
        .context("no RemoteDesktop portal on this desktop")?;
    let screencast = Screencast::new()
        .await
        .context("no ScreenCast portal on this desktop")?;
    let session = remote
        .create_session(CreateSessionOptions::default())
        .await
        .context("RemoteDesktop.CreateSession")?;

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
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false),
        )
        .await?
        .response()
        .context("ScreenCast.SelectSources")?;

    let selected = remote
        .start(&session, None, StartOptions::default())
        .await?
        .response()
        .context("the user declined screen sharing and remote control")?;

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

    Ok(DesktopSession {
        _remote: remote,
        _session: session,
        pipewire_fd,
        node_id,
        size,
        eis_fd,
    })
}
