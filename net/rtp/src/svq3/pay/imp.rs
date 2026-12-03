// GStreamer RTP SVQ3 Payloader
//
// Copyright (C) 2026 Edward Hervey <edward@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-rtpsv3vpay2
 * @see_also: rtpsv3vdepay2, rtpsv3vdepay
 *
 * Payloads SVQ3 (Sorenson Video 3) video into RTP packets. The payload
 * format has no registered RFC; it is the de facto format implemented by
 * FFmpeg and `rtpsv3vdepay`, first described on the MultimediaWiki page
 * "Sorenson Video 3".
 *
 * Each input buffer must contain exactly one coded picture, as produced by
 * a demuxer. The picture is sent as a contiguous run of RTP packets with
 * the same timestamp: the first has the `S` payload-header flag set and
 * each packet that ends the picture has `E` and the RTP marker bit.
 * Fragment boundaries fall at arbitrary byte offsets: SVQ3 pictures are
 * opaque byte ranges to the transport.
 *
 * The SEQH codec configuration must be known to the receiver before the
 * first picture. It is read from the input caps and transmitted in-band as
 * a configuration payload before the first picture, and again whenever it
 * changes (a resolution change). Repeated transmission before keyframes,
 * as some de facto senders do, is not implemented: late-joining receivers
 * need the record from the session description instead.
 *
 * ## Example pipeline
 *
 * |[
 * gst-launch-1.0 filesrc location=video.mov ! qtdemux ! rtpsv3vpay2 ! udpsink2 host=192.168.1.1 port=5000
 * ]| Streams the SVQ3 video track of a QuickTime file. The demuxer provides
 * the SEQH configuration through the `seqh` caps field; the
 * #rtpsv3vdepay2 element receives the stream.
 *
 * Since: plugins-rs-0.16.0
 */
use atomic_refcell::AtomicRefCell;
use gst::glib;
use gst::subclass::prelude::*;
use std::sync::LazyLock;

use crate::basepay::{RtpBasePay2Ext, RtpBasePay2Impl};
use crate::svq3::bitstream::{self, CONFIG_FLAG, END_FLAG, PAYLOAD_HEADER_LEN, START_FLAG};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpsv3vpay2",
        gst::DebugColorFlags::empty(),
        Some("RTP SVQ3 Payloader"),
    )
});

#[derive(Default)]
struct State {
    /// RTP payload of the configuration packet (header + SEQH record),
    /// built from each negotiation. Taken when queued before the first
    /// picture that follows it, so a reconfiguration re-arms it.
    config_packet: Option<Vec<u8>>,
}

#[derive(Default)]
pub struct RtpSv3VPay {
    state: AtomicRefCell<State>,
}

impl RtpSv3VPay {
    fn reset(&self) {
        *self.state.borrow_mut() = State::default();
    }
}

#[glib::object_subclass]
impl ObjectSubclass for RtpSv3VPay {
    const NAME: &'static str = "GstRtpSv3VPay2";
    type Type = super::RtpSv3VPay;
    type ParentType = crate::basepay::RtpBasePay2;
}

impl ObjectImpl for RtpSv3VPay {}

impl GstObjectImpl for RtpSv3VPay {}

impl ElementImpl for RtpSv3VPay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP SVQ3 Payloader",
                "Codec/Payloader/Network/RTP",
                "Payload SVQ3 (Sorenson Video 3) video into RTP packets",
                "Edward Hervey <edward@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_caps = gst::Caps::builder("video/x-svq")
                .field("svqversion", 3i32)
                .field("width", gst::IntRange::new(1i32, i32::MAX))
                .field("height", gst::IntRange::new(1i32, i32::MAX))
                .build();
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &sink_caps,
            )
            .unwrap();

            let src_caps = gst::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("encoding-name", "X-SV3V-ES")
                .field("clock-rate", 90_000i32)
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

impl RtpBasePay2Impl for RtpSv3VPay {
    const ALLOWED_META_TAGS: &'static [&'static str] = &["video"];

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        self.reset();
        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        self.reset();
        Ok(())
    }

    fn set_sink_caps(&self, caps: &gst::Caps) -> bool {
        // The codec configuration must be part of the input caps: the
        // demuxer provides it in the `seqh` field, RTP consumers in
        // `codec_data`. A resolution change renegotiates, which re-arms
        // the transmission of the new record. The sink pad template
        // carries no other stream variants to reflect: the output caps
        // are constant.
        let s = caps.structure(0).unwrap();
        let record = match extract_record(s) {
            Ok(record) => record,
            Err(err) => {
                gst::error!(
                    CAT,
                    imp = self,
                    "Input caps without usable codec configuration: {err}"
                );
                return false;
            }
        };
        if let Err(err) = bitstream::dimensions(&record) {
            gst::error!(
                CAT,
                imp = self,
                "Input caps with invalid codec configuration: {err}"
            );
            return false;
        }

        let mut config_packet = Vec::with_capacity(record.len() + PAYLOAD_HEADER_LEN);
        config_packet.extend_from_slice(&[CONFIG_FLAG, 0]);
        config_packet.extend_from_slice(&record);

        self.state.borrow_mut().config_packet = Some(config_packet);

        let src_caps = gst::Caps::builder("application/x-rtp")
            .field("media", "video")
            .field("encoding-name", "X-SV3V-ES")
            .field("clock-rate", 90_000i32)
            .build();

        gst::debug!(CAT, imp = self, "Negotiated src caps: {src_caps:?}");
        self.obj().set_src_caps(&src_caps);

        true
    }

    fn handle_buffer(
        &self,
        buffer: &gst::Buffer,
        id: u64,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let map = buffer.map_readable().map_err(|_| {
            gst::element_imp_error!(
                self,
                gst::ResourceError::Read,
                ["Failed to map buffer readable"]
            );

            gst::FlowError::Error
        })?;
        let data = map.as_slice();

        if data.is_empty() {
            gst::warning!(CAT, imp = self, "Dropping empty picture buffer");
            self.obj().drop_buffers(id..=id);
            return Ok(gst::FlowSuccess::Ok);
        }

        let max_payload_size = (self.obj().max_payload_size() as usize)
            .checked_sub(PAYLOAD_HEADER_LEN)
            .filter(|size| *size > 0)
            .ok_or_else(|| {
                gst::element_imp_error!(
                    self,
                    gst::LibraryError::Settings,
                    ["max payload size too small for the payload header"]
                );
                gst::FlowError::Error
            })?;

        let mut state = self.state.borrow_mut();

        // Send the configuration before the first picture (and before the
        // first picture of each reconfiguration); the packets of a picture
        // then form one contiguous run of sequence numbers on either side
        // of it.
        if let Some(packet) = state.config_packet.take() {
            gst::debug!(
                CAT,
                imp = self,
                "Queueing configuration payload of {} bytes",
                packet.len() - PAYLOAD_HEADER_LEN
            );
            self.obj().queue_packet(
                id.into(),
                rtp_types::RtpPacketBuilder::new().payload(&packet),
            )?;
        }

        let fragments = data.len().div_ceil(max_payload_size);
        for (index, chunk) in data.chunks(max_payload_size).enumerate() {
            let last = index + 1 == fragments;
            let mut header = [0u8; PAYLOAD_HEADER_LEN];
            if index == 0 {
                header[0] |= START_FLAG;
            }
            if last {
                header[0] |= END_FLAG;
            }

            gst::trace!(
                CAT,
                imp = self,
                "Queueing packet {}/{}, {} bytes of picture data, flags {:#04x}",
                index + 1,
                fragments,
                chunk.len(),
                header[0],
            );

            self.obj().queue_packet(
                id.into(),
                rtp_types::RtpPacketBuilder::new()
                    .marker_bit(last)
                    .payload(&header[..])
                    .payload(chunk),
            )?;
        }

        Ok(gst::FlowSuccess::Ok)
    }
}

/// Extract the SEQH record from negotiated caps. The demuxer field `seqh`
/// carries the bare record; `codec_data`, as produced by RTP consumers, is
/// a container of extension atoms searched for the `"SEQH"` atom
/// (`"SEQH"` + big-endian 32-bit length + record).
fn extract_record(structure: &gst::StructureRef) -> Result<Vec<u8>, &'static str> {
    if let Some(record) = structure
        .get_optional::<gst::Buffer>("seqh")
        .map_err(|_| "seqh field is not a buffer")?
    {
        let map = record.map_readable().map_err(|_| "failed to map seqh")?;
        return Ok(map.as_slice().to_vec());
    }

    if let Some(codec_data) = structure
        .get_optional::<gst::Buffer>("codec_data")
        .map_err(|_| "codec_data field is not a buffer")?
    {
        let map = codec_data
            .map_readable()
            .map_err(|_| "failed to map codec_data")?;
        let record = find_seqh(map.as_slice()).ok_or("no SEQH atom in codec_data")?;
        return Ok(record.to_vec());
    }

    Err("caps carry neither a seqh nor a codec_data field")
}

/// The record of the first well-formed `"SEQH"` atom (magic plus a length
/// that fits the remaining data) inside `data`.
fn find_seqh(data: &[u8]) -> Option<&[u8]> {
    data.windows(8).enumerate().find_map(|(offset, header)| {
        if header[..4] != *b"SEQH" {
            return None;
        }
        let len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
        data.get(offset + 8..offset + 8 + len)
    })
}
