// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::{glib, prelude::*};
use std::sync::{
    Arc, Once,
    atomic::{AtomicBool, Ordering},
};

fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        gst::init().unwrap();
        gstrsudp::plugin_register_static().unwrap();
        gstrsrtp::plugin_register_static().unwrap();
        gstrsrtsp::plugin_register_static().unwrap();
        gstsdp::plugin_register_static().unwrap();
    });
}

fn make_src(properties: &[(&str, &glib::Value)]) -> (gst::Pipeline, gst::Element) {
    let pipeline = gst::Pipeline::default();
    let src = gst::ElementFactory::make("sdpsrc2").build().unwrap();
    for &(name, value) in properties {
        src.set_property(name, value);
    }
    pipeline.add(&src).unwrap();
    (pipeline, src)
}

// An RTSP description with redirect disabled is received by an internal RTSP
// source holding the SDP as its location. Without a server no pads
// appear on its own, so their exposure is simulated.
fn rtsp_source_embedded(sdp: &str) {
    init();

    let redirect = glib::Value::from(false);
    let sdp = glib::Value::from(sdp);
    let (pipeline, src) = make_src(&[("sdp", &sdp), ("redirect", &redirect)]);

    // The session bin announces its children too, only the stream pads are of
    // interest here
    let (added_tx, added_rx) = std::sync::mpsc::channel::<String>();
    src.dynamic_cast_ref::<gst::ChildProxy>()
        .unwrap()
        .connect_child_added(move |_obj, _child, name| {
            if name.starts_with("stream_") {
                let _ = added_tx.send(name.to_string());
            }
        });
    let (removed_tx, removed_rx) = std::sync::mpsc::channel::<String>();
    src.dynamic_cast_ref::<gst::ChildProxy>()
        .unwrap()
        .connect_child_removed(move |_obj, _child, name| {
            if name.starts_with("stream_") {
                let _ = removed_tx.send(name.to_string());
            }
        });

    // No RTSP server is listening, the state change may fail either way
    let _ = pipeline.set_state(gst::State::Playing);

    let source = src
        .dynamic_cast_ref::<gst::Bin>()
        .unwrap()
        .children()
        .into_iter()
        .find(|child| child.name() == "rtsp-source")
        .expect("an internal RTSP source was created");
    let location = source
        .property::<Option<String>>("location")
        .expect("the source has a location");
    assert!(
        location.starts_with("rtsp-sdp:///#"),
        "embedded SDP in the location: {location}"
    );

    // The pads of the RTSP source appear without caps and are only exposed
    // through their template caps. No server answers, so their arrival is
    // simulated instead of waiting for it.
    let rtp_templ = gst::PadTemplate::new(
        "stream_%u",
        gst::PadDirection::Src,
        gst::PadPresence::Sometimes,
        &gst::Caps::new_empty_simple("application/x-rtp"),
    )
    .unwrap();
    let rtp_pad = gst::Pad::builder_from_template(&rtp_templ)
        .name("stream_0")
        .build();
    source.emit_by_name::<()>("pad-added", &[&rtp_pad]);
    let ghost = src
        .static_pad("stream_0")
        .expect("the RTP pad of the RTSP source is exposed");
    assert_eq!(
        added_rx.try_recv().as_deref(),
        Ok("stream_0"),
        "the stream pad is announced through the child proxy"
    );
    assert_eq!(
        ghost
            .downcast_ref::<gst::GhostPad>()
            .and_then(|ghost| ghost.target())
            .as_ref(),
        Some(&rtp_pad),
        "the stream pad ghosts the pad of the RTSP source"
    );

    // RTCP pads have no contract on the element and must not appear as
    // stream pads or consume a stream number
    let rtcp_templ = gst::PadTemplate::new(
        "rtcp_src_%u",
        gst::PadDirection::Src,
        gst::PadPresence::Sometimes,
        &gst::Caps::new_empty_simple("application/x-rtp-control"),
    )
    .unwrap();
    let rtcp_pad = gst::Pad::builder_from_template(&rtcp_templ)
        .name("rtcp_src_0")
        .build();
    source.emit_by_name::<()>("pad-added", &[&rtcp_pad]);
    assert_eq!(
        src.pads()
            .iter()
            .filter(|pad| pad.name().starts_with("stream_"))
            .count(),
        1,
        "the RTCP pad stays internal"
    );

    // Applications wait for the completion of the session
    let no_more_pads = Arc::<AtomicBool>::default();
    src.connect_no_more_pads(glib::clone!(
        #[strong]
        no_more_pads,
        move |_src| {
            no_more_pads.store(true, Ordering::Relaxed);
        }
    ));
    source.emit_by_name::<()>("no-more-pads", &[]);
    assert!(
        no_more_pads.load(Ordering::Relaxed),
        "the no-more-pads of the RTSP source is forwarded"
    );

    let _ = pipeline.set_state(gst::State::Null);
    assert!(
        src.pads()
            .iter()
            .all(|pad| !pad.name().starts_with("stream_")),
        "the stream pads go away with the session"
    );
    assert_eq!(
        removed_rx.try_recv().as_deref(),
        Ok("stream_0"),
        "the stream pad is retracted through the child proxy"
    );
}

// An RTSP description is not received as a UDP session: with `redirect`
// false an internal RTSP source takes it over. The session-level and the
// media-level `a=control` attributes are stored differently, both have to be
// detected.
#[test]
fn rtsp_description_not_redirected() {
    for sdp in [
        concat!(
            "v=0\r\n",
            "o=- 1 1 IN IP4 127.0.0.1\r\n",
            "s=test\r\n",
            "t=0 0\r\n",
            "a=control:rtsp://127.0.0.1:8554/\r\n",
            "m=audio 0 RTP/AVP 0\r\n",
            "a=rtpmap:0 PCMU/8000\r\n",
        ),
        concat!(
            "v=0\r\n",
            "o=- 1 1 IN IP4 127.0.0.1\r\n",
            "s=test\r\n",
            "t=0 0\r\n",
            "m=audio 0 RTP/AVP 0\r\n",
            "a=rtpmap:0 PCMU/8000\r\n",
            "a=control:rtsp://127.0.0.1:8554/audio\r\n",
        ),
    ] {
        rtsp_source_embedded(sdp);
    }
}
