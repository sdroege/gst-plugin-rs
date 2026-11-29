// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/> .
//
// SPDX-License-Identifier: MPL-2.0

use gst::{glib, prelude::*};

mod pngparse;

/**
 * SECTION:element-pngparse2
 * @title: pngparse2
 *
 * pngparse takes a data stream as input and packetises it into individual PNG frames.
 *
 * ## Example launch line
 * |[
 * gst-launch-1.0 -t filesrc location=image.png ! pngparse2 ! pngdec ! imagefreeze ! videoconvert ! autovideosink
 * ]| This pipeline parses and decodes a PNG image file and displays it on the screen, with
 * imagefreeze turning the single image into a continuous stream of repeat images.
 */

glib::wrapper! {
    pub struct PngParse(ObjectSubclass<pngparse::PngParse>) @extends gst_base::BaseParse, gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "pngparse2",
        gst::Rank::PRIMARY + 1,
        PngParse::static_type(),
    )
}

#[allow(clippy::module_inception)]
#[cfg(test)]
mod tests;
