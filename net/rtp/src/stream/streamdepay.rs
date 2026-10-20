// GStreamer RTP Stream Depayloader
//
// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * element-rtpstreamdepay2:
 *
 * Implements stream depayloading of RTP and RTCP packets for connection-oriented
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
use atomic_refcell::AtomicRefCell;

use gst::{glib, prelude::*, subclass::prelude::*};

use std::sync::LazyLock;

use crate::stream::utils;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpstreamdepay",
        gst::DebugColorFlags::empty(),
        Some("RTP stream depayloader"),
    )
});

#[derive(Default)]
struct State {
    adapter: gst_base::UniqueAdapter,
}

pub struct StreamDepay {
    src_pad: gst::Pad,
    sink_pad: gst::Pad,
    state: AtomicRefCell<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for StreamDepay {
    const NAME: &'static str = "GstRtpStreamDepay2";
    type Type = super::StreamDepay;
    type ParentType = gst::Element;

    fn with_class(klass: &Self::Class) -> Self {
        let templ = klass.pad_template("sink").unwrap();
        let sink_pad = gst::Pad::builder_from_template(&templ)
            .chain_function(|pad, parent, buffer| {
                StreamDepay::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |imp| imp.chain(pad, buffer),
                )
            })
            .event_function(|pad, parent, event| {
                StreamDepay::catch_panic_pad_function(
                    parent,
                    || false,
                    |imp| imp.sink_event(pad, event),
                )
            })
            .query_function(|pad, parent, query| {
                StreamDepay::catch_panic_pad_function(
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

        Self {
            src_pad,
            sink_pad,
            state: State::default().into(),
        }
    }
}

impl ObjectImpl for StreamDepay {
    fn constructed(&self) {
        self.parent_constructed();

        let obj = self.obj();
        obj.add_pad(&self.sink_pad).unwrap();
        obj.add_pad(&self.src_pad).unwrap();
    }
}

impl GstObjectImpl for StreamDepay {}

impl ElementImpl for StreamDepay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "RTP Stream Depayloader",
                "Codec/Depayloader/Network",
                "Depayloads RTP/RTCP packets for stream-based protocols according to RFC4571",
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
                    .structure(gst::Structure::builder("application/x-rtp-stream").build())
                    .structure(gst::Structure::builder("application/x-rtcp-stream").build())
                    .structure(gst::Structure::builder("application/x-srtp-stream").build())
                    .structure(gst::Structure::builder("application/x-srtcp-stream").build())
                    .build(),
            )
            .unwrap();

            let srcpad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::builder_full()
                    .structure(gst::Structure::builder("application/x-rtp").build())
                    .structure(gst::Structure::builder("application/x-rtcp").build())
                    .structure(gst::Structure::builder("application/x-srtp").build())
                    .structure(gst::Structure::builder("application/x-srtcp").build())
                    .build(),
            )
            .unwrap();

            vec![sinkpad_template, srcpad_template]
        });

        PAD_TEMPLATES.as_ref()
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        gst::debug!(CAT, imp = self, "Changing state: {transition}");

        let ret = self.parent_change_state(transition)?;

        if transition == gst::StateChange::PausedToReady {
            let mut state = self.state.borrow_mut();

            state.adapter.clear();
        }

        Ok(ret)
    }
}

impl StreamDepay {
    fn chain(
        &self,
        _pad: &gst::Pad,
        buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.borrow_mut();

        gst::trace!(CAT, imp = self, "Got {buffer:?}");

        if buffer.flags().contains(gst::BufferFlags::DISCONT) {
            gst::debug!(CAT, imp = self, "Discontinuity. Clearing adapter");
            state.adapter.clear();
        }

        state.adapter.push(buffer);

        loop {
            let avail = state.adapter.available();

            if avail == 0 {
                break;
            }

            gst::trace!(CAT, imp = self, "{avail} bytes available in adapter");

            if avail < 2 {
                break;
            }

            let mut len_bytes = [0u8; 2];

            state.adapter.copy(0, &mut len_bytes).expect("2 bytes");

            let packet_len = u16::from_be_bytes(len_bytes) as usize;

            gst::trace!(CAT, imp = self, "Packet length: {packet_len} bytes");

            if avail < packet_len + 2 {
                gst::log!(
                    CAT,
                    imp = self,
                    "Need 2+{packet_len} bytes, but only {avail} bytes available in adapter"
                );
                break;
            }

            let discont = state.adapter.distance_from_discont() == 0;

            state.adapter.flush(2);

            if packet_len == 0 {
                gst::debug!(CAT, imp = self, "Empty packet, ignoring");
                continue;
            }

            let (dts, _) = state.adapter.prev_dts();
            let (pts, _) = state.adapter.prev_pts();

            let mut outbuf = state.adapter.take_buffer(packet_len).unwrap();
            {
                let outbuf = outbuf.get_mut().unwrap();
                outbuf.set_pts(pts);
                outbuf.set_dts(dts);
                if discont {
                    outbuf.set_flags(gst::BufferFlags::DISCONT);
                } else {
                    outbuf.unset_flags(gst::BufferFlags::DISCONT);
                }
            }

            gst::log!(
                CAT,
                imp = self,
                "Pushing buffer of {packet_len} bytes, dts {dts:?}, pts {pts:?}"
            );

            self.src_pad.push(outbuf)?;
        }

        gst::trace!(CAT, imp = self, "Done");

        Ok(gst::FlowSuccess::Ok)
    }

    fn sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        use gst::EventView;

        gst::log!(CAT, obj = pad, "Handling {event:?}");

        match event.view() {
            EventView::Caps(ev) => {
                let mut output_caps = ev.caps().to_owned();
                let s = output_caps.make_mut().structure_mut(0).unwrap();
                // application/x-foo-stream => application/x-foo
                let output_format = utils::other_name(s.name());
                s.set_name(output_format);
                self.src_pad.push_event(gst::event::Caps::new(&output_caps))
            }

            EventView::StreamStart(_) | EventView::FlushStop(_) | EventView::Eos(_) => {
                let mut state = self.state.borrow_mut();

                state.adapter.clear();

                gst::Pad::event_default(pad, Some(&*self.obj()), event)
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
