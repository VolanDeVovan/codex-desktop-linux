//! Skydive's surfaces: a click-through overlay for the model's drawings
//! and pointer, the composer pill at the top centre (the blossom in voice
//! mode) and the status pill under it.
//!
//! The surfaces own nothing but their windows and the text being typed.
//! They draw the last `Snapshot` the core published and send back what the
//! user did as `UiAction`s. A view redraws when the snapshot changes, and
//! asks for frames only while something in it moves.

mod overlay;
mod shell;
mod views;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, AppContext as _};
use tokio::sync::watch;

use crate::desktop::{Rect, Surfaces};
use crate::state::{Dismiss, Snapshot};

/// What the user did on a surface, and what the surfaces found out.
#[derive(Debug)]
pub enum UiAction {
    /// A typed request.
    Submit(String),
    /// A click on the resting composer: take the keyboard.
    Focus,
    /// Enter on an empty composer: give the keyboard back.
    Unfocus,
    /// Esc with nothing typed.
    Escape,
    ToggleVoice,
    /// A click on the blossom.
    VoiceOff,
    Stop,
    Hide,
    /// The status pill's "Erase drawings" (GNOME, where the overlay takes
    /// no clicks).
    ClearDrawings,
    /// A button of the composer's issue.
    Issue(crate::issue::Action),
    /// The microphone off and on again, voice going on.
    ToggleMute,
    Dismiss(Dismiss),
    /// The × of a drawing: its marks, by number.
    Erase(Vec<u64>),
    /// Where the pills are on the shared output, in its logical pixels;
    /// None when they could not be put on that output.
    Placed(Option<Vec<Rect>>),
    /// Resume, or Continue now: the user's control or the pause ends, the
    /// review goes on.
    Go,
    Pause,
    /// What the user took becomes a pause.
    KeepControl,
    /// The review card's Cancel.
    CancelReview,
}

/// The snapshot the views draw, as an entity they observe.
pub(crate) struct Shown(pub Arc<Snapshot>);

pub(crate) type Act = Rc<dyn Fn(UiAction)>;

/// Run the surfaces on this thread until the core is gone (its end of
/// `snapshots` dropped) or the display is. An error is a desktop the
/// surfaces cannot be drawn on.
pub fn run(
    surfaces: Surfaces,
    mut snapshots: watch::Receiver<Arc<Snapshot>>,
    act: impl Fn(UiAction) + 'static,
) -> anyhow::Result<()> {
    let (shell, application) = match surfaces {
        Surfaces::LayerShell { .. } => (
            shell::Shell::Layer,
            gpui_platform::linux(gpui::WindowingModes::WAYLAND),
        ),
        Surfaces::X11 => (
            shell::Shell::X11(Rc::new(crate::x11::X11::connect()?)),
            gpui_platform::linux(gpui::WindowingModes::X11),
        ),
    };
    let act: Act = Rc::new(act);
    let failure = Rc::new(RefCell::new(None));
    let failed = failure.clone();
    application.run(move |cx: &mut App| {
        cx.set_quit_mode(gpui::QuitMode::Explicit);
        let shown = cx.new(|_| Shown(snapshots.borrow().clone()));
        cx.spawn(async move |cx| {
            let mut windows = shell::Windows::new(shell, shown.clone(), act);
            loop {
                let snapshot = snapshots.borrow_and_update().clone();
                shown.update(cx, |shown, cx| {
                    shown.0 = snapshot.clone();
                    cx.notify();
                });
                if let Err(err) = windows.sync(&snapshot, cx).await {
                    *failed.borrow_mut() = Some(err);
                    break;
                }
                if snapshots.changed().await.is_err() {
                    break;
                }
            }
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    match failure.take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
