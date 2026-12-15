//! The libwebrtc `abs-capture-time` RTP header extension: every video
//! packet carries the NTP time its frame was captured. The server ties the
//! model's commands to it (`input_video_capture_ntp_ms`), so it knows which
//! frame a command was based on.
//!
//! GStreamer has no element for it; this one is registered at startup and
//! found by URI when the caps after the payloader name it.

use std::time::{SystemTime, UNIX_EPOCH};

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_rtp as gst_rtp;
use gstreamer_rtp::subclass::prelude::*;

pub const URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";

/// Seconds between the NTP epoch (1900) and the Unix epoch.
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// Caps of the reference timestamp that carries the capture time (Unix
/// epoch) from the capture source to the payloader; encoders copy the meta.
fn unix_caps() -> &'static gst::Caps {
    static CAPS: std::sync::LazyLock<gst::Caps> =
        std::sync::LazyLock::new(|| gst::Caps::new_empty_simple("timestamp/x-unix"));
    &CAPS
}

/// Stamp every buffer leaving `pad` with the wall time it left. Timestamps
/// downstream cannot be used: video encoders shift PTS by 1000 hours.
pub fn stamp_captures(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::BUFFER, |_, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_mut() {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64;
            stamp(buffer.make_mut(), now);
        }
        gst::PadProbeReturn::Ok
    });
}

/// Say that a frame was captured at this wall time (Unix, ns).
pub fn stamp(buffer: &mut gst::BufferRef, unix_ns: u64) {
    while let Some(meta) = buffer.meta_mut::<gst::ReferenceTimestampMeta>() {
        if meta.remove().is_err() {
            break;
        }
    }
    gst::ReferenceTimestampMeta::add(
        buffer,
        unix_caps(),
        gst::ClockTime::from_nseconds(unix_ns),
        gst::ClockTime::NONE,
    );
}

/// When a frame was captured (Unix, ns), as `stamp` said.
pub fn captured_at(buffer: &gst::BufferRef) -> Option<u64> {
    buffer
        .iter_meta::<gst::ReferenceTimestampMeta>()
        .find(|meta| meta.reference().is_subset(unix_caps()))
        .map(|meta| meta.timestamp().nseconds())
}

/// The Unix time (ms) of an NTP time in ms, as the server gives the
/// capture time of the frame a command was based on
/// (`input_video_capture_ntp_ms`).
pub fn unix_ms_of_ntp_ms(ntp_ms: u64) -> u64 {
    ntp_ms.saturating_sub(NTP_UNIX_OFFSET * 1000)
}

/// The NTP time (ms) of a Unix time in ms, as telemetry gives it.
pub fn ntp_ms_of_unix_ms(unix_ms: u64) -> u64 {
    unix_ms + NTP_UNIX_OFFSET * 1000
}

fn ntp64(unix_ns: u64) -> u64 {
    let secs = unix_ns / 1_000_000_000 + NTP_UNIX_OFFSET;
    let frac = ((unix_ns % 1_000_000_000) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct AbsCaptureTime;

    #[glib::object_subclass]
    impl ObjectSubclass for AbsCaptureTime {
        const NAME: &'static str = "SkydiveRtpHdrExtAbsCaptureTime";
        type Type = super::AbsCaptureTime;
        type ParentType = gst_rtp::RTPHeaderExtension;
    }

    impl ObjectImpl for AbsCaptureTime {}
    impl GstObjectImpl for AbsCaptureTime {}

    impl ElementImpl for AbsCaptureTime {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: std::sync::LazyLock<gst::subclass::ElementMetadata> =
                std::sync::LazyLock::new(|| {
                    gst::subclass::ElementMetadata::new(
                        "Absolute capture time RTP header extension",
                        gst_rtp::RTP_HDREXT_ELEMENT_CLASS,
                        "Writes the NTP capture time of each frame",
                        "codex-skydive-linux",
                    )
                });
            Some(&*METADATA)
        }
    }

    impl RTPHeaderExtensionImpl for AbsCaptureTime {
        const URI: &'static str = super::URI;

        fn supported_flags(&self) -> gst_rtp::RTPHeaderExtensionFlags {
            gst_rtp::RTPHeaderExtensionFlags::ONE_BYTE | gst_rtp::RTPHeaderExtensionFlags::TWO_BYTE
        }

        fn max_size(&self, _input: &gst::BufferRef) -> usize {
            8
        }

        fn write(
            &self,
            input: &gst::BufferRef,
            _flags: gst_rtp::RTPHeaderExtensionFlags,
            _output: &gst::BufferRef,
            data: &mut [u8],
        ) -> Result<usize, gst::LoggableError> {
            let Some(unix_ns) = captured_at(input) else {
                return Ok(0);
            };
            data[..8].copy_from_slice(&ntp64(unix_ns).to_be_bytes());
            Ok(8)
        }
    }
}

glib::wrapper! {
    pub struct AbsCaptureTime(ObjectSubclass<imp::AbsCaptureTime>)
        @extends gst_rtp::RTPHeaderExtension, gst::Element, gst::Object;
}

/// Make the extension findable by URI for payloaders.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(
        None,
        "skydiveabscapturetime",
        gst::Rank::MARGINAL,
        AbsCaptureTime::static_type(),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn ntp64_of_unix_epoch() {
        assert_eq!(super::ntp64(0), super::NTP_UNIX_OFFSET << 32);
        assert_eq!(super::ntp64(500_000_000) & 0xffff_ffff, 1 << 31);
    }
}
