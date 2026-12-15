//! The session's media: the screen and the microphone up over WebRTC, the
//! model's voice down, and the data channel the two sides talk on.
//!
//! One GStreamer pipeline, owned by the session and built whole before it
//! plays: nothing is added to it or taken from it while it runs. The
//! microphone is in it from the start, muted until the user speaks to
//! Skydive, with echo cancellation against the model's voice. Its threads
//! tell the session what happens by posting events; nothing here waits on
//! the session.
//!
//! The video follows libwebrtc's screen-share behaviour as macOS has it:
//! frames as the screen changes, a constant bitrate starting at the 2 Mbit/s
//! macOS starts its estimate at, keyframes only when the server asks for one
//! (a PLI or FIR becomes a force-key-unit event at the encoder), lost
//! packets sent again (NACK/RTX), and the bitrate following the loss the
//! server reports.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;

use crate::capture::{self, CursorImage, Scaler, Seen};
use crate::desktop::Stream;
use crate::desktop::outputs::Picture;

pub enum MediaEvent {
    /// The screen share delivered its first picture, this size as the
    /// stream has it.
    FirstFrame(Option<(u32, u32)>),
    /// Where a frame shows the pointer, in content pixels.
    Cursor(f64, f64),
    /// The monitor's frames changed size (upright): mode, scale or turn.
    Resized((u32, u32)),
    /// The offer, with every ICE candidate in it.
    Offer(String),
    ChannelOpen,
    Message(String),
    ChannelClosed,
    /// How loud the microphone is, 0 to 1, after echo cancellation.
    Level(f32),
    /// How loud the model's voice is as it is played, 0 to 1.
    ModelLevel(f32),
    /// The connection's counters, once a second.
    Stats(Counters),
    /// A part of the pipeline failed.
    Error {
        part: Part,
        text: String,
    },
    /// The pipeline has let out its last data after `finish`.
    Eos,
}

/// The parts of the pipeline whose failure means different things.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Part {
    /// The screen share.
    Capture,
    Microphone,
    /// The connection to the model.
    Call,
}

const MICROPHONE: &str = "microphone";
/// The `level` elements on the microphone and on the model's voice.
const MIC_LEVEL: &str = "miclevel";
const MODEL_LEVEL: &str = "modellevel";
/// The mute switch of the microphone, and the encoder.
const MIC_VOLUME: &str = "micvolume";
const ENCODER: &str = "encoder";
/// The start of the model's voice, and the speaker it ends in.
const VOICE: &str = "voice";
const SPEAKER: &str = "speaker";
/// How often the connection's counters are read.
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How long webrtcbin's jitter buffer holds the model's voice.
const JITTER_MS: u32 = 100;

/// The video bitrate: where macOS starts its estimate, and the range the
/// loss controller keeps to.
pub const START_KBPS: u32 = 2000;
const LEAST_KBPS: u32 = 300;
const MOST_KBPS: u32 = 4000;
/// The fewest video packets a share of losses is taken from: a still
/// screen sends a few a second, and one late report would read as a
/// disaster.
const LOSS_SAMPLE: u64 = 50;

/// What has gone over the connection so far, by webrtcbin's statistics and
/// the pipeline's own counts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counters {
    /// Pictures the screen share has delivered.
    pub frames: u64,
    /// Pictures encoded and sent, and how many of them were keyframes.
    pub frames_sent: u64,
    pub keyframes: u64,
    pub audio_sent: u64,
    pub video_sent: u64,
    pub audio_received: u64,
    /// Keyframe and retransmission requests from the server.
    pub keyframe_requests: u64,
    pub nacks: u64,
    /// Video packets sent, and lost by the server's receiver reports.
    pub video_packets: u64,
    pub video_lost: u64,
    /// From the server's receiver reports: the round trip, where they
    /// carry it, and the share of video packets lost over the last
    /// `LOSS_SAMPLE` packets or more (set by the reader of the counters).
    pub rtt_ms: Option<u32>,
    pub loss: Option<f64>,
    /// The bitrate the encoder is told.
    pub target_kbps: u32,
    /// The peer connection's state: new, connecting, connected, failed…
    pub connection: String,
}

impl Counters {
    /// Read webrtcbin's `get-stats` reply. An RTP stream says what it
    /// carries by `kind`; where it does not, by its codec.
    fn read(reply: &gst::StructureRef, connection: String) -> Self {
        use gst_webrtc::WebRTCStatsType as Type;
        let mut counters = Counters {
            connection,
            ..Default::default()
        };
        let stats: Vec<gst::Structure> = reply
            .iter()
            .filter_map(|(_, value)| value.get::<gst::Structure>().ok())
            .collect();
        let codec = |id: &str| {
            stats
                .iter()
                .find(|s| s.get::<Type>("type") == Ok(Type::Codec) && s.get::<&str>("id") == Ok(id))
        };
        let kind = |stat: &gst::Structure| {
            stat.get::<&str>("kind")
                .ok()
                .map(str::to_string)
                .or_else(|| {
                    let codec = codec(stat.get::<&str>("codec-id").ok()?)?;
                    let mime = codec.get::<&str>("mime-type").ok()?;
                    Some(mime.split('/').next()?.to_ascii_lowercase())
                })
        };
        for stat in &stats {
            let video = kind(stat).as_deref() == Some("video");
            match stat.get::<Type>("type") {
                Ok(Type::OutboundRtp) if video => {
                    counters.video_sent += number(stat, "bytes-sent");
                    counters.video_packets += number(stat, "packets-sent");
                    counters.keyframe_requests +=
                        number(stat, "pli-count") + number(stat, "fir-count");
                    counters.nacks += number(stat, "nack-count");
                }
                Ok(Type::OutboundRtp) => counters.audio_sent += number(stat, "bytes-sent"),
                Ok(Type::InboundRtp) if !video => {
                    counters.audio_received += number(stat, "bytes-received")
                }
                Ok(Type::RemoteInboundRtp) if video => {
                    // Zero where the reports have no timing of their own.
                    if let Ok(rtt) = stat.get::<f64>("round-trip-time")
                        && rtt > 0.0
                    {
                        counters.rtt_ms = Some((rtt * 1000.0).round() as u32);
                    }
                    counters.video_lost += number(stat, "packets-lost");
                }
                _ => {}
            }
        }
        counters
    }
}

/// The share of video packets lost since the last measure, once enough
/// have gone for one; the measure moves on then.
fn interval_loss(sample: &Mutex<(u64, u64)>, counters: &Counters) -> Option<f64> {
    let mut last = sample
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let sent = counters.video_packets.saturating_sub(last.0);
    if sent < LOSS_SAMPLE {
        return None;
    }
    let lost = counters.video_lost.saturating_sub(last.1);
    *last = (counters.video_packets, counters.video_lost);
    Some((lost as f64 / sent as f64).clamp(0.0, 1.0))
}

/// A counter, whatever integer type the element gave it.
fn number(stat: &gst::StructureRef, field: &str) -> u64 {
    stat.get::<u64>(field)
        .ok()
        .or_else(|| stat.get::<i64>(field).ok().map(|n| n.max(0) as u64))
        .or_else(|| stat.get::<u32>(field).ok().map(u64::from))
        .or_else(|| stat.get::<i32>(field).ok().map(|n| n.max(0) as u64))
        .unwrap_or(0)
}

/// The next video bitrate from the loss the server reported, as libwebrtc's
/// loss-based estimate does: back off under heavy loss, hold under some,
/// grow slowly while the link is clean.
pub fn next_bitrate(kbps: u32, loss: f64) -> u32 {
    let next = if loss > 0.10 {
        kbps as f64 * (1.0 - 0.5 * loss)
    } else if loss < 0.02 {
        kbps as f64 * 1.05 + 1.0
    } else {
        kbps as f64
    };
    (next.round() as u32).clamp(LEAST_KBPS, MOST_KBPS)
}

/// Why there is no pipeline.
pub enum NoMedia {
    /// GStreamer has no H.264 encoder at all.
    NoEncoder,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for NoMedia {
    fn from(err: anyhow::Error) -> Self {
        Self::Failed(err)
    }
}

type Post = Arc<dyn Fn(MediaEvent) + Send + Sync>;

/// Start GStreamer for the life of the process.
pub fn init() -> Result<()> {
    gst::init().context("GStreamer")?;
    crate::abs_capture_time::register().context("registering the capture-time element")
}

/// The H.264 encoders, best first. Each is set for real time: constant
/// bitrate, no B-frames, no lookahead, and no keyframe of its own accord
/// (the longest interval the encoder takes): keyframes come when the server
/// asks. `SKYDIVE_ENCODER` picks one by name, for trouble-shooting.
///
/// The parameter sets must come once before a keyframe: twice (NVENC's
/// `repeat-sequence-header`, or x264's and openh264's own with the
/// payloader's) and the server decodes nothing, asks for a keyframe every
/// second, and the model never answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    Nvidia,
    VaApi,
    /// The software ones, for a machine with neither.
    X264,
    OpenH264,
}

impl Encoder {
    const ALL: [Encoder; 4] = [
        Encoder::Nvidia,
        Encoder::VaApi,
        Encoder::X264,
        Encoder::OpenH264,
    ];

    pub fn element(self) -> &'static str {
        match self {
            Encoder::Nvidia => "nvh264enc",
            Encoder::VaApi => "vah264enc",
            Encoder::X264 => "x264enc",
            Encoder::OpenH264 => "openh264enc",
        }
    }

    pub fn find() -> Option<Encoder> {
        let wanted = std::env::var("SKYDIVE_ENCODER").ok();
        Self::ALL.into_iter().find(|encoder| {
            wanted
                .as_deref()
                .is_none_or(|name| name == encoder.element())
                && gst::ElementFactory::find(encoder.element()).is_some()
        })
    }

    fn description(self, kbps: u32) -> String {
        let element = self.element();
        let half_second = kbps / 2;
        let settings = match self {
            Encoder::Nvidia => format!(
                "rc-mode=cbr bitrate={kbps} vbv-buffer-size={half_second} gop-size=-1 bframes=0 \
                 rc-lookahead=0 zerolatency=true tune=ultra-low-latency preset=p4"
            ),
            Encoder::VaApi => format!(
                "rate-control=cbr bitrate={kbps} cpb-size={half_second} key-int-max=1024 \
                 b-frames=0 target-usage=7"
            ),
            Encoder::X264 => format!(
                "tune=zerolatency speed-preset=ultrafast bitrate={kbps} vbv-buf-capacity=500 \
                 key-int-max=7200 bframes=0 b-adapt=false rc-lookahead=0 cabac=false"
            ),
            Encoder::OpenH264 => format!(
                "usage-type=camera rate-control=bitrate bitrate={} gop-size=4294967295 \
                 enable-frame-skip=false",
                kbps * 1000
            ),
        };
        format!("{element} name={ENCODER} {settings}")
    }

    /// Whether the bitrate follows the connection's losses while it runs:
    /// x264enc stopped encoding in a live session after its bitrate was
    /// changed, so the software encoders keep the one they start with.
    fn follows_the_connection(self) -> bool {
        matches!(self, Encoder::Nvidia | Encoder::VaApi)
    }

    /// How often the payloader puts the parameter sets before a keyframe
    /// (`config-interval`): before every one, for the encoders that send
    /// them once; never, for those that repeat them in-band, since the
    /// server decodes nothing with them twice.
    fn parameter_sets(self) -> i32 {
        match self {
            Encoder::Nvidia | Encoder::VaApi => -1,
            Encoder::X264 | Encoder::OpenH264 => 0,
        }
    }

    /// The raw format the encoder takes.
    fn input(self) -> &'static str {
        match self {
            Encoder::Nvidia | Encoder::VaApi => "NV12",
            Encoder::X264 | Encoder::OpenH264 => "I420",
        }
    }

    /// Tell a running encoder another bitrate.
    fn set_bitrate(self, encoder: &gst::Element, kbps: u32) {
        match self {
            Encoder::OpenH264 => encoder.set_property("bitrate", kbps * 1000),
            _ => encoder.set_property("bitrate", kbps),
        }
    }
}

/// Whether PulseAudio (or PipeWire's) answers: without it there is neither
/// a microphone, nor the model's voice, nor the cues.
fn sound_server() -> bool {
    gst::ElementFactory::make("pulsesink")
        .build()
        .is_ok_and(|sink| {
            let ok = sink.set_state(gst::State::Ready).is_ok();
            let _ = sink.set_state(gst::State::Null);
            ok
        })
}

/// What the pipeline is built around.
pub struct Setup<'a> {
    pub session: u64,
    pub pipewire: OwnedFd,
    pub stream: &'a Stream,
    pub picture: Picture,
    pub cursor: Option<CursorImage>,
}

/// What the pipeline turned out to have, for the debug panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Equipment {
    pub encoder: Encoder,
    pub scaler: Scaler,
    /// A microphone is in the pipeline.
    pub microphone: bool,
    /// The microphone goes through echo cancellation.
    pub echo_cancel: bool,
}

pub struct Media {
    pipeline: gst::Pipeline,
    rtc: gst::Element,
    channel: gst_webrtc::WebRTCDataChannel,
    equipment: Equipment,
    /// The picture the pipeline makes now; the capture probes read it.
    picture: Arc<Mutex<Picture>>,
    /// The microphone is let through; the cue's thread reads it too.
    listening: Arc<AtomicBool>,
    /// Ends the reading of the counters.
    stats: Arc<AtomicBool>,
    _cursor: Option<CursorImage>,
    /// The portal's PipeWire remote; the pipeline reads it by number.
    _pipewire: OwnedFd,
}

impl Media {
    /// Build the pipeline around the shared monitor and set it going. The
    /// first events to come are `FirstFrame` and `Offer`, in either order.
    pub fn start(
        setup: Setup,
        post: impl Fn(MediaEvent) + Send + Sync + 'static,
    ) -> Result<Self, NoMedia> {
        let post: Post = Arc::new(post);
        let encoder = Encoder::find().ok_or(NoMedia::NoEncoder)?;
        let scaler = capture::scaler();
        let screen = capture::branch(
            setup.pipewire.as_fd(),
            setup.stream,
            &setup.picture,
            setup.cursor.as_ref(),
            scaler,
        );
        let speaker = sound_server();
        let echo_cancel = speaker && gst::ElementFactory::find("webrtcdsp").is_some();
        // The echo probe is found by name across the process.
        let probe = format!("echo{}", setup.session);
        let (microphone, playback) = if speaker {
            let (dsp, probe_element) = if echo_cancel {
                (
                    format!("! webrtcdsp probe={probe} "),
                    format!("! webrtcechoprobe name={probe} "),
                )
            } else {
                (String::new(), String::new())
            };
            (
                format!(
                    "pulsesrc name={MICROPHONE} do-timestamp=true \
                     ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=1 \
                     {dsp}! level name={MIC_LEVEL} interval=60000000 post-messages=true \
                     ! volume name={MIC_VOLUME} mute=true"
                ),
                format!(
                    "rtpopusdepay name={VOICE} ! opusdec plc=true ! audioconvert ! audioresample \
                     ! audio/x-raw,format=S16LE,rate=48000 {probe_element}\
                     ! level name={MODEL_LEVEL} interval=60000000 post-messages=true \
                     ! pulsesink name={SPEAKER} buffer-time=60000"
                ),
            )
        } else {
            (
                "audiotestsrc is-live=true wave=silence".to_string(),
                format!("rtpopusdepay name={VOICE} ! fakesink"),
            )
        };
        let abs_capture_time = crate::abs_capture_time::URI;
        let video = encoder.description(START_KBPS);
        let raw = encoder.input();
        let parameter_sets = encoder.parameter_sets();
        let description = format!(
            "webrtcbin name=rtc bundle-policy=max-bundle latency={JITTER_MS} \
             {microphone} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
               ! opusenc bitrate=32000 frame-size=20 inband-fec=true packet-loss-percentage=10 \
               ! rtpopuspay pt=111 \
               ! application/x-rtp,media=audio,encoding-name=OPUS,payload=111 ! rtc. \
             {playback} \
             {screen} ! videoconvert ! video/x-raw,format={raw} ! {video} \
               ! video/x-h264,profile=constrained-baseline,stream-format=byte-stream \
               ! rtph264pay config-interval={parameter_sets} pt=102 aggregate-mode=zero-latency \
               ! application/x-rtp,media=video,encoding-name=H264,payload=102,clock-rate=90000,packetization-mode=(string)1,extmap-1=(string){abs_capture_time} \
               ! rtc."
        );
        let pipeline = gst::parse::launch(&description)
            .context("building the pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("the pipeline description is not a pipeline"))?;
        let rtc = pipeline
            .by_name("rtc")
            .context("the pipeline's webrtcbin")?;

        let seen = post.clone();
        let frames = Arc::new(AtomicU64::new(0));
        let picture = Arc::new(Mutex::new(setup.picture));
        capture::watch(&pipeline, picture.clone(), frames.clone(), move |what| {
            seen(match what {
                Seen::FirstFrame(size) => MediaEvent::FirstFrame(size),
                Seen::Cursor(x, y) => MediaEvent::Cursor(x, y),
                Seen::Resized(size) => MediaEvent::Resized(size),
            })
        })?;
        let sent = count_sent(&pipeline)?;
        watch_bus(&pipeline, post.clone())?;
        play_remote_audio(&pipeline, &rtc)?;
        negotiate(&rtc, post.clone());

        // The data channel can be made once the element is READY, and has
        // to be there before the offer is.
        pipeline
            .set_state(gst::State::Ready)
            .context("preparing the pipeline")?;
        let channel = rtc
            .emit_by_name::<Option<gst_webrtc::WebRTCDataChannel>>(
                "create-data-channel",
                &[
                    &"",
                    &gst::Structure::builder("config")
                        .field("negotiated", true)
                        .field("id", 0i32)
                        .field("ordered", true)
                        .build(),
                ],
            )
            .ok_or_else(|| anyhow!("webrtcbin refused the data channel"))?;
        let opened = post.clone();
        channel.connect_on_open(move |_| opened(MediaEvent::ChannelOpen));
        let received = post.clone();
        channel.connect_on_message_string(move |_, text| {
            if let Some(text) = text {
                received(MediaEvent::Message(text.to_string()));
            }
        });
        let closed = post.clone();
        channel.connect_on_close(move |_| closed(MediaEvent::ChannelClosed));

        // The screen goes one way, with lost packets sent again. Said
        // before the pipeline plays, so that it is in the one offer and
        // does not ask for a second.
        set_up_video(&rtc);
        let stats = poll_stats(
            &rtc,
            pipeline.by_name(ENCODER).context("the encoder")?,
            encoder,
            Probes { frames, sent },
            post.clone(),
        );
        let media = Self {
            pipeline,
            rtc,
            channel,
            equipment: Equipment {
                encoder,
                scaler,
                microphone: speaker,
                echo_cancel,
            },
            picture,
            listening: Arc::new(AtomicBool::new(false)),
            stats,
            _cursor: setup.cursor,
            _pipewire: setup.pipewire,
        };
        // On failure `media` is dropped, which takes the pipeline down.
        media
            .pipeline
            .set_state(gst::State::Playing)
            .context("starting the pipeline")?;
        Ok(media)
    }

    pub fn equipment(&self) -> Equipment {
        self.equipment
    }

    /// Give the server's answer to the offer.
    pub fn answer(&self, sdp: &str) -> Result<()> {
        let sdp = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
            .map_err(|_| anyhow!("realtime/sd: the answer is not valid SDP"))?;
        let answer =
            gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, sdp);
        self.rtc
            .emit_by_name::<()>("set-remote-description", &[&answer, &None::<gst::Promise>]);
        Ok(())
    }

    /// One message down the data channel.
    pub fn send(&self, text: &str) {
        if let Err(err) = self.channel.send_string_full(Some(text)) {
            eprintln!("skydive: data channel: {err}");
        }
    }

    pub fn listening(&self) -> bool {
        self.listening.load(Ordering::Relaxed)
    }

    /// Let the microphone through to the model, or mute it. The microphone
    /// runs all along; only its sound is held back. A rising cue plays
    /// before the microphone opens and a falling one after it closes, so
    /// neither reaches the model.
    pub fn set_listening(&mut self, on: bool) -> Result<()> {
        if on == self.listening() {
            return Ok(());
        }
        if !self.equipment.microphone {
            return Err(anyhow!("there is no sound server"));
        }
        let volume = self
            .pipeline
            .by_name(MIC_VOLUME)
            .context("the microphone's mute")?;
        self.listening.store(on, Ordering::Relaxed);
        if !on {
            volume.set_property("mute", true);
        }
        cue(on, volume, self.listening.clone());
        Ok(())
    }

    /// Drop the model's voice that is still to be played: the user spoke
    /// over it.
    pub fn silence_model(&self) {
        let Some(pad) = self
            .pipeline
            .by_name(SPEAKER)
            .and_then(|speaker| speaker.static_pad("sink"))
        else {
            return;
        };
        pad.send_event(gst::event::FlushStart::new());
        pad.send_event(gst::event::FlushStop::new(false));
    }

    /// The monitor changed shape: make the new picture from here on.
    pub fn refit(&self, picture: Picture) {
        *self
            .picture
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = picture;
        capture::refit(&self.pipeline, &picture);
    }

    /// Let the pipeline run dry; `Eos` follows.
    pub fn finish(&self) {
        self.pipeline.send_event(gst::event::Eos::new());
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        self.stats.store(true, Ordering::Relaxed);
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Pass on what the pipeline posts, from the thread that posts it.
fn watch_bus(pipeline: &gst::Pipeline, post: Post) -> Result<()> {
    let bus = pipeline.bus().context("the pipeline's bus")?;
    bus.set_sync_handler(move |_, message| {
        match message.view() {
            gst::MessageView::Error(err) => {
                // The element that failed, or the named branch it is in.
                let mut part = Part::Call;
                let mut at = err.src().cloned();
                while let Some(object) = at {
                    match object.name().as_str() {
                        capture::SOURCE => part = Part::Capture,
                        MICROPHONE => part = Part::Microphone,
                        _ => {}
                    }
                    at = object.parent();
                }
                post(MediaEvent::Error {
                    part,
                    text: format!("{} ({})", err.error(), err.debug().unwrap_or_default()),
                });
            }
            gst::MessageView::Eos(_) => post(MediaEvent::Eos),
            gst::MessageView::Element(element) => {
                if let Some(level) = level(element) {
                    let from = element.src().map(|src| src.name());
                    post(match from.as_deref() {
                        Some(MODEL_LEVEL) => MediaEvent::ModelLevel(level),
                        _ => MediaEvent::Level(level),
                    });
                }
            }
            _ => {}
        }
        gst::BusSyncReply::Drop
    });
    Ok(())
}

/// The loudness from a `level` message: -50 dB is silence, -10 dB is loud
/// speech.
fn level(element: &gst::message::Element) -> Option<f32> {
    let structure = element.structure().filter(|s| s.name() == "level")?;
    let rms = structure.get::<gst::glib::ValueArray>("rms").ok()?;
    let db = rms
        .iter()
        .filter_map(|value| value.get::<f64>().ok())
        .fold(-100.0, f64::max);
    Some(((db + 50.0) / 40.0).clamp(0.0, 1.0) as f32)
}

/// The model's voice: webrtcbin's audio pad goes into the playback branch
/// that is in the pipeline from the start, so the echo probe on it is there
/// before the microphone's echo canceller looks for it.
fn play_remote_audio(pipeline: &gst::Pipeline, rtc: &gst::Element) -> Result<()> {
    let voice = pipeline
        .by_name(VOICE)
        .and_then(|depay| depay.static_pad("sink"))
        .context("the playback branch")?;
    let pipeline = pipeline.downgrade();
    rtc.connect_pad_added(move |_, pad| {
        if pad.direction() != gst::PadDirection::Src {
            return;
        }
        let opus = pad
            .current_caps()
            .is_some_and(|caps| caps.to_string().contains("OPUS"));
        if opus && !voice.is_linked() {
            let _ = pad.link(&voice);
            return;
        }
        // Nothing else is expected; whatever it is, it is not played.
        let Some(pipeline) = pipeline.upgrade() else {
            return;
        };
        let Ok(sink) = gst::ElementFactory::make("fakesink").build() else {
            return;
        };
        if pipeline.add(&sink).is_ok()
            && sink.sync_state_with_parent().is_ok()
            && let Some(input) = sink.static_pad("sink")
        {
            let _ = pad.link(&input);
        }
    });
    Ok(())
}

/// Make the one offer of the session, and hand it over when ICE gathering
/// is done: the server answers one HTTP request and takes no candidates
/// afterwards.
fn negotiate(rtc: &gst::Element, post: Post) {
    let offered = AtomicBool::new(false);
    rtc.connect("on-negotiation-needed", false, move |values| {
        if offered.swap(true, Ordering::SeqCst) {
            return None;
        }
        let rtc = values[0].get::<gst::Element>().ok()?;
        let described = rtc.clone();
        let promise = gst::Promise::with_change_func(move |reply| {
            let offer = reply.ok().flatten().and_then(|reply| {
                reply
                    .get::<gst_webrtc::WebRTCSessionDescription>("offer")
                    .ok()
            });
            if let Some(offer) = offer {
                described
                    .emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
            }
        });
        rtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
        None
    });
    let sent = AtomicBool::new(false);
    rtc.connect_notify(Some("ice-gathering-state"), move |rtc, _| {
        let state = rtc.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state");
        if state != gst_webrtc::WebRTCICEGatheringState::Complete {
            return;
        }
        let Some(local) =
            rtc.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
        else {
            return;
        };
        if let Ok(sdp) = local.sdp().as_text()
            && !sent.swap(true, Ordering::SeqCst)
        {
            post(MediaEvent::Offer(sdp));
        }
    });
}

/// Frames and keyframes out of the encoder.
#[derive(Clone)]
struct Sent {
    frames: Arc<AtomicU64>,
    keyframes: Arc<AtomicU64>,
}

fn count_sent(pipeline: &gst::Pipeline) -> Result<Sent> {
    let pad = pipeline
        .by_name(ENCODER)
        .and_then(|encoder| encoder.static_pad("src"))
        .context("the encoder's output")?;
    let sent = Sent {
        frames: Arc::new(AtomicU64::new(0)),
        keyframes: Arc::new(AtomicU64::new(0)),
    };
    let counted = sent.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buffer) = info.buffer() {
            counted.frames.fetch_add(1, Ordering::Relaxed);
            if !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                counted.keyframes.fetch_add(1, Ordering::Relaxed);
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(sent)
}

/// The pipeline's own counts the statistics are read with.
struct Probes {
    frames: Arc<AtomicU64>,
    sent: Sent,
}

/// Read the connection's counters once a second, from a thread of its own,
/// until the flag is raised or the element is gone; and set the video
/// bitrate by the loss they report.
fn poll_stats(
    rtc: &gst::Element,
    encoder_element: gst::Element,
    encoder: Encoder,
    probes: Probes,
    post: Post,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let rtc = rtc.downgrade();
    let encoder_element = encoder_element.downgrade();
    let target = Arc::new(AtomicU32::new(START_KBPS));
    // Packets sent and lost when the loss was last measured.
    let sample = Arc::new(Mutex::new((0u64, 0u64)));
    let spawned = std::thread::Builder::new()
        .name("skydive-stats".into())
        .spawn(move || {
            loop {
                std::thread::sleep(STATS_EVERY);
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let Some(rtc) = rtc.upgrade() else {
                    return;
                };
                let connection = format!(
                    "{:?}",
                    rtc.property::<gst_webrtc::WebRTCPeerConnectionState>("connection-state")
                )
                .to_lowercase();
                let (post, target, encoder_element, sample) = (
                    post.clone(),
                    target.clone(),
                    encoder_element.clone(),
                    sample.clone(),
                );
                let frames = probes.frames.load(Ordering::Relaxed);
                let frames_sent = probes.sent.frames.load(Ordering::Relaxed);
                let keyframes = probes.sent.keyframes.load(Ordering::Relaxed);
                let promise = gst::Promise::with_change_func(move |reply| {
                    let Ok(Some(reply)) = reply else {
                        return;
                    };
                    let mut counters = Counters::read(reply, connection);
                    counters.frames = frames;
                    counters.frames_sent = frames_sent;
                    counters.keyframes = keyframes;
                    counters.loss = interval_loss(&sample, &counters);
                    let kbps = target.load(Ordering::Relaxed);
                    if let Some(loss) = counters.loss
                        && encoder.follows_the_connection()
                    {
                        let next = next_bitrate(kbps, loss);
                        if next != kbps
                            && let Some(element) = encoder_element.upgrade()
                        {
                            encoder.set_bitrate(&element, next);
                            target.store(next, Ordering::Relaxed);
                        }
                    }
                    counters.target_kbps = target.load(Ordering::Relaxed);
                    post(MediaEvent::Stats(counters));
                });
                rtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
            }
        });
    if let Err(err) = spawned {
        eprintln!("skydive: no connection counters: {err}");
    }
    stop
}

/// The video transceiver sends only, and resends what the server reports
/// lost.
fn set_up_video(rtc: &gst::Element) {
    for index in 0.. {
        let Some(transceiver) = rtc
            .emit_by_name::<Option<gst_webrtc::WebRTCRTPTransceiver>>("get-transceiver", &[&index])
        else {
            break;
        };
        let kind: gst_webrtc::WebRTCKind = transceiver.property("kind");
        if kind == gst_webrtc::WebRTCKind::Video {
            transceiver.set_property(
                "direction",
                gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly,
            );
            transceiver.set_property("do-nack", true);
        }
    }
}

/// A short tone when voice turns on (rising) or off (falling), played on
/// its own. Once it is over the microphone's mute is set to what is wanted
/// by then.
fn cue(on: bool, volume: gst::Element, listening: Arc<AtomicBool>) {
    let (first, second) = if on { (660, 880) } else { (880, 660) };
    std::thread::spawn(move || {
        for freq in [first, second] {
            let Ok(tone) = gst::parse::launch(&format!(
                "audiotestsrc num-buffers=4 samplesperbuffer=1024 freq={freq} volume=0.08 \
                 ! audioconvert ! pulsesink"
            )) else {
                break;
            };
            if tone.set_state(gst::State::Playing).is_ok()
                && let Some(bus) = tone.bus()
            {
                // Four buffers are 85 ms; the limit is for a sink that stalls.
                let _ = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(500),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                );
            }
            let _ = tone.set_state(gst::State::Null);
        }
        volume.set_property("mute", !listening.load(Ordering::Relaxed));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_is_measured_over_enough_packets() {
        let sample = Mutex::new((0, 0));
        let counters = |video_packets, video_lost| Counters {
            video_packets,
            video_lost,
            ..Counters::default()
        };
        // A still screen: a few packets, one of them reported lost.
        assert_eq!(interval_loss(&sample, &counters(10, 1)), None);
        assert_eq!(interval_loss(&sample, &counters(100, 1)), Some(0.01));
        assert_eq!(interval_loss(&sample, &counters(140, 30)), None);
        assert_eq!(interval_loss(&sample, &counters(200, 26)), Some(0.25));
    }

    #[test]
    fn the_bitrate_follows_the_loss() {
        // Clean: up by a twentieth, to the ceiling.
        assert_eq!(next_bitrate(2000, 0.0), 2101);
        assert_eq!(next_bitrate(3990, 0.01), MOST_KBPS);
        // Some loss: held.
        assert_eq!(next_bitrate(2000, 0.05), 2000);
        // Heavy loss: down by half the share lost, to the floor.
        assert_eq!(next_bitrate(2000, 0.2), 1800);
        assert_eq!(next_bitrate(400, 0.9), LEAST_KBPS);
    }

    #[test]
    fn every_encoder_is_set_for_real_time() {
        gst::init().unwrap();
        for encoder in Encoder::ALL {
            if gst::ElementFactory::find(encoder.element()).is_none() {
                continue;
            }
            // Every property named exists and takes its value.
            let description = encoder.description(START_KBPS);
            gst::parse::launch(&description).unwrap_or_else(|err| panic!("{description}: {err}"));
        }
    }
}
