// GStreamer RTP Stream (de)payloader - utility functions
//
// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;

use std::ops::ControlFlow;

// For convenience in a single function
pub(crate) fn other_name(fmt: &str) -> &'static str {
    match fmt {
        "application/x-rtp" => "application/x-rtp-stream",
        "application/x-rtcp" => "application/x-rtcp-stream",
        "application/x-srtp" => "application/x-srtp-stream",
        "application/x-srtcp" => "application/x-srtcp-stream",
        "application/x-rtp-stream" => "application/x-rtp",
        "application/x-rtcp-stream" => "application/x-rtcp",
        "application/x-srtp-stream" => "application/x-srtp",
        "application/x-srtcp-stream" => "application/x-srtcp",
        _ => unreachable!("{fmt}"),
    }
}

pub(crate) fn sink_getcaps(
    filter_caps: Option<gst::Caps>,
    sink_pad: &gst::Pad,
    src_pad: &gst::Pad,
) -> gst::Caps {
    let peer_filter_caps = filter_caps.clone().map(|mut c| {
        c.make_mut().map_in_place(|_, s| {
            // application/x-foo-stream <=> application/x-foo
            s.set_name(other_name(s.name().as_str()));
            ControlFlow::Continue(())
        });
        c
    });

    let mut peer_caps = src_pad.peer_query_caps(peer_filter_caps.as_ref());

    let sink_template_caps = sink_pad.pad_template_caps();

    let peer_caps = if peer_caps.is_any() {
        sink_template_caps.clone()
    } else {
        peer_caps.make_mut().map_in_place(|_, s| {
            // application/x-foo <=> application/x-foo-stream
            s.set_name(other_name(s.name().as_str()));
            ControlFlow::Continue(())
        });
        peer_caps
    };

    let res = peer_caps.intersect_with_mode(&sink_template_caps, gst::CapsIntersectMode::First);

    match filter_caps {
        None => res,
        Some(filter) => filter.intersect_with_mode(&res, gst::CapsIntersectMode::First),
    }
}
