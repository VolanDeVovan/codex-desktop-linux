//! Skydive's own global shortcuts, through the GlobalShortcuts portal where
//! the desktop has one (KDE Plasma, GNOME 48 and later, Hyprland; niri
//! through xdg-desktop-portal-gnome from its next release). The defaults are
//! macOS's: Ctrl+Space opens Skydive, Ctrl+Shift+Period stops it. The
//! desktop asks the user once and keeps them; the user may pick other keys
//! there. A desktop without the portal (sway and other wlroots desktops,
//! niri 26.04) binds the CLI instead: `codex-skydive-linux toggle`, `stop`
//! and `continue`.

use anyhow::{Context as _, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;

use super::Bus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    /// Open Skydive, or hide it.
    Open,
    Stop,
    /// Let a review go on before its countdown ends (macOS: Tab).
    Continue,
}

impl Shortcut {
    const ALL: [Shortcut; 3] = [Shortcut::Open, Shortcut::Stop, Shortcut::Continue];

    fn id(self) -> &'static str {
        match self {
            Shortcut::Open => "open",
            Shortcut::Stop => "stop",
            Shortcut::Continue => "continue",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Shortcut::Open => "Open Skydive",
            Shortcut::Stop => "Stop Skydive",
            Shortcut::Continue => "Continue a review now",
        }
    }

    /// In the shortcuts specification's words. Continue has none: macOS
    /// takes Tab only while a review counts down, which a desktop's
    /// shortcuts cannot do, and Tab for good would be no Tab anywhere.
    fn preferred(self) -> Option<&'static str> {
        match self {
            Shortcut::Open => Some("CTRL+space"),
            Shortcut::Stop => Some("CTRL+SHIFT+period"),
            Shortcut::Continue => None,
        }
    }

    fn named(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|shortcut| shortcut.id() == id)
    }
}

/// The shortcuts the desktop bound, each with its keys as the desktop
/// describes them (empty: bound to nothing yet).
pub type Bound = Vec<(Shortcut, String)>;

/// Bind Skydive's shortcuts, then pass on every press for as long as the
/// returned future runs. `bound` hears what the desktop agreed to, again
/// whenever the user changes it there.
pub async fn serve(
    bus: Bus,
    bound: impl Fn(Bound) + 'static,
    pressed: impl Fn(Shortcut) + 'static,
) -> Result<()> {
    let portal = GlobalShortcuts::with_connection(bus.connection().clone())
        .await
        .context("the desktop has no GlobalShortcuts portal")?;
    let session = portal
        .create_session(Default::default())
        .await
        .context("GlobalShortcuts: CreateSession")?;
    let wanted: Vec<NewShortcut> = Shortcut::ALL
        .into_iter()
        .map(|shortcut| {
            NewShortcut::new(shortcut.id(), shortcut.description())
                .preferred_trigger(shortcut.preferred())
        })
        .collect();
    let response = portal
        .bind_shortcuts(&session, &wanted, None, Default::default())
        .await
        .context("GlobalShortcuts: BindShortcuts")?
        .response()
        .context("the shortcuts were not bound")?;
    let describe = |shortcuts: &[ashpd::desktop::global_shortcuts::Shortcut]| -> Bound {
        shortcuts
            .iter()
            .filter_map(|shortcut| {
                Some((
                    Shortcut::named(shortcut.id())?,
                    shortcut.trigger_description().to_string(),
                ))
            })
            .collect()
    };
    bound(describe(response.shortcuts()));

    // The portal signals this connection only, and it has this one
    // session; the session lives as long as this future.
    let _session = session;
    let mut activated = portal.receive_activated().await?;
    let mut changed = portal.receive_shortcuts_changed().await?;
    loop {
        tokio::select! {
            Some(press) = activated.next() => {
                if let Some(shortcut) = Shortcut::named(press.shortcut_id()) {
                    pressed(shortcut);
                }
            }
            Some(change) = changed.next() => bound(describe(change.shortcuts())),
            else => return Ok(()),
        }
    }
}

/// How the settings page and the README name a shortcut's keys.
pub fn describe(bound: &Bound) -> Option<String> {
    let named = |shortcut: Shortcut| {
        bound
            .iter()
            .find(|(bound, keys)| *bound == shortcut && !keys.is_empty())
            .map(|(_, keys)| keys.clone())
    };
    let parts: Vec<String> = Shortcut::ALL
        .into_iter()
        .filter_map(|shortcut| {
            named(shortcut).map(|keys| format!("{}: {keys}", shortcut.description()))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortcuts_are_macs_and_named_back() {
        assert_eq!(Shortcut::Open.preferred(), Some("CTRL+space"));
        assert_eq!(Shortcut::Stop.preferred(), Some("CTRL+SHIFT+period"));
        for shortcut in Shortcut::ALL {
            assert_eq!(Shortcut::named(shortcut.id()), Some(shortcut));
        }
        let bound = vec![
            (Shortcut::Open, "Ctrl+Space".to_string()),
            (Shortcut::Continue, String::new()),
        ];
        assert_eq!(
            describe(&bound).as_deref(),
            Some("Open Skydive: Ctrl+Space")
        );
        assert_eq!(describe(&Vec::new()), None);
    }
}
