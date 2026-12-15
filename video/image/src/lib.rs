// SPDX-FileCopyrightText: 2026 Amyspark <amy@centricular.com>
// SPDX-License-Identifier: MPL-2.0
#![allow(clippy::non_send_fields_in_send_ty, unused_doc_comments)]

/**
 * plugin-imagers:
 *
 * Since: plugins-rs-0.16
 */
use gst::glib;

mod buffer;
#[macro_use]
mod caps;
mod cicp;
pub mod format;

mod anim;
mod decoder;
mod encoder;
mod overlay;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    #[cfg(feature = "v1_30")]
    plugin.set_static_features_flag();

    encoder::register(plugin)?;
    overlay::register(plugin)?;
    decoder::register(plugin)?;
    anim::register(plugin)?;
    Ok(())
}

gst::plugin_define!(
    imagers,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "MPL-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
