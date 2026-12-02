// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_analytics::AnalyticsRelationMeta;
use std::sync::{LazyLock, Mutex};

use crate::composition::{self, FrameContext, OverlayCore, OverlayElement};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "analyticstextoverlay",
        gst::DebugColorFlags::empty(),
        Some("Analytics text overlay"),
    )
});

const DEFAULT_DRAW_BOXES: bool = true;
const DEFAULT_LABELS_COLOR: u32 = 0xffff_ffff;
const DEFAULT_BOX_OUTLINE_COLOR: u32 = 0xffc0_c0c0;
const DEFAULT_BOX_OUTLINE_WIDTH: f64 = 3.0;

#[derive(Clone, Copy)]
pub(super) struct Settings {
    pub(super) draw_boxes: bool,
    pub(super) labels_color: u32,
    pub(super) box_outline_color: u32,
    pub(super) box_outline_width: f64,
    expire_overlay: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            draw_boxes: DEFAULT_DRAW_BOXES,
            labels_color: DEFAULT_LABELS_COLOR,
            box_outline_color: DEFAULT_BOX_OUTLINE_COLOR,
            box_outline_width: DEFAULT_BOX_OUTLINE_WIDTH,
            expire_overlay: crate::lifecycle::DEFAULT_EXPIRE_OVERLAY,
        }
    }
}

#[derive(Default)]
struct OverlayCache {
    composition: Option<gst_video::VideoOverlayComposition>,
    last_update_running_time: Option<gst::ClockTime>,
}

pub struct AnalyticsTextOverlay {
    core: OverlayCore,
    settings: Mutex<Settings>,
    overlay_cache: Mutex<OverlayCache>,
}

#[glib::object_subclass]
impl ObjectSubclass for AnalyticsTextOverlay {
    const NAME: &'static str = "GstAnalyticsTextOverlay";
    type Type = super::AnalyticsTextOverlay;
    type ParentType = gst::Element;

    fn new() -> Self {
        Self {
            core: OverlayCore::new::<Self>(),
            settings: Mutex::default(),
            overlay_cache: Mutex::default(),
        }
    }
}

impl ObjectImpl for AnalyticsTextOverlay {
    fn constructed(&self) {
        self.parent_constructed();
        self.core.add_pads(&*self.obj());
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecBoolean::builder("draw-boxes")
                    .nick("Draw Boxes")
                    .blurb("Draw detection boxes associated with text")
                    .default_value(DEFAULT_DRAW_BOXES)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt::builder("labels-color")
                    .nick("Labels color")
                    .blurb("Text labels color in ARGB format")
                    .default_value(DEFAULT_LABELS_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt::builder("box-outline-color")
                    .nick("Box outline color")
                    .blurb("Outline color for object detection boxes in ARGB format")
                    .default_value(DEFAULT_BOX_OUTLINE_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecDouble::builder("box-outline-width")
                    .nick("Box outline width")
                    .blurb("Outline width in pixels for object detection boxes")
                    .minimum(1.0)
                    .maximum(10.0)
                    .default_value(DEFAULT_BOX_OUTLINE_WIDTH)
                    .mutable_playing()
                    .build(),
                crate::lifecycle::expire_overlay_param_spec(),
            ]
        });
        &PROPERTIES
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = self.settings.lock().unwrap();
        match pspec.name() {
            "draw-boxes" => settings.draw_boxes = value.get().unwrap(),
            "labels-color" => settings.labels_color = value.get().unwrap(),
            "box-outline-color" => settings.box_outline_color = value.get().unwrap(),
            "box-outline-width" => settings.box_outline_width = value.get().unwrap(),
            "expire-overlay" => settings.expire_overlay = value.get().unwrap(),
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "draw-boxes" => settings.draw_boxes.to_value(),
            "labels-color" => settings.labels_color.to_value(),
            "box-outline-color" => settings.box_outline_color.to_value(),
            "box-outline-width" => settings.box_outline_width.to_value(),
            "expire-overlay" => settings.expire_overlay.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for AnalyticsTextOverlay {}

impl ElementImpl for AnalyticsTextOverlay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Analytics text overlay",
                "Analyzer/Video/Overlay",
                "Renders analytics text metadata over video frames",
                "Seungha Yang <seungha@centricular.com>",
            )
        });
        Some(&METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        composition::pad_templates()
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        self.overlay_change_state(transition)
    }
}

impl OverlayElement for AnalyticsTextOverlay {
    fn cat() -> &'static gst::DebugCategory {
        &CAT
    }

    fn core(&self) -> &OverlayCore {
        &self.core
    }

    fn clear_overlay_cache(&self) {
        let mut cache = self.overlay_cache.lock().unwrap();
        cache.composition = None;
        cache.last_update_running_time = None;
    }

    fn draw_overlay(
        &self,
        buffer: &mut gst::BufferRef,
        ctx: &FrameContext,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let settings = *self.settings.lock().unwrap();
        let discont = buffer.flags().contains(gst::BufferFlags::DISCONT);
        let has_meta = buffer.meta::<AnalyticsRelationMeta>().is_some();

        let composition = if has_meta {
            let composition = super::renderer::generate_composition(
                buffer,
                ctx.info.width() as i32,
                ctx.info.height() as i32,
                settings,
            )?;
            let mut cache = self.overlay_cache.lock().unwrap();
            cache.composition = composition.clone();
            cache.last_update_running_time = ctx.running_time;
            composition
        } else {
            let mut cache = self.overlay_cache.lock().unwrap();
            if crate::lifecycle::should_reuse_cached_overlay(
                ctx.running_time,
                cache.last_update_running_time,
                settings.expire_overlay,
                discont,
            ) {
                cache.composition.clone()
            } else {
                cache.composition = None;
                cache.last_update_running_time = None;
                None
            }
        };

        if let Some(comp) = composition {
            composition::attach_or_blend(buffer, &ctx.info, &comp, ctx.attach).map_err(|err| {
                gst::error!(CAT, imp = self, "Failed to blend text overlay: {err}");
                gst::FlowError::Error
            })?;
        }

        Ok(gst::FlowSuccess::Ok)
    }
}
