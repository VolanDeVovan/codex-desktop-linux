//! How the connection to the model is doing, for the debug panel: what
//! goes up and down and how fast, who is speaking, and how long the model
//! takes to answer.
//!
//! Fed by the session with the pipeline's counters, the two sound levels
//! and the data channel's messages; it keeps no state of the session's
//! own.

use std::time::{Duration, Instant};

use super::media::Counters;

/// A sound level (0 to 1, -50 dB to -10 dB) above which someone speaks.
const SPEAKING: f32 = 0.4;
/// How long a level stays under that before the speech counts as over.
const PAUSE: Duration = Duration::from_millis(900);
/// Below this many pictures a second the model sees the screen late.
const SLOW_FRAMES: f32 = 10.0;
/// After this long without a message from the server, the line is marked.
const QUIET_SERVER: Duration = Duration::from_secs(15);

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
    video: (u32, u32),
    messages_in: u64,
    messages_out: u64,
    last_in: Option<Instant>,
    you: Voice,
    model: Voice,
    /// The user finished a request at this moment and nothing has come of
    /// it yet.
    waiting: Option<Instant>,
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

impl Link {
    pub fn new(video: (u32, u32)) -> Self {
        Self {
            video,
            ..Self::default()
        }
    }

    pub fn video(&mut self, video: (u32, u32)) {
        self.video = video;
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

    /// A typed request went out.
    pub fn asked(&mut self, now: Instant) {
        self.waiting = Some(now);
    }

    /// The model answered, by a command or by voice: how long after the
    /// request, if one was waiting.
    pub fn answered(&mut self, now: Instant) -> Option<Duration> {
        self.waiting.take().map(|asked| now.duration_since(asked))
    }

    /// The pipeline's counters came: the panel's lines, from what changed
    /// since the last ones.
    pub fn counters(&mut self, counters: Counters, now: Instant) -> Vec<LinkLine> {
        let (seconds, delta) = match &self.last {
            Some((at, last)) => (
                now.duration_since(*at).as_secs_f32(),
                Counters {
                    frames: counters.frames.saturating_sub(last.frames),
                    audio_sent: counters.audio_sent.saturating_sub(last.audio_sent),
                    video_sent: counters.video_sent.saturating_sub(last.video_sent),
                    audio_received: counters.audio_received.saturating_sub(last.audio_received),
                    connection: String::new(),
                },
            ),
            None => (0.0, Counters::default()),
        };
        let first = self.last.is_none();
        self.last = Some((now, counters.clone()));
        let fps = delta.frames as f32 / seconds.max(0.001);
        let capture = match self.capture {
            Some((w, h)) => format!("{w}×{h} → {}×{}", self.video.0, self.video.1),
            None => "no picture yet".into(),
        };
        let quiet = self.last_in.map(|at| now.duration_since(at));
        let mut lines = vec![
            LinkLine {
                text: format!("connection {}", counters.connection),
                warn: counters.connection != "connected",
            },
            LinkLine {
                text: if first {
                    format!("screen {capture}")
                } else {
                    format!("screen {capture} · {fps:.0} fps")
                },
                warn: !first && fps < SLOW_FRAMES,
            },
        ];
        if !first {
            lines.push(LinkLine {
                text: format!(
                    "up: video {:.0} kb/s · audio {:.0} kb/s · mic {}",
                    kbps(delta.video_sent, seconds),
                    kbps(delta.audio_sent, seconds),
                    decibels(self.you.take_peak()),
                ),
                warn: delta.video_sent == 0,
            });
            lines.push(LinkLine {
                text: format!(
                    "down: model voice {:.0} kb/s, {}",
                    kbps(delta.audio_received, seconds),
                    decibels(self.model.take_peak()),
                ),
                warn: false,
            });
        }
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

    fn counters(frames: u64, video: u64, audio: u64, received: u64) -> Counters {
        Counters {
            frames,
            audio_sent: audio,
            video_sent: video,
            audio_received: received,
            connection: "connected".into(),
        }
    }

    #[test]
    fn speech_begins_loud_and_ends_after_a_pause() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut link = Link::new((1024, 576));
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
    fn the_lines_show_rates_and_mark_what_explains_a_silent_model() {
        let t0 = Instant::now();
        let mut link = Link::new((1024, 576));
        link.capture(Some((3840, 2160)));
        let first = link.counters(counters(0, 0, 0, 0), t0);
        assert_eq!(first[1].text, "screen 3840×2160 → 1024×576");
        assert!(first.last().unwrap().warn, "nothing received yet");
        link.received(t0);
        link.you(0.5, t0);
        let lines = link.counters(counters(5, 100_000, 4_000, 0), t0 + Duration::from_secs(1));
        assert_eq!(lines[1].text, "screen 3840×2160 → 1024×576 · 5 fps");
        assert!(lines[1].warn);
        assert_eq!(
            lines[2].text,
            "up: video 800 kb/s · audio 32 kb/s · mic −30 dB"
        );
        assert_eq!(lines[3].text, "down: model voice 0 kb/s, < −50 dB");
        assert_eq!(lines[4].text, "data: 0 sent · 1 received · last 1 s ago");
        assert!(!lines[4].warn);
    }
}
