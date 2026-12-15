//! The compositor's outputs, and the one a session shares.
//!
//! Which monitor the portal shared is answered once per session, here, and
//! the answer is the only description of that monitor anywhere: the input
//! backends, the surfaces and the click guard all work from it.

pub use wayland_client::protocol::wl_output::Transform;

use super::portal::Stream;

/// A rectangle: of the compositor's logical space, or of the video.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    pub fn scaled(&self, by: f64) -> Rect {
        Rect {
            x: self.x * by,
            y: self.y * by,
            width: self.width * by,
            height: self.height * by,
        }
    }
}

/// The size of every picture the model gets, as on macOS: a monitor of
/// another shape is letterboxed into it.
pub const PICTURE: (u32, u32) = (1024, 640);
/// The size macOS gives for a look closer (`inspect`), a tenth larger.
pub const INSPECT: (u32, u32) = (1126, 704);
/// The text size of macOS ink labels, in desktop points.
const TEXT_POINTS: f64 = 20.0;

/// Where the monitor is in the picture the model gets.
///
/// The model works in picture pixels; the hands, the overlay and the cursor
/// readings in content pixels, the monitor's own image scaled into the
/// picture. Between the two is a shift by the bars, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    /// Left and top bar.
    pub offset: (u32, u32),
    /// The monitor's image in the picture.
    pub content: (u32, u32),
}

impl Picture {
    /// The picture of a monitor of this upright size, in any unit. The
    /// image keeps the monitor's shape and fills the picture's width or its
    /// height; sizes and bars are even, as the encoder's chroma needs.
    pub fn of(monitor: (u32, u32)) -> Self {
        let (pw, ph) = (PICTURE.0 as f64, PICTURE.1 as f64);
        let (mw, mh) = (monitor.0.max(1) as f64, monitor.1.max(1) as f64);
        let scale = (pw / mw).min(ph / mh);
        let even = |value: f64, most: u32| (((value / 2.0).round() as u32) * 2).clamp(2, most);
        let content = (even(mw * scale, PICTURE.0), even(mh * scale, PICTURE.1));
        let bar = |room: u32| (room / 4) * 2;
        Self {
            offset: (bar(PICTURE.0 - content.0), bar(PICTURE.1 - content.1)),
            content,
        }
    }

    /// A point of the picture as a point of the monitor's image. Points on
    /// the bars come out beyond the image; the hands keep the pointer on
    /// it.
    pub fn to_content(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (x - self.offset.0 as f64, y - self.offset.1 as f64)
    }

    /// Pixels of `space` per pixel of the monitor's image in the picture.
    /// `space` is the monitor's image as an earlier picture had it (the
    /// hands keep the one they started with): a picture after a change of
    /// mode, scale or rotation maps into it by the share of the monitor.
    pub fn scale_to(&self, space: (u32, u32)) -> (f64, f64) {
        (
            space.0 as f64 / self.content.0.max(1) as f64,
            space.1 as f64 / self.content.1.max(1) as f64,
        )
    }

    /// A point of the picture in `space` (see `scale_to`).
    pub fn to_space(&self, at: (f64, f64), space: (u32, u32)) -> (f64, f64) {
        let (x, y) = self.to_content(at);
        let (sx, sy) = self.scale_to(space);
        (x * sx, y * sy)
    }

    /// The size, in picture pixels, of text that would be 20 points on the
    /// desktop: what macOS tells the model as `Default text1 SIZE`.
    pub fn text_size(&self, logical_width: f64) -> f64 {
        let size = TEXT_POINTS * self.content.0 as f64 / logical_width.max(1.0);
        ((size * 10.0).round() / 10.0).clamp(1.0, 256.0)
    }
}

/// One output of the compositor, as `wl_output` and `xdg_output` describe
/// it.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// The connector name; None from a compositor older than `wl_output` 4.
    pub name: Option<String>,
    /// Its place in the compositor's logical space.
    pub logical: Rect,
    pub transform: Transform,
}

/// The output a session shares.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedOutput {
    pub name: Option<String>,
    pub logical: Rect,
    pub transform: Transform,
    /// The portal's name for the stream; a libei region carries the same.
    pub mapping_id: Option<String>,
}

/// The output behind a portal stream: the one the stream names, else the one
/// at the stream's place with its size, else the only one there is. Anything
/// less certain is no answer.
pub fn shared_output(stream: &Stream, outputs: &[Output]) -> Option<SharedOutput> {
    let named = stream.mapping_id.as_ref().and_then(|id| {
        outputs
            .iter()
            .find(|output| output.name.as_ref() == Some(id))
    });
    // A fractional scale leaves the logical size between pixels, and the
    // portal's number and the output's own are two roundings of it: niri
    // cuts the one off and rounds the other. A pixel apart is the same size.
    let same = |ours: f64, theirs: u32| (ours - theirs as f64).abs() <= 1.0;
    let placed = || {
        let (x, y) = stream.position?;
        let (width, height) = stream.size;
        outputs.iter().find(|output| {
            let logical = &output.logical;
            (logical.x, logical.y) == (x as f64, y as f64)
                && same(logical.width, width)
                && same(logical.height, height)
        })
    };
    let only = || match outputs {
        [output] => Some(output),
        _ => None,
    };
    let output = named.or_else(placed).or_else(only)?;
    Some(SharedOutput {
        name: output.name.clone(),
        logical: output.logical,
        transform: output.transform,
        mapping_id: stream.mapping_id.clone(),
    })
}

/// Whether a transform swaps width and height.
pub fn turns(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    )
}

/// A point of the picture, as fractions of its width and height, in the
/// output's own untransformed space. Compositors take the absolute motion
/// of a pointer bound to an output there, the way they take a touchscreen's,
/// and apply the output's transform themselves (wlroots `wlr_cursor`, niri
/// `compute_absolute_location`).
pub fn to_panel(transform: Transform, (u, v): (f64, f64)) -> (f64, f64) {
    match transform {
        Transform::_90 => (v, 1.0 - u),
        Transform::_180 => (1.0 - u, 1.0 - v),
        Transform::_270 => (1.0 - v, u),
        Transform::Flipped => (1.0 - u, v),
        Transform::Flipped90 => (v, u),
        Transform::Flipped180 => (u, 1.0 - v),
        Transform::Flipped270 => (1.0 - v, 1.0 - u),
        _ => (u, v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: f64, y: f64, width: f64, height: f64) -> Output {
        Output {
            name: Some(name.into()),
            logical: Rect {
                x,
                y,
                width,
                height,
            },
            transform: Transform::Normal,
        }
    }

    fn stream(mapping_id: Option<&str>, position: Option<(i32, i32)>, size: (u32, u32)) -> Stream {
        Stream {
            node: 1,
            size,
            position,
            mapping_id: mapping_id.map(str::to_string),
            cursor_metadata: false,
        }
    }

    #[test]
    fn a_monitor_is_letterboxed_into_the_picture() {
        // 16:10 fills it, as a MacBook's display does.
        let picture = Picture::of((1920, 1200));
        assert_eq!((picture.offset, picture.content), ((0, 0), (1024, 640)));
        assert_eq!(picture.to_content((512.0, 320.0)), (512.0, 320.0));
        // 16:9 gets bars above and below.
        let picture = Picture::of((3840, 2160));
        assert_eq!((picture.offset, picture.content), ((0, 32), (1024, 576)));
        assert_eq!(picture.to_content((512.0, 32.0)), (512.0, 0.0));
        assert_eq!(picture.to_content((10.0, 10.0)), (10.0, -22.0));
        // Ultrawide, and a monitor turned on its side: bars at the sides
        // for the latter.
        let picture = Picture::of((3440, 1440));
        assert_eq!((picture.offset, picture.content), ((0, 106), (1024, 428)));
        let picture = Picture::of((1080, 1920));
        assert_eq!((picture.offset, picture.content), ((332, 0), (360, 640)));
        assert_eq!(picture.to_content((332.0, 100.0)), (0.0, 100.0));
        // Fractional scales: the logical size carries the shape.
        let picture = Picture::of((1097, 686));
        assert_eq!((picture.offset, picture.content), ((0, 0), (1024, 640)));
    }

    #[test]
    fn a_later_picture_maps_into_the_first_one_by_the_share_of_the_monitor() {
        // 4K: the image is 1024x576 between bars of 32.
        let first = Picture::of((3840, 2160));
        let space = first.content;
        assert_eq!(first.to_space((512.0, 32.0 + 288.0), space), (512.0, 288.0));
        // The middle of the monitor after it was turned upright is the
        // middle still.
        let turned = Picture::of((2160, 3840));
        assert_eq!(turned.offset, (332, 0));
        let middle = turned.to_space((332.0 + 180.0, 320.0), space);
        assert!((middle.0 - 512.0).abs() < 0.01 && (middle.1 - 288.0).abs() < 0.01);
        assert_eq!(turned.scale_to(space).1, 576.0 / 640.0);
    }

    #[test]
    fn text_is_twenty_desktop_points_in_picture_pixels() {
        // A 1440-point MacBook display: what macOS says.
        assert_eq!(Picture::of((1440, 900)).text_size(1440.0), 14.2);
        assert_eq!(Picture::of((3840, 2160)).text_size(2560.0), 8.0);
        assert_eq!(Picture::of((1920, 1200)).text_size(1920.0), 10.7);
    }

    #[test]
    fn the_shared_output_is_named_or_placed_or_the_only_one() {
        let outputs = [
            output("DP-1", 0.0, 0.0, 2560.0, 1440.0),
            output("DP-2", 2560.0, 0.0, 2560.0, 1440.0),
            output("HDMI-A-1", 5120.0, 0.0, 1920.0, 1080.0),
        ];
        let found = |stream: &Stream, outputs: &[Output]| {
            shared_output(stream, outputs).and_then(|shared| shared.name)
        };
        // KWin and COSMIC name the output.
        assert_eq!(
            found(&stream(Some("DP-2"), None, (2560, 1440)), &outputs).as_deref(),
            Some("DP-2")
        );
        // niri and Mutter give the place; Mutter's mapping id is its own.
        assert_eq!(
            found(
                &stream(Some("stream-7"), Some((2560, 0)), (2560, 1440)),
                &outputs
            )
            .as_deref(),
            Some("DP-2")
        );
        // The right place with another size is another monitor layout.
        assert_eq!(
            found(&stream(None, Some((2560, 0)), (1920, 1080)), &outputs),
            None
        );
        assert_eq!(
            found(&stream(None, Some((2560, 0)), (2558, 1440)), &outputs),
            None
        );
        // A size alone does not tell two monitors apart, and is not asked to.
        assert_eq!(found(&stream(None, None, (1920, 1080)), &outputs), None);
        assert_eq!(
            found(&stream(None, None, (1280, 720)), &outputs[..1]).as_deref(),
            Some("DP-1")
        );
        assert_eq!(found(&stream(None, None, (1280, 720)), &[]), None);
    }

    #[test]
    fn the_shared_output_is_found_at_a_fractional_scale_and_turned() {
        // A desk: a monitor turned a quarter at the origin, and a 3840x2160
        // one at scale 1.5 beside it and lower.
        let turned = Output {
            transform: Transform::_90,
            ..output("DP-2", 0.0, 0.0, 1080.0, 1920.0)
        };
        let outputs = [turned, output("DP-3", 1080.0, 350.0, 2560.0, 1440.0)];
        // niri: the place and the logical size, no name.
        let shared = shared_output(&stream(None, Some((1080, 350)), (2560, 1440)), &outputs);
        assert_eq!(shared.unwrap().name.as_deref(), Some("DP-3"));
        let shared = shared_output(&stream(None, Some((0, 0)), (1080, 1920)), &outputs).unwrap();
        assert_eq!(
            (shared.name.as_deref(), shared.transform),
            (Some("DP-2"), Transform::_90)
        );
        // 1920x1200 at 1.75 is 1097.14x685.71: xdg-output says 1097x686,
        // niri's portal 1097x685.
        let outputs = [
            output("DP-1", 0.0, 0.0, 1097.0, 686.0),
            output("DP-2", 1097.0, 0.0, 1097.0, 686.0),
        ];
        let shared = shared_output(&stream(None, Some((1097, 0)), (1097, 685)), &outputs);
        assert_eq!(shared.unwrap().name.as_deref(), Some("DP-2"));
    }

    #[test]
    fn the_shared_output_keeps_the_streams_mapping_id() {
        let outputs = [output("Virtual-1", 0.0, 0.0, 1920.0, 1200.0)];
        let shared =
            shared_output(&stream(Some("abc"), Some((0, 0)), (1920, 1200)), &outputs).unwrap();
        assert_eq!(shared.mapping_id.as_deref(), Some("abc"));
        assert_eq!(shared.logical.width, 1920.0);
    }

    #[test]
    fn a_turned_output_takes_the_pointer_in_its_own_space() {
        // The top left of the picture, on a panel turned a quarter: its
        // bottom left corner.
        assert_eq!(to_panel(Transform::_90, (0.0, 0.0)), (0.0, 1.0));
        assert_eq!(to_panel(Transform::_270, (0.0, 0.0)), (1.0, 0.0));
        assert_eq!(to_panel(Transform::Flipped180, (0.25, 0.1)), (0.25, 0.9));
        assert_eq!(to_panel(Transform::Normal, (0.25, 0.1)), (0.25, 0.1));
        assert!(turns(Transform::_90));
        assert!(!turns(Transform::_180));
    }

    #[test]
    fn rectangles_scale_and_contain() {
        let pill = Rect {
            x: 680.0,
            y: 12.0,
            width: 560.0,
            height: 52.0,
        };
        assert!(pill.contains(700.0, 30.0));
        assert!(!pill.contains(679.0, 30.0));
        assert_eq!(pill.scaled(0.5).width, 280.0);
    }
}
