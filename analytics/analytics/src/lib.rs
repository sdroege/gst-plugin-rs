// Copyright (C) 2024 Benjamin Gaignard <benjamin.gaignard@collabora.com>
// Copyright (C) 2025 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
#![allow(clippy::non_send_fields_in_send_ty, unused_doc_comments)]

/**
 * plugin-rsanalytics:
 *
 * Since: plugins-rs-0.14.0
 */
use gst::glib;

pub(crate) const ONVIF_METADATA_SCHEMA: &str = "http://www.onvif.org/ver10/schema";
pub(crate) const ONVIF_METADATA_PREFIX: &str = "tt";

// helpers builds on gst_analytics::image_util, which is gated on v1_28, and is
// only consumed by the v1_28+ tensor decoders below.
#[cfg(feature = "v1_28")]
mod helpers;
mod onvifmeta2relationmeta;
mod relationmeta2onvifmeta;

#[cfg(feature = "v1_28")]
mod combiner;
#[cfg(feature = "v1_28")]
mod splitter;

#[cfg(feature = "v1_28")]
mod classifiertensordec;
#[cfg(feature = "v1_28")]
mod ssdmobilenettensordec;
#[cfg(feature = "v1_28")]
mod tensordecodebin;
#[cfg(feature = "v1_28")]
mod yolotensordec;
#[cfg(feature = "v1_30")]
mod zerodcetensordec;

#[cfg(feature = "v1_30")]
mod hand;

#[cfg(feature = "v1_30")]
mod ctctexttensordec;

#[cfg(feature = "v1_30")]
mod pipnettensordec;

#[cfg(feature = "v1_30")]
mod crafttensordec;

#[cfg(feature = "v1_30")]
mod bytetracker;

#[cfg(feature = "v1_30")]
mod videotensorpreproc;

#[cfg(feature = "v1_30")]
mod facemeshtensordec;

#[cfg(feature = "v1_30")]
mod whisper;

#[cfg(feature = "v1_30")]
mod l2cstensordec;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    #[cfg(feature = "v1_30")]
    plugin.set_static_features_flag();

    relationmeta2onvifmeta::register(plugin)?;
    onvifmeta2relationmeta::register(plugin)?;

    if !gst::meta::CustomMeta::is_registered("OnvifXMLFrameMeta") {
        gst::meta::CustomMeta::register("OnvifXMLFrameMeta", &[]);
    }

    #[cfg(feature = "v1_28")]
    {
        combiner::register(plugin)?;
        splitter::register(plugin)?;
    }

    #[cfg(feature = "v1_28")]
    classifiertensordec::register(plugin)?;

    #[cfg(feature = "v1_28")]
    ssdmobilenettensordec::register(plugin)?;

    #[cfg(feature = "v1_28")]
    yolotensordec::register(plugin)?;

    #[cfg(feature = "v1_28")]
    tensordecodebin::register(plugin)?;

    #[cfg(feature = "v1_30")]
    zerodcetensordec::register(plugin)?;

    #[cfg(feature = "v1_30")]
    hand::register(plugin)?;

    #[cfg(feature = "v1_30")]
    ctctexttensordec::register(plugin)?;

    #[cfg(feature = "v1_30")]
    pipnettensordec::register(plugin)?;

    #[cfg(feature = "v1_30")]
    crafttensordec::register(plugin)?;

    #[cfg(feature = "v1_30")]
    bytetracker::register(plugin)?;

    #[cfg(feature = "v1_30")]
    videotensorpreproc::register(plugin)?;

    #[cfg(feature = "v1_30")]
    facemeshtensordec::register(plugin)?;

    #[cfg(feature = "v1_30")]
    whisper::register(plugin)?;

    #[cfg(feature = "v1_30")]
    l2cstensordec::register(plugin)?;

    Ok(())
}

gst::plugin_define!(
    rsanalytics,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "MPL-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
