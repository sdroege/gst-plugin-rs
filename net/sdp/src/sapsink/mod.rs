// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

#![allow(unused_doc_comments)]

use gst::glib;
use gst::prelude::*;

mod imp;

glib::wrapper! {
    pub struct SapSink(ObjectSubclass<imp::SapSink>) @extends gst::Bin, gst::Element, gst::Object, @implements gst::ChildProxy;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    #[cfg(feature = "doc")]
    {
        crate::common::RtpProfile::static_type().mark_as_plugin_api(gst::PluginAPIFlags::empty());
        crate::common::sendpad::SinkPad::static_type()
            .mark_as_plugin_api(gst::PluginAPIFlags::empty());
    }

    gst::Element::register(
        Some(plugin),
        "sapsink",
        gst::Rank::NONE,
        SapSink::static_type(),
    )
}
