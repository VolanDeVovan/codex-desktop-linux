//! The session's media: the screen and the microphone up over WebRTC, the
//! model's voice down, and the data channel the two sides talk on.
//!
//! One GStreamer pipeline, owned by the session. Its threads tell the
//! session what happens by posting events; nothing here waits or polls.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;

use crate::capture::{self, CursorImage, Seen};
use crate::desktop::Stream;

pub enum MediaEvent {
    /// The screen share delivered its first picture, this size as the
    /// stream has it.
    FirstFrame(Option<(u32, u32)>),
    /// Where a frame shows the pointer, in video pixels.
    Cursor(f64, f64),
    /// The offer, with every ICE candidate in it.
    Offer(String),
    ChannelOpen,
    Message(String),
    ChannelClosed,
    /// How loud the microphone is, 0 to 1.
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
/// How often the connection's counters are read.
const STATS_EVERY: Duration = Duration::from_secs(1);

/// What has gone over the connection so far, by webrtcbin's statistics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counters {
    /// Pictures the screen share has delivered.
    pub frames: u64,
    pub audio_sent: u64,
    pub video_sent: u64,
    pub audio_received: u64,
    /// The peer connection's state: new, connecting, connected, failed…
    pub connection: String,
}

impl Counters {
    /// Read webrtcbin's `get-stats` reply. An RTP stream says what it
    /// carries by `kind`; where it does not, by its codec.
    fn read(reply: &gst::StructureRef, connection: String, frames: u64) -> Self {
        use gst_webrtc::WebRTCStatsType as Type;
        let mut counters = Counters {
            frames,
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
        for stat in &stats {
            let (field, audio, video) = match stat.get::<Type>("type") {
                Ok(Type::OutboundRtp) => (
                    "bytes-sent",
                    &mut counters.audio_sent,
                    Some(&mut counters.video_sent),
                ),
                Ok(Type::InboundRtp) => ("bytes-received", &mut counters.audio_received, None),
                _ => continue,
            };
            let kind = stat
                .get::<&str>("kind")
                .ok()
                .map(str::to_string)
                .or_else(|| {
                    let codec = codec(stat.get::<&str>("codec-id").ok()?)?;
                    let mime = codec.get::<&str>("mime-type").ok()?;
                    Some(mime.split('/').next()?.to_ascii_lowercase())
                });
            let bytes = number(stat, field);
            match (kind.as_deref(), video) {
                (Some("video"), Some(video)) => *video += bytes,
                (Some("audio"), _) => *audio += bytes,
                _ => {}
            }
        }
        counters
    }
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

/// Why there is no pipeline.
pub enum NoMedia {
    /// GStreamer has neither of the hardware encoders the server takes.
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

pub struct Media {
    pipeline: gst::Pipeline,
    rtc: gst::Element,
    channel: gst_webrtc::WebRTCDataChannel,
    microphone: Option<(gst::Element, gst::Pad)>,
    /// There is a sound server to play through.
    speaker: bool,
    /// Ends the reading of the counters.
    stats: Arc<AtomicBool>,
    _cursor: Option<CursorImage>,
    /// The portal's PipeWire remote; the pipeline reads it by number.
    _pipewire: OwnedFd,
}

/// The H.264 encoder. The server's decoder takes NVENC's stream; x264enc
/// drew a keyframe request every second and no model turn, so software
/// encoding is not offered. VA-API is the choice for Intel and AMD.
fn encoder() -> Option<&'static str> {
    if gst::ElementFactory::find("nvh264enc").is_some() {
        Some("nvh264enc preset=low-latency-hq gop-size=60 bframes=0 zerolatency=true")
    } else if gst::ElementFactory::find("vah264enc").is_some() {
        Some("vah264enc key-int-max=60 b-frames=0 target-usage=7")
    } else {
        None
    }
}

/// Whether PulseAudio (or PipeWire's) answers: without it there is neither
/// the model's voice nor the cues.
fn sound_server() -> bool {
    gst::ElementFactory::make("pulsesink")
        .build()
        .is_ok_and(|sink| {
            let ok = sink.set_state(gst::State::Ready).is_ok();
            let _ = sink.set_state(gst::State::Null);
            ok
        })
}

impl Media {
    /// Build the pipeline around the shared monitor and set it going. The
    /// first events to come are `FirstFrame` and `Offer`, in either order.
    pub fn start(
        pipewire: OwnedFd,
        stream: &Stream,
        video: (u32, u32),
        cursor: Option<CursorImage>,
        post: impl Fn(MediaEvent) + Send + Sync + 'static,
    ) -> Result<Self, NoMedia> {
        let post: Post = Arc::new(post);
        let encoder = encoder().ok_or(NoMedia::NoEncoder)?;
        let screen = capture::branch(pipewire.as_fd(), stream, video, cursor.as_ref());
        let abs_capture_time = crate::abs_capture_time::URI;
        let description = format!(
            "webrtcbin name=rtc bundle-policy=max-bundle \
             audiotestsrc is-live=true wave=silence ! audio/x-raw,rate=48000,channels=2 ! mix. \
             audiomixer name=mix ! audioconvert ! audioresample \
               ! audio/x-raw,rate=48000,channels=2 ! opusenc ! rtpopuspay pt=111 \
               ! application/x-rtp,media=audio,encoding-name=OPUS,payload=111 ! rtc. \
             {screen} ! videoconvert ! video/x-raw,format=NV12 ! {encoder} \
               ! video/x-h264,profile=constrained-baseline ! rtph264pay config-interval=-1 pt=102 aggregate-mode=zero-latency \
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
        capture::watch(&pipeline, video.0, frames.clone(), move |what| {
            seen(match what {
                Seen::FirstFrame(size) => MediaEvent::FirstFrame(size),
                Seen::Cursor(x, y) => MediaEvent::Cursor(x, y),
            })
        })?;
        watch_bus(&pipeline, post.clone())?;
        let speaker = sound_server();
        play_remote_audio(&pipeline, &rtc, speaker);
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

        // The screen goes one way. Said before the pipeline plays, so that
        // it is in the one offer and does not ask for a second.
        send_only_video(&rtc);
        let stats = poll_stats(&rtc, frames, post.clone());
        let media = Self {
            pipeline,
            rtc,
            channel,
            microphone: None,
            speaker,
            stats,
            _cursor: cursor,
            _pipewire: pipewire,
        };
        // On failure `media` is dropped, which takes the pipeline down.
        media
            .pipeline
            .set_state(gst::State::Playing)
            .context("starting the pipeline")?;
        Ok(media)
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
        self.microphone.is_some()
    }

    /// Put the microphone into the audio going up, or take it out.
    pub fn set_voice(&mut self, on: bool) -> Result<()> {
        if on == self.microphone.is_some() {
            return Ok(());
        }
        self.set_muted(!on)?;
        if self.speaker {
            cue(on);
        }
        Ok(())
    }

    /// The microphone out of the mixer and back, without the cue: the
    /// mixer goes on with silence, and voice with it.
    pub fn set_muted(&mut self, muted: bool) -> Result<()> {
        let on = !muted;
        if on == self.microphone.is_some() {
            return Ok(());
        }
        let mixer = self.pipeline.by_name("mix").context("the audio mixer")?;
        if on {
            self.microphone = Some(add_microphone(&self.pipeline, &mixer)?);
        } else if let Some((bin, pad)) = self.microphone.take() {
            if let Some(src) = bin.static_pad("src") {
                let _ = src.unlink(&pad);
            }
            let _ = bin.set_state(gst::State::Null);
            let _ = self.pipeline.remove(&bin);
            mixer.release_request_pad(&pad);
        }
        Ok(())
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

/// The microphone's loudness from a `level` message: -50 dB is silence,
/// -10 dB is loud speech.
fn level(element: &gst::message::Element) -> Option<f32> {
    let structure = element.structure().filter(|s| s.name() == "level")?;
    let rms = structure.get::<gst::glib::ValueArray>("rms").ok()?;
    let db = rms
        .iter()
        .filter_map(|value| value.get::<f64>().ok())
        .fold(-100.0, f64::max);
    Some(((db + 50.0) / 40.0).clamp(0.0, 1.0) as f32)
}

/// The model's voice, when it has one.
fn play_remote_audio(pipeline: &gst::Pipeline, rtc: &gst::Element, speaker: bool) {
    let sink = if speaker { "pulsesink" } else { "fakesink" };
    let pipeline = pipeline.downgrade();
    rtc.connect_pad_added(move |_, pad| {
        let Some(pipeline) = pipeline.upgrade() else {
            return;
        };
        if pad.direction() != gst::PadDirection::Src {
            return;
        }
        let opus = pad
            .current_caps()
            .is_some_and(|caps| caps.to_string().contains("OPUS"));
        let description = if opus {
            format!(
                "rtpopusdepay ! opusdec ! audioconvert \
                 ! level name={MODEL_LEVEL} interval=60000000 post-messages=true \
                 ! audioresample ! {sink}"
            )
        } else {
            "fakesink".to_string()
        };
        let Ok(bin) = gst::parse::bin_from_description(&description, true) else {
            return;
        };
        let bin = bin.upcast::<gst::Element>();
        if pipeline.add(&bin).is_ok()
            && bin.sync_state_with_parent().is_ok()
            && let Some(sink) = bin.static_pad("sink")
        {
            let _ = pad.link(&sink);
        }
    });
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

/// Read the connection's counters once a second, from a thread of its own,
/// until the flag is raised or the element is gone.
fn poll_stats(rtc: &gst::Element, frames: Arc<AtomicU64>, post: Post) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let rtc = rtc.downgrade();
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
                let (post, frames) = (post.clone(), frames.load(Ordering::Relaxed));
                let promise = gst::Promise::with_change_func(move |reply| {
                    if let Ok(Some(reply)) = reply {
                        post(MediaEvent::Stats(Counters::read(reply, connection, frames)));
                    }
                });
                rtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
            }
        });
    if let Err(err) = spawned {
        eprintln!("skydive: no connection counters: {err}");
    }
    stop
}

fn send_only_video(rtc: &gst::Element) {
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
        }
    }
}

/// The microphone as a bin linked into the audio mixer.
fn add_microphone(
    pipeline: &gst::Pipeline,
    mixer: &gst::Element,
) -> Result<(gst::Element, gst::Pad)> {
    let bin = gst::parse::bin_from_description_with_name(
        &format!(
            "pulsesrc ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
             ! level name={MIC_LEVEL} interval=60000000 post-messages=true ! queue"
        ),
        true,
        MICROPHONE,
    )
    .context("building the microphone branch")?
    .upcast::<gst::Element>();
    pipeline.add(&bin)?;
    let pad = mixer
        .request_pad_simple("sink_%u")
        .ok_or_else(|| anyhow!("the audio mixer has no free input"))?;
    let linked = bin
        .static_pad("src")
        .ok_or_else(|| anyhow!("microphone branch without output"))
        .and_then(|src| {
            src.link(&pad)
                .map_err(|err| anyhow!("linking the microphone: {err:?}"))
        })
        .and_then(|_| {
            bin.sync_state_with_parent()
                .map_err(|_| anyhow!("the microphone did not start"))
        });
    if let Err(err) = linked {
        let _ = bin.set_state(gst::State::Null);
        let _ = pipeline.remove(&bin);
        mixer.release_request_pad(&pad);
        bail!(err);
    }
    Ok((bin, pad))
}

/// A short tone when voice turns on (rising) or off (falling). Played on
/// its own, so that it is heard whatever the session's pipeline is doing.
fn cue(on: bool) {
    let (first, second) = if on { (660, 880) } else { (880, 660) };
    std::thread::spawn(move || {
        for freq in [first, second] {
            let Ok(tone) = gst::parse::launch(&format!(
                "audiotestsrc num-buffers=4 samplesperbuffer=1024 freq={freq} volume=0.08 \
                 ! audioconvert ! pulsesink"
            )) else {
                return;
            };
            if tone.set_state(gst::State::Playing).is_ok()
                && let Some(bus) = tone.bus()
            {
                // Four buffers are 85 ms; the limit is for a sink that stalls.
                let _ = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(Duration::from_millis(500).as_millis() as u64),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                );
            }
            let _ = tone.set_state(gst::State::Null);
        }
    });
}
