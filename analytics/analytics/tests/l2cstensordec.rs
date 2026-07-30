// Copyright (C) 2026 Collabora Ltd
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

#![cfg(feature = "v1_30")]

use gst::glib;
use gst::prelude::*;
use gst_analytics::AnalyticsMetaRefExt;

const NUM_BINS: usize = 4;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstrsanalytics::plugin_register_static().unwrap();
    });
}

fn make_caps(group_id: &str, yaw_id: &str, pitch_id: &str, num_bins: usize) -> gst::Caps {
    let tensor_caps = |tensor_id| {
        gst::Caps::builder("tensor/strided")
            .field("tensor-id", tensor_id)
            .field(
                "dims",
                gst::Array::from_values([1i32.to_send_value(), (num_bins as i32).to_send_value()]),
            )
            .field("dims-order", "row-major")
            .field("type", "float32")
            .build()
    };

    gst::Caps::builder("video/x-raw")
        .field(
            "tensors",
            gst::Structure::builder("tensorgroups")
                .field(
                    group_id,
                    gst::UniqueList::new([tensor_caps(yaw_id), tensor_caps(pitch_id)]),
                )
                .build(),
        )
        .build()
}

fn make_tensor(id: &str, values: &[f32]) -> gst_analytics::Tensor {
    let data = values
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect::<Vec<_>>();

    gst_analytics::Tensor::new_simple(
        glib::Quark::from_str(id),
        gst_analytics::TensorDataType::Float32,
        gst::Buffer::from_mut_slice(data),
        gst_analytics::TensorDimOrder::RowMajor,
        &[1, values.len()],
    )
}

fn decode(
    group_id: &str,
    yaw_id: &str,
    pitch_id: &str,
    yaw_values: &[f32],
    pitch_values: &[f32],
) -> gst::Buffer {
    decode_with_caps(
        group_id,
        yaw_id,
        pitch_id,
        NUM_BINS,
        yaw_id,
        pitch_id,
        yaw_values,
        pitch_values,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_with_caps(
    caps_group_id: &str,
    caps_yaw_id: &str,
    caps_pitch_id: &str,
    caps_num_bins: usize,
    yaw_id: &str,
    pitch_id: &str,
    yaw_values: &[f32],
    pitch_values: &[f32],
) -> gst::Buffer {
    init();

    let element = gst::ElementFactory::make("l2cstensordec").build().unwrap();
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.set_src_caps(make_caps(
        caps_group_id,
        caps_yaw_id,
        caps_pitch_id,
        caps_num_bins,
    ));
    harness.play();

    let mut buffer = gst::Buffer::new();
    let mut meta = gst_analytics::TensorMeta::add(buffer.make_mut());
    meta.set(
        [
            make_tensor(yaw_id, yaw_values),
            make_tensor(pitch_id, pitch_values),
        ]
        .into(),
    );

    harness.push_and_pull(buffer).unwrap()
}

fn assert_orientation(buffer: &gst::Buffer) {
    let relation = buffer
        .meta::<gst_analytics::AnalyticsRelationMeta>()
        .unwrap();
    let orientation = relation
        .mtd::<gst_analytics::AnalyticsOrientationMtd>(0)
        .unwrap();
    let angles = orientation.angles().unwrap();

    assert!(angles.yaw.abs() < 1e-5);
    assert!(angles.pitch.abs() < 1e-5);
}

#[test]
fn decodes_logits_tensors() {
    let buffer = decode(
        "l2cs-net-out",
        "hopenet-out-yaw",
        "hopenet-out-pitch",
        &[-100.0, -100.0, 100.0, -100.0],
        &[-100.0, -100.0, 100.0, -100.0],
    );

    assert_orientation(&buffer);
}

#[test]
fn decodes_softmaxed_tensors_without_reapplying_softmax() {
    let buffer = decode(
        "l2cs-net-softmaxed-out",
        "hopenet-softmaxed-out-yaw",
        "hopenet-softmaxed-out-pitch",
        &[0.0, 0.0, 1.0, 0.0],
        &[0.0, 0.0, 1.0, 0.0],
    );

    assert_orientation(&buffer);
}

#[test]
fn decodes_tensor_meta_when_negotiated_caps_describe_an_alternate_group() {
    let buffer = decode_with_caps(
        "l2cs-net-out",
        "hopenet-out-yaw",
        "hopenet-out-pitch",
        1,
        "hopenet-softmaxed-out-yaw",
        "hopenet-softmaxed-out-pitch",
        &[0.0, 0.0, 1.0, 0.0],
        &[0.0, 0.0, 1.0, 0.0],
    );

    assert_orientation(&buffer);
}

#[test]
fn converts_gaze_directions_to_orientation_convention() {
    for (group_id, yaw_id, pitch_id, off, on) in [
        (
            "l2cs-net-out",
            "hopenet-out-yaw",
            "hopenet-out-pitch",
            -100.0,
            100.0,
        ),
        (
            "l2cs-net-softmaxed-out",
            "hopenet-softmaxed-out-yaw",
            "hopenet-softmaxed-out-pitch",
            0.0,
            1.0,
        ),
    ] {
        for (yaw_bin, pitch_bin, expected_yaw, expected_pitch) in [
            (40, 50, 20.0, 20.0),
            (50, 40, -20.0, -20.0),
            (45, 45, 0.0, 0.0),
        ] {
            let mut yaw = [off; 90];
            let mut pitch = [off; 90];
            yaw[yaw_bin] = on;
            pitch[pitch_bin] = on;
            let buffer = decode_with_caps(
                group_id, yaw_id, pitch_id, 90, yaw_id, pitch_id, &yaw, &pitch,
            );
            let relation = buffer
                .meta::<gst_analytics::AnalyticsRelationMeta>()
                .unwrap();
            let orientation = relation
                .mtd::<gst_analytics::AnalyticsOrientationMtd>(0)
                .unwrap();
            let angles = orientation.angles().unwrap();

            assert!((angles.yaw - expected_yaw).abs() < 1e-5);
            assert!((angles.pitch - expected_pitch).abs() < 1e-5);
        }
    }
}

#[test]
fn angle_span_sets_the_bin_width_and_the_default_offset() {
    init();

    // 28 bins of 3 degrees spanning 84 degrees
    let element = gst::ElementFactory::make("l2cstensordec")
        .property("angle-span", 84.0f32)
        .build()
        .unwrap();
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.set_src_caps(make_caps(
        "l2cs-net-out",
        "hopenet-out-yaw",
        "hopenet-out-pitch",
        28,
    ));
    harness.play();

    let mut yaw = [-100.0; 28];
    let mut pitch = [-100.0; 28];
    yaw[20] = 100.0;
    pitch[10] = 100.0;

    let mut buffer = gst::Buffer::new();
    let mut meta = gst_analytics::TensorMeta::add(buffer.make_mut());
    meta.set(
        [
            make_tensor("hopenet-out-yaw", &yaw),
            make_tensor("hopenet-out-pitch", &pitch),
        ]
        .into(),
    );
    let buffer = harness.push_and_pull(buffer).unwrap();

    let relation = buffer
        .meta::<gst_analytics::AnalyticsRelationMeta>()
        .unwrap();
    let orientation = relation
        .mtd::<gst_analytics::AnalyticsOrientationMtd>(0)
        .unwrap();
    let angles = orientation.angles().unwrap();

    // Yaw bin 20 is at 20 * 3 minus the default offset of half-span, which is 18 degrees.
    // The yaw is flipped as L2CS yaw increases towards the image left, unlike the
    // orientation metadata, so it is -18.
    // The pitch is not flipped: bin 10 is -12 degrees.
    assert!((angles.yaw + 18.0).abs() < 1e-5);
    assert!((angles.pitch + 12.0).abs() < 1e-5);
}
