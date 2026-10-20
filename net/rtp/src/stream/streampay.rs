// GStreamer RTP Stream Payloader
//
// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * element-rtpstreampay2:
 *
 * Implements stream payloading of RTP and RTCP packets for connection-oriented
 * transport protocols according to RFC4571.
 *
 * ## Example launch line
 * |[
 * gst-launch-1.0 audiotestsrc ! "audio/x-raw,rate=48000" ! vorbisenc ! rtpvorbispay2 config-interval=1 ! rtpstreampay2 ! tcpserversink port=5678
 * gst-launch-1.0 tcpclientsrc port=5678 host=127.0.0.1 do-timestamp=true ! "application/x-rtp-stream,media=audio,clock-rate=48000,encoding-name=VORBIS" ! rtpstreamdepay2 ! rtpvorbisdepay2 ! decodebin3 ! audioconvert ! audioresample ! autoaudiosink
 * ]|
 *
 * Since: plugins-rs-0.16
 */
use gst::{glib, prelude::*, subclass::prelude::*};

use std::sync::LazyLock;

use crate::stream::utils;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpstreampay",
        gst::DebugColorFlags::empty(),
        Some("RTP stream payloader"),
    )
});

pub struct StreamPay {
    src_pad: gst::Pad,
    sink_pad: gst::Pad,
}

#[glib::object_subclass]
impl ObjectSubclass for StreamPay {
    const NAME: &'static str = "GstRtpStreamPay2";
    type Type = super::StreamPay;
    type ParentType = gst::Element;

    fn with_class(klass: &Self::Class) -> Self {
        let templ = klass.pad_template("sink").unwrap();
        let sink_pad = gst::Pad::builder_from_template(&templ)
            .chain_function(|pad, parent, buffer| {
                StreamPay::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |imp| imp.chain(pad, buffer),
                )
            })
            .event_function(|pad, parent, event| {
                StreamPay::catch_panic_pad_function(
                    parent,
                    || false,
                    |imp| imp.sink_event(pad, event),
                )
            })
            .query_function(|pad, parent, query| {
                StreamPay::catch_panic_pad_function(
                    parent,
                    || false,
                    |imp| imp.sink_query(pad, query),
                )
            })
            .build();

        let templ = klass.pad_template("src").unwrap();
        let src_pad = gst::Pad::builder_from_template(&templ)
            .flags(gst::PadFlags::FIXED_CAPS)
            .build();

        Self { src_pad, sink_pad }
    }
}

impl ObjectImpl for StreamPay {
    fn constructed(&self) {
        self.parent_constructed();

        let obj = self.obj();
        obj.add_pad(&self.sink_pad).unwrap();
        obj.add_pad(&self.src_pad).unwrap();
    }
}

impl GstObjectImpl for StreamPay {}

impl ElementImpl for StreamPay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP Stream Payloader",
                "Codec/Payloader/Network",
                "Payloads RTP/RTCP packets for stream-based protocols according to RFC4571",
                "Tim-Philipp Müller <tim centricular com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sinkpad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::builder_full()
                    .structure(gst::Structure::builder("application/x-rtp").build())
                    .structure(gst::Structure::builder("application/x-rtcp").build())
                    .structure(gst::Structure::builder("application/x-srtp").build())
                    .structure(gst::Structure::builder("application/x-srtcp").build())
                    .build(),
            )
            .unwrap();

            let srcpad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::builder_full()
                    .structure(gst::Structure::builder("application/x-rtp-stream").build())
                    .structure(gst::Structure::builder("application/x-rtcp-stream").build())
                    .structure(gst::Structure::builder("application/x-srtp-stream").build())
                    .structure(gst::Structure::builder("application/x-srtcp-stream").build())
                    .build(),
            )
            .unwrap();

            vec![sinkpad_template, srcpad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl StreamPay {
    fn chain(
        &self,
        _pad: &gst::Pad,
        buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let size = buffer.size();

        if size > u16::MAX as usize {
            gst::element_imp_error!(
                self,
                gst::StreamError::Failed,
                ("Buffer too large"),
                ["Only buffers up to 65535 bytes are supported, got {size} bytes"]
            );
            return Err(gst::FlowError::Error);
        }

        let mut out_buf = gst::Buffer::from_slice(u16::to_be_bytes(size as u16).to_vec());

        // Shouldn't ever fail with the flags we pass and the range we pass
        buffer
            .copy_into(out_buf.make_mut(), gst::BufferCopyFlags::all(), ..)
            .expect("copy into buffer");

        self.src_pad.push(out_buf)
    }

    fn sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        use gst::EventView;

        gst::log!(CAT, obj = pad, "Handling event {event:?}");

        match event.view() {
            EventView::Caps(ev) => {
                let mut output_caps = ev.caps().to_owned();
                let s = output_caps.make_mut().structure_mut(0).unwrap();
                // application/x-foo => application/x-foo-stream
                let output_format = utils::other_name(s.name());
                s.set_name(output_format);
                self.src_pad.push_event(gst::event::Caps::new(&output_caps))
            }
            _ => gst::Pad::event_default(pad, Some(&*self.obj()), event),
        }
    }

    fn sink_query(&self, pad: &gst::Pad, query: &mut gst::QueryRef) -> bool {
        match query.view_mut() {
            gst::QueryViewMut::Caps(q) => {
                let filter_caps = self.sink_getcaps(q.filter_owned());

                q.set_result(&filter_caps);

                true
            }
            _ => gst::Pad::query_default(pad, Some(&*self.obj()), query),
        }
    }

    fn sink_getcaps(&self, filter_caps: Option<gst::Caps>) -> gst::Caps {
        // Unclear if this serves any real purpose, seems a bit over the top
        crate::stream::utils::sink_getcaps(filter_caps, &self.sink_pad, &self.src_pad)
    }
}
