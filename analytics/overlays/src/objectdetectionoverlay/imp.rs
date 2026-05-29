// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use crate::composition::{FrameContext, OverlayCore, OverlayElement};
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_analytics::AnalyticsRelationMeta;

use crate::geometry::FrameBounds;
use crate::render::DrawCommand;

use super::commands::{
    DEFAULT_DRAW_LABELS, DEFAULT_DRAW_TRACKING_LABELS, DEFAULT_FILLED_BOX, DEFAULT_LABELS_COLOR,
    DEFAULT_OBJECT_DETECTION_OUTLINE_COLOR, DEFAULT_TRACKING_OUTLINE_COLORS, OVERLAY_OWNER,
    Settings, analytics_to_overlay,
};

use std::sync::{LazyLock, Mutex};

pub struct ObjectDetectionOverlay {
    core: OverlayCore,
    settings: Mutex<Settings>,
    overlay_cache: Mutex<OverlayCache>,
}

#[derive(Debug, Clone, Default)]
struct OverlayCache {
    commands: Vec<DrawCommand>,
    last_update_running_time: Option<gst::ClockTime>,
}

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "objectdetectionoverlay2",
        gst::DebugColorFlags::empty(),
        Some("Object detection overlay"),
    )
});

#[glib::object_subclass]
impl ObjectSubclass for ObjectDetectionOverlay {
    // The C element owns "GstObjectDetectionOverlay" and the "objectdetectionoverlay"
    // factory name, so this one carries a 2 suffix.
    const NAME: &'static str = "GstObjectDetectionOverlay2";
    type Type = super::ObjectDetectionOverlay;
    type ParentType = gst::Element;

    fn with_class(_klass: &Self::Class) -> Self {
        Self {
            core: OverlayCore::new::<Self>(),
            settings: Mutex::default(),
            overlay_cache: Mutex::default(),
        }
    }
}

impl ObjectImpl for ObjectDetectionOverlay {
    fn constructed(&self) {
        self.parent_constructed();
        self.core.add_pads(&*self.obj());
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecUInt::builder("object-detection-outline-color")
                    .nick("Object detection outline color")
                    .blurb("Outline color for object detection boxes")
                    .minimum(0)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_OBJECT_DETECTION_OUTLINE_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecBoolean::builder("draw-labels")
                    .nick("Draw labels")
                    .blurb("Draw class and confidence labels")
                    .default_value(DEFAULT_DRAW_LABELS)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecBoolean::builder("draw-tracking-labels")
                    .nick("Draw tracking labels")
                    .blurb("Draw tracking labels when tracking metadata exists")
                    .default_value(DEFAULT_DRAW_TRACKING_LABELS)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt::builder("labels-color")
                    .nick("Labels color")
                    .blurb("Text labels color")
                    .minimum(0)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_LABELS_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecBoolean::builder("filled-box")
                    .nick("Filled box")
                    .blurb("Fill object detection boxes instead of drawing outlines only")
                    .default_value(DEFAULT_FILLED_BOX)
                    .mutable_playing()
                    .build(),
                crate::lifecycle::expire_overlay_param_spec(),
                glib::ParamSpecBoolean::builder("tracking-outline-colors")
                    .nick("Tracking outline colors")
                    .blurb("Use tracking-based dynamic outline colors")
                    .default_value(DEFAULT_TRACKING_OUTLINE_COLORS)
                    .mutable_playing()
                    .build(),
                crate::coordination::priority_param_spec(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "object-detection-outline-color" => {
                let mut settings = self.settings.lock().unwrap();
                settings.object_detection_outline_color =
                    value.get().expect("type checked upstream");
            }
            "draw-labels" => {
                let mut settings = self.settings.lock().unwrap();
                settings.draw_labels = value.get().expect("type checked upstream");
            }
            "draw-tracking-labels" => {
                let mut settings = self.settings.lock().unwrap();
                settings.draw_tracking_labels = value.get().expect("type checked upstream");
            }
            "labels-color" => {
                let mut settings = self.settings.lock().unwrap();
                settings.labels_color = value.get().expect("type checked upstream");
            }
            "filled-box" => {
                let mut settings = self.settings.lock().unwrap();
                settings.filled_box = value.get().expect("type checked upstream");
            }
            "expire-overlay" => {
                let mut settings = self.settings.lock().unwrap();
                settings.expire_overlay = value.get().expect("type checked upstream");
            }
            "tracking-outline-colors" => {
                let mut settings = self.settings.lock().unwrap();
                settings.tracking_outline_colors = value.get().expect("type checked upstream");
            }
            "priority" => {
                let mut settings = self.settings.lock().unwrap();
                settings.priority = value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "object-detection-outline-color" => {
                let settings = self.settings.lock().unwrap();
                settings.object_detection_outline_color.to_value()
            }
            "draw-labels" => {
                let settings = self.settings.lock().unwrap();
                settings.draw_labels.to_value()
            }
            "draw-tracking-labels" => {
                let settings = self.settings.lock().unwrap();
                settings.draw_tracking_labels.to_value()
            }
            "labels-color" => {
                let settings = self.settings.lock().unwrap();
                settings.labels_color.to_value()
            }
            "filled-box" => {
                let settings = self.settings.lock().unwrap();
                settings.filled_box.to_value()
            }
            "expire-overlay" => {
                let settings = self.settings.lock().unwrap();
                settings.expire_overlay.to_value()
            }
            "tracking-outline-colors" => {
                let settings = self.settings.lock().unwrap();
                settings.tracking_outline_colors.to_value()
            }
            "priority" => {
                let settings = self.settings.lock().unwrap();
                settings.priority.to_value()
            }
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for ObjectDetectionOverlay {}

impl ElementImpl for ObjectDetectionOverlay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Object Detection Overlay",
                "Analyzer/Video/Overlay",
                "Draws object detection analytics metadata on video frames",
                "Jeremy Whiting <jeremy.whiting@collabora.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        crate::composition::pad_templates()
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        self.overlay_change_state(transition)
    }
}

impl OverlayElement for ObjectDetectionOverlay {
    fn cat() -> &'static gst::DebugCategory {
        &CAT
    }

    fn core(&self) -> &OverlayCore {
        &self.core
    }

    fn clear_overlay_cache(&self) {
        let mut cache = self.overlay_cache.lock().unwrap();
        cache.commands.clear();
        cache.last_update_running_time = None;
    }

    fn draw_overlay(
        &self,
        buffer: &mut gst::BufferRef,
        ctx: &FrameContext,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let settings = *self.settings.lock().unwrap();
        let width = ctx.info.width();
        let height = ctx.info.height();
        let discont = buffer.flags().contains(gst::BufferFlags::DISCONT);
        let has_meta = buffer.meta::<AnalyticsRelationMeta>().is_some();

        let commands = if has_meta {
            let commands =
                analytics_to_overlay(buffer, settings, FrameBounds::from_info(&ctx.info));
            let mut cache = self.overlay_cache.lock().unwrap();
            cache.commands = commands.clone();
            cache.last_update_running_time = ctx.running_time;
            commands
        } else {
            let mut cache = self.overlay_cache.lock().unwrap();
            if crate::lifecycle::should_reuse_cached_overlay(
                ctx.running_time,
                cache.last_update_running_time,
                settings.expire_overlay,
                discont,
            ) {
                cache.commands.clone()
            } else {
                cache.commands.clear();
                cache.last_update_running_time = None;
                Vec::new()
            }
        };

        if let Some(composition) =
            crate::composition::build_overlay_composition(width, height, &commands)
                .inspect_err(|_| gst::error!(CAT, imp = self, "Failed to render overlay"))?
        {
            crate::composition::attach_or_blend(buffer, &ctx.info, &composition, ctx.attach)
                .map_err(|err| {
                    gst::error!(CAT, imp = self, "Blending failed: {err}");
                    gst::FlowError::Error
                })?;
        }

        // Publish what we drew so other overlays further down the chain steer
        // around it.
        if !commands.is_empty() {
            crate::coordination::publish_rendered_regions(
                buffer,
                &commands,
                OVERLAY_OWNER,
                settings.priority,
            );
        }

        Ok(gst::FlowSuccess::Ok)
    }
}
