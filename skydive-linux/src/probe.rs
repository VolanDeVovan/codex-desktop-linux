//! `probe`: one Skydive session with test media, to see what the server
//! accepts from a Linux client.
//!
//! Sends silence and a test pattern instead of the microphone and the screen,
//! records the model's voice to an Ogg file and every data channel message to
//! a JSONL log, optionally types one request, and closes the session.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use serde_json::{Value, json};

use crate::{auth, executor, portal};

pub struct Options {
    pub platform: String,
    pub say: Option<String>,
    pub duration: Duration,
    pub out_dir: PathBuf,
    /// Share a monitor and take input through the desktop portals instead
    /// of a test pattern.
    pub screen: bool,
    /// Execute the model's commands (needs `screen`).
    pub execute: bool,
}

/// Width of the video the model sees; the height follows the monitor.
const VIDEO_WIDTH: u32 = 1024;

/// Video size for a monitor: 1024 wide, same aspect, even height.
fn video_size(monitor: (u32, u32)) -> (u32, u32) {
    let height =
        (VIDEO_WIDTH as f64 * monitor.1 as f64 / monitor.0 as f64 / 2.0).round() as u32 * 2;
    (VIDEO_WIDTH, height)
}

const SIGNALING_URL: &str = "https://chatgpt.com/realtime/sd";
const CLIENT_VERSION: &str = "26.1213.1002518";

enum Event {
    OfferReady(String),
    ChannelOpen,
    Message(String),
    ChannelClosed,
}

fn event_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("evt_{nanos:x}")
}

fn build_pipeline(
    audio_out: &std::path::Path,
    snapshots: &std::path::Path,
    screen: Option<(i32, u32)>,
    (vw, vh): (u32, u32),
) -> Result<(gst::Pipeline, gst::Element)> {
    let encoder = std::env::var("SKYDIVE_PROBE_VENC").unwrap_or_else(|_| {
        // x264enc streams drew a PLI every second and no model turn;
        // NVENC is decoded fine.
        "video/x-raw,format=NV12 ! nvh264enc preset=low-latency-hq gop-size=60 bframes=0 zerolatency=true".into()
    });
    // A spoken request mixed over live silence, or silence alone.
    let audio = match std::env::var("SKYDIVE_PROBE_SPEECH") {
        Ok(wav) => format!(
            "audiotestsrc is-live=true wave=silence ! audio/x-raw,rate=48000,channels=2 ! mix. \
             filesrc location={wav} ! wavparse ! audioconvert ! audioresample \
               ! audio/x-raw,rate=48000,channels=2 ! queue ! mix. \
             audiomixer name=mix"
        ),
        Err(_) => "audiotestsrc is-live=true wave=silence".into(),
    };
    let fps = std::env::var("SKYDIVE_PROBE_FPS").unwrap_or_else(|_| "30".into());
    // pipewiresrc repeats the last frame (keepalive) so a still screen keeps
    // the encoder fed.
    let video = if let Some((fd, node)) = screen {
        format!(
            "pipewiresrc name=capture fd={fd} path={node} do-timestamp=true keepalive-time=100 \
               ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! videoscale \
               ! video/x-raw,width={vw},height={vh} ! videorate ! video/x-raw,framerate=30/1 \
               ! tee name=seen \
             seen. ! queue leaky=downstream ! videorate ! video/x-raw,framerate=1/2 ! videoconvert \
               ! pngenc ! multifilesink location={}/screen-%04d.png \
             seen. ! queue",
            snapshots.display()
        )
    } else {
        format!(
            "videotestsrc is-live=true pattern=ball ! video/x-raw,width={vw},height={vh},framerate={fps}/1"
        )
    };
    let abs_capture_time = crate::abs_capture_time::URI;
    let description = format!(
        "webrtcbin name=rtc bundle-policy=max-bundle \
         {audio} ! audioconvert ! audioresample \
           ! audio/x-raw,rate=48000,channels=2 ! opusenc ! rtpopuspay pt=111 \
           ! application/x-rtp,media=audio,encoding-name=OPUS,payload=111 ! rtc. \
         {video} \
           ! videoconvert ! {encoder} \
           ! video/x-h264,profile=constrained-baseline ! rtph264pay config-interval=-1 pt=102 aggregate-mode=zero-latency \
           ! application/x-rtp,media=video,encoding-name=H264,payload=102,clock-rate=90000,packetization-mode=(string)1,extmap-1=(string){abs_capture_time} \
           ! rtc."
    );
    let pipeline = gst::parse::launch(&description)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let rtc = pipeline.by_name("rtc").unwrap();
    if let Some(capture) = pipeline.by_name("capture") {
        crate::abs_capture_time::stamp_captures(&capture.static_pad("src").unwrap());
    }

    // Incoming voice: depayload and keep it as Ogg/Opus for listening later.
    let pipeline_weak = pipeline.downgrade();
    let audio_out = audio_out.to_path_buf();
    rtc.connect_pad_added(move |_, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        if pad.direction() != gst::PadDirection::Src {
            return;
        }
        let caps = pad
            .current_caps()
            .map(|c| c.to_string())
            .unwrap_or_default();
        eprintln!("probe: incoming stream {caps}");
        let sink = if caps.contains("OPUS") {
            let bin = gst::parse::bin_from_description(
                &format!(
                    "rtpopusdepay ! opusparse ! oggmux ! filesink location={}",
                    audio_out.display()
                ),
                true,
            )
            .unwrap();
            bin.upcast::<gst::Element>()
        } else {
            gst::ElementFactory::make("fakesink").build().unwrap()
        };
        pipeline.add(&sink).unwrap();
        sink.sync_state_with_parent().unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
    });

    Ok((pipeline, rtc))
}

pub fn run(options: Options) -> Result<()> {
    gst::init()?;
    crate::abs_capture_time::register()?;
    std::fs::create_dir_all(&options.out_dir)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let log_path = options.out_dir.join(format!("probe-{stamp}.jsonl"));
    let audio_path = options.out_dir.join(format!("probe-{stamp}-voice.ogg"));
    let mut log = File::create(&log_path)?;
    eprintln!("probe: log {}", log_path.display());

    let credentials = auth::credentials().context("getting ChatGPT credentials")?;
    eprintln!(
        "probe: signed in, account {}…",
        &credentials.account_id[..8]
    );

    // The portal session must outlive the pipeline.
    let desktop = if options.screen {
        let desktop = portal::open()?;
        eprintln!(
            "probe: portal shares node {} ({}x{})",
            desktop.node_id, desktop.size.0, desktop.size.1
        );
        Some(desktop)
    } else {
        None
    };
    let video = video_size(desktop.as_ref().map(|d| d.size).unwrap_or((1024, 640)));
    let screen = desktop
        .as_ref()
        .map(|d| (std::os::fd::AsRawFd::as_raw_fd(&d.pipewire_fd), d.node_id));
    // What the model saw, one frame every two seconds.
    let snapshots = options.out_dir.join(format!("probe-{stamp}-screen"));
    std::fs::create_dir_all(&snapshots)?;
    let (pipeline, rtc) = build_pipeline(&audio_path, &snapshots, screen, video)?;
    let (tx, rx) = mpsc::channel::<Event>();

    // webrtcbin hands out data channels only once it is at least READY.
    pipeline.set_state(gst::State::Ready)?;

    // Pre-negotiated, unlabeled data channel with id 0 (`dcid: 0` in the offer).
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
    {
        let tx1 = tx.clone();
        channel.connect_on_open(move |_| {
            let _ = tx1.send(Event::ChannelOpen);
        });
        let tx2 = tx.clone();
        channel.connect_on_message_string(move |_, text| {
            if let Some(text) = text {
                let _ = tx2.send(Event::Message(text.to_string()));
            }
        });
        let tx3 = tx.clone();
        channel.connect_on_close(move |_| {
            let _ = tx3.send(Event::ChannelClosed);
        });
    }

    // Offer once negotiation is needed; send it after ICE gathering completes
    // (no trickle: the server answers one HTTP request).
    {
        let tx = tx.clone();
        rtc.connect("on-negotiation-needed", false, move |values| {
            let rtc = values[0].get::<gst::Element>().unwrap();
            let rtc_inner = rtc.clone();
            let tx = tx.clone();
            let promise = gst::Promise::with_change_func(move |reply| {
                let offer = reply
                    .ok()
                    .flatten()
                    .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok());
                let Some(offer) = offer else {
                    eprintln!("probe: create-offer failed");
                    return;
                };
                rtc_inner
                    .emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
                let rtc_wait = rtc_inner.clone();
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        let state = rtc_wait
                            .property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state");
                        if state == gst_webrtc::WebRTCICEGatheringState::Complete {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let local = rtc_wait
                        .property::<Option<gst_webrtc::WebRTCSessionDescription>>(
                            "local-description",
                        )
                        .unwrap();
                    let _ = tx.send(Event::OfferReady(local.sdp().as_text().unwrap()));
                });
            });
            rtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
            None
        });
    }

    pipeline.set_state(gst::State::Playing)?;

    let (job_tx, report_rx) = if let (true, Some(desktop)) = (options.execute, &desktop) {
        let eis_fd = desktop.eis_fd.try_clone()?;
        let paster = desktop.paster();
        let (job_tx, job_rx) = mpsc::channel::<executor::Job>();
        let (report_tx, report_rx) = mpsc::channel::<executor::Report>();
        std::thread::spawn(move || {
            if let Err(err) = executor::run(
                eis_fd,
                paster,
                video,
                executor::Control::new(1800.0),
                job_rx,
                report_tx,
            ) {
                eprintln!("probe: executor stopped: {err:#}");
            }
        });
        (Some(job_tx), Some(report_rx))
    } else {
        (None, None)
    };

    // The screen goes one way: make the video transceiver send-only.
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

    let bus = pipeline.bus().unwrap();
    let started = Instant::now();
    let mut said = false;
    let mut opened_at: Option<Instant> = None;
    let mut closing = false;

    'session: loop {
        while let Some(message) = bus.pop() {
            if let gst::MessageView::Error(err) = message.view() {
                if closing {
                    // The server tears down SCTP right after session.closed.
                    break 'session;
                }
                bail!("pipeline error: {} ({:?})", err.error(), err.debug());
            }
        }
        let event = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => Some(event),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(err) => bail!("event channel: {err}"),
        };
        match event {
            Some(Event::OfferReady(sdp)) => {
                writeln!(log, "{}", json!({ "dir": "offer", "sdp": sdp }))?;
                let answer = signal(&credentials, &options.platform, video, &sdp, &mut log)?;
                let sdp = gst_sdp::SDPMessage::parse_buffer(answer.as_bytes())
                    .map_err(|_| anyhow!("answer is not valid SDP"))?;
                let answer = gst_webrtc::WebRTCSessionDescription::new(
                    gst_webrtc::WebRTCSDPType::Answer,
                    sdp,
                );
                rtc.emit_by_name::<()>("set-remote-description", &[&answer, &None::<gst::Promise>]);
                eprintln!("probe: answer applied after {:?}", started.elapsed());
            }
            Some(Event::ChannelOpen) => {
                opened_at = Some(Instant::now());
                eprintln!("probe: data channel open after {:?}", started.elapsed());
            }
            Some(Event::Message(text)) => {
                writeln!(
                    log,
                    "{}",
                    json!({ "dir": "in", "at_ms": started.elapsed().as_millis(), "msg": serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text.clone())) })
                )?;
                let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
                let kind = parsed["type"].as_str().unwrap_or("?");
                match kind {
                    "session.created" => {
                        eprintln!(
                            "probe: session.created platform={} keys={} hotkeys={}",
                            parsed["session"]["computer"]["platform"],
                            parsed["session"]["computer"]["keyboard"]["keys"],
                            parsed["session"]["computer"]["symbolic_hotkeys"]
                        );
                        if let (Some(say), false) = (&options.say, said) {
                            said = true;
                            let id = event_id();
                            let message = json!({
                                "type": "input.text.append",
                                "event_id": id,
                                "submission_id": id,
                                "source": "typed",
                                "text": say,
                            });
                            let _ = channel.send_string_full(Some(&message.to_string()));
                            writeln!(log, "{}", json!({ "dir": "out", "msg": message }))?;
                            eprintln!("probe: typed request sent");
                        }
                    }
                    "session.closed" => {
                        eprintln!("probe: <- session.closed");
                        closing = true;
                    }
                    "computer.commands" => {
                        for update in parsed["updates"].as_array().into_iter().flatten() {
                            let op = update["op"].as_str().unwrap_or("");
                            let command = &update["command"];
                            eprintln!(
                                "probe: <- {op} {}",
                                serde_json::to_string(if command.is_null() {
                                    update
                                } else {
                                    command
                                })?
                                .chars()
                                .take(200)
                                .collect::<String>()
                            );
                            if op != "ready" {
                                continue;
                            }
                            if command["type"] == "computer.hangup" {
                                closing = true;
                            }
                            if let Some(job_tx) = &job_tx {
                                let _ = job_tx.send(executor::Job {
                                    command_id: update["command_id"]
                                        .as_str()
                                        .unwrap_or("")
                                        .to_string(),
                                    command: command.clone(),
                                });
                            }
                        }
                    }
                    other => eprintln!(
                        "probe: <- {other} {}",
                        text.chars().take(300).collect::<String>()
                    ),
                }
            }
            Some(Event::ChannelClosed) => {
                eprintln!("probe: data channel closed");
                break;
            }
            None => {}
        }

        if let Some(report_rx) = &report_rx {
            while let Ok(report) = report_rx.try_recv() {
                let message = json!({
                    "type": "computer.command.results",
                    "event_id": event_id(),
                    "results": [report.to_result()],
                    "held_modifiers": report.held_modifiers,
                });
                let _ = channel.send_string_full(Some(&message.to_string()));
                writeln!(log, "{}", json!({ "dir": "out", "msg": message }))?;
            }
        }

        let elapsed_open = opened_at.map(|t| t.elapsed()).unwrap_or_default();
        if !closing && opened_at.is_some() && elapsed_open > options.duration {
            dump_stats(&rtc);
            closing = true;
            let message = json!({ "type": "session.close", "event_id": event_id() });
            let _ = channel.send_string_full(Some(&message.to_string()));
            writeln!(log, "{}", json!({ "dir": "out", "msg": message }))?;
            eprintln!("probe: session.close sent");
        }
        if closing && elapsed_open > options.duration + Duration::from_secs(3) {
            break;
        }
        if opened_at.is_none() && started.elapsed() > Duration::from_secs(20) {
            bail!("data channel did not open within 20 s");
        }
    }

    pipeline.send_event(gst::event::Eos::new());
    std::thread::sleep(Duration::from_millis(300));
    pipeline.set_state(gst::State::Null)?;
    drop(desktop);
    eprintln!("probe: voice {}", audio_path.display());
    Ok(())
}

/// Print what actually flowed: RTP counters and the ICE pair.
fn dump_stats(rtc: &gst::Element) {
    let (tx, rx) = mpsc::channel();
    let promise = gst::Promise::with_change_func(move |reply| {
        if let Ok(Some(stats)) = reply {
            let _ = tx.send(stats.to_owned());
        }
    });
    rtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    let Ok(stats) = rx.recv_timeout(Duration::from_secs(2)) else {
        return;
    };
    for (_, value) in stats.iter() {
        let Ok(entry) = value.get::<gst::Structure>() else {
            continue;
        };
        let kind = entry.name().to_string();
        if !(kind.contains("rtp") || kind.contains("candidate-pair") || kind.contains("transport"))
        {
            continue;
        }
        let pick = |field: &str| entry.value(field).ok().map(|v| format!("{field}={v:?}"));
        let fields: Vec<String> = [
            "kind",
            "media-type",
            "ssrc",
            "packets-sent",
            "bytes-sent",
            "packets-received",
            "bytes-received",
            "frames-encoded",
            "pli-count",
            "fir-count",
            "nack-count",
            "state",
        ]
        .iter()
        .filter_map(|f| pick(f))
        .collect();
        eprintln!("probe: stats {kind}: {}", fields.join(" "));
    }
}

/// POST the offer to `realtime/sd` and return the SDP answer.
fn signal(
    credentials: &auth::Credentials,
    platform: &str,
    (vw, vh): (u32, u32),
    offer: &str,
    log: &mut File,
) -> Result<String> {
    let body = json!({
        "session": {
            "type": "skydive",
            "context": format!("Screen {vw}×{vh}.\nDefault save folder: \"~/Documents/Skydive\""),
            "frame_telemetry": true,
            "input": [],
            "computer": {
                "platform": platform,
                "reasoning_effort": "xhigh",
                "inspect": false,
                "timing": { "sleep_mode": "relative", "client_action_freshness": true, "client_monotonic": true },
                "command_extensions": ["hangup"],
            },
        },
        "transport": { "type": "webrtc", "sdp": offer, "dcid": 0 },
    });
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let response = client
        .post(SIGNALING_URL)
        .bearer_auth(&credentials.access_token)
        .header("ChatGPT-Account-ID", &credentials.account_id)
        .header("OAI-Client-Version", CLIENT_VERSION)
        .header("User-Agent", "Skydive/1.0 (Linux) SkydiveEvents/1")
        .json(&body)
        .send()
        .context("POST realtime/sd")?;
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let text = response.text()?;
    writeln!(
        log,
        "{}",
        json!({ "dir": "answer", "status": status.as_u16(), "content_type": content_type, "body": text })
    )?;
    eprintln!(
        "probe: realtime/sd -> {status} ({content_type}, {} bytes)",
        text.len()
    );
    if !status.is_success() {
        bail!(
            "realtime/sd rejected the offer: {status}: {}",
            &text[..text.len().min(600)]
        );
    }
    if content_type.contains("json") {
        let value: Value = serde_json::from_str(&text)?;
        let sdp = value["sdp"]
            .as_str()
            .or_else(|| value["transport"]["sdp"].as_str())
            .or_else(|| value["answer"]["sdp"].as_str())
            .ok_or_else(|| {
                anyhow!(
                    "JSON answer without sdp; keys: {:?}",
                    value.as_object().map(|o| o.keys().collect::<Vec<_>>())
                )
            })?;
        Ok(sdp.to_string())
    } else {
        Ok(text)
    }
}
