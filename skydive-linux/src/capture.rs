//! The shared monitor as the picture the model gets: the PipeWire stream of
//! the portal session, upright, scaled and letterboxed into the picture,
//! with a pointer in it.
//!
//! A stream is the monitor either as the desktop shows it or as the panel
//! has it, turned, with a note of how (xdg-desktop-portal-wlr on a rotated
//! output); `pipewiresrc` passes the note on as the image orientation, and
//! the picture and the pointer's place in it are put upright by it.
//!
//! Frames go as the screen changes, as macOS's do: the compositor sends a
//! frame on damage, at most thirty a second get through, and a still screen
//! is sent again once a second. The heavy work, a monitor's worth of pixels
//! a frame, is done by the GPU where GStreamer's GL can be had without a
//! display (EGL surfaceless): the compositor's DMA-BUFs are imported, never
//! copied to the CPU, and only the small picture comes back. Without GL the
//! CPU does it.
//!
//! This is a part of the session's pipeline, as text, and the probes that
//! read the stream. What the readings mean is not decided here: they are
//! posted to the session.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use gstreamer_video::VideoOrientationMethod as Orientation;

use crate::desktop::Stream;
use crate::desktop::outputs::{PICTURE, Picture};

const CURSOR_PNG: &[u8] = include_bytes!("cursor.png");
/// The arrow's tip in the picture of it.
const CURSOR_TIP: i32 = 2;
/// The most frames a second that go to the encoder.
pub const MOST_FPS: u32 = 30;
/// How long a still screen goes without a frame: its last one is sent again
/// (libwebrtc repeats an idle screen share about as often).
const KEEPALIVE_MS: u32 = 1000;

/// What the stream tells.
pub enum Seen {
    /// The first picture arrived, this size as the stream has it.
    FirstFrame(Option<(u32, u32)>),
    /// Where a frame shows the pointer, in the monitor's image in the
    /// picture (content pixels).
    Cursor(f64, f64),
    /// The stream's frames changed size: the monitor's mode, scale or
    /// turn changed.
    Resized((u32, u32)),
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

/// Who turns and scales the monitor's frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scaler {
    /// GStreamer's GL on a surfaceless EGL display.
    Gpu,
    Cpu,
}

impl Scaler {
    pub fn name(self) -> &'static str {
        match self {
            Scaler::Gpu => "GPU",
            Scaler::Cpu => "CPU",
        }
    }
}

/// Have GStreamer's GL work without a display: EGL's surfaceless platform,
/// so frames are scaled on the GPU whatever the session's display is.
/// An environment the user set is kept.
///
/// # Safety
///
/// Changes the environment: call it before any other thread runs.
pub unsafe fn gl_without_display() {
    for (name, value) in [("GST_GL_WINDOW", "surfaceless"), ("GST_GL_PLATFORM", "egl")] {
        if std::env::var_os(name).is_none() {
            // SAFETY: the caller's promise that no other thread runs.
            unsafe { std::env::set_var(name, value) };
        }
    }
}

/// Have GStreamer's GL make a context with no display, once per process:
/// a frame drawn and read back is the proof. `gl_without_display` has
/// been called.
pub fn scaler() -> Scaler {
    static FOUND: OnceLock<Scaler> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let works = (|| -> Result<bool> {
            let probe = gst::parse::launch(
                "gltestsrc num-buffers=1 ! video/x-raw(memory:GLMemory),width=64,height=64 \
                 ! glcolorscale ! video/x-raw(memory:GLMemory),width=32,height=32 \
                 ! gldownload ! fakesink",
            )?;
            probe.set_state(gst::State::Playing)?;
            let ended = probe.bus().and_then(|bus| {
                bus.timed_pop_filtered(
                    gst::ClockTime::from_seconds(5),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                )
            });
            let _ = probe.set_state(gst::State::Null);
            Ok(matches!(
                ended.as_ref().map(|message| message.view()),
                Some(gst::MessageView::Eos(_))
            ))
        })();
        match works {
            Ok(true) => Scaler::Gpu,
            Ok(false) => Scaler::Cpu,
            Err(err) => {
                eprintln!("skydive: no GL for the screen: {err:#}");
                Scaler::Cpu
            }
        }
    })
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
/// The queue that hands frames on at most `MOST_FPS` a second.
const PACER: &str = "pacer";
/// The element that sizes the picture's image, and the one that letterboxes
/// it; both are set again when the monitor changes.
const SCALED: &str = "scaled";
const HALVED: &str = "halved";
const BARS: &str = "bars";

/// The bars around the monitor's image, as `videobox` takes them (negative
/// crops are borders).
fn bars(picture: &Picture) -> [(&'static str, i32); 4] {
    let (x, y) = (picture.offset.0 as i32, picture.offset.1 as i32);
    let right = PICTURE.0 as i32 - picture.content.0 as i32 - x;
    let bottom = PICTURE.1 as i32 - picture.content.1 as i32 - y;
    [
        ("left", -x),
        ("right", -right),
        ("top", -y),
        ("bottom", -bottom),
    ]
}

fn scaled_caps(memory: &str, (width, height): (u32, u32)) -> String {
    format!("video/x-raw{memory},width={width},height={height},pixel-aspect-ratio=1/1")
}

const GL: &str = "(memory:GLMemory)";

/// The pipeline text from the shared monitor to raw frames of the picture,
/// changes only, at most `MOST_FPS` a second. `cursor` is given where the
/// stream reports the pointer instead of showing it.
pub fn branch(
    pipewire: BorrowedFd,
    stream: &Stream,
    picture: &Picture,
    cursor: Option<&CursorImage>,
    scaler: Scaler,
) -> String {
    let (fd, node) = (pipewire.as_raw_fd(), stream.node);
    // The monitor's own size is stated as the preference and any other is
    // accepted. Without it the scaler below proposes the video's size, and
    // a compositor that lets a stream choose (KWin up to 6.8.4 on a virtual
    // output) resizes the output to it. The portal's size is logical; a
    // HiDPI stream differs from it and falls through to the next entry. The
    // rate is capped at the source, so a 144 Hz monitor is not copied 144
    // times a second to be thinned out afterwards. With GL the compositor's
    // DMA-BUFs come first.
    let (mw, mh) = stream.size;
    let fps = MOST_FPS;
    let raw = |memory: &str| {
        format!(
            "video/x-raw{memory},width={mw},height={mh},max-framerate={fps}/1; \
             video/x-raw{memory},max-framerate={fps}/1; video/x-raw{memory}"
        )
    };
    let caps = match scaler {
        Scaler::Gpu => format!("{}; {}", raw("(memory:DMABuf)"), raw("")),
        Scaler::Cpu => raw(""),
    };
    // The picture is put upright before it is scaled: the picture's size
    // is the upright one. On the GPU the image is halved to twice its size
    // first: one linear step from a 4K monitor would skip pixels of text,
    // and a halving is an exact average.
    let (cw, ch) = picture.content;
    let scale = match scaler {
        Scaler::Gpu => format!(
            "glupload ! glcolorconvert ! glvideoflip video-direction=auto \
             ! glcolorscale ! capsfilter name={HALVED} caps=\"{}\" \
             ! glcolorscale ! capsfilter name={SCALED} caps=\"{}\" ! gldownload",
            scaled_caps(GL, (cw * 2, ch * 2)),
            scaled_caps(GL, picture.content),
        ),
        // The monitor fills its part of the picture exactly: a stream
        // whose caps leave the pixel shape open must not get borders of
        // its own.
        Scaler::Cpu => format!(
            "videoconvert ! videoflip video-direction=auto ! videoscale add-borders=false \
             ! capsfilter name={SCALED} caps=\"{}\"",
            scaled_caps("", picture.content),
        ),
    };
    let bars: String = bars(picture)
        .iter()
        .map(|(side, value)| format!(" {side}={value}"))
        .collect();
    let cursor = cursor.map_or_else(String::new, |image| {
        format!(
            "! videoconvert ! gdkpixbufoverlay name=cursor location=\"{}\" offset-x=-100 offset-y=-100 ",
            image.0.display()
        )
    });
    format!(
        "pipewiresrc name={SOURCE} fd={fd} path={node} do-timestamp=true keepalive-time={KEEPALIVE_MS} \
           ! capsfilter caps=\"{caps}\" \
           ! queue name={PACER} max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream \
           ! {scale} ! videobox name={BARS} fill=black{bars} {cursor}"
    )
}

/// Size the picture's image anew in a running pipeline: the monitor
/// changed shape. The encoder takes the new frames as they come.
pub fn refit(pipeline: &gst::Pipeline, picture: &Picture) {
    let (cw, ch) = picture.content;
    let gpu = pipeline.by_name(HALVED).is_some();
    let memory = if gpu { GL } else { "" };
    for (name, size) in [(HALVED, (cw * 2, ch * 2)), (SCALED, picture.content)] {
        if let Some(filter) = pipeline.by_name(name)
            && let Ok(caps) = scaled_caps(memory, size).parse::<gst::Caps>()
        {
            filter.set_property("caps", caps);
        }
    }
    if let Some(bars_element) = pipeline.by_name(BARS) {
        for (side, value) in bars(picture) {
            bars_element.set_property(side, value);
        }
    }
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

fn frame_size(caps: &gst::CapsRef) -> Option<(f64, f64)> {
    let caps = caps.structure(0)?;
    Some((
        caps.get::<i32>("width").ok()? as f64,
        caps.get::<i32>("height").ok()? as f64,
    ))
}

/// The stream as it is read: how its frames are turned and their size.
#[derive(Clone, Copy)]
struct Shape {
    orientation: Orientation,
    frame: Option<(f64, f64)>,
}

impl Shape {
    fn upright(&self) -> Option<(u32, u32)> {
        let (_, (width, height)) = upright(self.orientation, (0.0, 0.0), self.frame?);
        Some((width as u32, height as u32))
    }
}

/// Read the stream of a built pipeline: stamp capture times, hand frames on
/// at most `MOST_FPS` a second, report the first picture and a change of
/// size, and where the stream carries the pointer position, draw the pointer
/// there and report it. `picture` is the one the pipeline makes now.
pub fn watch(
    pipeline: &gst::Pipeline,
    picture: Arc<Mutex<Picture>>,
    frames: Arc<AtomicU64>,
    seen: impl Fn(Seen) + Send + Sync + 'static,
) -> Result<()> {
    let seen = Arc::new(seen);
    let capture = pipeline.by_name(SOURCE).context("the capture branch")?;
    let pad = capture
        .static_pad("src")
        .context("pipewiresrc has no source pad")?;
    crate::abs_capture_time::stamp_captures(&pad);
    pace(pipeline)?;

    // How the stream's frames are turned and how large they are: said
    // before the first of them, and again whenever the monitor changes.
    let shape = Arc::new(Mutex::new(Shape {
        orientation: Orientation::Identity,
        frame: None,
    }));
    let first = Arc::new(AtomicBool::new(false));
    let (reshaped, said, started) = (shape.clone(), seen.clone(), first.clone());
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let mut shape = lock(&reshaped);
        let before = shape.upright();
        match info.event().map(|event| event.view()) {
            Some(gst::EventView::Tag(tag)) => {
                if let Some(orientation) = Orientation::from_tag(tag.tag()) {
                    shape.orientation = orientation;
                }
            }
            Some(gst::EventView::Caps(caps)) => shape.frame = frame_size(caps.caps()),
            _ => return gst::PadProbeReturn::Ok,
        }
        let after = shape.upright();
        if started.load(Ordering::Relaxed)
            && after != before
            && let Some(size) = after
        {
            said(Seen::Resized(size));
        }
        gst::PadProbeReturn::Ok
    });

    let overlay = pipeline.by_name("cursor");
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        frames.fetch_add(1, Ordering::Relaxed);
        if !first.swap(true, Ordering::Relaxed) {
            let size = pad.current_caps().and_then(|caps| {
                let (width, height) = frame_size(&caps)?;
                Some((width as u32, height as u32))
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
        let Some(frame) = pad.current_caps().and_then(|caps| frame_size(&caps)) else {
            return gst::PadProbeReturn::Ok;
        };
        let orientation = lock(&shape).orientation;
        let picture = *lock(&picture);
        let ((x, y), (width, _)) = upright(orientation, (rect.0 as f64, rect.1 as f64), frame);
        let scale = picture.content.0 as f64 / width.max(1.0);
        let (x, y) = (x * scale, y * scale);
        let (left, top) = (picture.offset.0 as f64, picture.offset.1 as f64);
        overlay.set_property("offset-x", (x + left).round() as i32 - CURSOR_TIP);
        overlay.set_property("offset-y", (y + top).round() as i32 - CURSOR_TIP);
        seen(Seen::Cursor(x, y));
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Hand frames on from the pacer at most `MOST_FPS` a second. The pacer
/// keeps the newest frame while its thread waits, so the last frame of a
/// burst is never the one left out.
fn pace(pipeline: &gst::Pipeline) -> Result<()> {
    let pad = pipeline
        .by_name(PACER)
        .and_then(|queue| queue.static_pad("src"))
        .context("the capture branch's pacer")?;
    let spacing = Duration::from_secs(1) / MOST_FPS;
    let last = Mutex::new(None::<Instant>);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        let mut last = lock(&last);
        if let Some(due) = last.map(|at| at + spacing) {
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
        }
        *last = Some(Instant::now());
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

    /// Run the capture branch, from its first filter on, behind a frame of
    /// our own for the screen share: four pixels by two, the top left
    /// one white, said to be turned a quarter. The picture of the
    /// upright two-by-four monitor comes back.
    fn through_the_branch(scaler: Scaler) -> (gst::Sample, gst::Pipeline) {
        gst::init().unwrap();
        let stream = Stream {
            node: 0,
            size: (2, 4),
            position: None,
            mapping_id: None,
            cursor_metadata: false,
        };
        let picture = Picture::of((2, 4));
        let fd = std::fs::File::open("/dev/null").unwrap();
        let text = branch(
            std::os::fd::AsFd::as_fd(&fd),
            &stream,
            &picture,
            None,
            scaler,
        );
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
        {
            let frame = frame.get_mut().unwrap();
            frame.set_pts(gst::ClockTime::ZERO);
            crate::abs_capture_time::stamp(frame, 1_234_000_000);
        }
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
        (sample, pipeline)
    }

    fn check_the_picture(scaler: Scaler) {
        let (sample, pipeline) = through_the_branch(scaler);
        let size = sample.caps().unwrap().structure(0).unwrap();
        assert_eq!(
            (size.get::<i32>("width"), size.get::<i32>("height")),
            (Ok(1024), Ok(640))
        );
        let buffer = sample.buffer().unwrap();
        // The capture time goes all the way through, to the encoder.
        assert_eq!(
            crate::abs_capture_time::captured_at(buffer),
            Some(1_234_000_000)
        );
        let picture = buffer.map_readable().unwrap();
        let white = |x: usize, y: usize| picture[(y * 1024 + x) * 4] > 127;
        // The monitor's image is 320x640 between bars of 352, a source
        // pixel 160 square; the white one is now the top right one.
        assert_eq!(Picture::of((2, 4)).offset, (352, 0));
        assert!(white(352 + 240, 80), "the white pixel, upright");
        assert!(!white(352 + 80, 80), "the top left");
        assert!(!white(352 + 240, 400), "below it");
        assert!(!white(100, 300) && !white(900, 300), "the bars are black");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn the_picture_is_upright_and_letterboxed() {
        check_the_picture(Scaler::Cpu);
    }

    /// GL needs `GST_GL_WINDOW=surfaceless` in the environment, as the
    /// helper sets it; without it, or without a GPU, there is nothing to
    /// check.
    #[test]
    fn the_gpu_makes_the_same_picture() {
        gst::init().unwrap();
        if std::env::var_os("GST_GL_WINDOW").is_none() || scaler() != Scaler::Gpu {
            eprintln!("no surfaceless GL here: not checked");
            return;
        }
        check_the_picture(Scaler::Gpu);
    }
}
