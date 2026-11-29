// GStreamer RTP Stream Depayloader and Payloader
//
// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::glib;
use gst::prelude::*;

pub mod streamdepay;
pub mod streampay;
pub mod utils;

glib::wrapper! {
    pub struct StreamDepay(ObjectSubclass<streamdepay::StreamDepay>) @extends gst::Element, gst::Object;
}

glib::wrapper! {
    pub struct StreamPay(ObjectSubclass<streampay::StreamPay>) @extends gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "rtpstreamdepay2",
        gst::Rank::NONE,
        StreamDepay::static_type(),
    )?;

    gst::Element::register(
        Some(plugin),
        "rtpstreampay2",
        gst::Rank::NONE,
        StreamPay::static_type(),
    )
}

#[allow(clippy::module_inception)]
#[cfg(test)]
mod tests;
