// GStreamer RTP Speex Payloader
//
// Copyright (C) 2026 François Laignel <francois@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-rtpspeexpay2
 * @see_also: rtpspeexpay, rtpspeexdepay, speexenc, speexdec
 *
 * Payloads a Speex audio stream into RTP packets as per [RFC 5574][rfc-5574].
 *
 * The RTP payload has no payload-specific header: each input buffer is sent as the
 * payload of a single RTP packet and contains one or more Speex frames, oldest first
 * (RFC 5574 sections 3.2 to 3.5). Speex frames are never fragmented across RTP packets.
 * The RTP timestamp is the sampling instant of the first frame in the packet, and the
 * marker bit is set on the first packet sent after a silence period, during which
 * packets have not been transmitted contiguously (RFC 5574 section 3.1).
 *
 * The sink caps are restricted to what RFC 5574 allows: `rate` must be 8, 16 or 32 kHz,
 * and the audio is mono only (`channels=1`). This differs from the C `rtpspeexpay` element,
 * which accepts rates in [6000, 48000].
 *
 * Unlike the C `rtpspeexpay`, no Speex identification header is parsed or skipped:
 * per RFC 5574 section 3.3 the RTP payload consists only of the bits output by the Speex
 * encoder. The RTP clock rate is taken from the `rate` field of the sink caps, and
 * buffers flagged as `HEADER` (e.g. stream headers) are not payloaded.
 *
 * Like all `RtpBasePay2`-based payloaders, input buffers are expected to carry timestamps
 * (PTS): the RTP timestamp is the sampling instant of the first frame in the packet
 * (RFC 5574 section 3.1). Note that `speexenc` runs in "perfect timestamp" mode and emits
 * buffers without PTS for non-live sources; use a live source (as in the example below)
 * or any upstream element that provides timestamps.
 *
 * ## Example pipeline
 *
 * |[
 * gst-launch-1.0 audiotestsrc is-live=true wave=ticks ! audio/x-raw,rate=8000,channels=1 ! speexenc ! rtpspeexpay2 ! udpsink2 host=127.0.0.1 port=5004
 * ]| This will encode a live audio test signal as Speex and payload it as RTP and send it out
 * over UDP to localhost port 5004.
 *
 * [rfc-5574]: https://www.rfc-editor.org/rfc/rfc5574.html
 *
 * Since: plugins-rs-0.16.0
 */
use gst::{glib, prelude::*, subclass::prelude::*};

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::basepay::{RtpBasePay2Ext, RtpBasePay2Impl, RtpBasePay2ImplExt};

pub struct RtpSpeexPay {
    marker_pending: AtomicBool,
}

impl Default for RtpSpeexPay {
    fn default() -> Self {
        // The first packet of a talkspurt is marked (RFC 5574 section 3.1)
        Self {
            marker_pending: AtomicBool::new(true),
        }
    }
}

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpspeexpay2",
        gst::DebugColorFlags::empty(),
        Some("RTP Speex Payloader"),
    )
});

#[glib::object_subclass]
impl ObjectSubclass for RtpSpeexPay {
    const NAME: &'static str = "GstRtpSpeexPay2";
    type Type = super::RtpSpeexPay;
    type ParentType = crate::basepay::RtpBasePay2;
}

impl ObjectImpl for RtpSpeexPay {}

impl GstObjectImpl for RtpSpeexPay {}

impl ElementImpl for RtpSpeexPay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP Speex Payloader",
                "Codec/Payloader/Network/RTP",
                "Payload a Speex audio stream into RTP packets (RFC 5574)",
                "François Laignel <francois@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<[gst::PadTemplate; 2]> = LazyLock::new(|| {
            // RFC 5574: the sampling rate MUST be 8, 16 or 32 kHz and only
            // single channel audio (mono) is defined.
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::builder("audio/x-speex")
                    .field("rate", gst::List::new(crate::speex::RFC_5574_RATES))
                    .field("channels", 1i32)
                    .build(),
            )
            .unwrap();

            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::builder("application/x-rtp")
                    .field("media", "audio")
                    .field("encoding-name", "SPEEX")
                    // The RTP clock rate is the sampling rate (RFC 5574 section 4.1.1)
                    .field("clock-rate", gst::List::new(crate::speex::RFC_5574_RATES))
                    // encoding-params is the number of channels
                    .field("encoding-params", "1")
                    .build(),
            )
            .unwrap();

            [src_pad_template, sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl RtpBasePay2Impl for RtpSpeexPay {
    const ALLOWED_META_TAGS: &'static [&str] = &["audio"];

    // Speex stream headers (identification/comment headers) are not part of the RTP
    // payload, see RFC 5574 section 3.3
    const DROP_HEADER_BUFFERS: bool = true;

    fn set_sink_caps(&self, caps: &gst::Caps) -> bool {
        let s = caps.structure(0).unwrap();

        let src_caps = gst::Caps::builder("application/x-rtp")
            .field("media", "audio")
            .field("encoding-name", "SPEEX")
            .field(
                "clock-rate",
                s.get::<i32>("rate").expect("enforced by pad template"),
            )
            .field("encoding-params", 1.to_string())
            .build();

        self.obj().set_src_caps(&src_caps);

        true
    }

    // RFC 5574 sections 3.2 to 3.5: no payload-specific header, one or more Speex
    // frames per RTP packet, oldest first, never fragmented across packets.
    // We payload each input buffer verbatim as a single RTP packet.
    fn handle_buffer(
        &self,
        buffer: &gst::Buffer,
        id: u64,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        // RFC 5574 section 3.1: the marker bit is set on the first packet sent after
        // a silence period, during which packets have not been transmitted contiguously.
        if buffer.flags().contains(gst::BufferFlags::DISCONT)
            || buffer.flags().contains(gst::BufferFlags::GAP)
        {
            self.marker_pending.store(true, Ordering::Relaxed);
        }

        // Gap buffers signal a silence period: nothing to send, but the next packet
        // has to be marked (see above)
        if buffer.flags().contains(gst::BufferFlags::GAP) {
            gst::log!(CAT, imp = self, "Dropping gap buffer {buffer:?}");
            self.obj().drop_buffers(..=id);
            return Ok(gst::FlowSuccess::Ok);
        }

        let marker = self.marker_pending.swap(false, Ordering::Relaxed);

        let map = buffer.map_readable().map_err(|_| {
            gst::error!(CAT, imp = self, "Can't map buffer readable");
            gst::FlowError::Error
        })?;

        self.obj().queue_packet(
            id.into(),
            rtp_types::RtpPacketBuilder::new()
                .payload(map.as_slice())
                .marker_bit(marker),
        )
    }

    fn sink_query(&self, query: &mut gst::QueryRef) -> bool {
        if let gst::QueryViewMut::Caps(query) = query.view_mut() {
            let src_tmpl_caps = self.obj().src_pad().pad_template_caps();

            let peer_caps = self.obj().src_pad().peer_query_caps(Some(&src_tmpl_caps));

            if peer_caps.is_empty() {
                query.set_result(&peer_caps);
                return true;
            }

            // Baseline: sink pad template caps
            let mut ret_caps = self.obj().sink_pad().pad_template_caps();

            // If downstream restricts the clock-rate, proxy that as a restriction on
            // the sink rate: the RTP clock rate is the sampling rate (RFC 5574 section 4.1.1)
            if let Some(peer_s) = peer_caps.structure(0)
                && let Ok(clock_rate) = peer_s.value("clock-rate")
            {
                let ret_caps = ret_caps.make_mut();
                ret_caps.set_value("rate", clock_rate.to_owned());
            }

            if let Some(filter) = query.filter() {
                ret_caps = ret_caps.intersect_with_mode(filter, gst::CapsIntersectMode::First);
            }

            query.set_result(&ret_caps);

            return true;
        }

        self.parent_sink_query(query)
    }

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        self.marker_pending.store(true, Ordering::Relaxed);

        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        self.marker_pending.store(true, Ordering::Relaxed);

        Ok(())
    }
}
