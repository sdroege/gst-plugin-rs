// GStreamer RTP SVQ3 Depayloader
//
// Copyright (C) 2026 Edward Hervey <edward@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-rtpsv3vdepay2
 * @see_also: rtpsv3vpay2, rtpsv3vdepay
 *
 * Depayloads SVQ3 (Sorenson Video 3) video from RTP packets. The payload
 * format has no registered RFC; it is the de facto format implemented by
 * FFmpeg and `rtpsv3vdepay`, first described on the MultimediaWiki page
 * "Sorenson Video 3".
 *
 * Every RTP payload starts with a two-byte payload header. The `C` flag
 * marks a configuration payload carrying the SEQH codec configuration
 * record; the `S` and `E` flags mark the first and last payload of a
 * picture. A picture is complete on the `E` flag or the RTP marker bit.
 * A picture with a missing packet is dropped whole: SVQ3 offers no
 * resynchronisation point inside a picture, so a truncated picture is
 * never delivered to the decoder.
 *
 * The codec configuration arrives either in-band (configuration payloads,
 * accepted at any time and applied to all pictures that follow) or
 * out-of-band through the `sprop-seqh` SDP parameter; nothing can be
 * decoded without one, and picture data received before any configuration
 * is dropped.
 *
 * Output buffers carry the `GST_BUFFER_FLAG_DELTA_UNIT` buffer flag on
 * inter (P and B) pictures, and never on intra pictures or on pictures
 * whose type cannot be read from their first slice.
 *
 * ## Example pipeline
 *
 * |[
 * gst-launch-1.0 udpsrc2 caps='application/x-rtp,media=video,clock-rate=90000,encoding-name=X-SV3V-ES' ! rtpjitterbuffer ! rtpsv3vdepay2 ! decodebin3 ! autovideosink
 * ]| This will depayload an incoming RTP SVQ3 stream. You can use the
 * #rtpsv3vpay2 element to create such an RTP stream.
 *
 * Since: plugins-rs-0.16.0
 */
use atomic_refcell::AtomicRefCell;
use std::sync::LazyLock;

use gst::{glib, subclass::prelude::*};

use crate::basedepay::{PacketToBufferRelation, RtpBaseDepay2Ext, RtpBaseDepay2Impl};
use crate::svq3::bitstream::{
    self, CONFIG_FLAG, END_FLAG, PAYLOAD_HEADER_LEN, PictureType, START_FLAG, flags_are_valid,
    picture_type,
};

/// SVQ3 bounds picture size nowhere; this cap only bounds reassembly
/// memory against a hostile sender. Recorded streams go up to 704x576,
/// whose dense intra pictures must not be cut off.
pub(crate) const MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;

/// Encoding names of the de facto payload format.
const ENCODING_NAMES: [&str; 4] = [
    "X-SV3V-ES",
    "X-SORENSON-VIDEO",
    "X-SORENSONVIDEO",
    "X-SorensonVideo",
];

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpsv3vdepay2",
        gst::DebugColorFlags::empty(),
        Some("RTP SVQ3 Depayloader"),
    )
});

#[derive(Default)]
pub struct RtpSv3VDepay {
    state: AtomicRefCell<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for RtpSv3VDepay {
    const NAME: &'static str = "GstRtpSv3VDepay2";
    type Type = super::RtpSv3VDepay;
    type ParentType = crate::basedepay::RtpBaseDepay2;
}

impl ObjectImpl for RtpSv3VDepay {}

impl GstObjectImpl for RtpSv3VDepay {}

impl ElementImpl for RtpSv3VDepay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP SVQ3 Depayloader",
                "Codec/Depayloader/Network/RTP",
                "Extract SVQ3 (Sorenson Video 3) video from RTP packets",
                "Edward Hervey <edward@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_caps = gst::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("clock-rate", 90_000i32)
                .field("encoding-name", gst::List::new(ENCODING_NAMES))
                .build();
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &sink_caps,
            )
            .unwrap();

            // width/height and codec_data are derived from the SEQH
            // configuration and only appear once it has been received.
            let src_caps = gst::Caps::builder("video/x-svq")
                .field("svqversion", 3i32)
                .field("width", gst::IntRange::new(1i32, i32::MAX))
                .field("height", gst::IntRange::new(1i32, i32::MAX))
                .build();
            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &src_caps,
            )
            .unwrap();

            vec![src_pad_template, sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

/// The active codec configuration: the SEQH record it was built from,
/// the record wrapped in the atom layout the decoder expects, plus the
/// picture dimensions.
#[derive(Debug)]
struct Config {
    record: Vec<u8>,
    codec_data: gst::Buffer,
    width: u16,
    height: u16,
}

/// Picture under reassembly. Membership is by RTP timestamp: all packets
/// of one picture carry the same one.
#[derive(Debug)]
struct PendingPicture {
    /// Sequence number of the `S` packet, the start of the run.
    start_ext_seqnum: u64,
    ext_timestamp: u64,
    /// Sequence number the next packet of this picture must have: the
    /// packets of a picture form a contiguous run of sequence numbers.
    next_expected_seqnum: u64,
    data: Vec<u8>,
}

impl PendingPicture {
    /// Let a configuration packet with `ext_seqnum` pass through the run
    /// without breaking it: only the packet that would otherwise have
    /// been next qualifies.
    fn accept_interleaved_config(&mut self, ext_seqnum: u64) {
        if ext_seqnum == self.next_expected_seqnum {
            self.next_expected_seqnum += 1;
        }
    }
}

#[derive(Default)]
struct State {
    config: Option<Config>,
    pending: Option<PendingPicture>,
}

fn src_caps_for(config: &Config) -> gst::Caps {
    gst::Caps::builder("video/x-svq")
        .field("svqversion", 3i32)
        .field("width", config.width as i32)
        .field("height", config.height as i32)
        .field("codec_data", &config.codec_data)
        .build()
}

impl RtpBaseDepay2Impl for RtpSv3VDepay {
    const ALLOWED_META_TAGS: &'static [&'static str] = &["video"];

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        *self.state.borrow_mut() = State::default();
        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        *self.state.borrow_mut() = State::default();
        Ok(())
    }

    fn drain(&self) -> Result<gst::FlowSuccess, gst::FlowError> {
        // Incomplete pictures are dropped: a truncated picture is not a
        // decodable picture.
        self.state.borrow_mut().pending = None;

        Ok(gst::FlowSuccess::Ok)
    }

    fn flush(&self) {
        // The configuration describes the session, not the packet stream in
        // flight: only reassembly is dropped. The base class reports an
        // SSRC change through the same discontinuity path as a packet gap
        // or a seek, and the format (SPEC.md §3) keeps the configuration across a
        // gap but resets it on an SSRC change; without a distinct signal,
        // keeping it is the only reachable behavior.
        self.state.borrow_mut().pending = None;
    }

    fn set_sink_caps(&self, caps: &gst::Caps) -> bool {
        let s = caps.structure(0).unwrap();

        // An out-of-band SEQH record (SDP `sprop-seqh`) activates the
        // configuration before any packet arrives. In-band configuration
        // payloads remain accepted afterwards, as at any other time.
        let record = match s.get_optional::<&str>("sprop-seqh") {
            Ok(Some(record)) => record,
            Ok(None) => return true,
            Err(err) => {
                gst::error!(CAT, imp = self, "Invalid sprop-seqh caps field: {err}");
                return false;
            }
        };

        let record = match data_encoding::BASE64.decode(record.as_bytes()) {
            Ok(record) => record,
            Err(err) => {
                gst::error!(CAT, imp = self, "Invalid sprop-seqh parameter: {err}");
                return false;
            }
        };

        match self.activate_config(&record) {
            Ok(()) => true,
            Err(err) => {
                gst::error!(CAT, imp = self, "Invalid sprop-seqh record: {err}");
                false
            }
        }
    }

    fn handle_packet(
        &self,
        packet: &crate::basedepay::Packet,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let payload = packet.payload();
        if payload.len() <= PAYLOAD_HEADER_LEN {
            gst::warning!(
                CAT,
                imp = self,
                "Dropping packet with payload too small for header and one data byte"
            );
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }

        let byte0 = payload[0];
        if !flags_are_valid(byte0) {
            gst::warning!(
                CAT,
                imp = self,
                "Dropping packet with C and S/E both set in payload header"
            );
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }
        let data = &payload[PAYLOAD_HEADER_LEN..];

        if byte0 & CONFIG_FLAG != 0 {
            if let Err(err) = self.activate_config(data) {
                gst::warning!(
                    CAT,
                    imp = self,
                    "Dropping invalid configuration payload: {err}"
                );
                self.obj().drop_packet(packet);
            } else {
                // A configuration payload carries no media and never
                // advances the playout timeline. It does consume a
                // sequence number: one interleaved in a picture's run
                // must not drop the picture.
                let mut state = self.state.borrow_mut();
                if let Some(pending) = state.pending.as_mut() {
                    pending.accept_interleaved_config(packet.ext_seqnum());
                }
            }
            return Ok(gst::FlowSuccess::Ok);
        }

        let mut state = self.state.borrow_mut();

        if packet.discont() {
            gst::debug!(
                CAT,
                imp = self,
                "Discontinuity, dropping incomplete picture"
            );
            state.pending = None;
        }

        if state.config.is_none() {
            gst::warning!(
                CAT,
                imp = self,
                "Picture data before any codec configuration, dropping packet"
            );
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }

        // A new `S` while one picture is still open means its completion
        // marker will never arrive — lost on the wire or never sent — so
        // the pending picture can only be dropped.
        if byte0 & START_FLAG != 0 {
            if let Some(pending) = state.pending.take() {
                gst::warning!(
                    CAT,
                    imp = self,
                    "New picture started before completion of the pending one, dropping incomplete picture"
                );
                // Release the abandoned picture's queued packets and flag
                // the discontinuity. The range stops before this packet:
                // the `S` opens the new picture and must stay queued.
                self.obj()
                    .drop_packets(pending.start_ext_seqnum..packet.ext_seqnum());
            }
            state.pending = Some(PendingPicture {
                start_ext_seqnum: packet.ext_seqnum(),
                ext_timestamp: packet.ext_timestamp(),
                next_expected_seqnum: packet.ext_seqnum(),
                data: Vec::new(),
            });
        }

        let Some(pending) = state.pending.as_mut() else {
            gst::debug!(CAT, imp = self, "No picture start yet, dropping packet");
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        };

        // Packets of one picture carry the same RTP timestamp: a change
        // means the pending picture ended without completion.
        if pending.ext_timestamp != packet.ext_timestamp() {
            gst::warning!(
                CAT,
                imp = self,
                "RTP timestamp changed before picture completion, dropping incomplete picture"
            );
            state.pending = None;
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }

        // The packets of a picture form a contiguous run of sequence
        // numbers. A gap also arrives as `discont` from the base class; the
        // explicit run check keeps picture integrity independent of it.
        let expected_seqnum = pending.next_expected_seqnum;
        if packet.ext_seqnum() != expected_seqnum {
            gst::warning!(
                CAT,
                imp = self,
                "Non-contiguous packet run (expected {expected_seqnum}, got {}), dropping incomplete picture",
                packet.ext_seqnum()
            );
            state.pending = None;
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }

        if pending.data.len() + data.len() > MAX_FRAME_SIZE {
            gst::warning!(
                CAT,
                imp = self,
                "Too big (> {MAX_FRAME_SIZE} bytes) reassembled picture, dropping."
            );
            state.pending = None;
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }

        pending.next_expected_seqnum += 1;
        pending.data.extend_from_slice(data);

        // The picture is complete on the `E` flag or the marker bit:
        // senders of the de facto format set one or the other, so a
        // receiver accepts either indication.
        if byte0 & END_FLAG == 0 && !packet.marker_bit() {
            return Ok(gst::FlowSuccess::Ok);
        }

        let pending = state
            .pending
            .take()
            .expect("pending picture was accepted above");

        // DELTA_UNIT on inter pictures. B pictures count too: they are
        // never references (SPEC.md §4), so in decode-order delivery
        // their references have all been pushed before them.
        let is_delta = matches!(
            picture_type(&pending.data),
            Some(PictureType::Predicted) | Some(PictureType::Bidirectional)
        );

        let mut buffer = gst::Buffer::from_mut_slice(pending.data);
        if is_delta {
            buffer
                .get_mut()
                .unwrap()
                .set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        self.obj().queue_buffer(
            PacketToBufferRelation::Seqnums(pending.start_ext_seqnum..=packet.ext_seqnum()),
            buffer,
        )
    }
}

impl RtpSv3VDepay {
    /// Parse a SEQH record and make it the active configuration, updating
    /// the src caps. Configuration changes mid-session are legal and take
    /// effect for all pictures that follow.
    fn activate_config(&self, record: &[u8]) -> Result<(), bitstream::SeqhError> {
        let (width, height) = bitstream::dimensions(record)?;

        // Senders MAY repeat configuration payloads; an identical record
        // is not a reconfiguration.
        if self
            .state
            .borrow()
            .config
            .as_ref()
            .is_some_and(|config| config.record == record)
        {
            return Ok(());
        }

        let config = Config {
            record: record.to_vec(),
            codec_data: bitstream::codec_data(record),
            width,
            height,
        };

        gst::debug!(CAT, imp = self, "New configuration: {width}x{height}");

        let mut state = self.state.borrow_mut();
        let caps = src_caps_for(&config);
        state.config = Some(config);
        drop(state);

        // The base class does not re-push identical caps.
        self.obj().set_src_caps(&caps);

        Ok(())
    }
}
