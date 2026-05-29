// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;

pub(crate) const DEFAULT_EXPIRE_OVERLAY: u64 = 1_000_000_000;

/// The shared `expire-overlay` GObject property, shared by all overlays.
pub(crate) fn expire_overlay_param_spec() -> glib::ParamSpec {
    glib::ParamSpecUInt64::builder("expire-overlay")
        .nick("Expire overlay")
        .blurb("Duration in nanoseconds to keep last overlay when metadata is missing")
        .minimum(0)
        .maximum(u64::MAX)
        .default_value(DEFAULT_EXPIRE_OVERLAY)
        .mutable_playing()
        .build()
}

/// Whether an overlay with no fresh analytics metadata should keep drawing the
/// last one it built.
///
/// Mirrors the C elements' `expire-overlay` semantics: `u64::MAX`.
/// A (`GST_CLOCK_TIME_NONE`) never expires, and a buffer with no usable running
/// time keeps the last overlay rather than dropping it.
///
/// A `discont` buffer drops the overlay, because otherwise after a seek
/// the elapsed time saturates to 0 and the old overlay is reused forever.
pub fn should_reuse_cached_overlay(
    running_time: Option<gst::ClockTime>,
    last_update_running_time: Option<gst::ClockTime>,
    expire_overlay: u64,
    discont: bool,
) -> bool {
    if discont {
        return false;
    }

    let Some(last_update_running_time) = last_update_running_time else {
        return false;
    };

    if expire_overlay == u64::MAX {
        return true;
    }

    let Some(running_time) = running_time else {
        return true;
    };

    let elapsed = running_time
        .nseconds()
        .saturating_sub(last_update_running_time.nseconds());
    elapsed < expire_overlay
}
