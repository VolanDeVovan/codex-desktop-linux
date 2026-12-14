//! Overlay prototype for the Linux Skydive helper.
//!
//! Opens two layer-shell surfaces on the focused output:
//! - a full-screen, click-through overlay where the model's ink, annotations
//!   and agent cursor are drawn;
//! - a blurred composer panel at the bottom (ext-background-effect).
//!
//! Escape, or SKYDIVE_PROTO_SECS seconds (30 by default), quits. The composer
//! holds the keyboard while it is open.

use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Corners, FocusHandle, Hsla, KeyDownEvent, LineCap, LineJoin, PathBuilder,
    PathStyle, Pixels, Point, Size, StrokeOptions, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, canvas, div, hsla, layer_shell::*, point, prelude::*,
    px, rgba, size,
};
use gpui_platform::application;

fn lifetime() -> Duration {
    let secs = std::env::var("SKYDIVE_PROTO_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    Duration::from_secs(secs)
}
const INK_SPEED: f32 = 600.0; // pixels per second along the stroke

struct Overlay {
    start: Instant,
    ink: Vec<Point<Pixels>>,
}

impl Overlay {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Empty input region: every click goes to whatever is underneath.
        window.set_input_region(Some(&[]));

        cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
            }
        })
        .detach();

        Self {
            start: Instant::now(),
            ink: demo_ink(),
        }
    }

    /// The part of the ink stroke drawn so far, as if the model were writing it live.
    fn visible_ink(&self) -> Vec<Point<Pixels>> {
        let budget = self.start.elapsed().as_secs_f32() * INK_SPEED;
        let mut travelled = 0.0;
        let mut out = vec![self.ink[0]];
        for pair in self.ink.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let seg = (b - a).magnitude() as f32;
            if travelled + seg >= budget {
                let t = ((budget - travelled) / seg).clamp(0.0, 1.0);
                out.push(a + (b - a) * t);
                return out;
            }
            travelled += seg;
            out.push(b);
        }
        out
    }
}

/// A looping signature-like stroke plus an underline.
fn demo_ink() -> Vec<Point<Pixels>> {
    let mut points = Vec::new();
    for i in 0..=240 {
        let t = i as f32 / 240.0;
        let x = 180.0 + t * 620.0;
        let y = 420.0 + (t * 18.0).sin() * 46.0 * (1.0 - t * 0.5);
        points.push(point(px(x), px(y)));
    }
    points
}

fn stroke(points: &[Point<Pixels>], width: f32) -> Option<gpui::Path> {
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

fn circle(center: Point<Pixels>, radius: f32, segments: usize) -> Vec<Point<Pixels>> {
    (0..=segments)
        .map(|i| {
            let a = i as f32 / segments as f32 * std::f32::consts::TAU;
            center + point(px(a.cos() * radius), px(a.sin() * radius))
        })
        .collect()
}

impl Render for Overlay {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let ink = self.visible_ink();
        let tip = *ink.last().unwrap();
        let ring = circle(point(px(1100.), px(300.)), 90.0, 96);
        let ink_color: Hsla = hsla(0.07, 0.95, 0.58, 1.0);
        let ring_color: Hsla = hsla(0.58, 0.9, 0.62, 0.95);

        div()
            .size_full()
            .relative()
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        if let Some(path) = stroke(&ink, 7.0) {
                            window.paint_path(path, ink_color);
                        }
                        if let Some(path) = stroke(&ring, 5.0) {
                            window.paint_path(path, ring_color);
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            // An annotation platter with a label, as `platter` + `label` would draw it.
            .child(
                div()
                    .absolute()
                    .left(px(180.))
                    .top(px(140.))
                    .w(px(460.))
                    .h(px(150.))
                    .rounded(px(30.))
                    .bg(rgba(0x10141cb0))
                    .border_1()
                    .border_color(rgba(0xffffff40))
                    .p(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(30.))
                            .text_color(rgba(0xffffffff))
                            .child("Skydive overlay"),
                    )
                    .child(
                        div()
                            .text_size(px(18.))
                            .text_color(rgba(0xffffffb0))
                            .child("Клики проходят насквозь — попробуй кликнуть сюда"),
                    ),
            )
            // Agent cursor at the ink tip.
            .child(
                div()
                    .absolute()
                    .left(tip.x - px(11.))
                    .top(tip.y - px(11.))
                    .size(px(22.))
                    .rounded_full()
                    .bg(rgba(0xffffffee))
                    .border_2()
                    .border_color(rgba(0x3b82f6ff)),
            )
    }
}

struct Composer {
    focus: FocusHandle,
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.focus(&self.focus, cx);
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.quit();
                }
            }))
            .size_full()
            .rounded(px(32.))
            .bg(rgba(0x16181e66))
            .border_1()
            .border_color(rgba(0xffffff38))
            .px(px(26.))
            .flex()
            .items_center()
            .gap(px(14.))
            .child(div().size(px(14.)).rounded_full().bg(rgba(0x34d399ff)))
            .child(
                div()
                    .text_size(px(20.))
                    .text_color(rgba(0xffffffb8))
                    .child("Спросите Skydive… (Esc — выход)"),
            )
    }
}

fn layer_window(
    kind: LayerShellOptions,
    size: Size<Pixels>,
    background: WindowBackgroundAppearance,
) -> WindowOptions {
    WindowOptions {
        titlebar: None,
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.), px(0.)),
            size,
        })),
        app_id: Some("codex-skydive-linux".to_string()),
        window_background: background,
        kind: WindowKind::LayerShell(kind),
        ..Default::default()
    }
}

pub fn run() {
    application().run(|cx: &mut App| {
        cx.open_window(
            layer_window(
                LayerShellOptions {
                    namespace: "skydive-overlay".to_string(),
                    layer: Layer::Overlay,
                    anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                    exclusive_zone: Some(px(-1.)),
                    keyboard_interactivity: KeyboardInteractivity::None,
                    ..Default::default()
                },
                size(px(0.), px(0.)),
                WindowBackgroundAppearance::Transparent,
            ),
            |window, cx| cx.new(|cx| Overlay::new(window, cx)),
        )
        .detach_and_log_err(cx);

        cx.open_window(
            layer_window(
                LayerShellOptions {
                    namespace: "skydive-composer".to_string(),
                    layer: Layer::Overlay,
                    anchor: Anchor::BOTTOM,
                    margin: Some((px(0.), px(0.), px(90.), px(0.))),
                    // While the composer is open it owns the keyboard, like a launcher:
                    // on-demand focus never reached it on niri, so Escape went nowhere.
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    ..Default::default()
                },
                size(px(680.), px(64.)),
                WindowBackgroundAppearance::Blurred,
            ),
            |window, cx| {
                window.set_client_corner_radii(Corners::all(px(32.)));
                cx.new(|cx| Composer {
                    focus: cx.focus_handle(),
                })
            },
        )
        .detach_and_log_err(cx);

        cx.spawn(async move |cx| {
            cx.background_executor().timer(lifetime()).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
