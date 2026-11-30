// Copyright (C) 2026 Collabora
//  @author: Daniel Morin <daniel.morin@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-tensordecodebin2
 * @short_description: Find and instantiate compatible tensor decoder
 *
 * This element instantiates a tensor decoder compatible with upstream caps.
 *
 * ## Example launch command:
 * |[
 * gst-launch-1.0 filesrc location=/onnx-models/images/bus.jpg \
 *   ! jpegdec ! videoconvert ! onnxinference execution-provider=cpu \
 *     model-file=/onnx-models/models/ssd_mobilenet_v1_coco.onnx \
 *   ! tensordecodebin2 ! objectdetectionoverlay ! videoconvert ! imagefreeze \
 *   ! autovideosink
 * ]| Assuming the model is an object detection model this pipeline will instantiate
 * a tensor decoder compatible with the upstream tensor caps.
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::prelude::*;

mod imp;

glib::wrapper! {
    pub struct TensorDecodeBin(ObjectSubclass<imp::TensorDecodeBin>) @extends gst::Bin, gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    // The alias registered below is a subtype of this type, which is also the type of
    // "tensordecodebin2". Mark it as plugin API so the documentation can resolve the parent type.
    TensorDecodeBin::static_type().mark_as_plugin_api(gst::PluginAPIFlags::empty());

    gst::Element::register(
        Some(plugin),
        "tensordecodebin2",
        gst::Rank::NONE,
        TensorDecodeBin::static_type(),
    )?;

    // The C implementation was removed from the tensordecoders plugin in GStreamer 1.29.2.1, so
    // only take over its element name from that version on.
    if gst::version() >= (1, 29, 2, 1) {
        // A type can only be registered under a single element name, so the alias needs its own
        // type.
        let subtype = glib::subclass::register_subtype::<TensorDecodeBin, _>(
            TensorDecodeBin::static_type(),
            "GstRsTensorDecodeBin",
            glib::TypeFlags::empty(),
            |_| {},
        );
        gst::Element::register(Some(plugin), "tensordecodebin", gst::Rank::NONE, subtype)?;
    }

    Ok(())
}
