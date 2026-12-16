//! The click-through overlay over the shared display: the model's ink, its
//! pointer, the ×s that erase a drawing, and the debug panel.
//!
//! Ink comes in display points, which are the overlay's logical pixels;
//! the overlay scales by its own size over the display's in case the two
//! differ.

use std::time::Instant;

use gpui::{
    Bounds, Context, Entity, FontWeight, LineCap, LineJoin, MouseButton, PathBuilder, PathStyle,
    Pixels, Point, Rgba, SharedString, StrokeOptions, Subscription, Window, canvas, div, fill,
    point, prelude::*, px, rgba,
};

use super::views::{DIM, TEXT, with_alpha};
use super::{Act, Shown, UiAction};
use crate::ink::canvas::{Label, Mark, Nib, Stroke};
use crate::ink::{self, Lasso};
use crate::state::{DebugKind, DebugLine, DebugMark, DebugPanel, Halo};

/// How long the pointer's halo stays after the model rests, and how long
/// it takes to go.
const HALO_STAYS: f32 = 1.5;
const HALO_FADES: f32 = 1.0;
const RIPPLE: f32 = 0.45;

/// A drawing's ×, as macOS has it, in logical pixels: a circle this wide,
/// its centre this far left of and above the ink nearest the drawing's
/// top-left and at least this far inside the screen. It shows while the
/// pointer is within `ERASE_HOVER` of the drawing, and stays while it is
/// within `ERASE_KEEP` of the way from the drawing to the ×.
const ERASE_SIZE: f32 = 20.0;
const ERASE_OFF: f32 = 10.0;
const ERASE_MARGIN: f32 = 22.0;
const ERASE_HOVER: f32 = 18.0;
const ERASE_KEEP: f32 = 14.0;

/// A pen's ends narrow to this share of its width over this many widths
/// of its length, as a felt tip does.
const TAPER_TO: f32 = 0.55;
const TAPER_OVER: f32 = 2.5;
/// A label's line height, and the platter around it when it has a
/// background, by its size.
const LINE_HEIGHT: f32 = 1.25;
const PLATTER_PAD: f32 = 0.3;

type Point2 = (f32, f32);

/// A line: a dot when it has one point.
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

/// A pen line, its ends a little narrower as a felt tip leaves them: the
/// body at full width, each end in narrowing steps to a round tip.
fn paint_pen(window: &mut Window, points: &[Point<Pixels>], width: f32, color: Rgba) {
    let flat: Vec<Point2> = points
        .iter()
        .map(|p| (f32::from(p.x), f32::from(p.y)))
        .collect();
    let length = ink::canvas::length(&flat);
    let taper = (width * TAPER_OVER).min(length / 3.0);
    if points.len() < 2 || taper < 1.0 {
        paint_line(window, points, width, LineCap::Round, color);
        return;
    }
    let to_px = |line: Vec<Point2>| -> Vec<Point<Pixels>> {
        line.into_iter().map(|(x, y)| point(px(x), px(y))).collect()
    };
    let body = ink::canvas::span(&flat, taper, length - taper);
    paint_line(window, &to_px(body), width, LineCap::Butt, color);
    const STEPS: usize = 4;
    const SEAM: f32 = 0.5;
    for step in 0..STEPS {
        let (near, far) = (
            taper * step as f32 / STEPS as f32,
            taper * (step + 1) as f32 / STEPS as f32 + SEAM,
        );
        let w = width * (TAPER_TO + (1.0 - TAPER_TO) * (step as f32 + 0.5) / STEPS as f32);
        let cap = if step == 0 {
            LineCap::Round
        } else {
            LineCap::Butt
        };
        let head = ink::canvas::span(&flat, near, far);
        let tail = ink::canvas::span(&flat, length - far, length - near);
        paint_line(window, &to_px(head), w, cap, color);
        paint_line(window, &to_px(tail), w, cap, color);
    }
}

pub struct Overlay {
    shown: Entity<Shown>,
    act: Act,
    /// Where the overlay takes clicks: on its ×s and nowhere else.
    region: Vec<Bounds<Pixels>>,
    /// The drawing whose × shows under the pointer, by its marks.
    hovered: Option<Vec<u64>>,
    _watch: Subscription,
}

impl Overlay {
    pub fn new(shown: Entity<Shown>, act: Act, cx: &mut Context<Self>) -> Self {
        Self {
            _watch: cx.observe(&shown, |_, _, cx| cx.notify()),
            shown,
            act,
            region: Vec::new(),
            hovered: None,
        }
    }
}

/// A stroke as far as it is drawn, in overlay pixels, with its width.
struct Line {
    points: Vec<Point<Pixels>>,
    width: f32,
    color: u32,
    /// Its head while the pen is still moving.
    head: Option<Point<Pixels>>,
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.shown.read(cx).0.clone();
        let Some(overlay) = &snapshot.overlay else {
            return div().size_full();
        };
        let viewport = window.viewport_size();
        let sx = f32::from(viewport.width) / overlay.display.0.max(1.0) as f32;
        let sy = f32::from(viewport.height) / overlay.display.1.max(1.0) as f32;
        let at = move |(x, y): Point2| point(px(x * sx), px(y * sy));
        let scale = sx.max(0.01);
        let now = Instant::now();
        let scene = &overlay.ink;

        // The ink: the marker under everything, then label platters, pens
        // and the lasso, then labels; a stroke grows at its speed, a label
        // is written a few characters at a time.
        let line = |stroke: &Stroke| {
            let drawn = stroke.drawn(now);
            let points: Vec<Point<Pixels>> = ink::prefix(&stroke.points, drawn)
                .into_iter()
                .map(at)
                .collect();
            Line {
                head: (drawn > 0.0 && drawn < 1.0)
                    .then(|| points.last().copied())
                    .flatten(),
                points,
                width: stroke.width * scale,
                color: stroke.color,
            }
        };
        let strokes = |nib: Nib| -> Vec<Line> {
            scene
                .marks
                .iter()
                .filter_map(|placed| match &placed.mark {
                    Mark::Stroke(stroke) if stroke.nib == nib && stroke.start <= now => {
                        Some(line(stroke))
                    }
                    _ => None,
                })
                .collect()
        };
        let (markers, pens) = (strokes(Nib::Marker), strokes(Nib::Pen));
        let labels: Vec<&Label> = scene
            .marks
            .iter()
            .filter_map(|placed| match &placed.mark {
                Mark::Label(label) if label.written(now) > 0 => Some(label),
                _ => None,
            })
            .collect();
        let lasso = scene.lasso.as_ref().map(|lasso: &Lasso| {
            let drawn = ink::lasso_drawn(lasso, now);
            let points: Vec<Point<Pixels>> = ink::prefix(&lasso.points, drawn)
                .into_iter()
                .map(at)
                .collect();
            (points, lasso.closed && drawn >= 1.0)
        });

        let mut root = div().size_full().relative().child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for line in &markers {
                        // The colour's own alpha: `#161923ee` is a dark
                        // board, `yellow` an opaque swatch.
                        paint_line(
                            window,
                            &line.points,
                            line.width,
                            LineCap::Butt,
                            rgba(line.color),
                        );
                    }
                },
            )
            .absolute()
            .size_full(),
        );
        let label_box = |label: &Label| {
            let font = (label.size * scale).max(6.0);
            let origin = at(label.at);
            let text: String = label.text.chars().take(label.written(now)).collect();
            div()
                .absolute()
                .left(origin.x)
                .top(origin.y)
                .text_size(px(font))
                .line_height(px(font * LINE_HEIGHT))
                .whitespace_nowrap()
                .child(SharedString::from(text))
        };
        for label in labels.iter().filter(|label| label.background.is_some()) {
            let pad = label.size * scale * PLATTER_PAD;
            root = root.child(
                label_box(label)
                    .ml(px(-pad))
                    .mt(px(-pad / 2.0))
                    .px(px(pad))
                    .py(px(pad / 2.0))
                    .rounded(px(pad))
                    .text_color(rgba(0))
                    .bg(rgba(label.background.unwrap_or_default())),
            );
        }
        root = root.child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    for line in &pens {
                        paint_pen(window, &line.points, line.width, rgba(line.color));
                    }
                    if let Some((points, closed)) = &lasso {
                        let mut ring = points.clone();
                        if *closed && let Some(first) = points.first() {
                            ring.push(*first);
                        }
                        paint_line(window, &ring, 3.0, LineCap::Round, rgba(0x00000080));
                        paint_line(window, &ring, 1.5, LineCap::Round, rgba(0xffffffe0));
                    }
                    // The ink cursor: a dot at each moving pen's head.
                    for line in &pens {
                        if let Some(head) = line.head {
                            let r = (line.width / 2.0 + 3.0).max(4.0);
                            let bounds = Bounds::from_corners(
                                point(head.x - px(r), head.y - px(r)),
                                point(head.x + px(r), head.y + px(r)),
                            );
                            window.paint_quad(
                                fill(bounds, with_alpha(line.color, 0.35)).corner_radii(px(r)),
                            );
                        }
                    }
                },
            )
            .absolute()
            .size_full(),
        );
        for label in &labels {
            root = root.child(label_box(label).text_color(rgba(label.color)));
        }
        let mut moving = scene.drawing(now);

        // The model's pointer: a halo where it last went, a ripple on
        // clicks. Both move by the clock, and only then are frames asked
        // for.
        if let Some((position, since)) = overlay.pointer {
            let center = at(position);
            let ring = |radius: f32| {
                div()
                    .absolute()
                    .left(center.x - px(radius))
                    .top(center.y - px(radius))
                    .size(px(radius * 2.0))
                    .rounded_full()
            };
            let radius = 15.0;
            match overlay.halo {
                Halo::Acting => {
                    root = root.child(
                        ring(radius)
                            .bg(rgba(0x4f9dff38))
                            .border_2()
                            .border_color(rgba(0x8cc0ffd8)),
                    );
                }
                Halo::Dim => {
                    root = root.child(
                        ring(radius)
                            .bg(rgba(0x4f9dff14))
                            .border_2()
                            .border_color(rgba(0x8cc0ff60)),
                    );
                }
                // Hollow and grey where the model stopped, turning blue as
                // control returns.
                Halo::Ghost(back) => {
                    let back = back.clamp(0.0, 1.0);
                    let mix = |grey: u32, blue: u32| {
                        let channel = |shift: u32| {
                            let g = (grey >> shift & 0xff) as f32;
                            let b = (blue >> shift & 0xff) as f32;
                            ((g + (b - g) * back) as u32) << shift
                        };
                        channel(24) | channel(16) | channel(8) | 0xd0
                    };
                    moving |= back > 0.0 && back < 1.0;
                    root = root.child(
                        ring(radius)
                            .border_2()
                            .border_color(rgba(mix(0xb4b9c800, 0x8cc0ff00))),
                    );
                }
                // Grey, with a pause mark.
                Halo::Paused => {
                    let bar = || {
                        div()
                            .w(px(3.))
                            .h(px(10.))
                            .rounded(px(1.))
                            .bg(rgba(0xd8dce6d0))
                    };
                    root = root.child(
                        ring(radius)
                            .bg(rgba(0x9aa0b030))
                            .border_2()
                            .border_color(rgba(0xb4b9c8c0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(3.))
                            .child(bar())
                            .child(bar()),
                    );
                }
                Halo::Rest => {
                    let rested = since.elapsed().as_secs_f32() - HALO_STAYS;
                    let alpha = (1.0 - rested / HALO_FADES).clamp(0.0, 1.0);
                    moving |= rested < HALO_FADES;
                    if alpha > 0.0 {
                        root = root.child(
                            ring(radius)
                                .bg(with_alpha(0x4f9dff38, alpha))
                                .border_2()
                                .border_color(with_alpha(0x8cc0ffd8, alpha)),
                        );
                    }
                }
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

        // One × per drawing, as macOS has it ("Erase this drawing"): marks
        // that sit within 24 points of each other are one drawing. It shows
        // on the drawing the pointer hovers; where the pointer is unknown
        // (no session), on every drawing. The overlay takes clicks on the
        // ×s only.
        let mut region = Vec::new();
        let mut hovered = None;
        if overlay.erasable {
            let marks = &scene.marks;
            let drawings: Vec<ink::Drawing> = ink::drawings(marks, ink::DRAWING_GAP)
                .into_iter()
                .filter(|drawing| {
                    marks
                        .iter()
                        .filter(|placed| drawing.ids.contains(&placed.id))
                        .all(|placed| placed.mark.done(now))
                })
                .collect();
            let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
            let flat = |p: Point<Pixels>| (f32::from(p.x), f32::from(p.y));
            // The ×'s centre: off the ink nearest the drawing's top-left,
            // kept inside the screen.
            let place = |drawing: &ink::Drawing| {
                let (x, y) = flat(at(drawing.anchor));
                (
                    (x - ERASE_OFF).clamp(ERASE_MARGIN, (width - ERASE_MARGIN).max(ERASE_MARGIN)),
                    (y - ERASE_OFF).clamp(ERASE_MARGIN, (height - ERASE_MARGIN).max(ERASE_MARGIN)),
                )
            };
            let outset = |((x0, y0), (x1, y1)): (Point2, Point2), by: f32| {
                ((x0 - by, y0 - by), (x1 + by, y1 + by))
            };
            let inside = |(x, y): Point2, ((x0, y0), (x1, y1)): (Point2, Point2)| {
                x >= x0 && x <= x1 && y >= y0 && y <= y1
            };
            let screen_box = |drawing: &ink::Drawing| {
                let (low, high) = drawing.bounds;
                (flat(at(low)), flat(at(high)))
            };
            let shown: Vec<&ink::Drawing> = match overlay.user_pointer {
                None => drawings.iter().collect(),
                Some(pointer) => {
                    let pointer = flat(at(pointer));
                    // The one shown stays while the pointer is on the way
                    // from the drawing to its ×; otherwise the newest
                    // drawing under the pointer.
                    let kept = self.hovered.as_ref().and_then(|ids| {
                        let drawing = drawings.iter().find(|drawing| &drawing.ids == ids)?;
                        let (cx, cy) = place(drawing);
                        let ((x0, y0), (x1, y1)) = screen_box(drawing);
                        let (nx, ny) = (cx.clamp(x0, x1), cy.clamp(y0, y1));
                        let half = ERASE_SIZE / 2.0 + 1.0;
                        let corridor = (
                            ((cx - half).min(nx), (cy - half).min(ny)),
                            ((cx + half).max(nx), (cy + half).max(ny)),
                        );
                        let near = inside(pointer, outset(corridor, ERASE_KEEP))
                            || inside(pointer, outset(screen_box(drawing), ERASE_HOVER));
                        near.then_some(drawing)
                    });
                    let newest = || {
                        drawings
                            .iter()
                            .filter(|drawing| {
                                inside(pointer, outset(screen_box(drawing), ERASE_HOVER))
                            })
                            .max_by_key(|drawing| drawing.newest)
                    };
                    kept.or_else(newest).into_iter().collect()
                }
            };
            if overlay.user_pointer.is_some() {
                hovered = shown.first().map(|drawing| drawing.ids.clone());
            }
            for drawing in shown {
                let (cx, cy) = place(drawing);
                let (x, y) = (cx - ERASE_SIZE / 2.0, cy - ERASE_SIZE / 2.0);
                region.push(Bounds::new(
                    point(px(x - 1.0), px(y - 1.0)),
                    gpui::size(px(ERASE_SIZE + 2.0), px(ERASE_SIZE + 2.0)),
                ));
                let (act, ids) = (self.act.clone(), drawing.ids.clone());
                root = root.child(
                    div()
                        .id(("erase", drawing.newest as usize))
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
                            act(UiAction::Erase(ids.clone()))
                        }),
                );
            }
        }
        self.hovered = hovered;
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
            Some(DebugMark::Ended("succeeded", _)) => ("✓".into(), 0x32c276ff),
            Some(DebugMark::Ended("failed", code)) => {
                (format!("✗ {}", code.unwrap_or_default()), 0xff5148ff)
            }
            Some(DebugMark::Ended(status, code)) => {
                (format!("{status} {}", code.unwrap_or_default()), 0xff9230ff)
            }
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
