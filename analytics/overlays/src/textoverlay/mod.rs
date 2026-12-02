// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-analyticstextoverlay
 * @see_also: onnxtensorinference, crafttensordec, ctctexttensordec
 *
 * Renders text from analytics metadata on video frames
 *
 * This element reads text from `GstAnalyticsTextMtd` and renders it as a
 * video overlay. The overlay is attached as `GstVideoOverlayCompositionMeta`
 * when supported by downstream, or blended directly into system-memory video
 * frames otherwise
 *
 * Text related to a `GstAnalyticsODMtd` is rendered near the detected region,
 * with its detection box drawn when `draw-boxes` is enabled (the default).
 *
 * This example uses EasyOCR models to detect text regions and recognize the
 * text in each region. The overlay draws the detection boxes and recognized
 * text on the original image.
 *
 * |[
 * gst-launch-1.0 filesrc location=/PATH/TO/image.jpg ! \
 *     decodebin ! videoconvertscale ! \
 *     videotensorpreproc model-info=/PATH/TO/detector.onnx.modelinfo ! \
 *     onnxtensorinference execution-provider=cpu model-file=/PATH/TO/detector.onnx ! \
 *     crafttensordec group-text-box=true ! \
 *     videotensorpreproc model-info=/PATH/TO/recognizer.onnx.modelinfo ! \
 *     onnxtensorinference execution-provider=cpu model-file=/PATH/TO/recognizer.onnx ! \
 *     ctctexttensordec dictionary-file=/PATH/TO/easyocr-onnx-float-english-g2-dict.txt ! \
 *     videoconvert ! imagefreeze ! analyticstextoverlay ! autovideosink
 * ]|
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::prelude::*;

mod imp;
mod renderer;

glib::wrapper! {
    pub struct AnalyticsTextOverlay(ObjectSubclass<imp::AnalyticsTextOverlay>)
        @extends gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "analyticstextoverlay",
        gst::Rank::NONE,
        AnalyticsTextOverlay::static_type(),
    )
}
