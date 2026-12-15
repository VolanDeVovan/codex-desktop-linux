//! The shared monitor as video frames: the PipeWire stream of the portal
//! session, scaled to the size the model sees, with a pointer in the
//! picture.
//!
//! This is a part of the session's pipeline, as text, and the probes that
//! read the stream. What the readings mean is not decided here: they are
//! posted to the session.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use crate::desktop::Stream;

const CURSOR_PNG: &[u8] = include_bytes!("cursor.png");
/// The arrow's tip in the picture of it.
const CURSOR_TIP: i32 = 2;

/// What the stream tells.
pub enum Seen {
    /// The first picture arrived.
    FirstFrame,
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
    // 144 times a second to be thinned out afterwards.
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
           ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! videoscale \
           ! video/x-raw,width={vw},height={vh} ! videorate ! video/x-raw,framerate=30/1 {cursor}"
    )
}

/// Read the stream of a built pipeline: stamp capture times, report the
/// first picture, and where the stream carries the pointer position, draw
/// the pointer there and report it.
pub fn watch(
    pipeline: &gst::Pipeline,
    video_width: u32,
    seen: impl Fn(Seen) + Send + Sync + 'static,
) -> Result<()> {
    let capture = pipeline.by_name(SOURCE).context("the capture branch")?;
    let pad = capture
        .static_pad("src")
        .context("pipewiresrc has no source pad")?;
    crate::abs_capture_time::stamp_captures(&pad);

    let first = AtomicBool::new(false);
    let overlay = pipeline.by_name("cursor");
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if !first.swap(true, Ordering::Relaxed) {
            seen(Seen::FirstFrame);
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
        let stream_width = pad
            .current_caps()
            .and_then(|caps| caps.structure(0).and_then(|s| s.get::<i32>("width").ok()))
            .unwrap_or(video_width as i32)
            .max(1) as f64;
        let scale = video_width as f64 / stream_width;
        let (x, y) = (rect.0 as f64 * scale, rect.1 as f64 * scale);
        overlay.set_property("offset-x", x.round() as i32 - CURSOR_TIP);
        overlay.set_property("offset-y", y.round() as i32 - CURSOR_TIP);
        seen(Seen::Cursor(x, y));
        gst::PadProbeReturn::Ok
    });
    Ok(())
}
