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
use gst_analytics::{
    AnalyticsMetaRefExt, AnalyticsRelationMeta, AnalyticsSegmentationMask, AnalyticsSegmentationMtd,
};

use crate::coordination::{RenderedRegion, add_rendered_regions};
use crate::geometry::Rect;

use super::masks::{
    DEFAULT_HINT_MAXIMUM_SEGMENT_TYPE, OVERLAY_OWNER, Settings, State, cached_mask_filter,
    color_for_segment, related_classification, render_mask_canvas, update_selected_type_cache,
};

use std::sync::{LazyLock, Mutex};

pub struct SegmentationOverlay {
    core: OverlayCore,
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "segmentationoverlay2",
        gst::DebugColorFlags::empty(),
        Some("Segmentation overlay"),
    )
});

#[glib::object_subclass]
impl ObjectSubclass for SegmentationOverlay {
    // The C element in owns "GstSegmentationOverlay" and the "segmentationoverlay"
    // factory name, so this one carries a 2 suffix.
    const NAME: &'static str = "GstSegmentationOverlay2";
    type Type = super::SegmentationOverlay;
    type ParentType = gst::Element;

    fn with_class(_klass: &Self::Class) -> Self {
        Self {
            core: OverlayCore::new::<Self>(),
            settings: Mutex::default(),
            state: Mutex::default(),
        }
    }
}

impl ObjectImpl for SegmentationOverlay {
    fn constructed(&self) {
        self.parent_constructed();
        self.core.add_pads(&*self.obj());
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecUInt::builder("hint-maximum-segment-type")
                    .nick("Hint maximum segment type")
                    .blurb("Hint for expected maximum segment type value")
                    .minimum(1)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_HINT_MAXIMUM_SEGMENT_TYPE)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecString::builder("selected-types")
                    .nick("Selected types")
                    .blurb("Semicolon-separated type names to render")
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
            "hint-maximum-segment-type" => {
                let hint = value.get().expect("type checked upstream");
                let mut settings = self.settings.lock().unwrap();
                let changed = settings.hint_maximum_segment_type != hint;
                settings.hint_maximum_segment_type = hint;
                drop(settings);

                if changed {
                    // Colors depend on the hint, so recolor every segment.
                    self.state.lock().unwrap().clear_segment_colors();
                }
            }
            "selected-types" => {
                let mut settings = self.settings.lock().unwrap();
                settings.selected_types = value.get().expect("type checked upstream");

                let mut state = self.state.lock().unwrap();
                update_selected_type_cache(&mut state, settings.selected_types.as_deref());
            }
            "priority" => {
                let mut settings = self.settings.lock().unwrap();
                settings.priority = value.get().expect("type checked upstream");
            }
            "expire-overlay" => {
                let mut settings = self.settings.lock().unwrap();
                settings.expire_overlay = value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "hint-maximum-segment-type" => {
                let settings = self.settings.lock().unwrap();
                settings.hint_maximum_segment_type.to_value()
            }
            "selected-types" => {
                let settings = self.settings.lock().unwrap();
                settings.selected_types.to_value()
            }
            "priority" => {
                let settings = self.settings.lock().unwrap();
                settings.priority.to_value()
            }
            "expire-overlay" => {
                let settings = self.settings.lock().unwrap();
                settings.expire_overlay.to_value()
            }
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for SegmentationOverlay {}

impl ElementImpl for SegmentationOverlay {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Segmentation Overlay",
                "Analyzer/Video/Overlay",
                "Overlay a visual representation of segmentation metadata on the video",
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

impl OverlayElement for SegmentationOverlay {
    fn cat() -> &'static gst::DebugCategory {
        &CAT
    }

    fn core(&self) -> &OverlayCore {
        &self.core
    }

    fn reset_overlay_state(&self) {
        let mut state = self.state.lock().unwrap();
        state.reset();
    }

    fn clear_overlay_cache(&self) {
        // Segment colors don't depend on frame size, so keep them.
        let mut state = self.state.lock().unwrap();
        state.set_composition(None);
        state.set_last_update_running_time(None);
    }

    fn draw_overlay(
        &self,
        buffer: &mut gst::BufferRef,
        ctx: &FrameContext,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let settings = self.settings.lock().unwrap().clone();
        let discont = buffer.flags().contains(gst::BufferFlags::DISCONT);
        let mut state = self.state.lock().unwrap();
        update_selected_type_cache(&mut state, settings.selected_types.as_deref());

        let selected_types = state.selected_type_quarks();

        // Destination rects of the masks we draw, published below so downstream
        // overlays steer their labels around them.
        let mut rendered_rects: Vec<Rect> = Vec::new();
        if let Some(meta) = buffer.meta::<AnalyticsRelationMeta>() {
            // Only our masks: downstream renders each producer's meta, so merging
            // an upstream one would draw it twice.
            let mut rects: Vec<gst_video::VideoOverlayRectangle> = Vec::new();

            for seg_mtd in meta.iter::<AnalyticsSegmentationMtd>() {
                let AnalyticsSegmentationMask {
                    buffer: mask,
                    x: mut ofx,
                    y: mut ofy,
                    w: mut canvas_w,
                    h: mut canvas_h,
                } = seg_mtd.mask();

                if canvas_w == 0 || canvas_h == 0 {
                    continue;
                }

                let frame_w = ctx.info.width() as i32;
                let frame_h = ctx.info.height() as i32;
                ofx = ofx.clamp(0, frame_w);
                ofy = ofy.clamp(0, frame_h);
                canvas_w = canvas_w.min((frame_w - ofx).max(0) as u32);
                canvas_h = canvas_h.min((frame_h - ofy).max(0) as u32);

                if canvas_w == 0 || canvas_h == 0 {
                    continue;
                }

                let cls_mtd = related_classification(&meta, &seg_mtd);
                let mask_filter =
                    cached_mask_filter(&mut state, cls_mtd.as_ref(), selected_types.as_deref());
                let Some(canvas) = render_mask_canvas(
                    mask,
                    canvas_w,
                    canvas_h,
                    mask_filter.as_deref(),
                    |segment_value| {
                        color_for_segment(
                            &mut state,
                            segment_value,
                            settings.hint_maximum_segment_type,
                        )
                    },
                )
                .inspect_err(|_| gst::error!(CAT, imp = self, "Failed to render mask"))?
                else {
                    continue;
                };

                rendered_rects.push(Rect::from_xywh(ofx, ofy, canvas_w as i32, canvas_h as i32));

                rects.push(gst_video::VideoOverlayRectangle::new_raw(
                    &canvas,
                    ofx,
                    ofy,
                    canvas_w,
                    canvas_h,
                    gst_video::VideoOverlayFormatFlags::PREMULTIPLIED_ALPHA,
                ));
            }

            let composition = if rects.is_empty() {
                None
            } else {
                let composition =
                    gst_video::VideoOverlayComposition::new(rects.iter()).map_err(|err| {
                        gst::error!(CAT, imp = self, "Failed to create composition: {err}");
                        gst::FlowError::Error
                    })?;
                Some(composition)
            };
            state.set_composition(composition);
            state.set_last_update_running_time(ctx.running_time);
        } else if !crate::lifecycle::should_reuse_cached_overlay(
            ctx.running_time,
            state.last_update_running_time(),
            settings.expire_overlay,
            discont,
        ) {
            state.set_composition(None);
            state.set_last_update_running_time(None);
        }

        let composition = state.composition();
        drop(state);

        if let Some(composition) = composition {
            crate::composition::attach_or_blend(buffer, &ctx.info, &composition, ctx.attach)
                .map_err(|err| {
                    gst::error!(CAT, imp = self, "Blending failed: {err}");
                    gst::FlowError::Error
                })?;
        }

        // Publish the masks as Sparse regions: they're lange and semi-transparent.
        if !rendered_rects.is_empty() {
            let regions: Vec<RenderedRegion> = rendered_rects
                .iter()
                .map(|rect| RenderedRegion::sparse(*rect, OVERLAY_OWNER, settings.priority))
                .collect();
            add_rendered_regions(buffer, &regions);
        }

        Ok(gst::FlowSuccess::Ok)
    }
}
