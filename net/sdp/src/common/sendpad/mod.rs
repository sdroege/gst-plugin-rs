// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! Request sink pad of the elements that send an SDP session.

#![allow(unused_doc_comments)]

use gst::glib;
use gst::subclass::prelude::*;

mod imp;

/**
 * GstSdpSinkPad:
 *
 * Request sink pad of an element that sends an SDP session, representing one
 * media stream with a configurable destination.
 *
 * Since: plugins-rs-0.16.0
 */
glib::wrapper! {
    pub struct SinkPad(ObjectSubclass<imp::SinkPad>)
        @extends gst::GhostPad, gst::ProxyPad, gst::Pad, gst::Object;
}

/// Result of checking caps against the caps a stream was started with.
#[derive(Debug, PartialEq, Eq)]
pub enum CapsStatus {
    /// The pad had no caps before, these are now stored.
    Stored,
    /// The caps are equivalent to the stored ones.
    Same,
    /// The caps differ from the stored ones.
    Conflict,
}

impl SinkPad {
    /// Configured destination of this stream, port 0 if unset.
    pub fn dest(&self) -> (Option<String>, u16) {
        self.imp().dest()
    }

    pub fn caps(&self) -> Option<gst::Caps> {
        self.imp().caps()
    }

    /// Clears the per-stream state, e.g. when going back to READY so the
    /// next start waits for new caps.
    pub fn reset(&self) {
        self.imp().reset();
    }

    /// Checks `caps` against the caps stored on the pad. The first caps are
    /// stored, later ones have to describe the same set of payload types.
    pub fn check_caps(&self, caps: &gst::Caps) -> CapsStatus {
        self.imp().check_caps(caps)
    }
}
