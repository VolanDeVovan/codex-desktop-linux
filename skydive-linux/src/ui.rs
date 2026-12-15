//! Skydive's surfaces: a click-through overlay for the model's drawings
//! and the agent's pointer, the composer pill at the top centre (the
//! blossom in voice mode) and the status pill under it.
//!
//! The views are the same everywhere. What they are shown in depends on
//! the desktop: layer-shell surfaces where the compositor has them, X11
//! windows under XWayland where it does not (GNOME).

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, Corners, DisplayId, FocusHandle, FontWeight,
    KeyDownEvent, LineCap, LineJoin, MouseButton, PathBuilder, PathStyle, Pixels, Point, Rgba,
    SharedString, StrokeOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowKind, WindowOptions, canvas, div, fill, layer_shell::*, point,
    prelude::*, px, rgba, size,
};

use crate::control::Hub;
use crate::desktop::{Monitor, SurfaceKind};
use crate::model::{Cmd, Phase, Rect, Shape, ShapeKind};
use crate::x11::{Area, X11};

const TOP_OFFSET: f32 = 12.0;
const COMPOSER_HEIGHT: f32 = 52.0;
const COMPACT_HEIGHT: f32 = 40.0;
const BLOSSOM_SIZE: f32 = 84.0;
const STATUS_HEIGHT: f32 = 32.0;
const FRAME: Duration = Duration::from_millis(33);

/// The compositor blurs behind the pills, so they can be glass.
static BLUR: AtomicBool = AtomicBool::new(false);

fn glass() -> Rgba {
    if BLUR.load(Ordering::Relaxed) {
        rgba(0x1c2036a0)
    } else {
        rgba(0x1c2036f0)
    }
}

const RIM: u32 = 0x78aeffd0;
const TEXT: u32 = 0xf4f6ffff;
const DIM: u32 = 0xf4f6ff80;

fn with_alpha(color: u32, alpha: f32) -> Rgba {
    let a = ((color & 0xff) as f32 * alpha.clamp(0.0, 1.0)) as u32;
    rgba(color & 0xffff_ff00 | a)
}

fn stroke_path(points: &[Point<Pixels>], width: f32) -> Option<gpui::Path> {
    if points.len() < 2 {
        return None;
    }
    let mut builder = PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));
    builder.move_to(points[0]);
    for p in &points[1..] {
        builder.line_to(*p);
    }
    builder.build().ok()
}

fn fill_path(points: &[Point<Pixels>]) -> Option<gpui::Path> {
    let mut builder = PathBuilder::fill();
    builder.move_to(*points.first()?);
    for p in &points[1..] {
        builder.line_to(*p);
    }
    builder.close();
    builder.build().ok()
}

// ---------------------------------------------------------------- overlay

struct Overlay {
    hub: Arc<Hub>,
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let (shapes, agent, moved, clicked, video, working) = {
            let model = self.hub.shared.lock().unwrap();
            (
                model.shapes.clone(),
                model.agent,
                model.agent_moved,
                model.clicked,
                model.video,
                model.phase == Phase::Working,
            )
        };
        let sx = f32::from(viewport.width) / video.0.max(1) as f32;
        let sy = f32::from(viewport.height) / video.1.max(1) as f32;
        let at = move |(x, y): (f32, f32)| point(px(x * sx), px(y * sy));

        let strokes: Vec<Shape> = shapes
            .iter()
            .filter(|shape| shape.kind != ShapeKind::Label)
            .cloned()
            .collect();
        let mut root = div().size_full().relative().child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for shape in &strokes {
                        let (a, b) = (at(shape.from), at(shape.to));
                        if let Some(color) = shape.fill {
                            window.paint_quad(fill(Bounds::from_corners(a, b), rgba(color)));
                        }
                        let Some(color) = shape.stroke else { continue };
                        let outline = match shape.kind {
                            ShapeKind::Line => vec![a, b],
                            _ => vec![a, point(b.x, a.y), b, point(a.x, b.y), a],
                        };
                        if let Some(path) = stroke_path(&outline, shape.width * sx.max(1.0)) {
                            window.paint_path(path, rgba(color));
                        }
                    }
                },
            )
            .absolute()
            .size_full(),
        );

        // Labels sit on platters so they read on any background.
        for shape in shapes.iter().filter(|shape| shape.kind == ShapeKind::Label) {
            let color = shape.stroke.unwrap_or(TEXT);
            let dark_text = (color >> 24) + ((color >> 16) & 0xff) + ((color >> 8) & 0xff) < 240;
            let font = (shape.size * sx).max(11.0);
            let pad = font * 0.45;
            let origin = at(shape.from);
            root = root.child(
                div()
                    .absolute()
                    .left(origin.x - px(pad))
                    .top(origin.y - px(pad * 0.6))
                    .px(px(pad))
                    .py(px(pad * 0.6))
                    .rounded(px(font * 0.6))
                    .bg(if dark_text {
                        rgba(0xf4f5f8e6)
                    } else {
                        rgba(0x14161ed8)
                    })
                    .border_1()
                    .border_color(rgba(0xffffff38))
                    .text_size(px(font))
                    .line_height(px(font * 1.25))
                    .text_color(rgba(color))
                    .when(shape.emphasized, |label| {
                        label.font_weight(FontWeight::SEMIBOLD)
                    })
                    .max_w(px(f32::from(viewport.width) * 0.6))
                    .child(SharedString::from(shape.text.clone())),
            );
        }

        // The agent's pointer: a halo where it last moved, a ripple on clicks.
        if let Some(position) = agent {
            let age = moved.map(|t| t.elapsed().as_secs_f32()).unwrap_or(10.0);
            let alpha = if working {
                1.0
            } else {
                (1.0 - (age - 1.5) / 1.0).clamp(0.0, 1.0)
            };
            let center = at(position);
            if alpha > 0.0 {
                let radius = 15.0;
                root = root.child(
                    div()
                        .absolute()
                        .left(center.x - px(radius))
                        .top(center.y - px(radius))
                        .size(px(radius * 2.0))
                        .rounded_full()
                        .bg(with_alpha(0x4f9dff38, alpha))
                        .border_2()
                        .border_color(with_alpha(0x8cc0ffd8, alpha)),
                );
            }
            if let Some(t) = clicked
                .map(|t| t.elapsed().as_secs_f32())
                .filter(|t| *t < 0.45)
            {
                let radius = 15.0 + t / 0.45 * 26.0;
                root = root.child(
                    div()
                        .absolute()
                        .left(center.x - px(radius))
                        .top(center.y - px(radius))
                        .size(px(radius * 2.0))
                        .rounded_full()
                        .border_2()
                        .border_color(with_alpha(0xffffffe0, 1.0 - t / 0.45)),
                );
            }
        }
        root
    }
}

// --------------------------------------------------------------- composer

#[derive(Clone, Copy, PartialEq, Debug)]
enum ComposerKind {
    /// Holds the keyboard; the user types.
    Focused,
    /// Visible, no keyboard; the agent works.
    Passive,
    /// Voice mode.
    Blossom,
}

struct Composer {
    hub: Arc<Hub>,
    kind: ComposerKind,
    focus: FocusHandle,
    draft: Vec<char>,
    cursor: usize,
    last_escape: Option<Instant>,
    born: Instant,
}

impl Composer {
    fn new(hub: Arc<Hub>, kind: ComposerKind, cx: &mut Context<Self>) -> Self {
        Self {
            hub,
            kind,
            focus: cx.focus_handle(),
            draft: Vec::new(),
            cursor: 0,
            last_escape: None,
            born: Instant::now(),
        }
    }

    fn insert(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            self.draft.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    fn word_start(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 && self.draft[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.draft[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let mods = &keystroke.modifiers;
        let command = mods.control || mods.platform || mods.alt;
        match keystroke.key.as_str() {
            "enter" => {
                let text: String = std::mem::take(&mut self.draft).into_iter().collect();
                self.cursor = 0;
                if text.trim().is_empty() {
                    self.hub.unfocus();
                } else {
                    self.hub.submit(&text);
                }
            }
            "escape" => {
                let again = self
                    .last_escape
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
                let working = self.hub.shared.lock().unwrap().busy();
                if !self.draft.is_empty() {
                    self.draft.clear();
                    self.cursor = 0;
                } else if working && again {
                    self.hub.stop();
                    self.last_escape = None;
                } else if working {
                    self.last_escape = Some(Instant::now());
                    self.hub
                        .shared
                        .lock()
                        .unwrap()
                        .notify("Press Esc again to stop");
                } else {
                    self.hub.unfocus();
                }
            }
            "backspace" if mods.control => {
                let start = self.word_start();
                self.draft.drain(start..self.cursor);
                self.cursor = start;
            }
            "backspace" => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.draft.remove(self.cursor);
                }
            }
            "delete" => {
                if self.cursor < self.draft.len() {
                    self.draft.remove(self.cursor);
                }
            }
            "left" if mods.control => self.cursor = self.word_start(),
            "left" => self.cursor = self.cursor.saturating_sub(1),
            "right" => self.cursor = (self.cursor + 1).min(self.draft.len()),
            "home" => self.cursor = 0,
            "end" => self.cursor = self.draft.len(),
            "d" if mods.control => self.hub.toggle_voice(),
            "u" if mods.control => {
                self.draft.clear();
                self.cursor = 0;
            }
            "w" if mods.control => {
                let start = self.word_start();
                self.draft.drain(start..self.cursor);
                self.cursor = start;
            }
            "v" if mods.control => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.insert(&text.replace('\n', " "));
                }
            }
            _ if !command => {
                if let Some(text) = keystroke.key_char.clone() {
                    self.insert(&text);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn microphone(&self, cx: &mut Context<Self>, active: bool) -> impl IntoElement + use<> {
        let color = if active { rgba(0x7fd0ffff) } else { rgba(TEXT) };
        let hub = self.hub.clone();
        div()
            .id("mic")
            .w(px(30.))
            .h(px(30.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(1.))
            .rounded_full()
            .hover(|style| style.bg(rgba(0xffffff1c)))
            .child(div().w(px(7.)).h(px(11.)).rounded(px(4.)).bg(color))
            .child(div().w(px(2.)).h(px(3.)).bg(color))
            .child(div().w(px(9.)).h(px(2.)).rounded(px(1.)).bg(color))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    hub.toggle_voice()
                }),
            )
    }

    fn field(&self, cx: &mut Context<Self>, size: f32) -> impl IntoElement + use<> {
        let focused = self.kind == ComposerKind::Focused;
        let before: String = self.draft[..self.cursor].iter().collect();
        let after: String = self.draft[self.cursor..].iter().collect();
        let blink = (self.born.elapsed().as_millis() / 530).is_multiple_of(2);
        let hub = self.hub.clone();
        div()
            .id("field")
            .flex_1()
            .h_full()
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(size))
            .text_color(rgba(TEXT))
            .child(SharedString::from(before))
            .when(focused, |field| {
                field.child(div().w(px(2.)).h(px(size * 1.2)).bg(if blink {
                    rgba(0x7fb6ffff)
                } else {
                    rgba(0x7fb6ff00)
                }))
            })
            .child(SharedString::from(after))
            .when(self.draft.is_empty(), |field| {
                field.child(div().text_color(rgba(DIM)).child("Skydive"))
            })
            .when(!focused, |field| {
                field.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        hub.send(Cmd::UserActivity);
                        hub.open();
                    }),
                )
            })
    }
}

fn stop_button(hub: Arc<Hub>, diameter: f32) -> impl IntoElement {
    div()
        .id("stop")
        .size(px(diameter))
        .flex_none()
        .rounded_full()
        .bg(rgba(0xffffffff))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .size(px(diameter * 0.38))
                .rounded(px(diameter * 0.1))
                .bg(rgba(0x232848ff)),
        )
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            cx.stop_propagation();
            hub.stop()
        })
}

fn text_button(label: &'static str, on_press: impl Fn() + 'static) -> impl IntoElement {
    div()
        .id(label)
        .flex_none()
        .px(px(10.))
        .h(px(22.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(rgba(0xffffff26))
        .hover(|style| style.bg(rgba(0xffffff40)))
        .text_size(px(12.))
        .text_color(rgba(TEXT))
        .child(label)
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            cx.stop_propagation();
            on_press()
        })
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (working, voice, level) = {
            let model = self.hub.shared.lock().unwrap();
            (model.busy(), model.voice, model.mic_level)
        };
        if self.kind == ComposerKind::Focused {
            window.focus(&self.focus, cx);
        }
        let hub = self.hub.clone();

        if self.kind == ComposerKind::Blossom {
            return blossom(hub, level).into_any_element();
        }

        let compact = self.kind == ComposerKind::Passive;
        let height = if compact {
            COMPACT_HEIGHT
        } else {
            COMPOSER_HEIGHT
        };
        let pill = div()
            .w_full()
            .h(px(height))
            .flex_none()
            .rounded(px(height / 2.0))
            .bg(glass())
            .border_2()
            .border_color(rgba(RIM))
            .pl(px(if compact { 16. } else { 22. }))
            .pr(px(if compact { 6. } else { 10. }))
            .flex()
            .items_center()
            .gap(px(6.))
            .child(self.field(cx, if compact { 14. } else { 18. }))
            .child(self.microphone(cx, voice))
            .when(working, |pill| {
                pill.child(stop_button(hub.clone(), height - 16.0))
            })
            .when(!working && !compact, |pill| {
                let hub = hub.clone();
                pill.child(
                    div()
                        .id("close")
                        .size(px(26.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .text_size(px(17.))
                        .text_color(rgba(DIM))
                        .hover(|style| style.bg(rgba(0xffffff1c)))
                        .child("×")
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            hub.hide()
                        }),
                )
            });

        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.key(event, cx)))
            .size_full()
            .child(pill)
            .into_any_element()
    }
}

/// The voice indicator: six petals that swell with the microphone level,
/// the agent's arrow in the middle.
fn blossom(hub: Arc<Hub>, level: f32) -> impl IntoElement {
    let center = BLOSSOM_SIZE / 2.0;
    let petal = 15.0 + level * 5.0;
    let reach = 13.0 + level * 4.0;
    let mut flower = div()
        .id("blossom")
        .size_full()
        .relative()
        .on_mouse_down(MouseButton::Left, move |_, _, _| hub.set_voice(false));
    for i in 0..6 {
        let angle = i as f32 / 6.0 * std::f32::consts::TAU + 0.5;
        flower = flower.child(
            div()
                .absolute()
                .left(px(center + angle.cos() * reach - petal))
                .top(px(center + angle.sin() * reach - petal))
                .size(px(petal * 2.0))
                .rounded_full()
                .bg(with_alpha(0x62a8ffd0, 0.75 + level * 0.25)),
        );
    }
    flower
        .child(
            div()
                .absolute()
                .left(px(center - 15.0))
                .top(px(center - 15.0))
                .size(px(30.0))
                .rounded_full()
                .bg(rgba(0x8fc6fff0)),
        )
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let o = bounds.origin + point(px(center), px(center));
                    let tip = |x: f32, y: f32| o + point(px(x), px(y));
                    if let Some(path) =
                        fill_path(&[tip(-7., -8.), tip(9., -1.), tip(1., 2.), tip(-2., 10.)])
                    {
                        window.paint_path(path, rgba(0x1b2a55ff));
                    }
                },
            )
            .absolute()
            .size_full(),
        )
}

// ----------------------------------------------------------------- status

struct Status {
    hub: Arc<Hub>,
}

/// What the status pill shows, and how wide it has to be.
#[derive(Clone, PartialEq, Debug)]
struct StatusLine {
    text: String,
    stop: bool,
    review: bool,
    clear: bool,
}

impl StatusLine {
    fn current(hub: &Hub) -> Option<Self> {
        let model = hub.shared.lock().unwrap();
        let text = model.status();
        let clear = !model.shapes.is_empty() && model.phase != Phase::Working;
        if text.is_none() && !clear {
            return None;
        }
        Some(Self {
            text: text.unwrap_or_else(|| "Drawings on screen".into()),
            // The blossom has no buttons of its own.
            stop: model.voice && model.live(),
            review: model.confirm.is_some(),
            clear,
        })
    }

    fn width(&self) -> f32 {
        let text = self.text.chars().count().min(70) as f32 * 7.4;
        let buttons = if self.stop { 30.0 } else { 0.0 }
            + if self.review { 150.0 } else { 0.0 }
            + if self.clear { 62.0 } else { 0.0 };
        (text + buttons + 34.0).clamp(96.0, 760.0)
    }
}

impl Render for Status {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let line = StatusLine::current(&self.hub);
        let (working, stop, review, clear, text) = {
            let model = self.hub.shared.lock().unwrap();
            let line = line.unwrap_or(StatusLine {
                text: String::new(),
                stop: false,
                review: false,
                clear: false,
            });
            (
                model.busy(),
                model.voice && model.live(),
                line.review,
                line.clear,
                line.text,
            )
        };
        // A slow shimmer while the model works.
        let pulse = if working {
            let t = Instant::now().elapsed().as_secs_f32();
            let phase = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                % 1600) as f32
                / 1600.0;
            0.72 + 0.28 * (phase * std::f32::consts::TAU + t).sin().abs()
        } else {
            1.0
        };
        let (hub_stop, hub_ok, hub_no, hub_clear) = (
            self.hub.clone(),
            self.hub.clone(),
            self.hub.clone(),
            self.hub.clone(),
        );
        div()
            .size_full()
            .rounded(px(STATUS_HEIGHT / 2.0))
            .bg(glass())
            .border_1()
            .border_color(rgba(0xffffff30))
            .px(px(14.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(13.))
                    .text_color(with_alpha(0xe6ebffff, pulse))
                    .child(SharedString::from(text)),
            )
            .when(review, |pill| {
                pill.child(text_button("Approve", move || {
                    hub_ok.send(Cmd::Confirm(true))
                }))
                .child(text_button("Cancel", move || {
                    hub_no.send(Cmd::Confirm(false))
                }))
            })
            .when(clear, |pill| {
                pill.child(text_button("Clear", move || {
                    hub_clear.send(Cmd::ClearDrawings)
                }))
            })
            .when(stop, |pill| pill.child(stop_button(hub_stop, 20.0)))
    }
}

// --------------------------------------------------------------- surfaces

#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Overlay,
    Composer(ComposerKind),
    Status,
}

/// A pill's place: centred at the top of its monitor, in logical pixels.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Spot {
    width: f32,
    height: f32,
    top: f32,
}

impl Spot {
    fn of(kind: ComposerKind) -> Self {
        let (width, height) = match kind {
            ComposerKind::Focused => (560.0, COMPOSER_HEIGHT),
            ComposerKind::Passive => (250.0, COMPACT_HEIGHT),
            ComposerKind::Blossom => (BLOSSOM_SIZE, BLOSSOM_SIZE),
        };
        Spot {
            width,
            height,
            top: TOP_OFFSET,
        }
    }

    /// The pill's rectangle on a monitor that wide.
    fn on(&self, monitor_width: f32) -> Rect {
        Rect {
            x: (monitor_width - self.width) / 2.0,
            y: self.top,
            width: self.width,
            height: self.height,
        }
    }
}

/// Where the surfaces go: the shared monitor while a session runs.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Target {
    /// A Wayland output; None leaves the choice to the compositor.
    Output(Option<DisplayId>),
    /// A monitor of the X screen, in its pixels.
    Area(Area),
}

struct Placement {
    target: Target,
    /// Logical width of the shared monitor, when the surfaces are on it.
    shared_width: Option<f32>,
}

/// What the surfaces are made of on this desktop.
enum Shell {
    Layer,
    X11(Rc<X11>),
}

struct Surface {
    handle: AnyWindowHandle,
    /// The X11 window, on that shell.
    xid: Option<u32>,
    spot: Spot,
}

struct Surfaces {
    shell: Shell,
    target: Target,
    overlay: Option<Surface>,
    composer: Option<(ComposerKind, Surface)>,
    status: Option<Surface>,
    generation: u64,
}

fn xid(window: &Window) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
        RawWindowHandle::Xlib(handle) => Some(handle.window as u32),
        _ => None,
    }
}

/// The Wayland output a session shares: by connector name, then by place,
/// then by being the only one of its size.
fn shared_output(monitor: &Monitor, cx: &App) -> Option<DisplayId> {
    let displays = cx.displays();
    let named = monitor.mapping_id.as_ref().and_then(|name| {
        let uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, name.as_bytes());
        displays
            .iter()
            .find(|display| display.uuid().is_ok_and(|other| other == uuid))
    });
    let placed = || {
        let (x, y) = monitor.position?;
        displays
            .iter()
            .find(|display| display.bounds().origin == point(px(x as f32), px(y as f32)))
    };
    let sized = || {
        let wanted = size(px(monitor.size.0 as f32), px(monitor.size.1 as f32));
        let mut same = displays
            .iter()
            .filter(|display| display.bounds().size == wanted);
        match (same.next(), same.next()) {
            (Some(display), None) => Some(display),
            _ => None,
        }
    };
    let only = || (displays.len() == 1).then(|| &displays[0]);
    named
        .or_else(placed)
        .or_else(sized)
        .or_else(only)
        .map(|display| display.id())
}

impl Shell {
    fn placement(&self, shared: Option<&Monitor>, cx: &App) -> Placement {
        match self {
            Shell::Layer => {
                let output = shared.and_then(|monitor| shared_output(monitor, cx));
                Placement {
                    target: Target::Output(output),
                    shared_width: shared
                        .filter(|_| output.is_some())
                        .map(|monitor| monitor.size.0 as f32),
                }
            }
            Shell::X11(x11) => {
                let (area, is_shared) = x11.monitor(shared).unwrap_or((
                    Area {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    false,
                ));
                Placement {
                    target: Target::Area(area),
                    shared_width: shared
                        .filter(|_| is_shared)
                        .map(|monitor| monitor.size.0 as f32),
                }
            }
        }
    }

    /// The pill's or, without a spot, the whole monitor's part of the X
    /// screen, for a window of that scale.
    fn area(target: Area, spot: Option<Spot>, scale: f32) -> Area {
        match spot {
            None => target,
            Some(spot) => {
                let width = (spot.width * scale).round() as u32;
                Area {
                    x: target.x + (target.width as i32 - width as i32) / 2,
                    y: target.y + (spot.top * scale).round() as i32,
                    width,
                    height: (spot.height * scale).round() as u32,
                }
            }
        }
    }

    fn options(&self, role: Role, spot: Option<Spot>, target: Target) -> WindowOptions {
        let extent = spot.map_or(size(px(0.), px(0.)), |spot| {
            size(px(spot.width), px(spot.height))
        });
        let glass = role != Role::Overlay
            && role != Role::Composer(ComposerKind::Blossom)
            && BLUR.load(Ordering::Relaxed);
        let common = WindowOptions {
            titlebar: None,
            app_id: Some(crate::config::APP_ID.to_string()),
            window_background: if glass {
                WindowBackgroundAppearance::Blurred
            } else {
                WindowBackgroundAppearance::Transparent
            },
            ..Default::default()
        };
        match (self, target) {
            (Shell::X11(_), Target::Area(monitor)) => {
                // The focused composer is a window like any other, so that
                // it gets the keyboard. Everything else is override-redirect:
                // above every window, and never given the keyboard, which
                // stays with the application the agent types into.
                let managed = role == Role::Composer(ComposerKind::Focused);
                let area = Self::area(monitor, spot, 1.0);
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: point(px(area.x as f32), px(area.y as f32)),
                        size: size(px(area.width as f32), px(area.height as f32)),
                    })),
                    kind: if managed {
                        WindowKind::Normal
                    } else {
                        WindowKind::PopUp
                    },
                    focus: managed,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    window_decorations: Some(WindowDecorations::Client),
                    ..common
                }
            }
            (_, target) => {
                let (namespace, anchor, keyboard) = match role {
                    Role::Overlay => (
                        "skydive-overlay",
                        Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                        KeyboardInteractivity::None,
                    ),
                    Role::Composer(ComposerKind::Focused) => (
                        "skydive-composer",
                        Anchor::TOP,
                        KeyboardInteractivity::Exclusive,
                    ),
                    Role::Composer(_) => {
                        ("skydive-composer", Anchor::TOP, KeyboardInteractivity::None)
                    }
                    Role::Status => ("skydive-status", Anchor::TOP, KeyboardInteractivity::None),
                };
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: point(px(0.), px(0.)),
                        size: extent,
                    })),
                    display_id: match target {
                        Target::Output(output) => output,
                        Target::Area(_) => None,
                    },
                    kind: WindowKind::LayerShell(LayerShellOptions {
                        namespace: namespace.to_string(),
                        layer: Layer::Overlay,
                        anchor,
                        margin: Some((
                            px(spot.map_or(0.0, |spot| spot.top)),
                            px(0.),
                            px(0.),
                            px(0.),
                        )),
                        // Panels do not push the pills down: their place on
                        // the monitor is the one the click guard knows.
                        exclusive_zone: Some(px(-1.)),
                        keyboard_interactivity: keyboard,
                        ..Default::default()
                    }),
                    ..common
                }
            }
        }
    }
}

fn close(surface: Surface, cx: &mut AsyncApp) {
    let _ = surface
        .handle
        .update(cx, |_, window, _| window.remove_window());
}

impl Surfaces {
    async fn open(
        &self,
        hub: &Arc<Hub>,
        role: Role,
        spot: Option<Spot>,
        cx: &mut AsyncApp,
    ) -> Option<Surface> {
        let options = self.shell.options(role, spot, self.target);
        let x11 = match (&self.shell, self.target) {
            (Shell::X11(x11), Target::Area(monitor)) => Some((x11.clone(), monitor)),
            _ => None,
        };
        // What the window needs beyond its options, before its first frame.
        let prepare = move |window: &mut Window| -> Option<u32> {
            let Some((x11, monitor)) = x11 else {
                match (role, spot) {
                    // Empty input region: clicks go to what is underneath.
                    (Role::Overlay, _) => window.set_input_region(Some(&[])),
                    (Role::Composer(ComposerKind::Blossom), _) | (_, None) => {}
                    (_, Some(spot)) => {
                        window.set_client_corner_radii(Corners::all(px(spot.height / 2.0)))
                    }
                }
                return None;
            };
            let xid = xid(window)?;
            match role {
                Role::Overlay => x11.click_through(xid),
                Role::Composer(ComposerKind::Focused) => x11.keep_above(xid),
                _ => {}
            }
            // GPUI creates the window two pixels off, and in pixels of
            // scale one.
            x11.place(xid, Shell::area(monitor, spot, window.scale_factor()));
            if role == Role::Composer(ComposerKind::Focused) {
                window.activate_window();
            }
            Some(xid)
        };
        let hub = hub.clone();
        let xid = Rc::new(std::cell::Cell::new(None));
        let found = xid.clone();
        let opened: anyhow::Result<AnyWindowHandle> = match role {
            Role::Overlay => cx
                .open_window(options, move |window, cx| {
                    found.set(prepare(window));
                    cx.new(|_| Overlay { hub })
                })
                .await
                .map(Into::into),
            Role::Composer(kind) => cx
                .open_window(options, move |window, cx| {
                    found.set(prepare(window));
                    cx.new(|cx| Composer::new(hub, kind, cx))
                })
                .await
                .map(Into::into),
            Role::Status => cx
                .open_window(options, move |window, cx| {
                    found.set(prepare(window));
                    cx.new(|_| Status { hub })
                })
                .await
                .map(Into::into),
        };
        match opened {
            Ok(handle) => Some(Surface {
                handle,
                xid: xid.get(),
                spot: spot.unwrap_or(Spot {
                    width: 0.0,
                    height: 0.0,
                    top: 0.0,
                }),
            }),
            Err(err) => {
                eprintln!("skydive: {role:?} surface: {err:#}");
                None
            }
        }
    }

    /// Give an open pill a new width in place. False when it has to be
    /// opened anew.
    fn refit(&self, surface: &mut Surface, spot: Spot, cx: &mut AsyncApp) -> bool {
        match (&self.shell, self.target, surface.xid) {
            (Shell::X11(x11), Target::Area(monitor), Some(xid)) => {
                let x11 = x11.clone();
                let placed = surface.handle.update(cx, |_, window, _| {
                    x11.place(xid, Shell::area(monitor, Some(spot), window.scale_factor()));
                });
                surface.spot = spot;
                placed.is_ok()
            }
            // A layer surface stays centred when it changes its size; its
            // margin is set once.
            _ if surface.spot.top == spot.top => {
                surface.spot = spot;
                surface
                    .handle
                    .update(cx, |_, window, _| {
                        window.resize(size(px(spot.width), px(spot.height)))
                    })
                    .is_ok()
            }
            _ => false,
        }
    }

    async fn sync(&mut self, hub: &Arc<Hub>, cx: &mut AsyncApp) {
        let (open, focused, voice, live, drawings, generation, unsupported, monitor) = {
            let model = hub.shared.lock().unwrap();
            (
                model.open,
                model.focused,
                model.voice,
                model.live(),
                !model.shapes.is_empty() || model.agent.is_some(),
                model.generation,
                model.desktop.is_err(),
                model.monitor.clone(),
            )
        };

        // Everything moves to the monitor a session shares.
        let placement = cx.update(|cx| self.shell.placement(monitor.as_ref(), cx));
        if placement.target != self.target {
            self.target = placement.target;
            let open = [
                self.overlay.take(),
                self.composer.take().map(|(_, surface)| surface),
                self.status.take(),
            ];
            for surface in open.into_iter().flatten() {
                close(surface, cx);
            }
        }

        // Composer.
        let wanted = if !open || unsupported {
            None
        } else if voice {
            Some(ComposerKind::Blossom)
        } else if focused {
            Some(ComposerKind::Focused)
        } else {
            Some(ComposerKind::Passive)
        };
        if self.composer.as_ref().map(|(kind, _)| *kind) != wanted {
            if let Some((_, surface)) = self.composer.take() {
                close(surface, cx);
            }
            if let Some(kind) = wanted {
                self.composer = self
                    .open(hub, Role::Composer(kind), Some(Spot::of(kind)), cx)
                    .await
                    .map(|surface| (kind, surface));
            }
        }

        // Overlay: while a session runs or drawings remain.
        if (live || drawings) && self.overlay.is_none() {
            self.overlay = self.open(hub, Role::Overlay, None, cx).await;
        } else if !(live || drawings)
            && let Some(surface) = self.overlay.take()
        {
            close(surface, cx);
        }

        // Status pill, under whatever the composer is.
        let wanted = StatusLine::current(hub).map(|line| Spot {
            width: line.width(),
            height: STATUS_HEIGHT,
            top: TOP_OFFSET
                + match self.composer.as_ref().map(|(kind, _)| *kind) {
                    Some(ComposerKind::Focused) => COMPOSER_HEIGHT + 8.0,
                    Some(ComposerKind::Passive) => COMPACT_HEIGHT + 8.0,
                    Some(ComposerKind::Blossom) => BLOSSOM_SIZE - 6.0,
                    None => 0.0,
                },
        });
        match (wanted, self.status.take()) {
            (None, None) => {}
            (None, Some(surface)) => close(surface, cx),
            (Some(spot), Some(mut surface)) => {
                let same =
                    surface.spot.top == spot.top && (surface.spot.width - spot.width).abs() <= 6.0;
                if same || self.refit(&mut surface, spot, cx) {
                    self.status = Some(surface);
                } else {
                    close(surface, cx);
                    self.status = self.open(hub, Role::Status, Some(spot), cx).await;
                }
            }
            (Some(spot), None) => {
                self.status = self.open(hub, Role::Status, Some(spot), cx).await;
            }
        }

        // The pills are in the model's picture: tell the session where.
        let pills: Vec<Rect> = match placement.shared_width {
            Some(width) => [
                self.composer.as_ref().map(|(_, surface)| surface.spot),
                self.status.as_ref().map(|surface| surface.spot),
            ]
            .into_iter()
            .flatten()
            .map(|spot| spot.on(width))
            .collect(),
            None => Vec::new(),
        };
        {
            let mut model = hub.shared.lock().unwrap();
            if model.pills != pills {
                model.pills = pills;
            }
        }

        // Redraw: on every change, and at frame rate while something moves.
        let animating = live || voice || focused;
        if generation != self.generation || animating {
            self.generation = generation;
            for surface in [
                self.overlay.as_ref(),
                self.composer.as_ref().map(|(_, surface)| surface),
                self.status.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                let _ = surface.handle.update(cx, |_, window, _| window.refresh());
            }
        }
    }
}

/// Run the surfaces until the helper is told to quit.
pub fn run(hub: Arc<Hub>, kind: SurfaceKind) -> anyhow::Result<()> {
    let (shell, application) = match kind {
        SurfaceKind::LayerShell { blur } => {
            BLUR.store(blur, Ordering::Relaxed);
            (
                Shell::Layer,
                gpui_platform::linux(gpui::WindowingModes::WAYLAND),
            )
        }
        SurfaceKind::X11 => (
            Shell::X11(Rc::new(X11::connect()?)),
            gpui_platform::linux(gpui::WindowingModes::X11),
        ),
    };
    application.run(move |cx: &mut App| {
        cx.set_quit_mode(gpui::QuitMode::Explicit);
        cx.spawn(async move |cx| {
            let mut surfaces = Surfaces {
                shell,
                target: Target::Output(None),
                overlay: None,
                composer: None,
                status: None,
                generation: 0,
            };
            loop {
                if hub.shared.lock().unwrap().quit {
                    cx.update(|cx| cx.quit());
                    break;
                }
                surfaces.sync(&hub, cx).await;
                cx.background_executor().timer(FRAME).await;
            }
        })
        .detach();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pills_are_centred_at_the_top_of_the_monitor() {
        let composer = Spot::of(ComposerKind::Focused);
        assert_eq!(
            composer.on(1920.0),
            Rect {
                x: 680.0,
                y: 12.0,
                width: 560.0,
                height: 52.0
            }
        );
        let monitor = Area {
            x: 1920,
            y: 0,
            width: 3840,
            height: 2160,
        };
        // The same pill on an X screen scaled by two.
        assert_eq!(
            Shell::area(monitor, Some(composer), 2.0),
            Area {
                x: 1920 + 1360,
                y: 24,
                width: 1120,
                height: 104
            }
        );
        assert_eq!(Shell::area(monitor, None, 2.0), monitor);
    }
}
