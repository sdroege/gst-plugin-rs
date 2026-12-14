// GStreamer RTP LDAC Payloader
//
// Copyright (C) 2026 François Laignel <francois@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-rtpldacpay2
 * @see_also: rtpldacpay
 *
 * Payload LDAC encoded audio into RTP packets.
 *
 * LDAC does not have a public specification and concerns itself only with bluetooth transmission.
 * Due to the unavailability of a specification, we consider the encoding-name as X-GST-LDAC.
 *
 * The best reference is [libldac](https://android.googlesource.com/platform/external/libldac/)
 * and the A2DP LDAC implementation in Android's bluetooth stack
 * [Fluoride](https://android.googlesource.com/platform/system/bt/+/refs/heads/main%5E/stack/a2dp/a2dp_vendor_ldac_encoder.cc).
 *
 * Each input buffer must contain exactly the number of whole LDAC frames implied by the `eqmid` and
 * `channels` fields of the sink caps (one 660 byte A2DP packet unit, as emitted by the LDAC encoder)
 * Buffers of any other size are rejected. Split frames are not supported: each RTP packet carries
 * only whole LDAC frames.
 *
 * ## Example pipeline
 * |[
 * gst-launch-1.0 -v audiotestsrc ! ldacenc ! rtpldacpay2 ! avdtpsink
 * ]| This example pipeline will payload LDAC encoded audio.
 *
 * Since: plugins-rs-0.16.0
 */
use atomic_refcell::AtomicRefCell;

use gst::{glib, subclass::prelude::*};

use std::sync::LazyLock;

use crate::basepay::{RtpBasePay2Ext, RtpBasePay2Impl};

/// MTU size required for LDAC A2DP streaming
const LDAC_MTU_REQUIRED: u32 = 679;

#[derive(Debug, Default)]
pub struct RtpLdacPay {
    state: AtomicRefCell<State>,
}

#[derive(Debug)]
struct State {
    frame_count: u8,
    frame_len: usize,
    discont_pending: bool,
}

impl Default for State {
    fn default() -> Self {
        State {
            frame_count: 0,
            frame_len: 0,
            discont_pending: true,
        }
    }
}

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpldacpay2",
        gst::DebugColorFlags::empty(),
        Some("RTP LDAC Payloader"),
    )
});

#[glib::object_subclass]
impl ObjectSubclass for RtpLdacPay {
    const NAME: &'static str = "GstRtpLdacPay2";
    type Type = super::RtpLdacPay;
    type ParentType = crate::basepay::RtpBasePay2;
}

impl ObjectImpl for RtpLdacPay {}

impl GstObjectImpl for RtpLdacPay {}

impl ElementImpl for RtpLdacPay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP LDAC Payloader",
                "Codec/Payloader/Network/RTP",
                "Payload LDAC encoded audio into RTP packets",
                "François Laignel <francois@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<[gst::PadTemplate; 2]> = LazyLock::new(|| {
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::builder("audio/x-ldac")
                    .field("channels", gst::List::new([1i32, 2]))
                    .field("eqmid", gst::List::new([0i32, 1, 2]))
                    .field("rate", gst::List::new([44_100i32, 48_000, 88_200, 96_000]))
                    .build(),
            )
            .unwrap();

            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::builder("application/x-rtp")
                    .field("media", "audio")
                    .field(
                        "clock-rate",
                        gst::List::new([44_100i32, 48_000, 88_200, 96_000]),
                    )
                    .field("encoding-name", "X-GST-LDAC")
                    .build(),
            )
            .unwrap();

            [src_pad_template, sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl RtpBasePay2Impl for RtpLdacPay {
    const ALLOWED_META_TAGS: &[&str] = &["audio"];

    // The only use case is LDAC A2DP streaming, which requires packets of
    // at most 679 bytes, so default to the required MTU instead of the base
    // class default.
    const DEFAULT_MTU: u32 = LDAC_MTU_REQUIRED;

    fn set_sink_caps(&self, caps: &gst::Caps) -> bool {
        let s = caps.structure(0).unwrap();

        // The mtu property is mutable while streaming and this check only runs
        // when the sink caps are (re)negotiated, so lowering mtu below
        // LDAC_MTU_REQUIRED mid-stream is not re-checked.
        // The implication is limited: this payloader never splits buffers to
        // fit the MTU (one input buffer = one packet), so a too small mtu only
        // results in packets bigger than the configured MTU, for which
        // queue_packet() logs a warning.
        let mtu = self.obj().mtu();
        if mtu < LDAC_MTU_REQUIRED {
            gst::element_imp_error!(
                self,
                gst::LibraryError::Settings,
                ("Invalid MTU, should be at least {LDAC_MTU_REQUIRED}"),
                [
                    "Configured MTU {mtu} is smaller than the {LDAC_MTU_REQUIRED} required for LDAC A2DP streaming"
                ]
            );
            return false;
        }

        let rate = s.get::<i32>("rate").expect("enforced by pad template");

        let channels = s.get::<i32>("channels").expect("enforced by pad template");
        let Some(channels) = Channels::from_caps(channels) else {
            gst::error!(
                CAT,
                imp = self,
                "Invalid channels {channels} in caps {caps:?}"
            );
            return false;
        };

        let eqmid = s.get::<i32>("eqmid").expect("enforced by pad template");
        let Some(eqmid) = Eqmid::from_caps_field(eqmid) else {
            gst::error!(CAT, imp = self, "Invalid eqmid {eqmid} in caps {caps:?}");
            return false;
        };

        let frame_count = eqmid.num_frames(channels);
        let frame_len = eqmid.frame_len(channels);

        gst::debug!(
            CAT,
            imp = self,
            "Setting sink {caps:?}: rate {rate}, {channels:?}, {eqmid:?}, {frame_count} frames of {frame_len} bytes per packet"
        );

        let src_caps = gst::Caps::builder("application/x-rtp")
            .field("media", "audio")
            .field("encoding-name", "X-GST-LDAC")
            .field("clock-rate", rate)
            .build();

        self.obj().set_src_caps(&src_caps);

        let mut state = self.state.borrow_mut();
        state.frame_count = frame_count;
        state.frame_len = frame_len;

        true
    }

    fn handle_buffer(
        &self,
        buffer: &gst::Buffer,
        id: u64,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let map = buffer.map_readable().map_err(|_| {
            gst::error!(CAT, imp = self, "Can't map buffer readable");
            gst::FlowError::Error
        })?;

        let mut state = self.state.borrow_mut();

        // The frame count written into the packet header is derived from the caps
        // (eqmid/channels) and never from the buffer content, so a buffer not holding
        // exactly `frame_count` whole LDAC frames would be emitted with a wrong header and
        // misparsed by consumers, which trust the header frame count to split the payload
        // into frames. LDAC frames are fixed-size (there is no per-frame header to parse),
        // so this is detectable from the buffer length alone, without decoding anything:
        // refuse such buffers instead of emitting mislabeled packets.
        // Note: this check is not performed by the C implementation
        let expected_size = state.frame_count as usize * state.frame_len;
        if map.size() != expected_size {
            let msg = format!(
                "Input buffer is {} bytes but negotiated caps imply {} frames of {} bytes (expected {expected_size}) per packet",
                map.size(),
                state.frame_count,
                state.frame_len,
            );
            gst::error!(CAT, "{msg}");
            gst::element_imp_error!(
                self,
                gst::StreamError::Format,
                ("Invalid LDAC packet unit size"),
                ["{msg}"]
            );

            return Err(gst::FlowError::Error);
        }

        // The 3 upper fragment bits (F) are always left at 0: only whole LDAC frames
        // are payloaded and a frame is never split across packets, so each packet holds
        // NF = frame_count complete frames (ref A2DP v13, 4.3.4).
        // Only the 4-bit NF is set here.
        debug_assert!(state.frame_count <= 0x0f);
        let header = [state.frame_count & 0x0f];

        let marker = std::mem::replace(&mut state.discont_pending, false)
            || buffer.flags().contains(gst::BufferFlags::DISCONT);
        drop(state);

        gst::debug!(CAT, imp = self, "Pushing {} bytes", map.size());

        self.obj().queue_packet(
            id.into(),
            rtp_types::RtpPacketBuilder::new()
                .payload(header.as_slice())
                .payload(map.as_slice())
                .marker_bit(marker),
        )
    }

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        *self.state.borrow_mut() = State::default();

        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        *self.state.borrow_mut() = State::default();

        Ok(())
    }

    fn flush(&self) {
        self.state.borrow_mut().discont_pending = true;
    }
}

/// LDAC encode quality mode index (`eqmid`), as found in the sink caps
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Eqmid {
    /// High Quality
    Hq,
    /// Standard Quality
    Sq,
    /// Mobile use Quality
    Mq,
}

impl Eqmid {
    pub(crate) fn from_caps_field(eqmid: i32) -> Option<Self> {
        match eqmid {
            0 => Some(Self::Hq),
            1 => Some(Self::Sq),
            2 => Some(Self::Mq),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn into_caps_field(self) -> i32 {
        match self {
            Self::Hq => 0,
            Self::Sq => 1,
            Self::Mq => 2,
        }
    }

    /// Returns the number of LDAC frames per packet
    ///
    /// A2DP v13 section 4.3.4.
    pub(crate) fn num_frames(self, channels: Channels) -> u8 {
        let frames = match self {
            Self::Hq => 4,
            Self::Sq => 6,
            Self::Mq => 12,
        };

        (frames / channels.count()) as u8
    }

    /// Returns the length in bytes of a single LDAC frame
    pub(crate) fn frame_len(self, channels: Channels) -> usize {
        let len = match self {
            Self::Hq => 165,
            Self::Sq => 110,
            Self::Mq => 55,
        };

        len * channels.count()
    }
}

/// Number of audio channels
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Channels {
    Mono,
    Stereo,
}

impl Channels {
    pub(crate) fn from_caps(channels: i32) -> Option<Self> {
        match channels {
            1 => Some(Self::Mono),
            2 => Some(Self::Stereo),
            _ => None,
        }
    }

    pub(crate) fn count(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LDAC_PACKET_SIZE: usize = 660;

    #[test]
    fn eqmid_channels() {
        // Parsing from caps values
        assert_eq!(Eqmid::from_caps_field(0), Some(Eqmid::Hq));
        assert_eq!(Eqmid::from_caps_field(1), Some(Eqmid::Sq));
        assert_eq!(Eqmid::from_caps_field(2), Some(Eqmid::Mq));
        assert_eq!(Eqmid::from_caps_field(3), None);
        assert_eq!(Eqmid::from_caps_field(-1), None);

        assert_eq!(Channels::from_caps(1), Some(Channels::Mono));
        assert_eq!(Channels::from_caps(2), Some(Channels::Stereo));
        assert_eq!(Channels::from_caps(0), None);
        assert_eq!(Channels::from_caps(3), None);

        // Number of frames per packet
        assert_eq!(Eqmid::Hq.num_frames(Channels::Mono), 4);
        assert_eq!(Eqmid::Hq.num_frames(Channels::Stereo), 2);
        assert_eq!(Eqmid::Sq.num_frames(Channels::Mono), 6);
        assert_eq!(Eqmid::Sq.num_frames(Channels::Stereo), 3);
        assert_eq!(Eqmid::Mq.num_frames(Channels::Mono), 12);
        assert_eq!(Eqmid::Mq.num_frames(Channels::Stereo), 6);

        // Size of a single frame in bytes
        assert_eq!(Eqmid::Hq.frame_len(Channels::Mono), 165);
        assert_eq!(Eqmid::Hq.frame_len(Channels::Stereo), 330);
        assert_eq!(Eqmid::Sq.frame_len(Channels::Mono), 110);
        assert_eq!(Eqmid::Sq.frame_len(Channels::Stereo), 220);
        assert_eq!(Eqmid::Mq.frame_len(Channels::Mono), 55);
        assert_eq!(Eqmid::Mq.frame_len(Channels::Stereo), 110);

        // A packet unit is always 660 bytes: num_frames * frame_len
        for eqmid in [Eqmid::Hq, Eqmid::Sq, Eqmid::Mq] {
            for channels in [Channels::Mono, Channels::Stereo] {
                assert_eq!(
                    eqmid.num_frames(channels) as usize * eqmid.frame_len(channels),
                    LDAC_PACKET_SIZE
                );
            }
        }
    }
}
