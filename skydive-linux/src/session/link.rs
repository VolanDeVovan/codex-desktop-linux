//! How the connection to the model is doing, for the debug panel: what
//! goes up and down and how fast, who is speaking, and how long the model
//! takes to answer.
//!
//! Fed by the session with the pipeline's counters, the two sound levels
//! and the data channel's messages; it keeps no state of the session's
//! own.

use std::time::{Duration, Instant};

use super::media::{Counters, Equipment};
use crate::desktop::outputs::Picture;

/// A sound level (0 to 1, -50 dB to -10 dB) above which someone speaks.
const SPEAKING: f32 = 0.4;
/// How long a level stays under that before the speech counts as over.
const PAUSE: Duration = Duration::from_millis(900);
/// After this long without a message from the server, the line is marked.
const QUIET_SERVER: Duration = Duration::from_secs(15);
/// A share of video packets lost that the bitrate is cut for.
const LOSSY: f64 = 0.05;
/// A command based on a picture older than this was planned on a stale
/// screen (macOS reports 0.6 to 1 s from capture to a command).
const LATE_COMMAND: Duration = Duration::from_secs(3);

/// Someone began or stopped speaking.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Speech {
    Began,
    /// It lasted this long.
    Ended(Duration),
}

/// When someone speaks, by their sound level.
#[derive(Debug, Default)]
struct Voice {
    /// Since when, and when it was last loud.
    speaking: Option<(Instant, Instant)>,
    /// The loudest since the counters were last read.
    peak: f32,
}

impl Voice {
    fn level(&mut self, level: f32, now: Instant) -> Option<Speech> {
        self.peak = self.peak.max(level);
        match (&mut self.speaking, level >= SPEAKING) {
            (Some((_, loud)), true) => {
                *loud = now;
                None
            }
            (None, true) => {
                self.speaking = Some((now, now));
                Some(Speech::Began)
            }
            (Some((since, loud)), false) if now.duration_since(*loud) >= PAUSE => {
                let lasted = loud.duration_since(*since);
                self.speaking = None;
                Some(Speech::Ended(lasted))
            }
            _ => None,
        }
    }

    fn speaking(&self) -> bool {
        self.speaking.is_some()
    }

    fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }
}

/// One line of the panel's connection block; `warn` marks a figure that
/// explains a slow or silent model.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkLine {
    pub text: String,
    pub warn: bool,
}

#[derive(Debug, Default)]
pub struct Link {
    last: Option<(Instant, Counters)>,
    /// The size of the stream's pictures, before they are scaled down.
    capture: Option<(u32, u32)>,
    picture: Option<Picture>,
    equipment: Option<Equipment>,
    /// The microphone is let through to the model.
    listening: bool,
    messages_in: u64,
    messages_out: u64,
    last_in: Option<Instant>,
    you: Voice,
    model: Voice,
    /// The user finished a request at this moment and nothing has come of
    /// it yet.
    waiting: Option<Instant>,
    /// How long after its picture the last command came.
    command_lag: Option<Duration>,
}

fn decibels(level: f32) -> String {
    if level <= 0.0 {
        "< −50 dB".into()
    } else {
        format!("{:.0} dB", level * 40.0 - 50.0).replace('-', "−")
    }
}

fn kbps(bytes: u64, seconds: f32) -> f32 {
    bytes as f32 * 8.0 / 1000.0 / seconds.max(0.001)
}

fn per_second(count: u64, seconds: f32) -> f32 {
    count as f32 / seconds.max(0.001)
}

impl Link {
    pub fn picture(&mut self, picture: Picture) {
        self.picture = Some(picture);
    }

    pub fn equipment(&mut self, equipment: Equipment) {
        self.equipment = Some(equipment);
    }

    pub fn listening(&mut self, on: bool) {
        self.listening = on;
    }

    pub fn capture(&mut self, size: Option<(u32, u32)>) {
        self.capture = size;
    }

    pub fn sent(&mut self) {
        self.messages_out += 1;
    }

    pub fn received(&mut self, now: Instant) {
        self.messages_in += 1;
        self.last_in = Some(now);
    }

    /// The microphone's level. A request that ends is one the model now
    /// has to answer.
    pub fn you(&mut self, level: f32, now: Instant) -> Option<Speech> {
        let speech = self.you.level(level, now);
        if let Some(Speech::Ended(_)) = speech {
            self.waiting = Some(now);
        }
        speech
    }

    pub fn model(&mut self, level: f32, now: Instant) -> Option<Speech> {
        self.model.level(level, now)
    }

    /// The model's voice is playing.
    pub fn model_speaking(&self) -> bool {
        self.model.speaking()
    }

    /// A typed request went out.
    pub fn asked(&mut self, now: Instant) {
        self.waiting = Some(now);
    }

    /// Since when a request has waited for the model, if one does.
    pub fn waiting(&self) -> Option<Instant> {
        self.waiting
    }

    /// The model answered, by a command or by voice: how long after the
    /// request, if one was waiting.
    pub fn answered(&mut self, now: Instant) -> Option<Duration> {
        self.waiting.take().map(|asked| now.duration_since(asked))
    }

    /// A command came this long after the frame it was based on was
    /// captured.
    pub fn command_lag(&mut self, lag: Duration) {
        self.command_lag = Some(lag);
    }

    /// The pipeline's counters came: the panel's lines, from what changed
    /// since the last ones.
    pub fn counters(&mut self, counters: Counters, now: Instant) -> Vec<LinkLine> {
        let (seconds, delta) = match &self.last {
            Some((at, last)) => (
                now.duration_since(*at).as_secs_f32(),
                Counters {
                    frames: counters.frames.saturating_sub(last.frames),
                    frames_sent: counters.frames_sent.saturating_sub(last.frames_sent),
                    audio_sent: counters.audio_sent.saturating_sub(last.audio_sent),
                    video_sent: counters.video_sent.saturating_sub(last.video_sent),
                    audio_received: counters.audio_received.saturating_sub(last.audio_received),
                    ..Counters::default()
                },
            ),
            None => (0.0, Counters::default()),
        };
        let first = self.last.is_none();
        self.last = Some((now, counters.clone()));
        let mut lines = vec![LinkLine {
            text: format!(
                "connection {}{}{}",
                counters.connection,
                counters
                    .rtt_ms
                    .map_or(String::new(), |rtt| format!(" · rtt {rtt} ms")),
                counters.loss.map_or(String::new(), |loss| format!(
                    " · loss {:.1} %",
                    loss * 100.0
                )),
            ),
            warn: counters.connection != "connected" || counters.loss.is_some_and(|l| l > LOSSY),
        }];
        let capture = match (self.capture, self.picture) {
            (Some((w, h)), Some(picture)) if picture.offset != (0, 0) => format!(
                "{w}×{h} → {}×{} in {}×{}",
                picture.content.0,
                picture.content.1,
                crate::desktop::outputs::PICTURE.0,
                crate::desktop::outputs::PICTURE.1
            ),
            (Some((w, h)), Some(picture)) => {
                format!("{w}×{h} → {}×{}", picture.content.0, picture.content.1)
            }
            _ => "no picture yet".into(),
        };
        let by = self.equipment.map_or(String::new(), |e| {
            format!(" ({}, {})", e.scaler.name(), e.encoder.element())
        });
        lines.push(LinkLine {
            text: if first {
                format!("screen {capture}{by}")
            } else {
                format!(
                    "screen {capture}{by} · {:.0} captured · {:.0} sent /s",
                    per_second(delta.frames, seconds),
                    per_second(delta.frames_sent, seconds),
                )
            },
            // Frames that come and do not go: the encoder cannot keep up.
            warn: !first && delta.frames > 0 && delta.frames_sent == 0,
        });
        if !first {
            lines.push(LinkLine {
                text: format!(
                    "video {:.0} kb/s, target {} · keyframes {} (asked {}) · resent {}",
                    kbps(delta.video_sent, seconds),
                    counters.target_kbps,
                    counters.keyframes,
                    counters.keyframe_requests,
                    counters.nacks,
                ),
                warn: delta.video_sent == 0,
            });
            let echo = match self.equipment {
                Some(e) if e.echo_cancel => " · echo cancel on",
                Some(e) if e.microphone => " · no echo cancel",
                _ => "",
            };
            let you = self.you.take_peak();
            lines.push(LinkLine {
                text: match self.equipment {
                    Some(e) if !e.microphone => "no microphone (no sound server)".to_string(),
                    _ if !self.listening => format!("mic off{echo}"),
                    _ => format!("mic {}{echo}", decibels(you)),
                },
                warn: false,
            });
            lines.push(LinkLine {
                text: format!(
                    "audio up {:.0} kb/s · model voice {:.0} kb/s, {}",
                    kbps(delta.audio_sent, seconds),
                    kbps(delta.audio_received, seconds),
                    decibels(self.model.take_peak()),
                ),
                warn: false,
            });
        }
        if let Some(lag) = self.command_lag {
            lines.push(LinkLine {
                text: format!("last command {:.1} s after its picture", lag.as_secs_f32()),
                warn: lag > LATE_COMMAND,
            });
        }
        let quiet = self.last_in.map(|at| now.duration_since(at));
        lines.push(LinkLine {
            text: format!(
                "data: {} sent · {} received · last {}",
                self.messages_out,
                self.messages_in,
                match quiet {
                    Some(quiet) => format!("{:.0} s ago", quiet.as_secs_f32()),
                    None => "never".into(),
                }
            ),
            warn: quiet.is_none_or(|quiet| quiet > QUIET_SERVER),
        });
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Scaler;
    use crate::session::media::Encoder;

    fn counters(frames: u64, sent: u64, video: u64, audio: u64, received: u64) -> Counters {
        Counters {
            frames,
            frames_sent: sent,
            keyframes: 2,
            audio_sent: audio,
            video_sent: video,
            audio_received: received,
            keyframe_requests: 1,
            nacks: 3,
            video_packets: 0,
            video_lost: 0,
            rtt_ms: Some(42),
            loss: Some(0.0),
            target_kbps: 2000,
            connection: "connected".into(),
        }
    }

    #[test]
    fn speech_begins_loud_and_ends_after_a_pause() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut link = Link::default();
        assert_eq!(link.you(0.1, at(0)), None);
        assert_eq!(link.you(0.6, at(100)), Some(Speech::Began));
        assert_eq!(link.you(0.7, at(1100)), None);
        // A short pause is part of the speech.
        assert_eq!(link.you(0.1, at(1500)), None);
        assert_eq!(
            link.you(0.1, at(2100)),
            Some(Speech::Ended(Duration::from_millis(1000)))
        );
        assert_eq!(link.answered(at(5100)), Some(Duration::from_millis(3000)));
        assert_eq!(link.answered(at(6000)), None);
    }

    #[test]
    fn the_lines_show_what_is_sent_and_mark_what_explains_a_silent_model() {
        let t0 = Instant::now();
        let mut link = Link::default();
        link.picture(Picture::of((3840, 2160)));
        link.equipment(Equipment {
            encoder: Encoder::Nvidia,
            scaler: Scaler::Gpu,
            microphone: true,
            echo_cancel: true,
        });
        link.capture(Some((3840, 2160)));
        let first = link.counters(counters(0, 0, 0, 0, 0), t0);
        assert_eq!(
            first[1].text,
            "screen 3840×2160 → 1024×576 in 1024×640 (GPU, nvh264enc)"
        );
        assert!(first.last().unwrap().warn, "nothing received yet");
        link.received(t0);
        link.you(0.5, t0);
        let lines = link.counters(
            counters(30, 5, 100_000, 4_000, 0),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(
            lines[0].text,
            "connection connected · rtt 42 ms · loss 0.0 %"
        );
        assert_eq!(
            lines[1].text,
            "screen 3840×2160 → 1024×576 in 1024×640 (GPU, nvh264enc) · 30 captured · 5 sent /s"
        );
        assert!(!lines[1].warn, "a still screen sends little");
        assert_eq!(
            lines[2].text,
            "video 800 kb/s, target 2000 · keyframes 2 (asked 1) · resent 3"
        );
        // The microphone is muted until the user speaks to Skydive.
        assert_eq!(lines[3].text, "mic off · echo cancel on");
        assert_eq!(
            lines[4].text,
            "audio up 32 kb/s · model voice 0 kb/s, < −50 dB"
        );
        assert_eq!(lines[5].text, "data: 0 sent · 1 received · last 1 s ago");
        assert!(!lines[5].warn);
        link.listening(true);
        link.you(0.5, t0);
        link.command_lag(Duration::from_millis(4200));
        let lines = link.counters(
            counters(31, 5, 100_000, 4_000, 0),
            t0 + Duration::from_secs(2),
        );
        assert_eq!(lines[3].text, "mic −30 dB · echo cancel on");
        assert!(lines[1].warn, "a frame came and none went");
        assert_eq!(lines[5].text, "last command 4.2 s after its picture");
        assert!(lines[5].warn);
    }
}
