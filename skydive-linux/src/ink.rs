//! The model's ink: what the `ink` drawing profile leaves on the desktop.
//!
//! The offer asks for `drawing: {supported: ["ink", "annotations.clear"]}`,
//! as macOS does. The model then draws with a pen, a marker that goes
//! under everything else, an eraser, and `text1`, the ink profile's one
//! text tool; `annotations.clear` wipes it all.
//!
//! This module is the boundary between the protocol and the overlay: the
//! parser hands it [`Op`]s, [`Ink`] keeps what is on the desktop, the
//! overlay draws it. Coordinates are video pixels, colours RGBA.
//!
//! What the wire looks like was never captured. [`Op::from_command`] reads
//! the shape assumed from the macOS client's field names (`style`, `color`,
//! `width`, `speed`, `points`, `text`, `size`), tolerantly; it is the only
//! place that changes when a live capture says otherwise.

use std::time::Instant;

use serde_json::Value;

pub type Point = (f32, f32);

/// `text1`'s size when the command gives none, in picture pixels: the
/// value macOS states in its context (`Default text1 SIZE=14.2`).
pub const TEXT_SIZE: f32 = 14.2;
const PEN_WIDTH: f32 = 3.0;
const MARKER_WIDTH: f32 = 16.0;
const ERASER_WIDTH: f32 = 24.0;
/// How much of its colour a marker lays down: it highlights, the desktop
/// shows through.
pub const MARKER_ALPHA: f32 = 0.38;
/// How fast ink appears when the command does not say: quick, but slow
/// enough to be seen being drawn. Picture pixels per second.
const DEFAULT_SPEED: f32 = 1600.0;
/// The `@1` … `@10000` range macOS allows.
const SPEEDS: (f32, f32) = (1.0, 10_000.0);
/// Points closer than this along a stroke are one for the eraser.
const ERASE_STEP: f32 = 1.5;
/// A long stroke is drawn by this much at the most, whatever its speed.
const LONGEST_DRAWING: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// An opaque line.
    Pen,
    /// A wide translucent line under the pen and the text.
    Marker,
    /// Takes away the ink under it.
    Eraser,
}

impl Tool {
    fn named(name: &str) -> Option<Tool> {
        Some(match name {
            "pen" | "stroke" | "ink" => Tool::Pen,
            "marker" | "bg" | "background" | "highlighter" => Tool::Marker,
            "eraser" | "erase" => Tool::Eraser,
            _ => return None,
        })
    }

    fn width(self) -> f32 {
        match self {
            Tool::Pen => PEN_WIDTH,
            Tool::Marker => MARKER_WIDTH,
            Tool::Eraser => ERASER_WIDTH,
        }
    }
}

/// A line of ink as the model drew it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stroke {
    pub tool: Tool,
    pub color: u32,
    pub width: f32,
    pub points: Vec<Point>,
    /// How fast it appears, in video pixels per second.
    pub speed: f32,
}

/// `text1`: a line of text written straight on the desktop.
#[derive(Clone, Debug, PartialEq)]
pub struct Text {
    /// The top-left corner.
    pub at: Point,
    pub color: u32,
    pub size: f32,
    pub text: String,
    /// A marker under the text, when the model asks for one.
    pub background: Option<u32>,
}

impl Text {
    /// Roughly where the text is, for the eraser; the overlay lays it out
    /// for real.
    pub fn bounds(&self) -> (Point, Point) {
        let longest = self
            .text
            .lines()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        let lines = self.text.lines().count().max(1);
        let (x, y) = self.at;
        (
            (x, y),
            (
                x + longest as f32 * self.size * 0.56,
                y + lines as f32 * self.size * 1.25,
            ),
        )
    }
}

/// One drawing command, as the parser hands it over.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Stroke(Stroke),
    Text(Text),
    /// `annotations.clear`.
    Clear,
}

/// What is on the desktop.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Stroke(Stroke),
    Text(Text),
}

impl Mark {
    /// The corners of the box the mark covers, ink width included.
    pub fn bounds(&self) -> (Point, Point) {
        match self {
            Mark::Text(text) => text.bounds(),
            Mark::Stroke(stroke) => {
                let half = stroke.width / 2.0;
                let (mut low, mut high) = ((f32::MAX, f32::MAX), (f32::MIN, f32::MIN));
                for &(x, y) in &stroke.points {
                    low = (low.0.min(x - half), low.1.min(y - half));
                    high = (high.0.max(x + half), high.1.max(y + half));
                }
                (low, high)
            }
        }
    }
}

/// A mark, its number among the marks (the user erases by it), and when
/// it began to appear.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub id: u64,
    pub mark: Mark,
    pub since: Instant,
}

impl Placed {
    /// How far along its length a stroke is drawn at `now`, 0 to 1.
    pub fn drawn(&self, now: Instant) -> f32 {
        let Mark::Stroke(stroke) = &self.mark else {
            return 1.0;
        };
        let length = length(&stroke.points);
        if length <= 0.0 || stroke.speed <= 0.0 {
            return 1.0;
        }
        let takes = (length / stroke.speed).min(LONGEST_DRAWING);
        (now.saturating_duration_since(self.since).as_secs_f32() / takes).min(1.0)
    }
}

/// The ink on the desktop, oldest first. It outlives the session until
/// the model or the user clears it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ink {
    marks: Vec<Placed>,
    /// The number the next mark gets.
    next: u64,
}

impl Ink {
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn marks(&self) -> &[Placed] {
        &self.marks
    }

    pub fn clear(&mut self) {
        self.marks.clear();
    }

    /// The user's ×: one drawing goes. False if it was gone already.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.marks.len();
        self.marks.retain(|placed| placed.id != id);
        self.marks.len() != before
    }

    fn placed(&mut self, mark: Mark, since: Instant) -> Placed {
        self.next += 1;
        Placed {
            id: self.next,
            mark,
            since,
        }
    }

    pub fn apply(&mut self, op: Op, now: Instant) {
        match op {
            Op::Clear => self.clear(),
            Op::Stroke(stroke) if stroke.tool == Tool::Eraser => self.erase(&stroke),
            Op::Stroke(stroke) => {
                let placed = self.placed(Mark::Stroke(stroke), now);
                self.marks.push(placed);
            }
            Op::Text(text) => {
                let placed = self.placed(Mark::Text(text), now);
                self.marks.push(placed);
            }
        }
    }

    /// Something is still being drawn at `now`.
    pub fn drawing(&self, now: Instant) -> bool {
        self.marks.iter().any(|placed| placed.drawn(now) < 1.0)
    }

    /// Take away what lies under the eraser's path: strokes lose the part
    /// under it and fall apart into what is left, text under it goes
    /// whole. What is cut is drawn at once from then on.
    fn erase(&mut self, eraser: &Stroke) {
        let reach = eraser.width / 2.0;
        let path = &eraser.points;
        let hit = |p: Point, slack: f32| distance_to_path(p, path) <= reach + slack;
        let mut kept = Vec::with_capacity(self.marks.len());
        for placed in std::mem::take(&mut self.marks) {
            match placed.mark {
                Mark::Text(text) => {
                    let ((x0, y0), (x1, y1)) = text.bounds();
                    let center = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
                    let touched = [(x0, y0), (x1, y0), (x0, y1), (x1, y1), center]
                        .into_iter()
                        .any(|corner| hit(corner, 0.0))
                        || path
                            .iter()
                            .any(|&(x, y)| x >= x0 && x <= x1 && y >= y0 && y <= y1);
                    if !touched {
                        kept.push(Placed {
                            mark: Mark::Text(text),
                            ..placed
                        });
                    }
                }
                Mark::Stroke(stroke) => {
                    let slack = stroke.width / 4.0;
                    let dense = densify(&stroke.points, ERASE_STEP);
                    if !dense.iter().any(|p| hit(*p, slack)) {
                        kept.push(Placed {
                            mark: Mark::Stroke(stroke),
                            ..placed
                        });
                        continue;
                    }
                    let mut piece: Vec<Point> = Vec::new();
                    let mut pieces = Vec::new();
                    for p in dense {
                        if hit(p, slack) {
                            if piece.len() > 1 {
                                pieces.push(std::mem::take(&mut piece));
                            }
                            piece.clear();
                        } else {
                            piece.push(p);
                        }
                    }
                    if piece.len() > 1 {
                        pieces.push(piece);
                    }
                    for points in pieces {
                        let piece = Mark::Stroke(Stroke {
                            points,
                            speed: 0.0,
                            ..stroke.clone()
                        });
                        kept.push(self.placed(piece, placed.since));
                    }
                }
            }
        }
        self.marks = kept;
    }
}

fn length(points: &[Point]) -> f32 {
    points.windows(2).map(|w| dist(w[0], w[1])).sum()
}

fn dist(a: Point, b: Point) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// The first `fraction` of a polyline's length.
pub fn prefix(points: &[Point], fraction: f32) -> Vec<Point> {
    if fraction >= 1.0 {
        return points.to_vec();
    }
    let mut left = length(points) * fraction.max(0.0);
    let mut out = Vec::with_capacity(points.len());
    let Some(first) = points.first() else {
        return out;
    };
    out.push(*first);
    for w in points.windows(2) {
        let step = dist(w[0], w[1]);
        if step >= left {
            let t = if step > 0.0 { left / step } else { 0.0 };
            out.push((
                w[0].0 + (w[1].0 - w[0].0) * t,
                w[0].1 + (w[1].1 - w[0].1) * t,
            ));
            break;
        }
        left -= step;
        out.push(w[1]);
    }
    out
}

/// The polyline with points at most `step` apart.
fn densify(points: &[Point], step: f32) -> Vec<Point> {
    let mut out = Vec::with_capacity(points.len());
    if let Some(first) = points.first() {
        out.push(*first);
    }
    for w in points.windows(2) {
        let n = (dist(w[0], w[1]) / step).ceil().max(1.0) as usize;
        for i in 1..=n {
            let t = i as f32 / n as f32;
            out.push((
                w[0].0 + (w[1].0 - w[0].0) * t,
                w[0].1 + (w[1].1 - w[0].1) * t,
            ));
        }
    }
    out
}

fn distance_to_segment(p: Point, a: Point, b: Point) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 == 0.0 {
        return dist(p, a);
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0);
    dist(p, (a.0 + dx * t, a.1 + dy * t))
}

fn distance_to_path(p: Point, path: &[Point]) -> f32 {
    match path {
        [] => f32::INFINITY,
        [only] => dist(p, *only),
        _ => path
            .windows(2)
            .map(|w| distance_to_segment(p, w[0], w[1]))
            .fold(f32::INFINITY, f32::min),
    }
}

/// The server's colour names and `#rrggbb[aa]`.
pub fn color(name: &str) -> Option<u32> {
    if let Some(hex) = name.strip_prefix('#') {
        let value = u32::from_str_radix(hex, 16).ok()?;
        return match hex.len() {
            6 => Some(value << 8 | 0xff),
            8 => Some(value),
            _ => None,
        };
    }
    Some(match name.to_ascii_lowercase().as_str() {
        "black" => 0x101114ff,
        "blue" => 0x3b8effff,
        "brown" => 0xa2774cff,
        "cyan" | "teal" => 0x35d0e6ff,
        "gray" | "grey" => 0x9aa0a8ff,
        "green" => 0x32c276ff,
        "indigo" => 0x6c6cffff,
        "orange" => 0xff9230ff,
        "pink" => 0xff5fa8ff,
        "primary" => 0xf5f6f8ff,
        "purple" => 0xa878ffff,
        "red" => 0xff5148ff,
        "secondary" => 0xc2c6cdff,
        "white" => 0xffffffff,
        "yellow" => 0xffd23cff,
        _ => return None,
    })
}

/// A point as `[x, y]`, `{x, y}` or `"x,y"`.
fn point(value: &Value) -> Option<Point> {
    let (x, y) = match value {
        Value::Array(list) => (list.first()?.as_f64()?, list.get(1)?.as_f64()?),
        Value::Object(_) => (value["x"].as_f64()?, value["y"].as_f64()?),
        Value::String(text) => {
            let (x, y) = text.trim().split_once(',')?;
            (x.trim().parse().ok()?, y.trim().parse().ok()?)
        }
        _ => return None,
    };
    (x.is_finite() && y.is_finite()).then_some((x as f32, y as f32))
}

/// A path as a list of points or as the DSL's `"x1,y1 x2,y2 …"`.
fn points(value: &Value) -> Option<Vec<Point>> {
    match value {
        Value::Array(list) => list.iter().map(point).collect(),
        Value::String(text) => text
            .split_whitespace()
            .map(|pair| point(&Value::String(pair.into())))
            .collect(),
        _ => None,
    }
}

fn positive(value: &Value) -> Option<f32> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as f32)
}

impl Op {
    /// The assumed wire shape:
    ///
    /// - `computer.ink {style: "pen" | "marker" | "eraser", color?, width?,
    ///   speed?, points: [[x, y], …] | "x,y x,y …"}`;
    /// - `computer.text1 {at | origin: [x, y], color?, size?, background?, text}`,
    ///   or `computer.ink` with `style: "text1"` and the same fields;
    /// - `computer.annotations.clear {}`.
    ///
    /// `None`: not a drawing this client can make sense of.
    pub fn from_command(command: &Value) -> Option<Op> {
        let kind = command["type"].as_str()?;
        if kind == "computer.annotations.clear" {
            return Some(Op::Clear);
        }
        let style = command["style"].as_str().or(command["tool"].as_str());
        let color_of = |field: &str| command[field].as_str().and_then(color);
        if kind == "computer.text1" || (kind == "computer.ink" && style == Some("text1")) {
            let text = command["text"].as_str()?.to_string();
            let at = point(&command["at"]).or_else(|| point(&command["origin"]))?;
            return Some(Op::Text(Text {
                at,
                color: color_of("color").unwrap_or(0xffffffff),
                size: positive(&command["size"]).unwrap_or(TEXT_SIZE),
                text,
                background: color_of("background"),
            }));
        }
        if kind != "computer.ink" {
            return None;
        }
        let tool = match style {
            Some(name) => Tool::named(name)?,
            None => Tool::Pen,
        };
        let points = points(&command["points"])?;
        if points.is_empty() {
            return None;
        }
        let speed = match positive(&command["speed"]) {
            Some(speed) => speed.clamp(SPEEDS.0, SPEEDS.1),
            None => DEFAULT_SPEED,
        };
        Some(Op::Stroke(Stroke {
            tool,
            color: color_of("color").unwrap_or(match tool {
                Tool::Marker => 0xffd23cff,
                _ => 0xff5148ff,
            }),
            width: positive(&command["width"]).unwrap_or(tool.width()),
            points,
            speed,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn stroke(tool: Tool, points: &[Point]) -> Op {
        Op::Stroke(Stroke {
            tool,
            color: 0xff0000ff,
            width: tool.width(),
            points: points.to_vec(),
            speed: 0.0,
        })
    }

    #[test]
    fn reads_the_assumed_shapes() {
        let pen = Op::from_command(&json!({"type": "computer.ink", "style": "pen",
            "color": "blue", "width": 4, "speed": 800, "points": [[10, 20], [30, 40]]}));
        let Some(Op::Stroke(pen)) = pen else { panic!() };
        assert_eq!(
            (pen.tool, pen.color, pen.width, pen.speed),
            (Tool::Pen, 0x3b8effff, 4.0, 800.0)
        );
        assert_eq!(pen.points, vec![(10.0, 20.0), (30.0, 40.0)]);

        let marker = Op::from_command(
            &json!({"type": "computer.ink", "style": "marker", "points": "1,2 3,4 5,6"}),
        );
        let Some(Op::Stroke(marker)) = marker else {
            panic!()
        };
        assert_eq!((marker.tool, marker.width), (Tool::Marker, MARKER_WIDTH));
        assert_eq!(marker.points.len(), 3);

        let text = Op::from_command(&json!({"type": "computer.text1", "at": [5, 6],
            "color": "#00ff00", "text": "Hi"}));
        let Some(Op::Text(text)) = text else { panic!() };
        assert_eq!(
            (text.at, text.color, text.size),
            ((5.0, 6.0), 0x00ff00ff, TEXT_SIZE)
        );

        assert_eq!(
            Op::from_command(&json!({"type": "computer.annotations.clear"})),
            Some(Op::Clear)
        );
        assert_eq!(
            Op::from_command(&json!({"type": "computer.ink", "style": "chalk",
            "points": [[1, 2]]})),
            None
        );
        assert_eq!(
            Op::from_command(&json!({"type": "computer.ink", "points": "1,x"})),
            None
        );
    }

    #[test]
    fn the_eraser_cuts_strokes_and_takes_text() {
        let now = Instant::now();
        let mut ink = Ink::default();
        ink.apply(stroke(Tool::Pen, &[(0.0, 100.0), (200.0, 100.0)]), now);
        ink.apply(
            Op::Text(Text {
                at: (300.0, 300.0),
                color: 0xffffffff,
                size: 14.0,
                text: "note".into(),
                background: None,
            }),
            now,
        );
        ink.apply(stroke(Tool::Pen, &[(0.0, 500.0), (50.0, 500.0)]), now);
        // Down through the middle of the first line and across the text.
        ink.apply(stroke(Tool::Eraser, &[(100.0, 0.0), (100.0, 200.0)]), now);
        ink.apply(stroke(Tool::Eraser, &[(290.0, 307.0), (340.0, 307.0)]), now);
        let strokes: Vec<&Stroke> = ink
            .marks()
            .iter()
            .filter_map(|placed| match &placed.mark {
                Mark::Stroke(stroke) => Some(stroke),
                Mark::Text(_) => None,
            })
            .collect();
        assert_eq!(strokes.len(), 3, "two halves and the untouched line");
        let left = strokes[0].points.last().unwrap().0;
        let right = strokes[1].points.first().unwrap().0;
        assert!(
            left < 100.0 - ERASER_WIDTH / 2.0 + 1.0 && left > 80.0,
            "{left}"
        );
        assert!(
            right > 100.0 + ERASER_WIDTH / 2.0 - 1.0 && right < 120.0,
            "{right}"
        );
        assert!(!ink.marks().iter().any(|p| matches!(p.mark, Mark::Text(_))));
        // The halves are drawings of their own; the user's × takes one.
        let ids: Vec<u64> = ink.marks().iter().map(|placed| placed.id).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.windows(2).all(|pair| pair[0] != pair[1]));
        let ((x0, y0), (x1, _)) = ink.marks()[0].mark.bounds();
        assert!(x0 < 0.0 && y0 < 100.0 && x1 > 80.0 && x1 < 100.0);
        assert!(ink.remove(ids[0]));
        assert!(!ink.remove(ids[0]));
        assert_eq!(ink.len(), 2);
        ink.apply(Op::Clear, now);
        assert!(ink.is_empty());
    }

    #[test]
    fn strokes_appear_at_their_speed() {
        let now = Instant::now();
        let mut ink = Ink::default();
        let mut op = stroke(Tool::Pen, &[(0.0, 0.0), (100.0, 0.0)]);
        if let Op::Stroke(stroke) = &mut op {
            stroke.speed = 100.0;
        }
        ink.apply(op, now);
        let placed = &ink.marks()[0];
        assert!((placed.drawn(now + Duration::from_millis(500)) - 0.5).abs() < 0.01);
        assert!(ink.drawing(now + Duration::from_millis(500)));
        assert!(!ink.drawing(now + Duration::from_secs(2)));
        assert_eq!(
            prefix(&[(0.0, 0.0), (100.0, 0.0)], 0.25),
            vec![(0.0, 0.0), (25.0, 0.0)]
        );
    }
}
