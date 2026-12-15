//! Skydive's surfaces.
//!
//! On compositors with layer-shell: a click-through overlay for the model's
//! drawings and the agent's pointer, the composer pill at the top centre
//! (or the blossom in voice mode) and the status pill under it. Without
//! layer-shell (GNOME): one regular window with the composer, the status
//! and the model's labels.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, Corners, FocusHandle, FontWeight,
    KeyDownEvent, LineCap, LineJoin, MouseButton, PathBuilder, PathStyle, Pixels, Point, Rgba,
    SharedString, Size, StrokeOptions, TitlebarOptions, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, canvas, div, fill, layer_shell::*, point, prelude::*,
    px, rgba, size,
};
use gpui_platform::application;

use crate::control::Hub;
use crate::model::{Cmd, Phase, Shape, ShapeKind};

const TOP_OFFSET: f32 = 12.0;
const COMPOSER_HEIGHT: f32 = 52.0;
const COMPACT_HEIGHT: f32 = 40.0;
const BLOSSOM_SIZE: f32 = 84.0;
const STATUS_HEIGHT: f32 = 32.0;
const WINDOW_WIDTH: f32 = 460.0;
const WINDOW_PADDING: f32 = 14.0;
const WINDOW_GAP: f32 = 10.0;
const WINDOW_LABELS: usize = 6;
const FRAME: Duration = Duration::from_millis(33);

/// Compositors known to blur behind surfaces that ask for it.
fn blur_available() -> bool {
    match std::env::var("SKYDIVE_BLUR").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => {
            std::env::var_os("NIRI_SOCKET").is_some()
                || std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
                || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("KDE"))
        }
    }
}

fn glass() -> Rgba {
    if blur_available() {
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
    /// The regular window of desktops without layer-shell.
    Window,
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
        // A regular window keeps the keyboard while the agent works: keys
        // the agent presses are not the user's request.
        let agent = self.hub.shared.lock().unwrap().control.clone();
        if agent.is_some_and(|control| control.agent_typing()) {
            return;
        }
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
                let working = {
                    let model = self.hub.shared.lock().unwrap();
                    matches!(model.phase, Phase::Working | Phase::Connecting)
                };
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
                } else if self.kind == ComposerKind::Window {
                    self.hub.hide();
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
        let focused = matches!(self.kind, ComposerKind::Focused | ComposerKind::Window);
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
        let (working, voice, level, status, labels) = {
            let model = self.hub.shared.lock().unwrap();
            (
                matches!(model.phase, Phase::Working | Phase::Connecting),
                model.voice,
                model.mic_level,
                model.status(),
                model
                    .shapes
                    .iter()
                    .filter(|shape| shape.kind == ShapeKind::Label)
                    .map(|shape| shape.text.clone())
                    .collect::<Vec<_>>(),
            )
        };
        if matches!(self.kind, ComposerKind::Focused | ComposerKind::Window) {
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

        let root = div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.key(event, cx)))
            .size_full();
        if self.kind != ComposerKind::Window {
            return root.child(pill).into_any_element();
        }
        // The regular window: composer, status, the model's labels.
        let hub_clear = hub.clone();
        // No layer-shell means no say in where the window sits or what it
        // covers, so it stays as small as what it shows.
        let wanted = size(px(WINDOW_WIDTH), px(window_height(&labels)));
        if window.viewport_size() != wanted {
            window.resize(wanted);
        }
        root.bg(rgba(0x171a2cff))
            // No title bar on GNOME: the window moves by its background.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
            .p(px(WINDOW_PADDING))
            .flex()
            .flex_col()
            .gap(px(WINDOW_GAP))
            .child(pill)
            .child(
                div()
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .text_color(rgba(0xc9d2ffff))
                    .child(SharedString::from(status.unwrap_or_else(|| {
                        "Type a request, or turn on the microphone.".into()
                    })))
                    .when(!labels.is_empty(), |row| {
                        row.child(text_button("Clear", move || {
                            hub_clear.send(Cmd::ClearDrawings)
                        }))
                    }),
            )
            .children(labels.into_iter().rev().take(WINDOW_LABELS).map(|text| {
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(10.))
                    .bg(rgba(0xffffff14))
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .text_color(rgba(TEXT))
                    .child(SharedString::from(text))
            }))
            .into_any_element()
    }
}

/// Height of the regular window for the labels it lists: the composer, the
/// status line and one row per label, wrapped lines counted by length.
fn window_height(labels: &[String]) -> f32 {
    let rows: f32 = labels
        .iter()
        .rev()
        .take(WINDOW_LABELS)
        .map(|text| {
            let lines = text.chars().count().div_ceil(52).max(1) as f32;
            WINDOW_GAP + 12.0 + lines * 20.0
        })
        .sum();
    WINDOW_PADDING * 2.0 + COMPOSER_HEIGHT + WINDOW_GAP + 22.0 + rows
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
                model.phase == Phase::Working || model.phase == Phase::Connecting,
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

fn layer_window(
    namespace: &str,
    anchor: Anchor,
    top: f32,
    keyboard: KeyboardInteractivity,
    size: Size<Pixels>,
    background: WindowBackgroundAppearance,
) -> WindowOptions {
    WindowOptions {
        titlebar: None,
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.), px(0.)),
            size,
        })),
        app_id: Some(crate::config::APP_ID.to_string()),
        window_background: background,
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: namespace.to_string(),
            layer: Layer::Overlay,
            anchor,
            margin: Some((px(top), px(0.), px(0.), px(0.))),
            exclusive_zone: Some(px(-1.)),
            keyboard_interactivity: keyboard,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn pill_background() -> WindowBackgroundAppearance {
    if blur_available() {
        WindowBackgroundAppearance::Blurred
    } else {
        WindowBackgroundAppearance::Transparent
    }
}

#[derive(Default)]
struct Surfaces {
    /// None until the first surface shows whether layer-shell exists.
    layer_shell: Option<bool>,
    overlay: Option<AnyWindowHandle>,
    composer: Option<(ComposerKind, AnyWindowHandle)>,
    status: Option<(f32, f32, AnyWindowHandle)>,
    generation: u64,
}

fn close(handle: AnyWindowHandle, cx: &mut AsyncApp) {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}

impl Surfaces {
    async fn open_composer(&mut self, hub: &Arc<Hub>, kind: ComposerKind, cx: &mut AsyncApp) {
        let (width, height, keyboard) = match kind {
            ComposerKind::Focused => (560.0, COMPOSER_HEIGHT, KeyboardInteractivity::Exclusive),
            ComposerKind::Passive => (250.0, COMPACT_HEIGHT, KeyboardInteractivity::None),
            ComposerKind::Blossom => (BLOSSOM_SIZE, BLOSSOM_SIZE, KeyboardInteractivity::None),
            ComposerKind::Window => (
                WINDOW_WIDTH,
                window_height(&[]),
                KeyboardInteractivity::None,
            ),
        };
        let options = if kind == ComposerKind::Window {
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Skydive".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(width), px(height)),
                })),
                app_id: Some(crate::config::APP_ID.to_string()),
                ..Default::default()
            }
        } else {
            layer_window(
                "skydive-composer",
                Anchor::TOP,
                TOP_OFFSET,
                keyboard,
                size(px(width), px(height)),
                if kind == ComposerKind::Blossom {
                    WindowBackgroundAppearance::Transparent
                } else {
                    pill_background()
                },
            )
        };
        let view_hub = hub.clone();
        let opened = cx
            .open_window(options, move |window, cx| {
                if !matches!(kind, ComposerKind::Blossom | ComposerKind::Window) {
                    window.set_client_corner_radii(Corners::all(px(height / 2.0)));
                }
                cx.new(|cx| Composer::new(view_hub, kind, cx))
            })
            .await;
        match opened {
            Ok(handle) => {
                self.layer_shell.get_or_insert(kind != ComposerKind::Window);
                self.composer = Some((kind, handle.into()));
            }
            Err(err) if err.downcast_ref::<LayerShellNotSupportedError>().is_some() => {
                eprintln!("skydive: no layer-shell here, using a regular window");
                self.layer_shell = Some(false);
                let mut model = hub.shared.lock().unwrap();
                model.windowed = true;
                model.focused = false;
                model.touch();
            }
            Err(err) => eprintln!("skydive: composer: {err:#}"),
        }
    }

    async fn sync(&mut self, hub: &Arc<Hub>, cx: &mut AsyncApp) {
        let (open, focused, voice, live, drawings, generation) = {
            let model = hub.shared.lock().unwrap();
            (
                model.open,
                model.focused,
                model.voice,
                model.live(),
                !model.shapes.is_empty() || model.agent.is_some(),
                model.generation,
            )
        };
        let layered = self.layer_shell != Some(false);

        // Composer.
        let wanted = if !layered {
            open.then_some(ComposerKind::Window)
        } else if !open {
            None
        } else if voice {
            Some(ComposerKind::Blossom)
        } else if focused {
            Some(ComposerKind::Focused)
        } else {
            Some(ComposerKind::Passive)
        };
        if self.composer.map(|(kind, _)| kind) != wanted {
            if let Some((_, handle)) = self.composer.take() {
                close(handle, cx);
            }
            if let Some(kind) = wanted {
                self.open_composer(hub, kind, cx).await;
            }
        } else if let Some((ComposerKind::Window, handle)) = self.composer {
            // The user closed the window: that hides Skydive.
            if handle.update(cx, |_, _, _| ()).is_err() {
                self.composer = None;
                hub.hide();
            }
        }

        if self.layer_shell == Some(true) {
            // Overlay: while a session runs or drawings remain.
            if (live || drawings) && self.overlay.is_none() {
                let view_hub = hub.clone();
                let opened = cx
                    .open_window(
                        layer_window(
                            "skydive-overlay",
                            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                            0.0,
                            KeyboardInteractivity::None,
                            size(px(0.), px(0.)),
                            WindowBackgroundAppearance::Transparent,
                        ),
                        move |window, cx| {
                            // Empty input region: clicks go to what is underneath.
                            window.set_input_region(Some(&[]));
                            cx.new(|_| Overlay { hub: view_hub })
                        },
                    )
                    .await;
                self.overlay = opened.ok().map(Into::into);
            } else if !(live || drawings)
                && let Some(handle) = self.overlay.take()
            {
                close(handle, cx);
            }

            // Status pill, under whatever the composer is.
            let composer = self.composer.map(|(kind, _)| kind);
            let line = StatusLine::current(hub);
            let top = TOP_OFFSET
                + match composer {
                    Some(ComposerKind::Focused) => COMPOSER_HEIGHT + 8.0,
                    Some(ComposerKind::Passive) => COMPACT_HEIGHT + 8.0,
                    Some(ComposerKind::Blossom) => BLOSSOM_SIZE - 6.0,
                    _ => 0.0,
                };
            match (line, self.status) {
                (None, Some((_, _, handle))) => {
                    close(handle, cx);
                    self.status = None;
                }
                (Some(line), current) => {
                    let width = line.width();
                    if let Some((_, old_top, handle)) = current.filter(|(_, old, _)| *old != top) {
                        let _ = old_top;
                        close(handle, cx);
                        self.status = None;
                    }
                    match self.status {
                        Some((old_width, _, handle)) if (old_width - width).abs() > 6.0 => {
                            let _ = handle.update(cx, |_, window, _| {
                                window.resize(size(px(width), px(STATUS_HEIGHT)));
                            });
                            self.status = Some((width, top, handle));
                        }
                        Some(_) => {}
                        None => {
                            let view_hub = hub.clone();
                            let opened = cx
                                .open_window(
                                    layer_window(
                                        "skydive-status",
                                        Anchor::TOP,
                                        top,
                                        KeyboardInteractivity::None,
                                        size(px(width), px(STATUS_HEIGHT)),
                                        pill_background(),
                                    ),
                                    move |window, cx| {
                                        window.set_client_corner_radii(Corners::all(px(
                                            STATUS_HEIGHT / 2.0,
                                        )));
                                        cx.new(|_| Status { hub: view_hub })
                                    },
                                )
                                .await;
                            self.status = opened.ok().map(|handle| (width, top, handle.into()));
                        }
                    }
                }
                (None, None) => {}
            }
        }

        // Redraw: on every change, and at frame rate while something moves.
        let animating = live || voice || focused;
        if generation != self.generation || animating {
            self.generation = generation;
            for handle in [
                self.overlay,
                self.composer.map(|(_, handle)| handle),
                self.status.map(|(_, _, handle)| handle),
            ]
            .into_iter()
            .flatten()
            {
                let _ = handle.update(cx, |_, window, _| window.refresh());
            }
        }
    }
}

/// Run the surfaces until the helper is told to quit.
pub fn run(hub: Arc<Hub>) {
    application().run(move |cx: &mut App| {
        cx.set_quit_mode(gpui::QuitMode::Explicit);
        cx.spawn(async move |cx| {
            let mut surfaces = Surfaces::default();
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
}
