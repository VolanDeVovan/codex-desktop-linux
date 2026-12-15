//! The shared monitor as video frames: the PipeWire stream of the portal
//! session, upright and scaled to the size the model sees, with a pointer
//! in the picture.
//!
//! A stream is the monitor either as the desktop shows it or as the panel
//! has it, turned, with a note of how (xdg-desktop-portal-wlr on a rotated
//! output); `pipewiresrc` passes the note on as the image orientation, and
//! the picture and the pointer's place in it are put upright by it.
//!
//! This is a part of the session's pipeline, as text, and the probes that
//! read the stream. What the readings mean is not decided here: they are
//! posted to the session.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use gstreamer_video::VideoOrientationMethod as Orientation;

use crate::desktop::Stream;

const CURSOR_PNG: &[u8] = include_bytes!("cursor.png");
/// The arrow's tip in the picture of it.
const CURSOR_TIP: i32 = 2;

/// What the stream tells.
pub enum Seen {
    /// The first picture arrived, this size as the stream has it.
    FirstFrame(Option<(u32, u32)>),
    /// Where a frame shows the pointer, in video pixels.
    Cursor(f64, f64),
}

/// `pipewiresrc` passes the cursor position on from PipeWire 1.6 (seen
/// working in 1.6.12; 1.4 has no such code). Older plugins get the cursor
/// drawn by the compositor.
pub fn reads_cursor_position() -> bool {
    let Some(plugin) = gst::Registry::get().find_plugin("pipewire") else {
        return false;
    };
    let version = plugin.version();
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (major, minor) >= (1, 6)
}

/// The picture of the pointer that the pipeline draws, in a file of this
/// session; gone with it.
pub struct CursorImage(PathBuf);

impl CursorImage {
    pub fn write(dir: &Path, session: u64) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("cursor-{session}.png"));
        std::fs::write(&path, CURSOR_PNG).context("writing the pointer picture")?;
        Ok(Self(path))
    }
}

impl Drop for CursorImage {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The name of the element the screen share comes in through.
pub const SOURCE: &str = "capture";

/// The pipeline text from the shared monitor to raw frames of the video's
/// size, at most thirty a second. `cursor` is given where the stream
/// reports the pointer instead of showing it.
pub fn branch(
    pipewire: BorrowedFd,
    stream: &Stream,
    (vw, vh): (u32, u32),
    cursor: Option<&CursorImage>,
) -> String {
    let (fd, node) = (pipewire.as_raw_fd(), stream.node);
    // The monitor's own size is stated as the preference and any other is
    // accepted. Without it the scaler below proposes the video's size, and
    // a compositor that lets a stream choose (KWin up to 6.8.4 on a virtual
    // output) resizes the output to it. The portal's size is logical; a
    // HiDPI stream differs from it and falls through to the second entry.
    // The rate is capped at the source, so a 144 Hz monitor is not copied
    // 144 times a second to be thinned out afterwards. The picture is put
    // upright before it is scaled: the video's size is the upright one.
    let (mw, mh) = stream.size;
    let cursor = cursor.map_or_else(String::new, |image| {
        format!(
            "! videoconvert ! gdkpixbufoverlay name=cursor location=\"{}\" offset-x=-100 offset-y=-100 ",
            image.0.display()
        )
    });
    format!(
        "pipewiresrc name={SOURCE} fd={fd} path={node} do-timestamp=true keepalive-time=100 \
           ! capsfilter caps=\"video/x-raw,width={mw},height={mh},max-framerate=30/1; \
                               video/x-raw,max-framerate=30/1; video/x-raw\" \
           ! queue max-size-buffers=2 leaky=downstream ! videoconvert \
           ! videoflip video-direction=auto ! videoscale \
           ! video/x-raw,width={vw},height={vh} ! videorate ! video/x-raw,framerate=30/1 {cursor}"
    )
}

/// Where a point of a frame is once the frame is upright, and the upright
/// frame's size: what `videoflip` does to the picture, done to a place.
fn upright(
    orientation: Orientation,
    (x, y): (f64, f64),
    (width, height): (f64, f64),
) -> ((f64, f64), (f64, f64)) {
    match orientation {
        Orientation::_90r => ((height - y, x), (height, width)),
        Orientation::_180 => ((width - x, height - y), (width, height)),
        Orientation::_90l => ((y, width - x), (height, width)),
        Orientation::Horiz => ((width - x, y), (width, height)),
        Orientation::Vert => ((x, height - y), (width, height)),
        Orientation::UlLr => ((y, x), (height, width)),
        Orientation::UrLl => ((height - y, width - x), (height, width)),
        _ => ((x, y), (width, height)),
    }
}

/// Read the stream of a built pipeline: stamp capture times, report the
/// first picture, and where the stream carries the pointer position, draw
/// the pointer there and report it.
pub fn watch(
    pipeline: &gst::Pipeline,
    video_width: u32,
    frames: Arc<AtomicU64>,
    seen: impl Fn(Seen) + Send + Sync + 'static,
) -> Result<()> {
    let capture = pipeline.by_name(SOURCE).context("the capture branch")?;
    let pad = capture
        .static_pad("src")
        .context("pipewiresrc has no source pad")?;
    crate::abs_capture_time::stamp_captures(&pad);

    // How the stream's frames are turned: said before the first of them,
    // and again whenever the monitor is turned.
    let orientation = Arc::new(Mutex::new(Orientation::Identity));
    let turned = orientation.clone();
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::EventView::Tag(tag)) = info.event().map(|event| event.view())
            && let Some(said) = Orientation::from_tag(tag.tag())
        {
            *turned
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = said;
        }
        gst::PadProbeReturn::Ok
    });

    let first = AtomicBool::new(false);
    let overlay = pipeline.by_name("cursor");
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        frames.fetch_add(1, Ordering::Relaxed);
        if !first.swap(true, Ordering::Relaxed) {
            let size = pad.current_caps().and_then(|caps| {
                let caps = caps.structure(0)?;
                Some((
                    caps.get::<i32>("width").ok()? as u32,
                    caps.get::<i32>("height").ok()? as u32,
                ))
            });
            seen(Seen::FirstFrame(size));
        }
        let Some(overlay) = &overlay else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(rect) = info.buffer().and_then(|buffer| {
            buffer
                .iter_meta::<gst_video::VideoRegionOfInterestMeta>()
                .find(|meta| meta.roi_type() == "cursor")
                .map(|meta| meta.rect())
        }) else {
            return gst::PadProbeReturn::Ok;
        };
        // The pointer's place is in the frame as the stream has it.
        let Some(frame) = pad.current_caps().and_then(|caps| {
            let caps = caps.structure(0)?;
            Some((
                caps.get::<i32>("width").ok()? as f64,
                caps.get::<i32>("height").ok()? as f64,
            ))
        }) else {
            return gst::PadProbeReturn::Ok;
        };
        let orientation = *orientation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ((x, y), (width, _)) = upright(orientation, (rect.0 as f64, rect.1 as f64), frame);
        let scale = video_width as f64 / width.max(1.0);
        let (x, y) = (x * scale, y * scale);
        overlay.set_property("offset-x", x.round() as i32 - CURSOR_TIP);
        overlay.set_property("offset-y", y.round() as i32 - CURSOR_TIP);
        seen(Seen::Cursor(x, y));
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_in_a_turned_frame_is_put_upright_with_the_picture() {
        // A 1920x1080 panel on its side: the frame is the panel's, the
        // picture 1080x1920.
        let frame = (1920.0, 1080.0);
        let at = |orientation, point| upright(orientation, point, frame);
        // Turned clockwise, the frame's top left is the picture's top right
        // and its bottom left the picture's top left.
        assert_eq!(
            at(Orientation::_90r, (0.0, 0.0)),
            ((1080.0, 0.0), (1080.0, 1920.0))
        );
        assert_eq!(at(Orientation::_90r, (0.0, 1080.0)).0, (0.0, 0.0));
        assert_eq!(at(Orientation::_90r, (100.0, 1000.0)).0, (80.0, 100.0));
        // Turned the other way, the frame's top right is the picture's top
        // left.
        assert_eq!(
            at(Orientation::_90l, (1920.0, 0.0)),
            ((0.0, 0.0), (1080.0, 1920.0))
        );
        assert_eq!(at(Orientation::_90l, (100.0, 1000.0)).0, (1000.0, 1820.0));
        assert_eq!(
            at(Orientation::_180, (100.0, 1000.0)),
            ((1820.0, 80.0), frame)
        );
        assert_eq!(at(Orientation::Horiz, (100.0, 1000.0)).0, (1820.0, 1000.0));
        assert_eq!(at(Orientation::Vert, (100.0, 1000.0)).0, (100.0, 80.0));
        // Across the diagonals.
        assert_eq!(
            at(Orientation::UlLr, (100.0, 1000.0)),
            ((1000.0, 100.0), (1080.0, 1920.0))
        );
        assert_eq!(at(Orientation::UrLl, (1920.0, 0.0)).0, (1080.0, 0.0));
        assert_eq!(at(Orientation::UrLl, (100.0, 1000.0)).0, (80.0, 1820.0));
        assert_eq!(
            at(Orientation::Identity, (100.0, 1000.0)),
            ((100.0, 1000.0), frame)
        );
    }

    #[test]
    fn the_picture_is_put_upright_before_it_is_scaled() {
        gst::init().unwrap();
        // The capture branch behind a frame of our own for the screen
        // share: four pixels by two, the top left one white, said to be
        // turned a quarter. It comes out two by four with the white pixel
        // at the top right.
        let stream = Stream {
            node: 0,
            size: (2, 4),
            position: None,
            mapping_id: None,
            cursor_metadata: false,
        };
        let fd = std::fs::File::open("/dev/null").unwrap();
        let text = branch(std::os::fd::AsFd::as_fd(&fd), &stream, (2, 4), None);
        let (_, tail) = text.split_once("! capsfilter").unwrap();
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=in format=time \
               caps=\"video/x-raw,format=BGRx,width=4,height=2,framerate=30/1\" \
             ! taginject tags=\"image-orientation=rotate-90\" ! capsfilter{tail} \
             ! videoconvert ! video/x-raw,format=BGRx ! appsink name=out sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let (source, out) = (
            pipeline.by_name("in").unwrap(),
            pipeline.by_name("out").unwrap(),
        );
        let mut pixels = vec![0u8; 4 * 2 * 4];
        pixels[..4].fill(255);
        let mut frame = gst::Buffer::from_slice(pixels);
        frame.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        pipeline.set_state(gst::State::Playing).unwrap();
        for (signal, with) in [("push-buffer", Some(&frame)), ("end-of-stream", None)] {
            let flow = match with {
                Some(frame) => source.emit_by_name::<gst::FlowReturn>(signal, &[frame]),
                None => source.emit_by_name::<gst::FlowReturn>(signal, &[]),
            };
            assert_eq!(flow, gst::FlowReturn::Ok, "{signal}");
        }
        let sample = out
            .emit_by_name::<Option<gst::Sample>>("pull-sample", &[])
            .unwrap();
        let size = sample.caps().unwrap().structure(0).unwrap();
        assert_eq!(
            (size.get::<i32>("width"), size.get::<i32>("height")),
            (Ok(2), Ok(4))
        );
        let picture = sample.buffer().unwrap().map_readable().unwrap();
        let white: Vec<usize> = picture
            .chunks(4)
            .enumerate()
            .filter_map(|(index, pixel)| (pixel[0] > 127).then_some(index))
            .collect();
        // Row 0, column 1 of two columns.
        assert_eq!(white, [1]);
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
