//! What is drawn inside the surfaces. The views are the same on every
//! desktop; what they are shown in is the shell's.

use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, LineCap, LineJoin, MouseButton,
    PathBuilder, PathStyle, Pixels, Point, Rgba, SharedString, StrokeOptions, Subscription, Task,
    Window, canvas, div, fill, point, prelude::*, px, rgba,
};

use super::{Act, Shown, UiAction};
use crate::ink::{self, Mark, Tool};
use crate::state::{Button, ComposerKind, DebugKind, DebugLine, DebugMark, DebugPanel};

pub const TOP_OFFSET: f32 = 12.0;
pub const COMPOSER_HEIGHT: f32 = 52.0;
pub const COMPACT_HEIGHT: f32 = 40.0;
pub const BLOSSOM_SIZE: f32 = 84.0;
pub const STATUS_HEIGHT: f32 = 32.0;
/// The status pill's text size, and what it has beside the text.
pub const STATUS_TEXT: f32 = 13.0;
pub const STATUS_PADDING: f32 = 14.0;
pub const STATUS_GAP: f32 = 8.0;
pub const STOP_DIAMETER: f32 = 20.0;
const BUTTON_PADDING: f32 = 10.0;
pub const BUTTON_TEXT: f32 = 12.0;
/// A card: the status pill with more to say.
pub const CARD_WIDTH: f32 = 420.0;
pub const CARD_PADDING: f32 = 14.0;
pub const CARD_DETAIL_TEXT: f32 = 12.5;
pub const CARD_LINE: f32 = 17.0;

const RIM: u32 = 0x78aeffd0;
const TEXT: u32 = 0xf4f6ffff;
const DIM: u32 = 0xf4f6ff80;
const CARET_BLINK: Duration = Duration::from_millis(530);
/// How long the pointer's halo stays after the model rests, and how long
/// it takes to go.
const HALO_STAYS: f32 = 1.5;
const HALO_FADES: f32 = 1.0;
const RIPPLE: f32 = 0.45;

/// The pills are glass where the compositor blurs behind them.
fn glass(blur: bool) -> Rgba {
    if blur {
        rgba(0x1c2036a0)
    } else {
        rgba(0x1c2036f0)
    }
}

fn with_alpha(color: u32, alpha: f32) -> Rgba {
    let a = ((color & 0xff) as f32 * alpha.clamp(0.0, 1.0)) as u32;
    rgba(color & 0xffff_ff00 | a)
}

/// A line of ink: a dot when it has one point.
fn paint_line(
    window: &mut Window,
    points: &[Point<Pixels>],
    width: f32,
    cap: LineCap,
    color: Rgba,
) {
    match points {
        [] => {}
        [dot] => {
            let r = px(width / 2.0);
            let bounds =
                Bounds::from_corners(point(dot.x - r, dot.y - r), point(dot.x + r, dot.y + r));
            window.paint_quad(fill(bounds, color).corner_radii(r));
        }
        [first, rest @ ..] => {
            let mut builder =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: cap,
                    line_join: LineJoin::Round,
                    ..Default::default()
                }));
            builder.move_to(*first);
            for p in rest {
                builder.line_to(*p);
            }
            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }
    }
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

/// The width of a text button with this label, given the label's width.
pub fn button_width(label: f32) -> f32 {
    label + BUTTON_PADDING * 2.0
}

// ---------------------------------------------------------------- overlay

/// The ×s on drawings: their size, and how far they sit off the corner.
const ERASE_SIZE: f32 = 20.0;

pub struct Overlay {
    shown: Entity<Shown>,
    act: Act,
    /// Where the overlay takes clicks: on its ×s and nowhere else.
    region: Vec<Bounds<Pixels>>,
    _watch: Subscription,
}

impl Overlay {
    pub fn new(shown: Entity<Shown>, act: Act, cx: &mut Context<Self>) -> Self {
        Self {
            _watch: cx.observe(&shown, |_, _, cx| cx.notify()),
            shown,
            act,
            region: Vec::new(),
        }
    }
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.shown.read(cx).0.clone();
        let Some(overlay) = &snapshot.overlay else {
            return div().size_full();
        };
        let viewport = window.viewport_size();
        let sx = f32::from(viewport.width) / overlay.video.0.max(1) as f32;
        let sy = f32::from(viewport.height) / overlay.video.1.max(1) as f32;
        let at = move |(x, y): (f32, f32)| point(px(x * sx), px(y * sy));

        // The ink: markers under everything, then what the marker sits
        // under on text, then pens, then text; each stroke grows along its
        // length at its speed.
        let now = Instant::now();
        let scale = sx.max(0.01);
        let strokes = |tool: Tool| -> Vec<(Vec<Point<Pixels>>, f32, u32)> {
            overlay
                .ink
                .marks()
                .iter()
                .filter_map(|placed| match &placed.mark {
                    Mark::Stroke(stroke) if stroke.tool == tool => Some((
                        ink::prefix(&stroke.points, placed.drawn(now))
                            .into_iter()
                            .map(at)
                            .collect(),
                        stroke.width * scale,
                        stroke.color,
                    )),
                    _ => None,
                })
                .collect()
        };
        let (markers, pens) = (strokes(Tool::Marker), strokes(Tool::Pen));
        let mut root = div().size_full().relative().child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for (points, width, color) in &markers {
                        let highlight = with_alpha(*color, ink::MARKER_ALPHA);
                        paint_line(window, points, *width, LineCap::Butt, highlight);
                    }
                },
            )
            .absolute()
            .size_full(),
        );
        let texts: Vec<&ink::Text> = overlay
            .ink
            .marks()
            .iter()
            .filter_map(|placed| match &placed.mark {
                Mark::Text(text) => Some(text),
                Mark::Stroke(_) => None,
            })
            .collect();
        let text_box = |text: &ink::Text| {
            let font = (text.size * scale).max(9.0);
            let origin = at(text.at);
            div()
                .absolute()
                .left(origin.x)
                .top(origin.y)
                .text_size(px(font))
                .line_height(px(font * 1.25))
                .max_w(px(f32::from(viewport.width) * 0.7))
                .child(SharedString::from(text.text.clone()))
        };
        for text in texts.iter().filter(|text| text.background.is_some()) {
            let background = text.background.unwrap_or_default();
            root = root.child(
                text_box(text)
                    .text_color(rgba(0))
                    .bg(with_alpha(background, ink::MARKER_ALPHA)),
            );
        }
        root = root.child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for (points, width, color) in &pens {
                        paint_line(window, points, *width, LineCap::Round, rgba(*color));
                    }
                },
            )
            .absolute()
            .size_full(),
        );
        for text in texts {
            root = root.child(text_box(text).text_color(rgba(text.color)));
        }
        let mut moving = overlay.ink.drawing(now);

        // The model's pointer: a halo where it last went, a ripple on
        // clicks. Both move by the clock, and only then are frames asked
        // for.
        if let Some((position, since)) = overlay.pointer {
            let rested = since.elapsed().as_secs_f32() - HALO_STAYS;
            let alpha = if overlay.working {
                1.0
            } else {
                (1.0 - rested / HALO_FADES).clamp(0.0, 1.0)
            };
            moving |= !overlay.working && rested < HALO_FADES;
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
            if let Some(t) = overlay
                .clicked
                .map(|at| at.elapsed().as_secs_f32())
                .filter(|t| *t < RIPPLE)
            {
                moving = true;
                let radius = 15.0 + t / RIPPLE * 26.0;
                root = root.child(
                    div()
                        .absolute()
                        .left(center.x - px(radius))
                        .top(center.y - px(radius))
                        .size(px(radius * 2.0))
                        .rounded_full()
                        .border_2()
                        .border_color(with_alpha(0xffffffe0, 1.0 - t / RIPPLE)),
                );
            }
        }
        if let Some(panel) = &overlay.debug {
            root = root.child(debug_panel(panel));
        }

        // A × at the top-right corner of every finished drawing, as macOS
        // has ("Erase this drawing"). The overlay takes clicks there only.
        let mut region = Vec::new();
        if overlay.erasable {
            for placed in overlay.ink.marks() {
                if placed.drawn(now) < 1.0 {
                    continue;
                }
                let ((_, top), (right, _)) = placed.mark.bounds();
                // Inside the overlay, which may not have its size yet.
                let corner = at((right, top));
                let x = (f32::from(corner.x) - ERASE_SIZE / 2.0)
                    .min(f32::from(viewport.width) - ERASE_SIZE)
                    .max(0.0);
                let y = (f32::from(corner.y) - ERASE_SIZE / 2.0)
                    .min(f32::from(viewport.height) - ERASE_SIZE)
                    .max(0.0);
                region.push(Bounds::new(
                    point(px(x), px(y)),
                    gpui::size(px(ERASE_SIZE), px(ERASE_SIZE)),
                ));
                let (act, id) = (self.act.clone(), placed.id);
                root = root.child(
                    div()
                        .id(("erase", id as usize))
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .size(px(ERASE_SIZE))
                        .rounded_full()
                        .bg(rgba(0x232848e0))
                        .border_1()
                        .border_color(rgba(0xffffff60))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(rgba(TEXT))
                        .hover(|style| style.bg(rgba(0x3a4370f0)))
                        .child("×")
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            act(UiAction::Erase(id))
                        }),
                );
            }
        }
        if region != self.region {
            window.set_input_region(Some(&region));
            self.region = region;
        }
        if moving {
            window.request_animation_frame();
        }
        root
    }
}

/// The debug panel: what the model sent and what came of it, the newest
/// at the bottom, in the bottom-right corner.
fn debug_panel(panel: &DebugPanel) -> impl IntoElement {
    let lines = &panel.lines;
    let row = |line: &DebugLine| {
        let (who, color) = match line.kind {
            DebugKind::User => ("you", 0x9fd3ffff),
            DebugKind::Model => ("model", TEXT),
            DebugKind::Server => ("server", 0xc9b6ffff),
            DebugKind::Session => ("skydive", 0xf4f6ffa0),
        };
        let (mark, mark_color) = match line.mark {
            None => (String::new(), DIM),
            Some(DebugMark::Running) => ("…".into(), DIM),
            Some(DebugMark::Held) => ("safety…".into(), 0xffd23cff),
            Some(DebugMark::Succeeded) => ("✓".into(), 0x32c276ff),
            Some(DebugMark::Failed(code)) => (format!("✗ {code}"), 0xff5148ff),
            Some(DebugMark::Interrupted) => ("✋ interrupted".into(), 0xff9230ff),
        };
        let text = if line.repeats > 1 {
            format!("{} ×{}", line.text, line.repeats)
        } else {
            line.text.clone()
        };
        div()
            .w_full()
            .flex()
            .gap(px(8.))
            .child(
                div()
                    .w(px(42.))
                    .flex_none()
                    .text_right()
                    .text_color(rgba(DIM))
                    .child(SharedString::from(format!("{:.1}", line.seconds))),
            )
            .child(
                div()
                    .w(px(50.))
                    .flex_none()
                    .text_color(rgba(DIM))
                    .child(who),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(rgba(color))
                    .child(SharedString::from(text)),
            )
            .when(!mark.is_empty(), |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_color(rgba(mark_color))
                        .child(SharedString::from(mark)),
                )
            })
    };
    div()
        .absolute()
        .right(px(16.))
        .bottom(px(16.))
        .w(px(520.))
        .p(px(10.))
        .rounded(px(10.))
        .bg(rgba(0x0e1018e0))
        .border_1()
        .border_color(rgba(0xffffff30))
        .flex()
        .flex_col()
        .gap(px(2.))
        .text_size(px(12.))
        .line_height(px(16.))
        .child(
            div()
                .pb(px(4.))
                .text_color(rgba(DIM))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Skydive debug"),
        )
        // The connection, figure by figure; a figure that explains a slow
        // or silent model is orange.
        .when(!panel.link.is_empty(), |block| {
            block.child(
                div()
                    .pb(px(6.))
                    .mb(px(4.))
                    .border_b_1()
                    .border_color(rgba(0xffffff20))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(panel.link.iter().map(|line| {
                        div()
                            .truncate()
                            .text_color(rgba(if line.warn { 0xff9230ff } else { 0x9fe3c0ff }))
                            .child(SharedString::from(line.text.clone()))
                    })),
            )
        })
        // What the model's keyboard holds: nothing, once a command is over.
        .when_some(panel.keys.clone(), |block, keys| {
            block.child(
                div()
                    .pb(px(4.))
                    .mb(px(4.))
                    .border_b_1()
                    .border_color(rgba(0xffffff20))
                    .truncate()
                    .text_color(rgba(if keys.contains("holds") {
                        0xffd23cff
                    } else {
                        0x9fe3c0ff
                    }))
                    .child(SharedString::from(keys)),
            )
        })
        .when(lines.is_empty(), |panel| {
            panel.child(
                div()
                    .text_color(rgba(DIM))
                    .child("Nothing yet: start a task to see what the model does."),
            )
        })
        .children(lines.iter().map(row))
}

// --------------------------------------------------------------- composer

pub struct Composer {
    shown: Entity<Shown>,
    act: Act,
    kind: ComposerKind,
    focus: FocusHandle,
    draft: Vec<char>,
    cursor: usize,
    /// Which earlier request Up and Down have brought back, and the draft
    /// they took the place of.
    recall: Option<(usize, Vec<char>)>,
    caret_lit: bool,
    _watch: Subscription,
    _blink: Option<Task<()>>,
}

impl Composer {
    pub fn new(shown: Entity<Shown>, act: Act, kind: ComposerKind, cx: &mut Context<Self>) -> Self {
        // The caret is the one thing here that moves by itself.
        let blink = (kind == ComposerKind::Focused).then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(CARET_BLINK).await;
                    let alive = this.update(cx, |this, cx| {
                        this.caret_lit = !this.caret_lit;
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
        });
        Self {
            _watch: cx.observe(&shown, |_, _, cx| cx.notify()),
            shown,
            act,
            kind,
            focus: cx.focus_handle(),
            draft: Vec::new(),
            cursor: 0,
            recall: None,
            caret_lit: true,
            _blink: blink,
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

    fn delete_word(&mut self) {
        let start = self.word_start();
        self.draft.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Up (back) or Down (forward) through the earlier requests; past the
    /// newest is the draft that was there.
    fn recall(&mut self, history: &[String], back: bool) {
        let at = match (&self.recall, back) {
            (None, false) => return,
            (None, true) if history.is_empty() => return,
            (None, true) => history.len() - 1,
            (Some((at, _)), true) => at.saturating_sub(1),
            (Some((at, _)), false) if at + 1 < history.len() => at + 1,
            (Some(_), false) => {
                if let Some((_, draft)) = self.recall.take() {
                    self.draft = draft;
                    self.cursor = self.draft.len();
                }
                return;
            }
        };
        let draft = match self.recall.take() {
            Some((_, draft)) => draft,
            None => std::mem::take(&mut self.draft),
        };
        self.draft = history[at].chars().collect();
        self.cursor = self.draft.len();
        self.recall = Some((at, draft));
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let mods = &keystroke.modifiers;
        let command = mods.control || mods.platform || mods.alt;
        match keystroke.key.as_str() {
            "up" | "down" => {
                let history = self
                    .shown
                    .read(cx)
                    .0
                    .composer
                    .as_ref()
                    .map(|composer| composer.history.clone());
                self.recall(&history.unwrap_or_default(), keystroke.key == "up");
            }
            "enter" => {
                self.recall = None;
                let text: String = std::mem::take(&mut self.draft).into_iter().collect();
                self.cursor = 0;
                if text.trim().is_empty() {
                    (self.act)(UiAction::Unfocus);
                } else {
                    (self.act)(UiAction::Submit(text));
                }
            }
            "escape" if !self.draft.is_empty() => {
                self.draft.clear();
                self.cursor = 0;
                self.recall = None;
            }
            "escape" => (self.act)(UiAction::Escape),
            "backspace" if mods.control => self.delete_word(),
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
            "d" if mods.control => (self.act)(UiAction::ToggleVoice),
            "u" if mods.control => {
                self.draft.clear();
                self.cursor = 0;
            }
            "w" if mods.control => self.delete_word(),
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
        self.caret_lit = true;
        cx.notify();
    }

    fn microphone(&self, active: bool) -> impl IntoElement + use<> {
        let color = if active { rgba(0x7fd0ffff) } else { rgba(TEXT) };
        let act = self.act.clone();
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
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                cx.stop_propagation();
                act(UiAction::ToggleVoice)
            })
    }

    fn field(&self, size: f32) -> impl IntoElement + use<> {
        let focused = self.kind == ComposerKind::Focused;
        let before: String = self.draft[..self.cursor].iter().collect();
        let after: String = self.draft[self.cursor..].iter().collect();
        let caret = if self.caret_lit {
            0x7fb6ffff
        } else {
            0x7fb6ff00
        };
        let act = self.act.clone();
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
                field.child(div().w(px(2.)).h(px(size * 1.2)).bg(rgba(caret)))
            })
            .child(SharedString::from(after))
            .when(self.draft.is_empty(), |field| {
                field.child(div().text_color(rgba(DIM)).child("Skydive"))
            })
            .when(!focused, |field| {
                field.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    act(UiAction::Focus)
                })
            })
    }
}

fn stop_button(act: Act, diameter: f32) -> impl IntoElement {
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
            act(UiAction::Stop)
        })
}

fn text_button(label: &'static str, on_press: impl Fn() + 'static) -> impl IntoElement {
    div()
        .id(label)
        .flex_none()
        .px(px(BUTTON_PADDING))
        .h(px(22.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(rgba(0xffffff26))
        .hover(|style| style.bg(rgba(0xffffff40)))
        .text_size(px(BUTTON_TEXT))
        .text_color(rgba(TEXT))
        .child(label)
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            cx.stop_propagation();
            on_press()
        })
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.shown.read(cx).0.clone();
        let Some(composer) = &snapshot.composer else {
            return div().into_any_element();
        };
        if self.kind == ComposerKind::Focused {
            window.focus(&self.focus, cx);
        }
        if self.kind == ComposerKind::Blossom {
            return blossom(self.act.clone(), composer.mic_level, composer.muted)
                .into_any_element();
        }

        let compact = self.kind == ComposerKind::Passive;
        let height = if compact {
            COMPACT_HEIGHT
        } else {
            COMPOSER_HEIGHT
        };
        let act = self.act.clone();
        let pill = div()
            .w_full()
            .h(px(height))
            .flex_none()
            .rounded(px(height / 2.0))
            .bg(glass(snapshot.blur))
            .border_2()
            .border_color(rgba(RIM))
            .pl(px(if compact { 16. } else { 22. }))
            .pr(px(if compact { 6. } else { 10. }))
            .flex()
            .items_center()
            .gap(px(6.))
            .child(self.field(if compact { 14. } else { 18. }))
            .child(self.microphone(composer.voice))
            .when(composer.busy, |pill| {
                pill.child(stop_button(act.clone(), height - 16.0))
            })
            .when(!composer.busy && !compact, |pill| {
                let act = act.clone();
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
                            act(UiAction::Hide)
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
/// the model's arrow in the middle.
fn blossom(act: Act, level: f32, muted: bool) -> impl IntoElement {
    let level = if muted { 0.0 } else { level };
    let petals = if muted { 0x8a93a8c0 } else { 0x62a8ffd0 };
    let center = BLOSSOM_SIZE / 2.0;
    let petal = 15.0 + level * 5.0;
    let reach = 13.0 + level * 4.0;
    let mut flower = div()
        .id("blossom")
        .size_full()
        .relative()
        .on_mouse_down(MouseButton::Left, move |_, _, _| act(UiAction::VoiceOff));
    for i in 0..6 {
        let angle = i as f32 / 6.0 * std::f32::consts::TAU + 0.5;
        flower = flower.child(
            div()
                .absolute()
                .left(px(center + angle.cos() * reach - petal))
                .top(px(center + angle.sin() * reach - petal))
                .size(px(petal * 2.0))
                .rounded_full()
                .bg(with_alpha(petals, 0.75 + level * 0.25)),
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

pub struct Status {
    shown: Entity<Shown>,
    act: Act,
    _watch: Subscription,
}

impl Status {
    pub fn new(shown: Entity<Shown>, act: Act, cx: &mut Context<Self>) -> Self {
        Self {
            _watch: cx.observe(&shown, |_, _, cx| cx.notify()),
            shown,
            act,
        }
    }
}

/// What a button on the status pill does.
fn pressed(button: Button) -> UiAction {
    match button {
        Button::Clear => UiAction::ClearDrawings,
        Button::Mute | Button::Unmute => UiAction::ToggleMute,
        Button::Dismiss(what) => UiAction::Dismiss(what),
    }
}

impl Render for Status {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.shown.read(cx).0.clone();
        let Some(line) = &snapshot.status else {
            return div();
        };
        let buttons = line.buttons.iter().map(|&button| {
            let act = self.act.clone();
            text_button(button.label(), move || act(pressed(button)))
        });
        let stop = line
            .stop
            .then(|| stop_button(self.act.clone(), STOP_DIAMETER));
        let title = div()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(STATUS_TEXT))
            .text_color(rgba(0xe6ebffff));
        match &line.detail {
            // A card: the title and its buttons, the words under them.
            Some(detail) => div()
                .size_full()
                .rounded(px(14.))
                .bg(glass(snapshot.blur))
                .border_1()
                .border_color(rgba(0xffffff30))
                .p(px(CARD_PADDING))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(STATUS_GAP))
                        .child(
                            title
                                .flex_1()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(SharedString::from(line.text.clone())),
                        )
                        .children(buttons)
                        .children(stop),
                )
                .child(
                    div()
                        .text_size(px(CARD_DETAIL_TEXT))
                        .line_height(px(CARD_LINE))
                        .text_color(rgba(0xc9d0e6ff))
                        .child(SharedString::from(detail.clone())),
                ),
            None => div()
                .size_full()
                .rounded(px(STATUS_HEIGHT / 2.0))
                .bg(glass(snapshot.blur))
                .border_1()
                .border_color(rgba(0xffffff30))
                .px(px(STATUS_PADDING))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(STATUS_GAP))
                .child(title.child(SharedString::from(line.text.clone())))
                .children(buttons)
                .children(stop),
        }
    }
}
