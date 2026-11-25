// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::glib;
use gst::prelude::*;

pub mod imp;

glib::wrapper! {
    pub struct ClassifierTensorDec(ObjectSubclass<imp::ClassifierTensorDec>) @extends gst_base::BaseTransform, gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    // Register the subclass only if the GStreamer version is 1.30.0 or higher
    // since the C element was removed then.
    if gst::version() >= (1, 29, 2, 1) {
        let subtype = glib::subclass::register_subtype::<ClassifierTensorDec, _>(
            ClassifierTensorDec::static_type(),
            "GstRsClassifierTensorDecoder",
            glib::TypeFlags::empty(),
            |_| {},
        );
        gst::Element::register(
            Some(plugin),
            "classifiertensordecoder",
            gst::Rank::NONE,
            subtype,
        )?;
    }
    gst::Element::register(
        Some(plugin),
        "classifiertensordec",
        gst::Rank::PRIMARY,
        ClassifierTensorDec::static_type(),
    )
}
