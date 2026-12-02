// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
#![allow(clippy::non_send_fields_in_send_ty, unused_doc_comments)]

/**
 * plugin-overlays:
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;

mod color;
mod composition;
mod coordination;
mod geometry;
mod keypointsoverlay;
mod lifecycle;
mod meta_transform;
mod objectdetectionoverlay;
mod placement;
mod render;
mod segmentationoverlay;
mod textoverlay;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    // Register the cross-element rendered-regions meta so overlay elements can
    // coordinate placement.
    plugin.set_static_features_flag();
    coordination::register();
    objectdetectionoverlay::register(plugin)?;
    segmentationoverlay::register(plugin)?;
    keypointsoverlay::register(plugin)?;
    textoverlay::register(plugin)?;
    Ok(())
}

gst::plugin_define!(
    overlays,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "MPL-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
