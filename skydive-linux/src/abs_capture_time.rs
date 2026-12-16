//! The libwebrtc `abs-capture-time` RTP header extension: every video
//! packet carries the NTP time its frame was captured. The server ties the
//! model's commands to it (`input_video_capture_ntp_ms`), so it knows which
//! frame a command was based on.
//!
//! GStreamer has no element for it; this one is registered at startup and
//! found by URI when the caps after the payloader name it.

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_rtp as gst_rtp;
use gstreamer_rtp::subclass::prelude::*;

use crate::clock::{self, NTP_UNIX_OFFSET_S};

pub use crate::clock::{ntp_ms_of_unix_ms, unix_ms_of_ntp_ms};

pub const URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";

/// Caps of the reference timestamp that carries the capture time (Unix
/// epoch) from the capture source to the payloader; encoders copy the meta.
fn unix_caps() -> &'static gst::Caps {
    static CAPS: std::sync::LazyLock<gst::Caps> =
        std::sync::LazyLock::new(|| gst::Caps::new_empty_simple("timestamp/x-unix"));
    &CAPS
}

/// The same moment on the session clock (`clock::Seconds`), for the SEI.
fn monotonic_caps() -> &'static gst::Caps {
    static CAPS: std::sync::LazyLock<gst::Caps> =
        std::sync::LazyLock::new(|| gst::Caps::new_empty_simple("timestamp/x-skydive-session"));
    &CAPS
}

/// Stamp every buffer leaving `pad` with the wall time it left, and the
/// session clock's. Timestamps downstream cannot be used: video encoders
/// shift PTS by 1000 hours.
pub fn stamp_captures(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::BUFFER, |_, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_mut() {
            let buffer = buffer.make_mut();
            stamp(buffer, clock::unix_ns_now());
            stamp_session(buffer, session_us_now());
        }
        gst::PadProbeReturn::Ok
    });
}

/// The session clock now, in microseconds.
pub fn session_us_now() -> u64 {
    (clock::Seconds::now().0 * 1e6) as u64
}

fn replace(buffer: &mut gst::BufferRef, caps: &gst::Caps, time: u64) {
    buffer.foreach_meta_mut(|mut meta| {
        let ours = meta
            .downcast_ref::<gst::ReferenceTimestampMeta>()
            .is_some_and(|meta| meta.reference().is_subset(caps));
        std::ops::ControlFlow::Continue(if ours {
            gst::buffer::BufferMetaForeachAction::Remove
        } else {
            gst::buffer::BufferMetaForeachAction::Keep
        })
    });
    gst::ReferenceTimestampMeta::add(
        buffer,
        caps,
        gst::ClockTime::from_nseconds(time),
        gst::ClockTime::NONE,
    );
}

/// Say that a frame was captured at this wall time (Unix, ns).
pub fn stamp(buffer: &mut gst::BufferRef, unix_ns: u64) {
    replace(buffer, unix_caps(), unix_ns);
}

/// Say that a frame was captured at this point of the session clock (µs).
pub fn stamp_session(buffer: &mut gst::BufferRef, session_us: u64) {
    replace(buffer, monotonic_caps(), session_us);
}

fn read(buffer: &gst::BufferRef, caps: &gst::Caps) -> Option<u64> {
    buffer
        .iter_meta::<gst::ReferenceTimestampMeta>()
        .find(|meta| meta.reference().is_subset(caps))
        .map(|meta| meta.timestamp().nseconds())
}

/// When a frame was captured (Unix, ns), as `stamp` said.
pub fn captured_at(buffer: &gst::BufferRef) -> Option<u64> {
    read(buffer, unix_caps())
}

/// When a frame was captured on the session clock (µs).
pub fn captured_session_us(buffer: &gst::BufferRef) -> Option<u64> {
    read(buffer, monotonic_caps())
}

/// NTP 64-bit time (seconds since 1900 << 32 | fraction) of a Unix time
/// in ns.
pub fn ntp64(unix_ns: u64) -> u64 {
    let secs = unix_ns / 1_000_000_000 + NTP_UNIX_OFFSET_S;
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

        /// Nothing is read: the helper only sends.
        fn read(
            &self,
            _flags: gst_rtp::RTPHeaderExtensionFlags,
            _input: &[u8],
            _output: &mut gst::BufferRef,
        ) -> Result<(), gst::LoggableError> {
            Ok(())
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
        assert_eq!(super::ntp64(0), super::NTP_UNIX_OFFSET_S << 32);
        assert_eq!(super::ntp64(500_000_000) & 0xffff_ffff, 1 << 31);
    }
}
