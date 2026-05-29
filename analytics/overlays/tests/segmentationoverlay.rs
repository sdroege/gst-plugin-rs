// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;
use gst_analytics::AnalyticsRelationMetaSegmentationExt;
use gst_analytics::{AnalyticsRelationMetaClassificationExt, RelTypes};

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

fn make_harness(selected_types: Option<&str>) -> gst_check::Harness {
    let mut harness = gst_check::Harness::new("segmentationoverlay2");
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    harness.set_sink_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");

    let element = harness.element().unwrap();
    if let Some(selected_types) = selected_types {
        element.set_property("selected-types", selected_types);
    }

    push_time_segment_to_harness(&mut harness);

    harness
}

fn push_time_segment_to_harness(harness: &mut gst_check::Harness) {
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    assert!(harness.push_event(gst::event::Segment::builder(&segment).build()));
}

fn make_pipeline(
    selected_types: Option<&str>,
) -> (gst::Pipeline, gst_app::AppSrc, gst_app::AppSink) {
    make_pipeline_with_options(selected_types, false)
}

fn make_pipeline_with_options(
    selected_types: Option<&str>,
    with_overlay_meta_feature: bool,
) -> (gst::Pipeline, gst_app::AppSrc, gst_app::AppSink) {
    let pipeline = gst::Pipeline::new();
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", WIDTH as i32)
        .field("height", HEIGHT as i32)
        .field("framerate", gst::Fraction::new(1, 1))
        .build();

    let mut downstream_caps = caps.clone();
    if with_overlay_meta_feature && let Some(features) = downstream_caps.make_mut().features_mut(0)
    {
        features.add(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION);
    }

    let appsrc = gst_app::AppSrc::builder()
        .name("src")
        .caps(&caps)
        .format(gst::Format::Time)
        .build();

    let mut overlay_builder = gst::ElementFactory::make("segmentationoverlay2");
    overlay_builder = overlay_builder.name("overlay");
    if let Some(selected_types) = selected_types {
        overlay_builder = overlay_builder.property("selected-types", selected_types);
    }
    let overlay = overlay_builder.build().unwrap();

    let appsink = gst_app::AppSink::builder().name("sink").sync(false).build();

    if with_overlay_meta_feature {
        let capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", &downstream_caps)
            .build()
            .unwrap();

        pipeline
            .add_many([
                appsrc.upcast_ref(),
                &overlay,
                &capsfilter,
                appsink.upcast_ref(),
            ])
            .unwrap();
        gst::Element::link_many([
            appsrc.upcast_ref(),
            &overlay,
            &capsfilter,
            appsink.upcast_ref(),
        ])
        .unwrap();
    } else {
        appsink.set_caps(Some(&caps));

        pipeline
            .add_many([appsrc.upcast_ref(), &overlay, appsink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([appsrc.upcast_ref(), &overlay, appsink.upcast_ref()]).unwrap();
    }

    (pipeline, appsrc, appsink)
}

// Upper bound on live-pipeline waits. Generous enough to never false-fail under
// CI load, but bounded so a stuck pipeline fails fast with a clear message
// instead of hanging until the test runner's (much longer) timeout.
const PIPELINE_WAIT: gst::ClockTime = gst::ClockTime::from_seconds(30);

fn wait_for_pipeline_eos(pipeline: &gst::Pipeline) {
    let bus = pipeline.bus().unwrap();

    match bus.timed_pop_filtered(
        PIPELINE_WAIT,
        &[gst::MessageType::Eos, gst::MessageType::Error],
    ) {
        Some(message) => {
            if let gst::MessageView::Error(err) = message.view() {
                panic!(
                    "pipeline error from {:?}: {} ({:?})",
                    err.src().map(|src| src.path_string()),
                    err.error(),
                    err.debug()
                );
            }
        }
        None => panic!("timed out waiting for EOS on the pipeline bus"),
    }
}

fn pull_buffer_from_appsink(appsink: &gst_app::AppSink) -> gst::Buffer {
    appsink
        .try_pull_sample(PIPELINE_WAIT)
        .expect("timed out waiting for a sample from appsink")
        .buffer()
        .unwrap()
        .copy()
}

fn make_mask_buffer(width: u32, height: u32, values: Vec<u8>) -> gst::Buffer {
    let mut mask = gst::Buffer::from_mut_slice(values);
    gst_video::VideoMeta::add(
        mask.get_mut().unwrap(),
        gst_video::VideoFrameFlags::empty(),
        gst_video::VideoFormat::Gray8,
        width,
        height,
    )
    .unwrap();
    mask
}

fn add_segmentation_mtd(
    relation: &mut gst::MetaRefMut<'_, gst_analytics::AnalyticsRelationMeta, gst::meta::Standalone>,
    mask: gst::Buffer,
    loc_x: i32,
    loc_y: i32,
    loc_w: u32,
    loc_h: u32,
) -> u32 {
    relation
        .add_segmentation_mtd(
            mask,
            gst_analytics::SegmentationType::Semantic,
            &[0, 1, 2, 3],
            loc_x,
            loc_y,
            loc_w,
            loc_h,
        )
        .expect("failed to add segmentation metadata")
        .id()
}

fn make_segmented_buffer(
    pts: gst::ClockTime,
    segments: Vec<(gst::Buffer, i32, i32, u32, u32)>,
    attach_classification: bool,
) -> gst::Buffer {
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(pts);

        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);

        for (mask, x, y, w, h) in segments {
            let seg_id = add_segmentation_mtd(&mut relation, mask, x, y, w, h);

            if attach_classification {
                let classes = [
                    glib::Quark::from_str("background"),
                    glib::Quark::from_str("person"),
                    glib::Quark::from_str("car"),
                    glib::Quark::from_str("dog"),
                ];
                let levels = [1.0_f32, 1.0_f32, 1.0_f32, 1.0_f32];
                let cls_id = {
                    let cls = relation.add_cls_mtd(&levels, &classes).unwrap();
                    cls.id()
                };
                relation
                    .set_relation(RelTypes::N_TO_N, seg_id, cls_id)
                    .unwrap();
            }
        }
    }

    buffer
}

fn make_plain_buffer(pts: gst::ClockTime) -> gst::Buffer {
    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    buffer.get_mut().unwrap().set_pts(pts);
    buffer
}

fn attach_upstream_overlay_rect(
    buffer: &mut gst::BufferRef,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    bgra: [u8; 4],
) {
    let mut pixels = vec![0_u8; (w as usize) * (h as usize) * 4];
    for px in pixels.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&bgra);
    }

    let mut overlay_buf = gst::Buffer::from_mut_slice(pixels);
    gst_video::VideoMeta::add(
        overlay_buf.get_mut().unwrap(),
        gst_video::VideoFrameFlags::empty(),
        gst_video::VideoFormat::Bgra,
        w,
        h,
    )
    .unwrap();

    let rect = gst_video::VideoOverlayRectangle::new_raw(
        &overlay_buf,
        x,
        y,
        w,
        h,
        gst_video::VideoOverlayFormatFlags::PREMULTIPLIED_ALPHA,
    );
    let comp = gst_video::VideoOverlayComposition::new(Some(&rect)).unwrap();
    gst_video::VideoOverlayCompositionMeta::add(buffer, &comp);
}

fn count_nonzero_alpha(buffer: &gst::Buffer) -> usize {
    let map = buffer.map_readable().unwrap();
    map.as_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] != 0)
        .count()
}

fn pixel_bgra(buffer: &gst::Buffer, x: usize, y: usize) -> [u8; 4] {
    let map = buffer.map_readable().unwrap();
    let offset = y * STRIDE + x * 4;
    let data = &map.as_slice()[offset..offset + 4];
    [data[0], data[1], data[2], data[3]]
}

fn buffer_has_drawn_pixels(buffer: &gst::Buffer) -> bool {
    count_nonzero_alpha(buffer) > 0
}

#[test]
fn pipeline_small_mask_vector_renders_overlay() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask = make_mask_buffer(4, 4, vec![0, 1, 1, 0, 1, 1, 1, 1, 0, 1, 1, 0, 0, 0, 1, 0]);
    let input = make_segmented_buffer(gst::ClockTime::ZERO, vec![(mask, 8, 8, 12, 12)], true);

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);
    assert!(count_nonzero_alpha(&out) > 0);
    // Verify pixel at (0, 0) remains untouched (alpha=0).
    assert_eq!(pixel_bgra(&out, 0, 0)[3], 0);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn publishes_sparse_regions_for_masks() {
    init();

    let mut harness = make_harness(None);

    let mask = make_mask_buffer(4, 4, vec![1; 16]);
    let input = make_segmented_buffer(gst::ClockTime::ZERO, vec![(mask, 8, 8, 12, 12)], false);
    let out = harness.push_and_pull(input).expect("pull output buffer");

    // The element publishes the regions it drew via the shared rendered-regions
    // meta so downstream overlays steer their labels away. Read it by its
    // well-known registered name (no crate-internal access needed).
    let meta = gst::meta::CustomMeta::from_buffer(&out, "GstAnalyticsRenderedRegions")
        .expect("segmentation should publish rendered regions");
    let structure = meta.structure();
    let coords = structure.get::<gst::Array>("coords").expect("coords array");
    let owners = structure.get::<gst::Array>("owners").expect("owners array");
    let coords = coords.as_slice();
    let owners = owners.as_slice();

    // The meta packs this many i32 per region: x, y, w, h, coverage (0 = Solid,
    // 1 = Sparse), priority.
    const COORDS_PER_REGION: usize = 6;
    assert_eq!(coords.len() % COORDS_PER_REGION, 0);
    let region_count = coords.len() / COORDS_PER_REGION;
    assert!(region_count >= 1, "expected at least one mask region");

    let mut found = false;
    for i in 0..region_count {
        let coord = |j: usize| coords[i * COORDS_PER_REGION + j].get::<i32>().unwrap();
        let owner = owners[i].get::<String>().unwrap();
        if owner == "segmentationoverlay2" {
            // Masks are published as soft Sparse (coverage == 1), at the destination
            // rect they were drawn into (clamped to the frame), at the default
            // priority.
            assert_eq!(coord(4), 1, "mask coverage should be Sparse, not Solid");
            assert_eq!((coord(0), coord(1), coord(2), coord(3)), (8, 8, 12, 12));
            assert_eq!(coord(5), 0, "default element priority");
            found = true;
        }
    }
    assert!(
        found,
        "expected a segmentationoverlay2-owned Sparse mask region"
    );
}

#[test]
fn pipeline_large_mask_vector_scales_over_full_frame() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask = make_mask_buffer(8, 8, vec![1_u8; 64]);
    let input = make_segmented_buffer(
        gst::ClockTime::ZERO,
        vec![(mask, 0, 0, WIDTH as u32, HEIGHT as u32)],
        true,
    );

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);
    // Verify large mask is scaled and rendered over the full frame bounds.
    // The element should scale the 8x8 mask to fill the 64x64 region and render
    // more than 50% of pixels with non-zero alpha (the mask is all 1s).
    assert!(count_nonzero_alpha(&out) > (WIDTH * HEIGHT) / 2);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

/// A frame whose only segmentation is a 4x4 GRAY16 mask in `format`, every
/// pixel region `id`, covering the 16x16 rect at (8, 8).
fn make_gray16_segmented_buffer(format: gst_video::VideoFormat, id: u16) -> gst::Buffer {
    let pixel = match format {
        gst_video::VideoFormat::Gray16Le => id.to_le_bytes(),
        gst_video::VideoFormat::Gray16Be => id.to_be_bytes(),
        _ => unreachable!("not a GRAY16 format"),
    };
    let mut mask = gst::Buffer::from_mut_slice(pixel.repeat(4 * 4));
    gst_video::VideoMeta::add(
        mask.get_mut().unwrap(),
        gst_video::VideoFrameFlags::empty(),
        format,
        4,
        4,
    )
    .unwrap();

    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);
        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        relation
            .add_segmentation_mtd(
                mask,
                gst_analytics::SegmentationType::Semantic,
                &[id as u32],
                8,
                8,
                16,
                16,
            )
            .expect("failed to add segmentation metadata");
    }
    buffer
}

// GRAY16 masks let a segmentation carry more than 255 region ids, so each pixel
// is two bytes, in the byte order the mask format gives.
#[test]
fn pipeline_gray16_masks_draw_their_whole_region() {
    init();

    let mut colors = Vec::new();
    for format in [
        gst_video::VideoFormat::Gray16Le,
        gst_video::VideoFormat::Gray16Be,
    ] {
        let mut harness = make_harness(None);
        let out = harness
            .push_and_pull(make_gray16_segmented_buffer(format, 300))
            .expect("pull output buffer");

        // Region 300 (0x012c) fills the whole destination rect in one color;
        // reading the mask a byte at a time would see regions 0x2c and 0x01
        // alternating across the left half of the mask instead.
        let color = pixel_bgra(&out, 8, 8);
        assert_ne!(color[3], 0, "{format:?}: region 300 should be drawn");
        for y in 8..24 {
            for x in 8..24 {
                assert_eq!(
                    pixel_bgra(&out, x, y),
                    color,
                    "{format:?}: pixel ({x}, {y})"
                );
            }
        }
        assert_eq!(
            count_nonzero_alpha(&out),
            16 * 16,
            "{format:?}: nothing is drawn outside the rect"
        );
        colors.push(color);
    }

    assert_eq!(
        colors[0], colors[1],
        "byte order must not change the region"
    );
}

#[test]
fn pipeline_overlapping_masks_vector_composites_in_order() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let first_mask = make_mask_buffer(8, 8, vec![1_u8; 64]);
    let second_mask = make_mask_buffer(8, 8, vec![2_u8; 64]);
    let input = make_segmented_buffer(
        gst::ClockTime::ZERO,
        vec![(first_mask, 10, 10, 24, 24), (second_mask, 18, 18, 24, 24)],
        true,
    );

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);

    let first_only = pixel_bgra(&out, 12, 12);
    let overlap = pixel_bgra(&out, 22, 22);
    assert!(first_only[3] > 0);
    assert!(overlap[3] > 0);
    // Verify pixels have different colors in non-overlapping vs overlapping regions.
    assert_ne!(first_only, overlap);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn pipeline_selected_types_filters_mask_values() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(Some("person"));
    pipeline.set_state(gst::State::Playing).unwrap();

    // Values 1 and 2 map to "person" and "car" respectively through attached classification.
    let mask = make_mask_buffer(4, 4, vec![1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2]);
    let input = make_segmented_buffer(gst::ClockTime::ZERO, vec![(mask, 16, 16, 16, 16)], true);

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);

    let left_person = pixel_bgra(&out, 18, 18);
    let right_car = pixel_bgra(&out, 30, 18);
    // Verify left region (value 1="person", matches filter) is rendered with non-zero alpha.
    assert!(left_person[3] > 0);
    // Verify right region (value 2="car", does not match filter) has zero alpha.
    assert_eq!(right_car[3], 0);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn pipeline_selected_types_without_classification_still_renders_mask() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(Some("person"));
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask = make_mask_buffer(4, 4, vec![1_u8; 16]);
    let input = make_segmented_buffer(gst::ClockTime::ZERO, vec![(mask, 8, 8, 16, 16)], false);

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);
    // Verify mask is still rendered even without classification metadata.
    // The element should fall back to rendering all mask regions when selected-types
    // filtering cannot be applied due to missing classification data.
    assert!(count_nonzero_alpha(&out) > 0);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn pipeline_mask_is_clipped_to_frame_bounds() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask = make_mask_buffer(8, 8, vec![1_u8; 64]);
    let input = make_segmented_buffer(gst::ClockTime::ZERO, vec![(mask, 56, 56, 24, 24)], true);

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);
    // Verify pixel at (0, 0) has zero alpha. The mask starts at (56, 56) so the
    // top-left corner should not be rendered, confirming clipping to frame bounds.
    assert_eq!(pixel_bgra(&out, 0, 0)[3], 0);
    // Verify pixel at (63, 63) has non-zero alpha. The mask extends into the
    // bottom-right corner of the frame, confirming it is rendered up to the frame edge.
    assert!(pixel_bgra(&out, 63, 63)[3] > 0);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

// An upstream composition belongs to whoever attached it: a buffer carries one
// composition meta per producer and downstream renders all of them. Blending it
// in here as well would draw it twice.
#[test]
fn pipeline_leaves_upstream_composition_for_downstream_to_render() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let seg_mask = make_mask_buffer(4, 4, vec![1_u8; 16]);
    let mut input =
        make_segmented_buffer(gst::ClockTime::ZERO, vec![(seg_mask, 28, 28, 16, 16)], true);

    {
        let buffer_ref = input.get_mut().unwrap();
        attach_upstream_overlay_rect(buffer_ref, 4, 4, 8, 8, [0x00, 0x00, 0x80, 0x80]);
    }

    appsrc.push_buffer(input).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);
    // Verify pixel at (30, 30) has non-zero alpha. This is within the segmentation
    // mask region (28, 28, 16, 16), confirming this element blended its own masks.
    assert!(pixel_bgra(&out, 30, 30)[3] > 0);
    // Verify pixel at (6, 6) has zero alpha. This is within the upstream
    // composition rectangle (4, 4, 8, 8), which this element must not blend: it
    // stays on the buffer as its own meta for a downstream renderer.
    assert_eq!(pixel_bgra(&out, 6, 6)[3], 0);

    // Verify the upstream meta survived untouched: exactly one, holding only the
    // upstream rectangle.
    let metas: Vec<_> = out
        .iter_meta::<gst_video::VideoOverlayCompositionMeta>()
        .collect();
    assert_eq!(
        metas.len(),
        1,
        "upstream composition meta should pass through"
    );
    let overlay = metas[0].overlay();
    assert_eq!(overlay.n_rectangles(), 1);
    assert_eq!(
        overlay.rectangle(0).unwrap().render_rectangle(),
        (4, 4, 8, 8)
    );

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

// The attach path is where a merged composition would be visible as a duplicate:
// the element's own meta would carry a copy of the upstream rectangle while the
// upstream meta still holds the original, and consumers iterate every meta on the
// buffer (see gst_gl_overlay_compositor_upload_overlays).
#[test]
fn attached_composition_does_not_duplicate_upstream_rectangles() {
    init();

    let mut harness = gst_check::Harness::new("segmentationoverlay2");
    harness.add_propose_allocation_meta(gst_video::VideoOverlayCompositionMeta::meta_api(), None);
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    push_time_segment_to_harness(&mut harness);

    let seg_mask = make_mask_buffer(4, 4, vec![1_u8; 16]);
    let mut input =
        make_segmented_buffer(gst::ClockTime::ZERO, vec![(seg_mask, 28, 28, 16, 16)], true);
    {
        let buffer_ref = input.get_mut().unwrap();
        attach_upstream_overlay_rect(buffer_ref, 4, 4, 8, 8, [0x00, 0x00, 0x80, 0x80]);
    }

    assert_eq!(harness.push(input), Ok(gst::FlowSuccess::Ok));
    let out = harness.pull().unwrap();

    // Nothing was blended: this is the attach path.
    assert_eq!(count_nonzero_alpha(&out), 0);

    // Every rectangle across every composition meta on the buffer. The upstream
    // rectangle must appear exactly once, alongside our one mask rectangle.
    let rects: Vec<(i32, i32, u32, u32)> = out
        .iter_meta::<gst_video::VideoOverlayCompositionMeta>()
        .flat_map(|meta| {
            let overlay = meta.overlay();
            (0..overlay.n_rectangles())
                .map(|i| overlay.rectangle(i).unwrap().render_rectangle())
                .collect::<Vec<_>>()
        })
        .collect();

    assert_eq!(
        rects,
        vec![(4, 4, 8, 8), (28, 28, 16, 16)],
        "upstream rectangle must not be copied into this element's composition"
    );
}

// A flush does not renegotiate, so the attach mode negotiated before it must
// still hold after it; falling back to blending would fail outright on memory
// the element cannot map.
#[test]
fn attach_mode_survives_flush() {
    init();

    let mut harness = gst_check::Harness::new("segmentationoverlay2");
    harness.add_propose_allocation_meta(gst_video::VideoOverlayCompositionMeta::meta_api(), None);
    harness.set_src_caps_str("video/x-raw,format=BGRA,width=64,height=64,framerate=1/1");
    push_time_segment_to_harness(&mut harness);

    let segmented = |pts| {
        make_segmented_buffer(
            pts,
            vec![(make_mask_buffer(4, 4, vec![1_u8; 16]), 28, 28, 16, 16)],
            true,
        )
    };
    let is_attached = |buffer: &gst::Buffer| {
        count_nonzero_alpha(buffer) == 0
            && buffer
                .meta::<gst_video::VideoOverlayCompositionMeta>()
                .is_some()
    };

    assert_eq!(
        harness.push(segmented(gst::ClockTime::ZERO)),
        Ok(gst::FlowSuccess::Ok)
    );
    assert!(is_attached(&harness.pull().unwrap()));

    assert!(harness.push_event(gst::event::FlushStart::new()));
    assert!(harness.push_event(gst::event::FlushStop::new(true)));
    push_time_segment_to_harness(&mut harness);

    assert_eq!(
        harness.push(segmented(gst::ClockTime::from_mseconds(10))),
        Ok(gst::FlowSuccess::Ok)
    );
    assert!(
        is_attached(&harness.pull().unwrap()),
        "the composition must still be attached, not blended, after a flush"
    );
}

// A segment's color is a function of its value, so the same value looks the
// same however it was reached: whatever else is in the frame, whichever value
// appeared first, and on either side of a seek. The C element gets this by
// indexing its color table with the value; keying on allocation order instead
// would recolor a class whenever the stream was seeked.
#[test]
fn segment_colors_do_not_depend_on_what_was_seen_before() {
    init();

    let only_two = || {
        make_segmented_buffer(
            gst::ClockTime::ZERO,
            vec![(make_mask_buffer(4, 4, vec![2_u8; 16]), 16, 16, 16, 16)],
            true,
        )
    };
    let one_and_two = || {
        make_segmented_buffer(
            gst::ClockTime::ZERO,
            vec![(
                make_mask_buffer(4, 4, vec![1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2]),
                16,
                16,
                16,
                16,
            )],
            true,
        )
    };

    // Value 2 on its own.
    let mut harness = make_harness(None);
    assert_eq!(harness.push(only_two()), Ok(gst::FlowSuccess::Ok));
    let alone = pixel_bgra(&harness.pull().unwrap(), 20, 20);
    assert!(alone[3] > 0);

    // Value 2 in a frame where value 1 comes first.
    let mut harness = make_harness(None);
    assert_eq!(harness.push(one_and_two()), Ok(gst::FlowSuccess::Ok));
    let after_one = pixel_bgra(&harness.pull().unwrap(), 28, 20);
    assert_eq!(
        after_one, alone,
        "a segment's color must not depend on which values were seen before it"
    );

    // And across a flush, which is what a seek looks like to the element.
    let mut harness = make_harness(None);
    assert_eq!(harness.push(one_and_two()), Ok(gst::FlowSuccess::Ok));
    let before_flush = pixel_bgra(&harness.pull().unwrap(), 28, 20);

    assert!(harness.push_event(gst::event::FlushStart::new()));
    assert!(harness.push_event(gst::event::FlushStop::new(true)));
    push_time_segment_to_harness(&mut harness);

    // After the seek only value 2 is present, so allocation order differs.
    assert_eq!(harness.push(only_two()), Ok(gst::FlowSuccess::Ok));
    let after_flush = pixel_bgra(&harness.pull().unwrap(), 20, 20);
    assert_eq!(
        after_flush, before_flush,
        "a seek must not recolor a segment"
    );
}

// `hint-maximum-segment-type` spreads the hues, so it is an input to every
// color: changing it re-colors every segment, not just the ones seen from then
// on. Leaving already-seen values on the old hint would give a frame a mix of
// two palettes.
#[test]
fn pipeline_hint_change_recolors_every_segment() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask = |pts| {
        make_segmented_buffer(
            pts,
            vec![(
                make_mask_buffer(4, 4, vec![1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2]),
                16,
                16,
                16,
                16,
            )],
            true,
        )
    };

    appsrc
        .push_buffer(mask(gst::ClockTime::from_seconds(0)))
        .unwrap();
    let out_first = pull_buffer_from_appsink(&appsink);
    let first_person = pixel_bgra(&out_first, 18, 18);
    let first_car = pixel_bgra(&out_first, 30, 18);
    assert!(first_person[3] > 0);
    assert!(first_car[3] > 0);

    let overlay = pipeline
        .by_name("overlay")
        .expect("overlay element not found");
    overlay.set_property("hint-maximum-segment-type", 100_u32);

    appsrc
        .push_buffer(mask(gst::ClockTime::from_seconds(1)))
        .unwrap();
    let out_second = pull_buffer_from_appsink(&appsink);
    let second_person = pixel_bgra(&out_second, 18, 18);
    let second_car = pixel_bgra(&out_second, 30, 18);

    // Both segments were seen under the old hint, and both follow the new one.
    assert_ne!(
        second_person, first_person,
        "a hint change must re-color a segment already seen"
    );
    assert_ne!(second_car, first_car);
    assert!(second_person[3] > 0);
    assert!(second_car[3] > 0);

    appsrc.end_of_stream().unwrap();
    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn pipeline_runtime_property_changes_apply_in_playing() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask_first = make_mask_buffer(4, 4, vec![1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2]);
    let input_first = make_segmented_buffer(
        gst::ClockTime::from_seconds(0),
        vec![(mask_first, 16, 16, 16, 16)],
        true,
    );

    appsrc.push_buffer(input_first).unwrap();
    let out_first = pull_buffer_from_appsink(&appsink);

    let first_person = pixel_bgra(&out_first, 18, 18);
    let first_car = pixel_bgra(&out_first, 30, 18);
    assert!(first_person[3] > 0);
    assert!(first_car[3] > 0);

    let overlay = pipeline
        .by_name("overlay")
        .expect("overlay element not found");
    overlay.set_property("selected-types", "person");

    let mask_second = make_mask_buffer(4, 4, vec![1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2]);
    let input_second = make_segmented_buffer(
        gst::ClockTime::from_seconds(1),
        vec![(mask_second, 16, 16, 16, 16)],
        true,
    );

    appsrc.push_buffer(input_second).unwrap();
    let out_second = pull_buffer_from_appsink(&appsink);

    let second_person = pixel_bgra(&out_second, 18, 18);
    let second_car = pixel_bgra(&out_second, 30, 18);

    // The hint is untouched here, so the person color is unchanged: a color is a
    // function of the segment value and the hint, nothing else.
    assert_eq!(second_person, first_person);
    // Verify car segment is now filtered out (alpha=0) after selected-types="person" is set.
    assert_eq!(second_car[3], 0);

    appsrc.end_of_stream().unwrap();
    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn pipeline_selected_types_with_multiple_n_to_n_classifications_still_filters() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(Some("person"));
    pipeline.set_state(gst::State::Playing).unwrap();

    let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; BUFFER_SIZE]);
    {
        let buffer_ref = buffer.get_mut().unwrap();
        buffer_ref.set_pts(gst::ClockTime::ZERO);

        let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
        let mask = make_mask_buffer(4, 4, vec![1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1, 2, 2]);
        let seg_id = add_segmentation_mtd(&mut relation, mask, 16, 16, 16, 16);

        let classes_primary = [
            glib::Quark::from_str("background"),
            glib::Quark::from_str("person"),
            glib::Quark::from_str("car"),
            glib::Quark::from_str("dog"),
        ];
        let levels_primary = [1.0_f32, 1.0_f32, 1.0_f32, 1.0_f32];
        let cls_primary_id = {
            let cls = relation
                .add_cls_mtd(&levels_primary, &classes_primary)
                .unwrap();
            cls.id()
        };
        relation
            .set_relation(RelTypes::N_TO_N, seg_id, cls_primary_id)
            .unwrap();

        let classes_secondary = [
            glib::Quark::from_str("background"),
            glib::Quark::from_str("person"),
            glib::Quark::from_str("car"),
            glib::Quark::from_str("tree"),
        ];
        let levels_secondary = [1.0_f32, 1.0_f32, 1.0_f32, 1.0_f32];
        let cls_secondary_id = {
            let cls = relation
                .add_cls_mtd(&levels_secondary, &classes_secondary)
                .unwrap();
            cls.id()
        };
        relation
            .set_relation(RelTypes::N_TO_N, seg_id, cls_secondary_id)
            .unwrap();
    }

    appsrc.push_buffer(buffer).unwrap();
    appsrc.end_of_stream().unwrap();

    let out = pull_buffer_from_appsink(&appsink);
    let left_person = pixel_bgra(&out, 18, 18);
    let right_car = pixel_bgra(&out, 30, 18);
    // Verify person segment (value 1, matches filter) renders with non-zero alpha.
    assert!(left_person[3] > 0);
    // Verify car segment (value 2, doesn't match filter) has zero alpha.
    assert_eq!(right_car[3], 0);

    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn pipeline_no_metadata_frame_reuses_then_expires_previous_overlay() {
    init();

    let (pipeline, appsrc, appsink) = make_pipeline(None);
    pipeline.set_state(gst::State::Playing).unwrap();

    let mask = make_mask_buffer(4, 4, vec![1_u8; 16]);
    let input_first = make_segmented_buffer(
        gst::ClockTime::from_seconds(0),
        vec![(mask, 16, 16, 16, 16)],
        true,
    );

    appsrc.push_buffer(input_first).unwrap();
    let out_first = pull_buffer_from_appsink(&appsink);
    let first_overlay_px = pixel_bgra(&out_first, 18, 18);
    assert!(first_overlay_px[3] > 0);

    let input_second = make_plain_buffer(gst::ClockTime::from_mseconds(500));
    appsrc.push_buffer(input_second).unwrap();
    let out_second = pull_buffer_from_appsink(&appsink);

    let second_overlay_px = pixel_bgra(&out_second, 18, 18);
    assert!(second_overlay_px[3] > 0);

    let input_third = make_plain_buffer(gst::ClockTime::from_mseconds(1500));
    appsrc.push_buffer(input_third).unwrap();
    let out_third = pull_buffer_from_appsink(&appsink);
    let third_overlay_px = pixel_bgra(&out_third, 18, 18);
    assert_eq!(third_overlay_px[3], 0);

    appsrc.end_of_stream().unwrap();
    wait_for_pipeline_eos(&pipeline);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn flush_stop_clears_stale_overlay_and_resumes_processing() {
    init();

    let mut harness = make_harness(None);

    assert_eq!(
        harness.push(make_segmented_buffer(
            gst::ClockTime::ZERO,
            vec![(make_mask_buffer(4, 4, vec![1_u8; 16]), 16, 16, 16, 16)],
            true,
        )),
        Ok(gst::FlowSuccess::Ok)
    );
    let first = harness.pull().unwrap();
    assert!(buffer_has_drawn_pixels(&first));

    // Initiate flush sequence.
    assert!(harness.push_event(gst::event::FlushStart::new()));
    assert_eq!(
        harness.push(make_plain_buffer(gst::ClockTime::from_mseconds(10))),
        Err(gst::FlowError::Flushing)
    );

    // Complete flush sequence.
    assert!(harness.push_event(gst::event::FlushStop::new(true)));
    push_time_segment_to_harness(&mut harness);

    assert_eq!(
        harness.push(make_plain_buffer(gst::ClockTime::from_mseconds(20))),
        Ok(gst::FlowSuccess::Ok)
    );
    let cleared = harness.pull().unwrap();
    // Verify no overlay is drawn. FLUSH_STOP should have cleared cached composition state.
    assert!(!buffer_has_drawn_pixels(&cleared));

    assert_eq!(
        harness.push(make_segmented_buffer(
            gst::ClockTime::from_mseconds(30),
            vec![(make_mask_buffer(4, 4, vec![1_u8; 16]), 16, 16, 16, 16)],
            true,
        )),
        Ok(gst::FlowSuccess::Ok)
    );
    let resumed = harness.pull().unwrap();
    assert!(buffer_has_drawn_pixels(&resumed));
}
