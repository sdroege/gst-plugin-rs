// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst_analytics::AnalyticsRelationMeta;
use gst_analytics::prelude::*;

#[test]
fn expire_overlay_reuses_then_expires() {
    gst::init().unwrap();
    gstoverlays::plugin_register_static().expect("overlays test");

    let mut harness = gst_check::Harness::new("analyticstextoverlay");
    let caps = "video/x-raw,format=BGRA,width=64,height=64,framerate=2/1";
    harness.set_src_caps_str(caps);
    harness.set_sink_caps_str(caps);

    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    assert!(harness.push_event(gst::event::Segment::builder(&segment).build()));

    let mut push_frame = |pts, with_text| {
        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        let input = buffer.get_mut().unwrap();
        input.set_pts(pts);
        if with_text {
            AnalyticsRelationMeta::add(input)
                .add_text_mtd("Text", 1.0)
                .unwrap();
        }
        harness.push_and_pull(buffer).unwrap()
    };

    let first = push_frame(gst::ClockTime::ZERO, true);
    let first = first.map_readable().unwrap();
    assert!(first.as_slice().iter().any(|&byte| byte != 0));

    let reused = push_frame(gst::ClockTime::from_mseconds(500), false);
    let reused = reused.map_readable().unwrap();
    assert_eq!(reused.as_slice(), first.as_slice());

    let expired = push_frame(gst::ClockTime::from_seconds(1), false);
    let expired = expired.map_readable().unwrap();
    assert!(expired.as_slice().iter().all(|&byte| byte == 0));
}
