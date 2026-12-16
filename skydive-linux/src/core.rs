//! The core: the one place where the helper's state changes.
//!
//! One thread with a single-threaded runtime. Everything that happens
//! arrives as an `Event` on one channel: a line from the CLI, a line from
//! ChatGPT, something the user did on a surface, something a session's
//! pipeline, hands or tasks have to say. The core handles one at a time,
//! and then publishes what the surfaces should show. Between events it
//! sleeps: until the next one, or until the nearest deadline.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::config::{self, Change, Settings};
use crate::desktop::exclude;
use crate::desktop::lock::{self, Locker, Watched};
use crate::desktop::shortcuts::{self, Desk, Shortcut};
use crate::desktop::{Bus, Route, Surfaces, Survey, survey};
use crate::issue;
use crate::media;
use crate::server::Backend;
use crate::session::{Outcome, Post, Session, SessionEvent, Start};
use crate::sockets::{self, FromChatGpt, Request, Seat};
use crate::state::{DebugKind, Dismiss, HISTORY_KEPT, Phase, Snapshot, State};
use crate::takeover::Control;
use crate::ui::UiAction;

/// A second Esc within this long stops the task.
const ESCAPE_AGAIN: Duration = Duration::from_secs(1);

/// Why a session stops, in macOS's words where it has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopReason {
    EscapeTwice,
    /// Skydive's stop shortcut, or the `stop` command a desktop binds.
    Shortcut,
    Composer,
    /// The sidebar button in ChatGPT.
    ChatGpt,
    /// Nobody watching and nothing to do.
    Hidden,
    Sleep,
    Quit,
}

impl StopReason {
    fn words(self) -> &'static str {
        match self {
            StopReason::EscapeTwice => "Escape pressed twice",
            StopReason::Shortcut => "Stop shortcut pressed",
            StopReason::Composer => "Stopped from composer",
            StopReason::ChatGpt => "Stopped from ChatGPT",
            StopReason::Hidden => "Composer hidden",
            StopReason::Sleep => "System going to sleep",
            StopReason::Quit => "Skydive quit",
        }
    }
}

/// The composer's recall, kept between runs.
mod kept {
    use crate::config::state_dir;

    pub fn history() -> Vec<String> {
        std::fs::read_to_string(state_dir().join("history.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn keep_history(history: &[String]) {
        let _ = std::fs::create_dir_all(state_dir());
        if let Ok(text) = serde_json::to_string(history) {
            let _ = std::fs::write(state_dir().join("history.json"), text);
        }
    }
}

pub enum Event {
    Request(Request),
    /// From the connection to ChatGPT with this number.
    ChatGpt(u64, FromChatGpt),
    Ui(UiAction),
    /// From the session with this number.
    Session(u64, SessionEvent),
    /// xdg-desktop-portal appeared on the bus (true) or left it.
    PortalOwner(bool),
    /// One of Skydive's global shortcuts was pressed.
    Shortcut(Shortcut),
    /// What the desktop does with Skydive's global shortcuts.
    Shortcuts(Desk),
    /// The desktop locked or unlocked, or goes to sleep.
    Watched(Watched),
    /// The surfaces are gone (the display connection died), or the
    /// process was asked to end (SIGTERM).
    Quit,
}

/// The connection to ChatGPT's settings socket.
struct ChatGpt {
    id: u64,
    lines: mpsc::UnboundedSender<String>,
    /// ChatGPT started this helper, and the helper goes away with it.
    owner: bool,
}

/// What the main thread holds of the core.
pub struct Handle {
    pub events: mpsc::UnboundedSender<Event>,
    pub snapshots: watch::Receiver<Arc<Snapshot>>,
    /// What to make the surfaces of, once the desktop has been looked at
    /// and has something; closed if the helper leaves before that.
    pub surfaces: std::sync::mpsc::Receiver<Surfaces>,
    pub thread: std::thread::JoinHandle<()>,
}

struct Core {
    events: mpsc::UnboundedReceiver<Event>,
    sender: mpsc::UnboundedSender<Event>,
    snapshots: watch::Sender<Arc<Snapshot>>,
    surfaces: Option<std::sync::mpsc::Sender<Surfaces>>,
    bus: Option<Bus>,
    settings: Settings,
    state: State,
    session: Option<Session>,
    sessions: u64,
    chatgpt: Option<ChatGpt>,
    connections: u64,
    /// The launcher state ChatGPT was last told.
    launcher: String,
    last_escape: Option<Instant>,
    /// Who says the desktop is locked.
    lockers: Vec<Locker>,
    /// The desktop leaves Skydive's surfaces out of captures.
    own_hidden: bool,
    /// Asks the shortcuts portal for its dialog.
    configure: Option<mpsc::UnboundedSender<()>>,
    /// The next session offers without `dot_id` (Try Default).
    default_model: bool,
    leaving: bool,
}

/// Start the core on its own thread. `first` is the CLI line this process
/// was started for, `chatgpt` the settings socket it was started with.
pub fn start(seat: Seat, first: Option<String>, chatgpt: Option<(String, String)>) -> Handle {
    let (sender, events) = mpsc::unbounded_channel();
    let settings = Settings::load();
    let state = State {
        debug: settings.debug_overlay,
        history: kept::history(),
        ..State::default()
    };
    let (snapshots, shown) = watch::channel(Arc::new(state.snapshot(Instant::now())));
    let (surfaces, wanted) = std::sync::mpsc::channel();
    let core = Core {
        events,
        sender: sender.clone(),
        snapshots,
        surfaces: Some(surfaces),
        bus: None,
        settings,
        state,
        session: None,
        sessions: 0,
        chatgpt: None,
        connections: 0,
        launcher: String::new(),
        last_escape: None,
        lockers: Vec::new(),
        own_hidden: false,
        configure: None,
        default_model: false,
        leaving: false,
    };
    let thread = std::thread::Builder::new()
        .name("skydive-core".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the core");
            tokio::task::LocalSet::new().block_on(&runtime, core.run(seat, first, chatgpt));
        })
        .expect("the core's thread");
    Handle {
        events: sender,
        snapshots: shown,
        surfaces: wanted,
        thread,
    }
}

impl Core {
    async fn run(mut self, seat: Seat, first: Option<String>, chatgpt: Option<(String, String)>) {
        if let Err(err) = media::init() {
            eprintln!("skydive: {err:#}");
        }
        match seat.listener() {
            Ok(listener) => {
                let sender = self.sender.clone();
                tokio::task::spawn_local(sockets::serve(listener, move |request| {
                    let _ = sender.send(Event::Request(request));
                }));
            }
            Err(err) => eprintln!("skydive: the control socket: {err:#}"),
        }
        if let Some((path, token)) = chatgpt {
            self.attach(path, token, true);
        }
        // ChatGPT quits the helper with SIGTERM: the session says goodbye
        // and lets go of what it holds first.
        let sender = self.sender.clone();
        tokio::task::spawn_local(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut terminate) = signal(SignalKind::terminate()) {
                terminate.recv().await;
                let _ = sender.send(Event::Quit);
            }
        });
        self.look().await;
        self.watch_desktop();
        if let Some(bus) = &self.bus {
            match exclude::hide_from_capture(bus).await {
                Ok(hidden) => self.own_hidden = hidden,
                Err(err) => eprintln!("skydive: hiding Skydive from captures: {err:#}"),
            }
        }
        if let Some(line) = first {
            self.request(&line).await;
        }
        self.settle();

        while !(self.leaving && self.session.is_none()) {
            let now = Instant::now();
            let deadline = [
                self.session.as_ref().and_then(Session::deadline),
                self.state.next_change(now),
            ]
            .into_iter()
            .flatten()
            .min();
            let event = tokio::select! {
                event = self.events.recv() => event,
                _ = tokio::time::sleep_until(deadline.unwrap_or(now).into()), if deadline.is_some() => None,
            };
            match event {
                Some(event) => self.handle(event).await,
                None => self.clock(),
            }
            self.settle();
        }
        drop(seat);
    }

    /// The session bus, and on it: who Skydive is to the portal, and a
    /// watch on the portal's comings and goings.
    async fn connect_bus(&mut self) {
        let bus = match Bus::session().await {
            Ok(bus) => bus,
            Err(err) => return eprintln!("skydive: {err:#}"),
        };
        if let Err(err) = bus.register().await {
            eprintln!("skydive: the portal does not know this application by name: {err:#}");
        }
        let (watched, sender) = (bus.clone(), self.sender.clone());
        tokio::task::spawn_local(async move {
            let Ok(owners) = watched.portal_owners().await else {
                return;
            };
            let mut owners = std::pin::pin!(owners);
            while let Some(up) = owners.next().await {
                if sender.send(Event::PortalOwner(up)).is_err() {
                    return;
                }
            }
        });
        self.bus = Some(bus);
    }

    /// Skydive's global shortcuts, and the lock and sleep of the desktop.
    fn watch_desktop(&mut self) {
        let Some(bus) = self.bus.clone() else {
            return;
        };
        let (bound, pressed) = (self.sender.clone(), self.sender.clone());
        let shortcut_bus = bus.clone();
        let (configure, asked) = mpsc::unbounded_channel();
        self.configure = Some(configure);
        tokio::task::spawn_local(async move {
            let served = shortcuts::serve(
                shortcut_bus,
                asked,
                move |desk| {
                    let _ = bound.send(Event::Shortcuts(desk));
                },
                move |shortcut| {
                    let _ = pressed.send(Event::Shortcut(shortcut));
                },
            )
            .await;
            // Where the desktop has no such portal, the CLI is bound.
            if let Err(err) = served {
                eprintln!("skydive: global shortcuts: {err:#}");
            }
        });
        let watched = self.sender.clone();
        tokio::task::spawn_local(lock::serve(bus.connection().clone(), move |what| {
            let _ = watched.send(Event::Watched(what));
        }));
    }

    /// Look at the desktop, now. What is found is what the surfaces are
    /// made of and what the user is told; a session looks again for itself.
    async fn look(&mut self) -> Survey {
        if self.bus.is_none() {
            self.connect_bus().await;
        }
        let survey = survey(self.bus.as_ref()).await;
        self.state.surfaces = survey.surfaces();
        self.state.unsupported = survey.plan().err().map(|unsupported| unsupported.reason);
        if let Some(surfaces) = self.state.surfaces
            && let Some(wanted) = self.surfaces.take()
        {
            let _ = wanted.send(surfaces);
        }
        survey
    }

    async fn handle(&mut self, event: Event) {
        match event {
            Event::Request(request) => {
                let answer = self.request(&request.line).await;
                request.reply.send(&answer).await;
            }
            Event::ChatGpt(id, message) => {
                if self.chatgpt.as_ref().is_some_and(|link| link.id == id) {
                    self.chatgpt_says(message).await;
                }
            }
            Event::Ui(action) => self.ui(action).await,
            Event::Session(id, event) => {
                if self.sessions == id
                    && let Some(session) = &mut self.session
                    && let Some(outcome) = session.handle(event, &mut self.state)
                {
                    self.ended(outcome);
                }
            }
            Event::PortalOwner(up) => {
                if let Some(outcome) = self.session.as_mut().and_then(Session::portal_changed) {
                    self.ended(outcome);
                }
                // A new portal has not heard of this connection.
                if up && let Some(bus) = &self.bus {
                    let _ = bus.register().await;
                }
            }
            Event::Shortcut(shortcut) => match shortcut {
                Shortcut::Open => self.toggle(None).await,
                Shortcut::Stop => self.stop(StopReason::Shortcut),
                Shortcut::Pause => self.with_session(Session::toggle_pause),
                Shortcut::Continue => self.with_session(Session::go),
            },
            Event::Shortcuts(desk) => {
                self.state.continue_keys = desk.keys(Shortcut::Continue).map(str::to_string);
                self.settings.shortcuts = desk;
            }
            Event::Watched(Watched::Sleep(true)) => {
                self.state
                    .log
                    .add(DebugKind::Session, "the system goes to sleep");
                self.stop(StopReason::Sleep);
            }
            Event::Watched(Watched::Sleep(false)) => {}
            Event::Watched(Watched::Locked(locker, locked)) => {
                self.lockers.retain(|other| *other != locker);
                if locked {
                    self.lockers.push(locker);
                }
                self.state.locked = !self.lockers.is_empty();
            }
            Event::Quit => self.leave(),
        }
    }

    /// What the user wants of the session under way, if there is one.
    fn with_session(&mut self, wish: fn(&mut Session, &mut State) -> Option<Outcome>) {
        if let Some(session) = &mut self.session
            && let Some(outcome) = wish(session, &mut self.state)
        {
            self.ended(outcome);
        }
    }

    /// A deadline passed.
    fn clock(&mut self) {
        let now = Instant::now();
        if let Some(session) = &mut self.session
            && session.deadline().is_some_and(|deadline| deadline <= now)
            && let Some(outcome) = session.timeout(&mut self.state)
        {
            self.ended(outcome);
        }
    }

    /// After every event: what follows from the new state, and telling the
    /// surfaces and ChatGPT about it.
    fn settle(&mut self) {
        // The composer's keyboard and the lock pause the model.
        if let Some(session) = &mut self.session
            && let Some(outcome) = session.composer_focus(self.state.focused, &mut self.state)
        {
            self.ended(outcome);
        }
        if let Some(session) = &mut self.session
            && let Some(outcome) = session.set_locked(self.state.locked, &mut self.state)
        {
            self.ended(outcome);
        }
        if let Some(session) = &mut self.session {
            // Nothing to do and nobody watching.
            if !self.state.open
                && self.state.phase == Phase::Ready
                && !self.state.voice
                && let Some(outcome) = session.stop(StopReason::Hidden.words(), &mut self.state)
            {
                self.ended(outcome);
            }
        }
        let snapshot = self.state.snapshot(Instant::now());
        self.snapshots.send_if_modified(|shown| {
            let changed = **shown != snapshot;
            if changed {
                *shown = Arc::new(snapshot);
            }
            changed
        });
        let launcher = json!({
            "sequence": -1,
            "visible": self.state.open,
            "working": self.state.busy(),
            "settingsReady": true,
            "canReopen": true,
        })
        .to_string();
        if launcher != self.launcher && self.tell_chatgpt(&launcher) {
            self.launcher = launcher;
        }
    }

    fn tell_chatgpt(&self, line: &str) -> bool {
        self.chatgpt
            .as_ref()
            .is_some_and(|link| link.lines.send(line.to_string()).is_ok())
    }

    /// Connect to ChatGPT's settings socket.
    fn attach(&mut self, path: String, token: String, owner: bool) {
        self.connections += 1;
        let id = self.connections;
        let (lines, outgoing) = mpsc::unbounded_channel();
        let sender = self.sender.clone();
        tokio::task::spawn_local(sockets::chatgpt(path, token, outgoing, move |message| {
            let _ = sender.send(Event::ChatGpt(id, message));
        }));
        self.chatgpt = Some(ChatGpt { id, lines, owner });
        self.launcher.clear();
    }

    async fn chatgpt_says(&mut self, message: FromChatGpt) {
        match message {
            FromChatGpt::Line(request, reply) => {
                let _ = reply.send(self.settings_request(&request).await);
            }
            FromChatGpt::Gone { connected } => {
                let owner = self.chatgpt.take().is_some_and(|link| link.owner);
                if owner && connected {
                    self.leave();
                }
            }
        }
    }

    /// One line of the settings protocol. Lines with a sequence above zero
    /// are requests and get the settings back; the others are the
    /// launcher's verbs and get nothing.
    async fn settings_request(&mut self, request: &Value) -> Option<Value> {
        let sequence = request["sequence"].as_i64()?;
        if sequence <= 0 {
            let asked = |verb: &str| request[verb].as_bool() == Some(true);
            if asked("stop") {
                self.stop(StopReason::ChatGpt);
            } else if asked("open") {
                self.open(None).await;
            } else if asked("toggle") {
                self.toggle(None).await;
            } else if asked("hide") {
                self.hide();
            }
            return None;
        }
        let failed = |err: anyhow::Error| json!({ "sequence": sequence, "error": err.to_string() });
        if let Some(id) = request["id"].as_str() {
            let value = match &request["value"] {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => flag.to_string(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            match self.settings.apply(id, &value) {
                Ok(Change::Setting) => {
                    if let Err(err) = self.settings.save() {
                        return Some(failed(err));
                    }
                    if let Some(session) = &mut self.session {
                        session.set_pace(self.settings.pace());
                    }
                    self.state.debug = self.settings.debug_overlay;
                }
                Ok(Change::ForgetScreenShare) => {
                    config::restore::forget(Route::Portal);
                    config::restore::forget(Route::Wlr);
                }
                // As on macOS, not while a session holds the memory.
                Ok(Change::ResetMemory) if self.session.is_some() => {
                    return Some(failed(anyhow::anyhow!(
                        "Settings changed. Try again after the session ends."
                    )));
                }
                Ok(Change::ResetMemory) => {
                    if let Err(err) = crate::memory::store::reset_all(&crate::memory::root()) {
                        return Some(failed(err));
                    }
                    self.state.log.add(DebugKind::User, "memory reset");
                }
                Ok(Change::ConfigureShortcuts) => {
                    if let Some(configure) = &self.configure {
                        let _ = configure.send(());
                    }
                }
                Err(err) => return Some(failed(err)),
            }
        } else if request["refresh"].as_bool() == Some(true) {
            self.settings = Settings {
                shortcuts: self.settings.shortcuts.clone(),
                ..Settings::load()
            };
            self.state.debug = self.settings.debug_overlay;
        }
        Some(json!({ "sequence": sequence, "sections": self.settings.sections() }))
    }

    /// One line from the CLI.
    async fn request(&mut self, line: &str) -> String {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let token = Some(rest).filter(|token| !token.is_empty());
        match verb {
            "toggle" => self.toggle(token).await,
            "open" => self.open(token).await,
            "hide" => self.hide(),
            "voice" => self.set_voice(!self.state.voice).await,
            "stop" => self.stop(StopReason::Shortcut),
            "pause" => self.with_session(Session::toggle_pause),
            "continue" => self.with_session(Session::go),
            "submit" => self.submit(rest).await,
            "settings" => {
                if !self.tell_chatgpt("open-settings") {
                    return format!(
                        "ChatGPT Community is not running; the settings file is {}",
                        config::config_dir().join("settings.json").display()
                    );
                }
            }
            "status" => {
                let survey = self.look().await;
                return self.status(&survey).to_string();
            }
            "quit" => self.leave(),
            // ChatGPT started while this helper was already up.
            "attach" => {
                if let Some((path, token)) = rest.rsplit_once(' ') {
                    self.attach(path.to_string(), token.to_string(), false);
                }
            }
            _ => return format!("unknown command {verb}"),
        }
        // What asked for Skydive is told when this desktop cannot have it.
        match self.state.unsupported {
            Some(reason) if matches!(verb, "toggle" | "open" | "voice" | "submit") => {
                format!("unsupported: {reason}")
            }
            _ => "ok".into(),
        }
    }

    fn status(&self, survey: &Survey) -> Value {
        let mut status = survey.report();
        status["helper"] = json!({
            "open": self.state.open,
            "focused": self.state.focused,
            "voice": self.state.voice,
            "phase": format!("{:?}", self.state.phase),
            "status": self.state.status(Instant::now()),
            "drawings": self.state.ink.len(),
            "display": [self.state.display.0, self.state.display.1],
            "issue": self.state.issue.as_ref().map(|issue| json!({
                "title": issue.title,
                "detail": issue.detail,
            })),
            "chatgpt": self.chatgpt.is_some(),
            "session": self.session.as_ref().map(Session::report),
            // The debug panel's connection figures, for the stands.
            "link": self.state.link.iter().map(|line| line.text.as_str()).collect::<Vec<_>>(),
        });
        status
    }

    async fn ui(&mut self, action: UiAction) {
        match action {
            UiAction::Submit(text) => self.submit(&text).await,
            UiAction::Focus => self.open(None).await,
            UiAction::Unfocus => self.unfocus(),
            UiAction::Escape => self.escape(),
            UiAction::ToggleVoice => self.set_voice(!self.state.voice).await,
            UiAction::VoiceOff => self.set_voice(false).await,
            UiAction::Stop => self.stop(StopReason::Composer),
            UiAction::Hide => self.hide(),
            // As on macOS, the model is not told: it sees the next picture.
            UiAction::ClearDrawings => {
                self.state.log.add(DebugKind::User, "drawings cleared");
                self.clear_drawings();
            }
            // As on macOS, the model is not told: it sees the next picture.
            UiAction::Erase(ids) => {
                self.state.ink.remove(&ids);
                if self.state.ink.is_empty() && self.session.is_none() {
                    self.state.shared = None;
                }
            }
            UiAction::ToggleMute => {
                let muted = !self.state.muted;
                match &mut self.session {
                    Some(session) => session.set_muted(muted, &mut self.state),
                    None => self.state.muted = muted,
                }
            }
            UiAction::Dismiss(what) => match what {
                Dismiss::Issue => self.state.issue = None,
                Dismiss::SlowConnection => self.state.slow_dismissed = true,
                Dismiss::Usage => self.state.usage_dismissed = true,
            },
            UiAction::Issue(action) => self.issue_action(action).await,
            UiAction::Placed(pills) => {
                if let Some(session) = &mut self.session {
                    session.placed(pills);
                }
            }
            UiAction::Go => self.with_session(Session::go),
            UiAction::Pause => self.with_session(Session::pause),
            UiAction::KeepControl => self.with_session(Session::keep_control),
            UiAction::CancelReview => self.with_session(Session::cancel_review),
        }
    }

    /// Show the composer and give it the keyboard; on a desktop Skydive
    /// cannot work on, show the reason instead.
    async fn open(&mut self, activation: Option<&str>) {
        self.look().await;
        self.state.activation = activation.map(Arc::from);
        let was_open = std::mem::replace(&mut self.state.open, true);
        if self.state.unsupported.is_some() {
            self.state.focused = false;
            return;
        }
        if self.settings.open_with_voice && !was_open && !self.state.voice {
            return self.voice(true);
        }
        self.state.focused = !self.state.voice;
    }

    fn hide(&mut self) {
        self.state.open = false;
        self.state.focused = false;
        if !self.state.live() {
            self.state.issue = None;
            self.clear_drawings();
        }
        if self.state.voice {
            self.voice(false);
        }
    }

    /// The `Open Skydive` shortcut: open, focus, or hide.
    async fn toggle(&mut self, activation: Option<&str>) {
        let state = &self.state;
        if state.open && (state.focused || state.voice || state.unsupported.is_some()) {
            self.hide();
        } else {
            self.open(activation).await;
        }
    }

    /// Leave the keyboard to the applications; the composer stays visible
    /// while a session runs.
    fn unfocus(&mut self) {
        self.state.focused = false;
        if !self.state.live() {
            self.state.open = false;
        }
    }

    /// Esc in the composer: twice within a second it stops a task, as on
    /// macOS; once without a task it gives the keyboard back.
    fn escape(&mut self) {
        let again = self
            .last_escape
            .take()
            .is_some_and(|at| at.elapsed() < ESCAPE_AGAIN);
        if !self.state.busy() {
            self.unfocus();
        } else if again {
            self.stop(StopReason::EscapeTwice);
        } else {
            self.last_escape = Some(Instant::now());
        }
    }

    /// A button of the composer's issue.
    async fn issue_action(&mut self, action: issue::Action) {
        let Some(issue) = self.state.issue.take() else {
            return;
        };
        match action {
            issue::Action::TryAgain | issue::Action::CheckAccess => {}
            issue::Action::TryDefault => self.default_model = true,
        }
        match (issue.unsent, &mut self.session) {
            (Some(text), Some(session)) => session.submit(text, &mut self.state),
            (Some(text), None) => self.submit(&text).await,
            (None, Some(_)) => {}
            (None, None) => {
                self.state.open = true;
                self.begin(None);
            }
        }
    }

    async fn set_voice(&mut self, on: bool) {
        if on {
            self.look().await;
            if self.state.unsupported.is_some() {
                self.state.open = true;
                self.state.focused = false;
                return;
            }
        }
        if self.state.voice != on {
            self.voice(on);
        }
    }

    /// Voice on brings the blossom and, if there is none, a session.
    fn voice(&mut self, on: bool) {
        self.state.voice = on;
        if on {
            self.state.open = true;
        }
        self.state.focused = self.state.open && !on;
        match &mut self.session {
            Some(session) => session.set_voice(on, &mut self.state),
            None if on => self.begin(None),
            None => {}
        }
    }

    async fn submit(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.look().await;
        self.state.open = true;
        self.state.focused = false;
        if self.state.unsupported.is_some() {
            return;
        }
        let history = &mut self.state.history;
        history.retain(|earlier| earlier != text);
        history.push(text.to_string());
        if history.len() > HISTORY_KEPT {
            history.remove(0);
        }
        kept::keep_history(history);
        match &mut self.session {
            Some(session) => session.submit(text.to_string(), &mut self.state),
            None => self.begin(Some(text.to_string())),
        }
    }

    fn begin(&mut self, request: Option<String>) {
        self.sessions += 1;
        let (id, sender) = (self.sessions, self.sender.clone());
        let post: Post = Arc::new(move |event| {
            let _ = sender.send(Event::Session(id, event));
        });
        self.session = Some(Session::start(
            Start {
                id,
                bus: self.bus.clone(),
                request,
                voice: self.state.voice,
                instructions: self.settings.instructions.clone(),
                pace: self.settings.pace(),
                record: self.settings.save_task_recordings,
                debug: self.settings.debug_overlay,
                own_hidden: self.own_hidden,
                dot: !std::mem::take(&mut self.default_model),
                service: Arc::new(Backend),
                tuning: self.settings.tuning(),
                post,
            },
            &mut self.state,
        ));
    }

    fn stop(&mut self, why: StopReason) {
        if let Some(outcome) = self
            .session
            .as_mut()
            .and_then(|session| session.stop(why.words(), &mut self.state))
        {
            self.ended(outcome);
        }
    }

    /// The session is over: drop it, which closes everything it had open,
    /// and show how it went.
    fn ended(&mut self, outcome: Outcome) {
        self.session = None;
        let state = &mut self.state;
        state.phase = Phase::Idle;
        match outcome {
            Ok(()) => state.log.add(DebugKind::Session, "session ended"),
            Err(failure) => {
                eprintln!("skydive: {}: {:#}", failure.issue.title, failure.cause);
                state.log.add(
                    DebugKind::Session,
                    format!(
                        "session ended: {} ({:#})",
                        failure.issue.title, failure.cause
                    ),
                );
                state.open = true;
                state.fail(failure.issue);
            }
        }
        state.voice = false;
        state.muted = false;
        state.mic_level = 0.0;
        state.link.clear();
        state.keys = None;
        state.slow_connection = false;
        state.slow_dismissed = false;
        state.using_credits = false;
        state.usage_dismissed = false;
        state.title.clear();
        state.review = None;
        state.control = Control::Model;
        state.safety_check = false;
        state.pointer = None;
        state.user_pointer = None;
        state.clicked = None;
        state.focused = state.focused && state.open;
        // Drawings stay where they are until the user clears them or hides
        // Skydive.
        if state.ink.is_empty() {
            state.shared = None;
        }
    }

    fn clear_drawings(&mut self) {
        self.state.ink.clear();
        if self.session.is_none() {
            self.state.shared = None;
        }
    }

    /// Stop what runs and go.
    fn leave(&mut self) {
        self.leaving = true;
        self.stop(StopReason::Quit);
    }
}
