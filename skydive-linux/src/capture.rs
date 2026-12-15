//! The shared monitor as video frames: the PipeWire stream of the portal
//! session, scaled to the size the model sees, with a pointer in the
//! picture.

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use crate::config;
use crate::desktop::Share;
use crate::executor::Control;

/// Cursor travel, in video pixels, that counts as the user's hand.
const USER_MOVE_THRESHOLD: f64 = 12.0;
const CURSOR_PNG: &[u8] = include_bytes!("cursor.png");

/// What the stream tells the session.
pub enum Signal {
    /// The first picture arrived.
    FirstFrame,
    /// The pointer moved and the executor did not move it.
    UserPointer,
}

/// `pipewiresrc` passes the cursor position on from PipeWire 1.6 (seen
/// working in 1.6.12; 1.4 has no such code). Older plugins get the cursor
/// drawn by the compositor, and no pointer watch.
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

/// The pipeline text from the shared monitor to raw frames of the video's
/// size, thirty a second.
pub fn branch(share: &Share, (vw, vh): (u32, u32)) -> Result<String> {
    let (fd, node) = (share.pipewire.as_raw_fd(), share.node_id);
    // The monitor's own size is stated as the preference and any other is
    // accepted. Without it the scaler below proposes the video's size, and
    // a compositor that lets a stream choose (KWin up to 6.8.4 on a virtual
    // output) resizes the output to it. The portal's size is logical; a
    // HiDPI stream differs from it and falls through to the second entry.
    let (mw, mh) = share.monitor.size;
    let cursor = if share.cursor_metadata {
        let path = config::runtime_dir().join("cursor.png");
        std::fs::create_dir_all(config::runtime_dir())?;
        std::fs::write(&path, CURSOR_PNG)?;
        format!(
            "! videoconvert ! gdkpixbufoverlay name=cursor location={} offset-x=-100 offset-y=-100 ",
            path.display()
        )
    } else {
        String::new()
    };
    // SKYDIVE_TAP=DIR: one JPEG a second of the video the model gets.
    let tap = match std::env::var("SKYDIVE_TAP") {
        Ok(dir) => format!(
            "! tee name=tap tap. ! queue leaky=downstream max-size-buffers=1 ! videorate \
             ! video/x-raw,framerate=1/1 ! videoconvert ! jpegenc ! multifilesink location={dir}/frame-%03d.jpg \
             tap. ! queue "
        ),
        Err(_) => String::new(),
    };
    Ok(format!(
        "pipewiresrc name=capture fd={fd} path={node} do-timestamp=true keepalive-time=100 \
           ! capsfilter caps=\"video/x-raw,width={mw},height={mh}; video/x-raw\" \
           ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! videoscale \
           ! video/x-raw,width={vw},height={vh} ! videorate ! video/x-raw,framerate=30/1 {cursor}{tap}"
    ))
}

/// Watch the stream of a built pipeline: report its first picture, stamp
/// capture times, and where the stream carries the pointer position, draw
/// the pointer and notice the user moving it.
pub fn watch(
    pipeline: &gst::Pipeline,
    share: &Share,
    video_width: u32,
    control: Arc<Control>,
    signal: impl Fn(Signal) + Send + Sync + 'static,
) {
    let capture = pipeline.by_name("capture").expect("the capture branch");
    let pad = capture
        .static_pad("src")
        .expect("pipewiresrc has a source pad");
    crate::abs_capture_time::stamp_captures(&pad);
    let signal = Arc::new(signal);

    let first = AtomicBool::new(false);
    let first_frame = signal.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        if !first.swap(true, Ordering::Relaxed) {
            first_frame(Signal::FirstFrame);
        }
        gst::PadProbeReturn::Ok
    });

    if !share.cursor_metadata {
        return;
    }
    struct Watch {
        settled: Option<(f64, f64)>,
        reported: Instant,
    }
    let watch = Mutex::new(Watch {
        settled: None,
        reported: Instant::now(),
    });
    let overlay = pipeline.by_name("cursor");
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(buffer) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(rect) = buffer
            .iter_meta::<gst_video::VideoRegionOfInterestMeta>()
            .find(|meta| meta.roi_type() == "cursor")
            .map(|meta| meta.rect())
        else {
            return gst::PadProbeReturn::Ok;
        };
        let stream_width = pad
            .current_caps()
            .and_then(|caps| caps.structure(0).and_then(|s| s.get::<i32>("width").ok()))
            .unwrap_or(video_width as i32)
            .max(1) as f64;
        // In video pixels, like everything the executor works in.
        let scale = video_width as f64 / stream_width;
        let (x, y) = (rect.0 as f64 * scale, rect.1 as f64 * scale);
        if let Some(overlay) = &overlay {
            // The arrow's tip is at 2,2 of the picture.
            overlay.set_property("offset-x", x.round() as i32 - 2);
            overlay.set_property("offset-y", y.round() as i32 - 2);
        }
        // The agent is moving it, or it rests where the agent left it
        // (frames lag behind the executor).
        let agent_recent = control.since_injection() < Duration::from_millis(400);
        let agent_left_it = control.put_pointer_near(x, y, USER_MOVE_THRESHOLD);
        let mut watch = watch.lock().unwrap();
        match watch.settled {
            Some(settled) if !agent_recent && !agent_left_it => {
                let moved = ((x - settled.0).powi(2) + (y - settled.1).powi(2)).sqrt();
                if moved > USER_MOVE_THRESHOLD {
                    watch.settled = Some((x, y));
                    control.user_moved_pointer(x, y);
                    if watch.reported.elapsed() > Duration::from_millis(150) {
                        watch.reported = Instant::now();
                        signal(Signal::UserPointer);
                    }
                }
            }
            _ => watch.settled = Some((x, y)),
        }
        gst::PadProbeReturn::Ok
    });
}
