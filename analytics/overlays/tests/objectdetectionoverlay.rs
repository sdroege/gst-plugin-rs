// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;
use gst_analytics::AnalyticsRelationMetaODExt;

const WIDTH: usize = 64;
const HEIGHT: usize = 64;
const STRIDE: usize = WIDTH * 4;
const BUFFER_SIZE: usize = STRIDE * HEIGHT;

fn init() {
    use std::sync::Once;

    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstoverlays::plugin_register_static().expect("overlays test");
    });
}

fn make_harness() -> gst_check::Harness {
    let mut harness = gst_check::Harness::new("objectdetectionoverlay2");
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.set_sink_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.element().unwrap();

    push_time_segment_to_harness(&mut harness);

    harness
}

fn push_time_segment_to_harness(harness: &mut gst_check::Harness) {
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    assert!(harness.push_event(gst::event::Segment::builder(&segment).build()));
}

fn make_buffer(pts: gst::ClockTime, with_meta: bool) -> gst::Buffer {
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(pts);

        if with_meta {
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
            relation
                .add_od_mtd(glib::Quark::from_str("person"), 10, 10, 24, 24, 0.9)
                .unwrap();
        }
    }

    buffer
}

fn buffer_has_drawn_pixels(buffer: &gst::Buffer) -> bool {
    let map = buffer.map_readable().unwrap();
    map.as_slice().iter().any(|byte| *byte != 0)
}

fn pixel_is_nonzero(buffer: &gst::Buffer, x: usize, y: usize) -> bool {
    let map = buffer.map_readable().unwrap();
    let offset = y * STRIDE + x * 4;
    if offset + 4 > map.len() {
        return false;
    }
    map.as_slice()[offset..offset + 4]
        .iter()
        .any(|byte| *byte != 0)
}

fn pixel_is_zero(buffer: &gst::Buffer, x: usize, y: usize) -> bool {
    !pixel_is_nonzero(buffer, x, y)
}

// A DISCONT buffer means the stream jumped, so the cached overlay was built
// for a different part of the timeline and must not be reused, even well
// inside the expire-overlay window.
#[test]
fn discont_buffer_drops_the_cached_overlay() {
    init();

    let mut harness = make_harness();
    harness.element().unwrap().set_property(
        "expire-overlay",
        gst::ClockTime::from_seconds(10).nseconds(),
    );

    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::ZERO, true)),
        Ok(gst::FlowSuccess::Ok)
    );
    assert!(buffer_has_drawn_pixels(&harness.pull().unwrap()));

    // Same window, no metadata, but flagged DISCONT: nothing is drawn.
    let mut buffer = make_buffer(gst::ClockTime::from_mseconds(500), false);
    buffer
        .get_mut()
        .unwrap()
        .set_flags(gst::BufferFlags::DISCONT);
    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();
    assert!(
        !buffer_has_drawn_pixels(&out),
        "a discontinuity must drop the cached overlay"
    );

    // And the cache stays dropped for the buffer after it.
    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::from_mseconds(600), false)),
        Ok(gst::FlowSuccess::Ok)
    );
    assert!(!buffer_has_drawn_pixels(&harness.pull().unwrap()));
}

// A cached overlay holds pixel coordinates for the frame size it was built at,
// so a caps change invalidates it. Without this the old layout is replayed onto
// the new frame: a box drawn for a 64x64 frame lands in the corner of a 128x128
// one instead of on the object.
#[test]
fn caps_change_drops_the_cached_overlay() {
    init();

    let mut harness = gst_check::Harness::new("objectdetectionoverlay2");
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.set_sink_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.element().unwrap().set_property(
        "expire-overlay",
        gst::ClockTime::from_seconds(10).nseconds(),
    );
    push_time_segment_to_harness(&mut harness);

    // A frame with metadata caches an overlay laid out for 64x64.
    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::ZERO, true)),
        Ok(gst::FlowSuccess::Ok)
    );
    assert!(buffer_has_drawn_pixels(&harness.pull().unwrap()));

    harness.set_src_caps_str("video/x-raw,format=BGRA,width=128,height=128,framerate=1/1");
    harness.set_sink_caps_str("video/x-raw,format=BGRA,width=128,height=128,framerate=1/1");

    // Well inside the expire-overlay window, but at the new size and with no
    // metadata of its own: nothing may be drawn.
    let mut resized = gst::Buffer::from_mut_slice(vec![0_u8; 128 * 128 * 4]);
    resized
        .get_mut()
        .unwrap()
        .set_pts(gst::ClockTime::from_mseconds(100));
    assert_eq!(harness.push(resized), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();
    assert!(
        !buffer_has_drawn_pixels(&out),
        "a caps change must drop the cached overlay rather than replay it at the old size"
    );
}

#[test]
fn expire_overlay_reuses_then_expires_end_to_end() {
    init();

    let mut harness = make_harness();
    harness
        .element()
        .unwrap()
        .set_property("expire-overlay", gst::ClockTime::from_seconds(1).nseconds());

    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::ZERO, true)),
        Ok(gst::FlowSuccess::Ok)
    );
    let first = harness.pull().unwrap();
    // Verify overlay was drawn. With metadata present, the element should draw
    // pixels representing the detected object bounding box.
    assert!(buffer_has_drawn_pixels(&first));

    // detection since it's within the expire-overlay timeout (1 second).
    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::from_mseconds(500), false)),
        Ok(gst::FlowSuccess::Ok)
    );
    let reused = harness.pull().unwrap();
    // Verify reused overlay is drawn. The element should apply the previous object
    // detection to this frame, drawing pixels for the still-valid detection.
    assert!(buffer_has_drawn_pixels(&reused));

    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::from_seconds(2), false)),
        Ok(gst::FlowSuccess::Ok)
    );
    let expired = harness.pull().unwrap();
    // Verify no overlay is drawn. The element should not draw anything since the
    // previous detection has expired and no new metadata is provided.
    assert!(!buffer_has_drawn_pixels(&expired));
}

#[test]
fn flush_stop_restores_processing_after_flush_start() {
    init();

    let mut harness = make_harness();

    assert!(harness.push_event(gst::event::FlushStart::new()));
    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::ZERO, true)),
        Err(gst::FlowError::Flushing)
    );

    assert!(harness.push_event(gst::event::FlushStop::new(true)));
    push_time_segment_to_harness(&mut harness);
    // Verify element resumes buffer processing after FlushStop.
    // The buffer should be accepted and processed normally.
    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::from_mseconds(100), true)),
        Ok(gst::FlowSuccess::Ok)
    );
    let buffer = harness.pull().unwrap();
    // Verify overlay is drawn after resume. The element should continue
    // rendering overlays correctly following the flush event sequence.
    assert!(buffer_has_drawn_pixels(&buffer));
}

#[test]
fn drawing_location_correctness() {
    init();

    let mut harness = make_harness();

    // Create a buffer with a bounding box at (10, 10) with size 20x20.
    // This places the box edges at x=[10,30] and y=[10,30].
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_od_mtd(glib::Quark::from_str("object"), 10, 10, 20, 20, 0.9)
            .unwrap();
    }

    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    // Verify pixels are drawn at the bounding box edges/corners.
    // Top-left corner area should have non-zero pixels.
    assert!(pixel_is_nonzero(&out, 10, 10));
    // Top-right corner area should have non-zero pixels.
    assert!(pixel_is_nonzero(&out, 30, 10));
    // Bottom-left corner area should have non-zero pixels.
    assert!(pixel_is_nonzero(&out, 10, 30));
    // Bottom-right corner area should have non-zero pixels.
    assert!(pixel_is_nonzero(&out, 30, 30));

    assert!(pixel_is_zero(&out, 20, 20));

    assert!(pixel_is_zero(&out, 5, 5));
    assert!(pixel_is_zero(&out, 35, 35));
}

#[test]
fn drawing_stroke_width_is_visible() {
    init();

    let mut harness = make_harness();

    // Create a buffer with a bounding box at (15, 15) with size 32x32.
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_od_mtd(glib::Quark::from_str("object"), 15, 15, 32, 32, 0.9)
            .unwrap();
    }

    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    assert!(pixel_is_nonzero(&out, 15, 15));
    // Stroke extends 1px inward from the edge path (x=15), confirming the 2px
    // thickness; (16, 15)/(15, 16) sit on the stroke band, the box interior does not.
    assert!(pixel_is_nonzero(&out, 16, 15));
    assert!(pixel_is_nonzero(&out, 15, 16));
}

#[test]
fn overlapping_boxes_draw_both() {
    init();

    let mut harness = make_harness();

    // Create two overlapping bounding boxes.
    // Box 1: (10, 10) size 20x20
    // Box 2: (20, 20) size 20x20 (overlaps with Box 1 in region 20-30, 20-30)
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_od_mtd(glib::Quark::from_str("object1"), 10, 10, 20, 20, 0.9)
            .unwrap();
        relation
            .add_od_mtd(glib::Quark::from_str("object2"), 20, 20, 20, 20, 0.9)
            .unwrap();
    }

    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    assert!(pixel_is_nonzero(&out, 10, 10));
    assert!(pixel_is_nonzero(&out, 40, 40));
    // Box1's bottom-right corner stroke (30, 30) falls inside box2, i.e. within
    // the overlap region (boxes are unfilled, so only edges are drawn).
    assert!(pixel_is_nonzero(&out, 30, 30));
}

#[test]
fn bbox_completely_outside_frame_is_skipped() {
    init();

    let mut harness = make_harness();

    // Create a bounding box completely outside the frame (to the right and below).
    // Frame is 64x64, so box starting at (100, 100) is completely outside.
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_od_mtd(glib::Quark::from_str("object"), 100, 100, 20, 20, 0.9)
            .unwrap();
    }

    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    // Verify no pixels are drawn when bbox is outside frame bounds.
    // Check multiple regions to ensure nothing was drawn.
    for x in [0, 16, 32, 48, 63] {
        for y in [0, 16, 32, 48, 63] {
            assert!(pixel_is_zero(&out, x, y));
        }
    }
}

#[test]
fn composition_meta_attached_when_downstream_supports_it() {
    init();

    // The element attaches a VideoOverlayCompositionMeta (instead of blending)
    // when downstream advertises support for it. Drive that with a harness whose
    // sink proposes the meta in the allocation query and accepts the composition
    // caps feature (sink caps left unset = ANY, so the element's
    // `peer_query_caps` with the feature succeeds).
    let mut harness = gst_check::Harness::new("objectdetectionoverlay2");
    harness.add_propose_allocation_meta(gst_video::VideoOverlayCompositionMeta::meta_api(), None);
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.element().unwrap();

    push_time_segment_to_harness(&mut harness);

    assert_eq!(
        harness.push(make_buffer(gst::ClockTime::ZERO, true)),
        Ok(gst::FlowSuccess::Ok),
    );
    let out = harness.pull().unwrap();

    // Attach mode: the composition meta is present and the frame pixels are left
    // untouched (compositing is deferred to the downstream that requested it).
    assert!(
        out.meta::<gst_video::VideoOverlayCompositionMeta>()
            .is_some(),
        "Buffer should carry VideoOverlayCompositionMeta when downstream supports it"
    );
    assert!(
        !buffer_has_drawn_pixels(&out),
        "Pixels should not be blended in attach mode"
    );
}

#[test]
fn composition_fallback_to_blend_when_downstream_lacks_support() {
    init();

    // Create harness where downstream does NOT support composition.
    // Element should fallback to blending (direct frame modification).
    let mut harness = gst_check::Harness::new("objectdetectionoverlay2");
    // Source caps without composition feature
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    // Sink (downstream) caps without composition feature - indicates no support
    harness.set_sink_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.element().unwrap();

    push_time_segment_to_harness(&mut harness);

    let buffer = make_buffer(gst::ClockTime::ZERO, true);
    assert_eq!(
        harness.push(buffer),
        Ok(gst::FlowSuccess::Ok),
        "Element should handle blend fallback when composition not available"
    );

    let out = harness.pull().unwrap();

    // Verify pixels were drawn (either via composition or blending).
    // In blend mode, pixels are modified directly in the frame.
    assert!(
        buffer_has_drawn_pixels(&out),
        "Overlay should be present even in fallback blend mode"
    );

    let has_composition_meta = out
        .meta::<gst_video::VideoOverlayCompositionMeta>()
        .is_some();
    assert!(
        !has_composition_meta,
        "Buffer should NOT have composition metadata in blend fallback mode"
    );
}

#[test]
fn bbox_partially_outside_frame_is_clipped() {
    init();

    let mut harness = make_harness();

    // Create a bounding box that partially extends outside the frame.
    // Box at (50, 50) with size 28x28 extends beyond the 64x64 frame boundary.
    // Expected to be clipped to (50-63, 50-63) region.
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_od_mtd(glib::Quark::from_str("object"), 50, 50, 28, 28, 0.9)
            .unwrap();
    }

    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    // The visible edges are the box's left (x=50) and top (y=50), the far
    // edges are off-frame. Check the corner and a point along the top edge near
    // the clip boundary.
    assert!(pixel_is_nonzero(&out, 50, 50));
    assert!(pixel_is_nonzero(&out, 63, 50));
}

#[test]
fn bbox_partially_outside_left_and_top_is_clipped() {
    init();

    let mut harness = make_harness();

    // Create a bounding box that extends outside the frame on the left and top.
    // Box at (-10, -10) with size 30x30 extends beyond frame boundaries.
    // Expected to be clipped to (0-19, 0-19) region.
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_od_mtd(glib::Quark::from_str("object"), -10, -10, 30, 30, 0.9)
            .unwrap();
    }

    assert_eq!(harness.push(buffer), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    // The box's visible edges are its right (x=20) and bottom (y=20); the left
    // and top edges are off-frame. Check a point on each visible edge.
    assert!(pixel_is_nonzero(&out, 20, 10));
    assert!(pixel_is_nonzero(&out, 10, 20));

    assert!(pixel_is_zero(&out, 5, 5));
}
