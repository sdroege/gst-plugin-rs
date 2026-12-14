// GStreamer RTP Speex Depayloader
//
// Copyright (C) 2026 François Laignel <francois@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-rtpspeexdepay2
 * @see_also: rtpspeexpay2, rtpspeexdepay, rtpspeexpay, speexenc, speexdec
 *
 * Depayloads an RTP Speex audio stream into a Speex audio stream as per [RFC 5574][rfc-5574].
 *
 * The RTP payload has no payload-specific header (RFC 5574 sections 3.2 to 3.5): the payload
 * of each packet, containing one or more Speex frames, is passed through verbatim as a
 * single output buffer. A packet may contain multiple frames (RFC 5574 section 3.5) and all
 * of them are kept in that single buffer. Detecting the 20 ms frame boundaries is left to
 * the decoder (RFC 5574 sections 3.5 and 6), so no buffer duration is set here (unlike the
 * C `rtpspeexdepay`, which sets a fixed 20 ms duration that is only correct for single-frame
 * packets). The marker bit marks the first packet sent after a silence period and results
 * in a `RESYNC` flag on the corresponding output buffer (RFC 5574 section 3.1).
 *
 * The output caps are `audio/x-speex` with `rate` and `channels` taken from the sink caps
 * (`clock-rate` and `encoding-params`). As Speex stream headers are not transported in RTP,
 * a synthetic identification header and comment header are generated from the sink caps and
 * provided both in the `streamheader` field of the output caps and as `HEADER` buffers, so
 * that `speexdec` can be used downstream.
 *
 * RFC 5574 mandates a sampling rate of 8, 16 or 32 kHz and mono audio only. This element is
 * lenient about what it accepts (unlike `rtpspeexpay2`, which is strict about what it produces):
 * In order to handle payloads produced by `rtpspeexpay`, `clock-rate`s are accepted in range
 * [6000, 48000] and any channel count, and a warning is emitted for streams that are not compliant
 * with RFC 5574.
 *
 * ## Example pipeline
 *
 * |[
 * gst-launch-1.0 udpsrc2 caps='application/x-rtp,media=audio,clock-rate=8000,encoding-name=SPEEX,payload=96' ! rtprecv ! rtpspeexdepay2 ! speexdec ! audioconvert ! audioresample ! autoaudiosink
 * ]| This will depayload an incoming RTP Speex audio stream and decode and play it.
 * You can use the `rtpspeexpay2` element with `speexenc` to create such an RTP stream.
 *
 * [rfc-5574]: https://www.rfc-editor.org/rfc/rfc5574.html
 *
 * Since: plugins-rs-0.16.0
 */
use gst::{glib, subclass::prelude::*};

use std::sync::LazyLock;

use crate::basedepay::{Packet, PacketToBufferRelation, RtpBaseDepay2Ext, RtpBaseDepay2Impl};

#[derive(Default)]
pub struct RtpSpeexDepay;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpspeexdepay2",
        gst::DebugColorFlags::empty(),
        Some("RTP Speex Depayloader"),
    )
});

#[glib::object_subclass]
impl ObjectSubclass for RtpSpeexDepay {
    const NAME: &'static str = "GstRtpSpeexDepay2";
    type Type = super::RtpSpeexDepay;
    type ParentType = crate::basedepay::RtpBaseDepay2;
}

impl ObjectImpl for RtpSpeexDepay {}

impl GstObjectImpl for RtpSpeexDepay {}

impl ElementImpl for RtpSpeexDepay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP Speex Depayloader",
                "Codec/Depayloader/Network/RTP",
                "Depayload an RTP Speex audio stream from RTP packets (RFC 5574)",
                "François Laignel <francois@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<[gst::PadTemplate; 2]> = LazyLock::new(|| {
            // Lenient on purpose: any clock-rate that senders (e.g. the C rtpspeexpay)
            // may emit is accepted, non RFC 5574 compliant streams are warned about in
            // set_sink_caps().
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::builder("application/x-rtp")
                    .field("media", "audio")
                    .field("encoding-name", "SPEEX")
                    .field("clock-rate", gst::IntRange::new(6_000i32, 48_000))
                    .build(),
            )
            .unwrap();

            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::new_empty_simple("audio/x-speex"),
            )
            .unwrap();

            [src_pad_template, sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl RtpBaseDepay2Impl for RtpSpeexDepay {
    const ALLOWED_META_TAGS: &'static [&str] = &["audio"];

    fn set_sink_caps(&self, caps: &gst::Caps) -> bool {
        let s = caps.structure(0).unwrap();

        let Some(clock_rate) = s.get::<i32>("clock-rate").ok().filter(|&r| r > 0) else {
            gst::error!(
                CAT,
                imp = self,
                "Sink caps without valid clock-rate: {caps:?}"
            );
            return false;
        };

        let channels = s
            .get::<&str>("encoding-params")
            .ok()
            .and_then(|p| p.trim().parse::<i32>().ok())
            .filter(|&c| c > 0)
            .unwrap_or(1);

        // RFC 5574 section 3.3: the sampling rate MUST be 8000, 16000 or 32000 Hz,
        // and section 1: only mono audio is defined. We are lenient about what we accept,
        // but warn about non-compliant streams.
        if !crate::speex::RFC_5574_RATES.contains(&clock_rate) {
            gst::warning!(
                CAT,
                imp = self,
                "clock-rate {clock_rate} is not one of the sampling rates mandated by \
                 RFC 5574 (8000, 16000 or 32000 Hz), depayloading anyway"
            );
        }
        if channels != 1 {
            gst::warning!(
                CAT,
                imp = self,
                "encoding-params {channels} is not 1: RFC 5574 defines mono audio only, \
                 depayloading anyway"
            );
        }

        let headers = speex_stream_headers(clock_rate, channels);

        let src_caps = gst::Caps::builder("audio/x-speex")
            .field("streamheader", gst::Array::new(&headers))
            .build();

        self.obj().set_src_caps(&src_caps);

        // Speex stream headers are not transported in RTP (RFC 5574 section 3.3), send the
        // synthetic ones out-of-band before the first payload buffer.
        for hdr in headers {
            if let Err(err) = self
                .obj()
                .queue_buffer(PacketToBufferRelation::OutOfBand, hdr)
            {
                gst::warning!(CAT, imp = self, "Failed to queue header buffer: {err:?}");
                return false;
            }
        }

        true
    }

    // RFC 5574 sections 3.2 to 3.5: no payload-specific header, the payload of a packet is
    // one or more Speex frames and is passed through verbatim as a single output buffer.
    // Frames are never fragmented across packets, and their boundaries are in-band, so the
    // number of frames in a packet (and thus the exact duration) is not known here: unlike
    // the C rtpspeexdepay, which sets a fixed 20 ms duration (only correct for single-frame
    // packets), the duration is left unset. Detecting the 20 ms frame boundaries within a
    // multi-frame packet is the decoder's job (RFC 5574 sections 3.5 and 6).
    fn handle_packet(&self, packet: &Packet) -> Result<gst::FlowSuccess, gst::FlowError> {
        if packet.payload().is_empty() {
            gst::warning!(CAT, imp = self, "Dropping packet with empty payload");
            self.obj().drop_packet(packet);
            return Ok(gst::FlowSuccess::Ok);
        }

        let mut buffer = packet.payload_buffer();

        // RFC 5574 section 3.1: the marker bit is set on the first packet sent after a
        // silence period, mark the start of the talkspurt with RESYNC
        if packet.marker_bit() {
            buffer
                .get_mut()
                .unwrap()
                .set_flags(gst::BufferFlags::RESYNC);
        }

        self.obj().queue_buffer(packet.into(), buffer)
    }
}

/// Builds the two Speex stream headers (identification header and comment header) as
/// `HEADER` buffers, to be provided in the `streamheader` field of the `audio/x-speex`
/// output caps and pushed before the first payload buffer.
fn speex_stream_headers(rate: i32, channels: i32) -> Vec<gst::Buffer> {
    fn push_u32(data: &mut Vec<u8>, value: u32) {
        data.extend_from_slice(&value.to_le_bytes());
    }

    // Speex mode for a given sampling rate: 0 = narrowband, 1 = wideband, 2 = ultra-wideband
    // (same rate thresholds as the C rtpspeexpay/rtpspeexdepay).
    let mode = if rate > 25_000 {
        2
    } else if rate > 12_500 {
        1
    } else {
        0
    };

    // Frame size in samples for a Speex mode: 160 (narrowband), 320 (wideband), 640
    // (ultra-wideband).
    let frame_size = match mode {
        1 => 320,
        2 => 640,
        _ => 160,
    };

    // Identification header: 80 bytes, little-endian fields
    let mut ident = Vec::with_capacity(80);
    ident.extend_from_slice(b"Speex   ");
    let mut version = [0u8; 20];
    version[..5].copy_from_slice(b"1.2.1");
    ident.extend_from_slice(&version);
    push_u32(&mut ident, 1); // version
    push_u32(&mut ident, 80); // header_size
    push_u32(&mut ident, rate as u32);
    push_u32(&mut ident, mode);
    push_u32(&mut ident, 4); // mode_bitstream_version
    push_u32(&mut ident, channels as u32);
    push_u32(&mut ident, -1i32 as u32); // bitrate
    push_u32(&mut ident, frame_size);
    push_u32(&mut ident, 0); // vbr
    push_u32(&mut ident, 1); // frames_per_packet
    push_u32(&mut ident, 0); // extra_headers
    push_u32(&mut ident, 0); // reserved1
    push_u32(&mut ident, 0); // reserved2
    debug_assert_eq!(ident.len(), 80);

    // Comment header (vorbis comment): vendor length + vendor string + user comment count
    let vendor = b"Depayloaded with GStreamer rtpspeexdepay2";
    let mut comment = Vec::with_capacity(4 + vendor.len() + 4);
    push_u32(&mut comment, vendor.len() as u32);
    comment.extend_from_slice(vendor);
    push_u32(&mut comment, 0);

    [ident, comment]
        .into_iter()
        .map(|hdr| {
            let mut buffer = gst::Buffer::from_slice(hdr);
            buffer
                .get_mut()
                .unwrap()
                .set_flags(gst::BufferFlags::HEADER);
            buffer
        })
        .collect()
}
