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
    CAT, DEFAULT_DRAW_LABELS, DEFAULT_DRAW_SKELETON, DEFAULT_KEYPOINT_COLOR,
    DEFAULT_KEYPOINT_RADIUS, DEFAULT_LABELS_COLOR, DEFAULT_SKELETON_COLOR,
    DEFAULT_SKELETON_LINE_WIDTH, OVERLAY_OWNER, Settings, analytics_to_overlay,
};

use std::sync::{LazyLock, Mutex};

#[derive(Debug, Clone, Default)]
struct OverlayCache {
    commands: Vec<DrawCommand>,
    last_update_running_time: Option<gst::ClockTime>,
}

pub struct KeypointsOverlay {
    core: OverlayCore,
    settings: Mutex<Settings>,
    overlay_cache: Mutex<OverlayCache>,
}

#[glib::object_subclass]
impl ObjectSubclass for KeypointsOverlay {
    const NAME: &'static str = "GstKeypointsOverlay";
    type Type = super::KeypointsOverlay;
    type ParentType = gst::Element;

    fn with_class(_klass: &Self::Class) -> Self {
        Self {
            core: OverlayCore::new::<Self>(),
            settings: Mutex::default(),
            overlay_cache: Mutex::default(),
        }
    }
}

impl ObjectImpl for KeypointsOverlay {
    fn constructed(&self) {
        self.parent_constructed();
        self.core.add_pads(&*self.obj());
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecUInt::builder("keypoint-color")
                    .nick("Keypoint color")
                    .blurb("Color used to draw keypoints")
                    .minimum(0)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_KEYPOINT_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecDouble::builder("keypoint-radius")
                    .nick("Keypoint radius")
                    .blurb("Radius in pixels used for keypoints")
                    .minimum(1.0)
                    .maximum(20.0)
                    .default_value(DEFAULT_KEYPOINT_RADIUS)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecBoolean::builder("draw-labels")
                    .nick("Draw labels")
                    .blurb("Draw keypoint confidence labels")
                    .default_value(DEFAULT_DRAW_LABELS)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt::builder("labels-color")
                    .nick("Labels color")
                    .blurb("Color used for keypoint labels")
                    .minimum(0)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_LABELS_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecBoolean::builder("draw-skeleton")
                    .nick("Draw skeleton")
                    .blurb("Draw skeleton relations between keypoints")
                    .default_value(DEFAULT_DRAW_SKELETON)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecUInt::builder("skeleton-color")
                    .nick("Skeleton color")
                    .blurb("Color used for skeleton lines")
                    .minimum(0)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_SKELETON_COLOR)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecDouble::builder("skeleton-line-width")
                    .nick("Skeleton line width")
                    .blurb("Line width in pixels for skeleton rendering")
                    .minimum(1.0)
                    .maximum(10.0)
                    .default_value(DEFAULT_SKELETON_LINE_WIDTH)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecString::builder("semantic-tag")
                    .nick("Semantic tag")
                    .blurb("Semantic tag prefix used to filter grouped keypoints")
                    .default_value(None)
                    .mutable_playing()
                    .build(),
                crate::lifecycle::expire_overlay_param_spec(),
                crate::coordination::priority_param_spec(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "keypoint-color" => {
                let mut settings = self.settings.lock().unwrap();
                settings.keypoint_color = value.get().expect("type checked upstream");
            }
            "keypoint-radius" => {
                let mut settings = self.settings.lock().unwrap();
                settings.keypoint_radius = value.get().expect("type checked upstream");
            }
            "draw-labels" => {
                let mut settings = self.settings.lock().unwrap();
                settings.draw_labels = value.get().expect("type checked upstream");
            }
            "labels-color" => {
                let mut settings = self.settings.lock().unwrap();
                settings.labels_color = value.get().expect("type checked upstream");
            }
            "draw-skeleton" => {
                let mut settings = self.settings.lock().unwrap();
                settings.draw_skeleton = value.get().expect("type checked upstream");
            }
            "skeleton-color" => {
                let mut settings = self.settings.lock().unwrap();
                settings.skeleton_color = value.get().expect("type checked upstream");
            }
            "skeleton-line-width" => {
                let mut settings = self.settings.lock().unwrap();
                settings.skeleton_line_width = value.get().expect("type checked upstream");
            }
            "semantic-tag" => {
                let mut settings = self.settings.lock().unwrap();
                settings.semantic_tag = value.get().expect("type checked upstream");
            }
            "expire-overlay" => {
                let mut settings = self.settings.lock().unwrap();
                settings.expire_overlay = value.get().expect("type checked upstream");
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
            "keypoint-color" => {
                let settings = self.settings.lock().unwrap();
                settings.keypoint_color.to_value()
            }
            "keypoint-radius" => {
                let settings = self.settings.lock().unwrap();
                settings.keypoint_radius.to_value()
            }
            "draw-labels" => {
                let settings = self.settings.lock().unwrap();
                settings.draw_labels.to_value()
            }
            "labels-color" => {
                let settings = self.settings.lock().unwrap();
                settings.labels_color.to_value()
            }
            "draw-skeleton" => {
                let settings = self.settings.lock().unwrap();
                settings.draw_skeleton.to_value()
            }
            "skeleton-color" => {
                let settings = self.settings.lock().unwrap();
                settings.skeleton_color.to_value()
            }
            "skeleton-line-width" => {
                let settings = self.settings.lock().unwrap();
                settings.skeleton_line_width.to_value()
            }
            "semantic-tag" => {
                let settings = self.settings.lock().unwrap();
                settings.semantic_tag.to_value()
            }
            "expire-overlay" => {
                let settings = self.settings.lock().unwrap();
                settings.expire_overlay.to_value()
            }
            "priority" => {
                let settings = self.settings.lock().unwrap();
                settings.priority.to_value()
            }
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for KeypointsOverlay {}

impl ElementImpl for KeypointsOverlay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Keypoints Overlay",
                "Analyzer/Video/Overlay",
                "Draws keypoint analytics metadata on video frames",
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

impl OverlayElement for KeypointsOverlay {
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
        let settings = self.settings.lock().unwrap().clone();
        let bounds = FrameBounds::from_info(&ctx.info);
        let discont = buffer.flags().contains(gst::BufferFlags::DISCONT);
        let has_meta = buffer.meta::<AnalyticsRelationMeta>().is_some();

        let commands = if has_meta {
            let commands = analytics_to_overlay(buffer, &settings, bounds);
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

        if let Some(composition) = crate::composition::build_overlay_composition(
            ctx.info.width(),
            ctx.info.height(),
            &commands,
        )
        .inspect_err(|_| gst::error!(CAT, imp = self, "Failed to render overlay"))?
        {
            crate::composition::attach_or_blend(buffer, &ctx.info, &composition, ctx.attach)
                .map_err(|err| {
                    gst::error!(CAT, imp = self, "Blending failed: {err}");
                    gst::FlowError::Error
                })?;
        }

        // Publish what we drew so other overlays further down the chain steer around it.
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
