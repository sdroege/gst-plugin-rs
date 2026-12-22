// Copyright (C) 2026 Collabora Ltd
//  @author: Daniel Morin <daniel.morin@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

#![cfg(feature = "v1_30")]

use gst::prelude::*;

const GROUP_ID: &str = "image-rgb-hwc-out";
const WIDTH: i32 = 8;
const HEIGHT: i32 = 4;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstrsanalytics::plugin_register_static().unwrap();
    });
}

/// Builds image caps declaring the group
fn image_caps(dims: &[i32]) -> gst::Caps {
    gst_video::VideoCapsBuilder::new()
        .format(gst_video::VideoFormat::Rgb)
        .width(WIDTH)
        .height(HEIGHT)
        .framerate(gst::Fraction::new(30, 1))
        .field(
            "tensors",
            gst::Structure::builder("tensorgroups")
                .field(
                    GROUP_ID,
                    gst::UniqueList::new([gst::Caps::builder("tensor/strided")
                        .field("tensor-id", GROUP_ID)
                        .field(
                            "dims",
                            gst::Array::from_values(dims.iter().map(|d| d.to_send_value())),
                        )
                        .field("dims-order", "row-major")
                        .field("type", "float32")
                        .build()]),
                )
                .build(),
        )
        .build()
}

fn explicit_batch_size_caps() -> gst::Caps {
    image_caps(&[1, HEIGHT, WIDTH, 3])
}

fn implicit_batch_size_caps() -> gst::Caps {
    image_caps(&[HEIGHT, WIDTH, 3])
}

fn sink_pad(element: &gst::Element) -> gst::Pad {
    element.static_pad("sink").unwrap()
}

#[test]
fn accept_fixated_template() {
    init();

    let element = gst::ElementFactory::make("zerodcetensordec")
        .build()
        .unwrap();
    let pad = sink_pad(&element);

    let mut template_caps = pad.pad_template().unwrap().caps().to_owned();
    template_caps.fixate();
    assert!(template_caps.is_fixed());
    assert!(pad.query_accept_caps(&template_caps));
}

#[test]
fn accepts_batched_and_unbatched() {
    init();

    let element = gst::ElementFactory::make("zerodcetensordec")
        .build()
        .unwrap();
    let pad = sink_pad(&element);

    assert!(pad.query_accept_caps(&explicit_batch_size_caps()));
    assert!(pad.query_accept_caps(&implicit_batch_size_caps()));
}

#[test]
fn tensor_height_and_width_follow_frame_size() {
    init();

    let mut h = gst_check::Harness::new("zerodcetensordec");
    h.set_sink_caps(
        gst_video::VideoCapsBuilder::new()
            .format(gst_video::VideoFormat::Rgb)
            .width(WIDTH)
            .height(HEIGHT)
            .framerate(gst::Fraction::new(30, 1))
            .build(),
    );

    let element = h.element().unwrap();
    let pad = sink_pad(&element);

    let compatible = |caps: &gst::Caps| !pad.query_caps(Some(caps)).is_empty();
    assert!(compatible(&explicit_batch_size_caps()));
    assert!(compatible(&implicit_batch_size_caps()));
    assert!(!compatible(&image_caps(&[1, HEIGHT + 1, WIDTH, 3])));
    assert!(!compatible(&image_caps(&[HEIGHT, WIDTH + 1, 3])));
}

/// Verify negotiation completes with the batched and the unbatched tensor
#[test]
fn negotiates_batched_and_unbatched() {
    init();

    for caps in [explicit_batch_size_caps(), implicit_batch_size_caps()] {
        let mut h = gst_check::Harness::new("zerodcetensordec");
        h.set_src_caps(caps.clone());

        let element = h.element().unwrap();
        let negotiated = sink_pad(&element)
            .current_caps()
            .unwrap_or_else(|| panic!("{caps:?} was not negotiated"));
        assert_eq!(negotiated, caps);
    }
}
