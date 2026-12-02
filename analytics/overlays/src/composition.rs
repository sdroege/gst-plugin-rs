// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! Overlay-composition plumbing shared by every CPU overlay element.
//!
//! An overlay can put its drawing on a frame two ways: attach it as a
//! [`gst_video::VideoOverlayCompositionMeta`] for a downstream element (usually
//! the sink) to compose, or blend it into the frame here. Which one applies is
//! negotiated from the caps and the downstream ALLOCATION query, just like
//! the C overlays.
//!
//! Only blending needs to touch the pixels, so an element using this module can
//! also accept memory it could never map as long as the attach route is available.
//! [`TEMPLATE_CAPS`] offers those memory types and [`decide_attach`] refuses them
//! unless downstream composes the meta.
//!
//! The elements are plain `gst::Element`s rather than `GstVideoFilter`s: the
//! base class maps every frame before handing it over, which in attach mode
//! downloads GL and other memory. [`OverlayElement`] provides the
//! pad plumbing in its place.

use gst::prelude::*;
use gst::subclass::prelude::*;

use std::sync::{LazyLock, Mutex};

use crate::geometry::Rect;
use crate::render::{DrawCommand, replay_commands};

/// Caps we can blend into ourselves when nothing downstream wants the meta.
pub(crate) static BLEND_CAPS: LazyLock<gst::Caps> =
    LazyLock::new(|| gst_video::VideoCapsBuilder::new().build());

/// Pad-template caps. Everything in [`BLEND_CAPS`] we can draw into directly,
/// and any other memory type we can still serve by attaching the composition as
/// a meta for a downstream element to compose.
pub(crate) static TEMPLATE_CAPS: LazyLock<gst::Caps> = LazyLock::new(|| {
    let mut caps = gst::Caps::new_empty();
    {
        let caps = caps.get_mut().unwrap();
        caps.append(gst_video::VideoCapsBuilder::new().any_features().build());
        caps.append(BLEND_CAPS.clone());
    }
    caps
});

/// Pad templates for an overlay element: [`TEMPLATE_CAPS`] on both pads.
pub(crate) fn pad_templates() -> &'static [gst::PadTemplate] {
    static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
        let caps = TEMPLATE_CAPS.clone();

        let src_pad_template = gst::PadTemplate::new(
            "src",
            gst::PadDirection::Src,
            gst::PadPresence::Always,
            &caps,
        )
        .unwrap();

        let sink_pad_template = gst::PadTemplate::new(
            "sink",
            gst::PadDirection::Sink,
            gst::PadPresence::Always,
            &caps,
        )
        .unwrap();

        vec![src_pad_template, sink_pad_template]
    });

    PAD_TEMPLATES.as_ref()
}

/// What the shared plumbing remembers about the current stream: the caps and
/// segment upstream sent and the attach-vs-blend decision taken for them.
#[derive(Debug, Default)]
pub(crate) struct StreamState {
    caps: Option<gst::Caps>,
    info: Option<gst_video::VideoInfo>,
    segment: Option<gst::FormattedSegment<gst::ClockTime>>,
    attach: bool,
}

/// Everything an element needs, beside the buffer itself, to draw one frame.
#[derive(Debug)]
pub(crate) struct FrameContext {
    pub(crate) info: gst_video::VideoInfo,
    /// Attach the composition as a meta (true) or blend it (false), as negotiated.
    pub(crate) attach: bool,
    /// The buffer's running time, when it has a timestamp inside the segment.
    /// None for non-TIME segments.
    pub(crate) running_time: Option<gst::ClockTime>,
}

/// The pads and stream state every overlay element carries.
#[derive(Debug)]
pub(crate) struct OverlayCore {
    sinkpad: gst::Pad,
    srcpad: gst::Pad,
    state: Mutex<StreamState>,
}

impl OverlayCore {
    /// Build the sink and src pads from [`pad_templates`], routing buffers and
    /// sink events to `T`.
    pub(crate) fn new<T: OverlayElement>() -> Self {
        let template = |name: &str| {
            pad_templates()
                .iter()
                .find(|templ| templ.name_template() == name)
                .unwrap()
        };

        let sinkpad = gst::Pad::builder_from_template(template("sink"))
            .chain_function(|_pad, parent, buffer| {
                T::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |imp| imp.overlay_sink_chain(buffer),
                )
            })
            .event_function(|pad, parent, event| {
                T::catch_panic_pad_function(
                    parent,
                    || false,
                    |imp| imp.overlay_sink_event(pad, event),
                )
            })
            .query_function(|pad, parent, query| {
                T::catch_panic_pad_function(parent, || false, |imp| imp.overlay_query(pad, query))
            })
            .build();

        let srcpad = gst::Pad::builder_from_template(template("src"))
            .query_function(|pad, parent, query| {
                T::catch_panic_pad_function(parent, || false, |imp| imp.overlay_query(pad, query))
            })
            .build();

        Self {
            sinkpad,
            srcpad,
            state: Mutex::new(StreamState::default()),
        }
    }

    pub(crate) fn query_caps(&self, pad: &gst::Pad, filter: Option<&gst::CapsRef>) -> gst::Caps {
        let caps = if pad.direction() == gst::PadDirection::Sink {
            self.srcpad.peer_query_caps(Some(&pad.pad_template_caps()))
        } else {
            self.sinkpad.peer_query_caps(Some(&pad.pad_template_caps()))
        };

        let mut result = caps.clone();
        for (structure, features) in caps.iter_with_features() {
            if features.is_any() {
                continue;
            }

            let mut features = features.to_owned();
            if pad.direction() == gst::PadDirection::Sink {
                features.remove(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION);
            } else {
                features.add(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION);
            }

            result
                .make_mut()
                .append_structure_full(structure.to_owned(), Some(features));
        }

        if let Some(filter) = filter {
            filter.intersect_with_mode(&result, gst::CapsIntersectMode::First)
        } else {
            result
        }
    }

    /// Add the pads to the element. Called from `ObjectImpl::constructed`.
    pub(crate) fn add_pads(&self, element: &impl IsA<gst::Element>) {
        element.add_pad(&self.sinkpad).unwrap();
        element.add_pad(&self.srcpad).unwrap();
    }

    /// Forget the stream: caps, segment and attach decision. Called when the
    /// element goes back to READY.
    pub(crate) fn reset(&self) {
        *self.state.lock().unwrap() = StreamState::default();
    }
}

/// Pad plumbing and caps negotiation shared by the overlay elements with
/// each element implementing draw_overlay.
pub(crate) trait OverlayElement:
    ElementImpl + ObjectSubclass<Type: IsA<gst::Element>>
{
    /// Debug category to log negotiation under.
    fn cat() -> &'static gst::DebugCategory;

    fn core(&self) -> &OverlayCore;

    /// Drop any overlay an element cached from an earlier buffer.
    fn clear_overlay_cache(&self);

    /// Draw this element's overlay onto `buffer`, which is writable but not
    /// mapped.
    fn draw_overlay(
        &self,
        buffer: &mut gst::BufferRef,
        ctx: &FrameContext,
    ) -> Result<gst::FlowSuccess, gst::FlowError>;

    /// Reset this element's per-stream state.
    fn reset_overlay_state(&self) {
        self.clear_overlay_cache();
    }

    /// Shared change_state: resets per-stream state when the element stops.
    fn overlay_change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        let ret = self.parent_change_state(transition)?;

        if transition == gst::StateChange::PausedToReady {
            self.reset_overlay_state();
            self.core().reset();
        }

        Ok(ret)
    }

    fn overlay_query(&self, pad: &gst::Pad, query: &mut gst::QueryRef) -> bool {
        match query.view_mut() {
            gst::QueryViewMut::Caps(caps) => {
                let filter = caps.filter();
                let result = self.core().query_caps(pad, filter);
                caps.set_result(&result);
                true
            }
            gst::QueryViewMut::Allocation(q) => {
                let result = self.core().srcpad.peer_query(q);
                if result
                    && q.find_allocation_meta::<gst_video::VideoOverlayCompositionMeta>()
                        .is_none()
                {
                    q.add_allocation_meta::<gst_video::VideoOverlayCompositionMeta>(None);
                }
                result
            }
            _ => gst::Pad::query_default(pad, Some(&*self.obj()), query),
        }
    }

    fn overlay_sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        gst::log!(Self::cat(), obj = pad, "Handling event {event:?}");

        match event.view() {
            gst::EventView::Caps(c) => {
                let caps = c.caps_owned();
                let Ok(info) = gst_video::VideoInfo::from_caps(&caps) else {
                    gst::error!(Self::cat(), obj = pad, "Invalid video caps {caps}");
                    return false;
                };

                {
                    let mut state = self.core().state.lock().unwrap();
                    state.caps = Some(caps);
                    state.info = Some(info);
                }

                // negotiate() sends the caps downstream itself, and on failure marks
                // the pad for reconfiguration.
                let _ = self.negotiate();
                true
            }
            gst::EventView::Segment(s) => {
                // A non-time segment leaves buffers without a running time.
                self.core().state.lock().unwrap().segment =
                    s.segment().downcast_ref::<gst::ClockTime>().cloned();
                gst::Pad::event_default(pad, Some(&*self.obj()), event)
            }
            _ => {
                if matches!(event.view(), gst::EventView::FlushStop(_)) {
                    // The timeline moved, so a cached overlay belongs to the old
                    // one.
                    self.clear_overlay_cache();
                }
                gst::Pad::event_default(pad, Some(&*self.obj()), event)
            }
        }
    }

    fn overlay_sink_chain(
        &self,
        mut buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let core = self.core();

        if core.srcpad.check_reconfigure() {
            self.negotiate()?;
        }

        let ctx = {
            let state = core.state.lock().unwrap();
            let Some(info) = state.info.clone() else {
                gst::element_imp_error!(
                    self,
                    gst::CoreError::Negotiation,
                    ["Received a buffer before any caps"]
                );
                return Err(gst::FlowError::NotNegotiated);
            };
            FrameContext {
                info,
                attach: state.attach,
                running_time: buffer.pts().and_then(|pts| {
                    state
                        .segment
                        .as_ref()
                        .and_then(|seg| seg.to_running_time(pts))
                }),
            }
        };

        self.draw_overlay(buffer.make_mut(), &ctx)?;

        core.srcpad.push(buffer)
    }

    /// Runs when caps arrive and on reconfigure.
    fn negotiate(&self) -> Result<(), gst::FlowError> {
        let core = self.core();
        core.srcpad.check_reconfigure();

        let Some(in_caps) = core.state.lock().unwrap().caps.clone() else {
            gst::element_imp_error!(
                self,
                gst::CoreError::Negotiation,
                ["No caps received from upstream"]
            );
            return Err(gst::FlowError::NotNegotiated);
        };

        let out_caps = pick_output_caps(&core.srcpad, &in_caps);

        if !core.srcpad.push_event(gst::event::Caps::new(&out_caps)) {
            gst::info!(Self::cat(), imp = self, "Downstream refused {out_caps}");
        }

        let attach = decide_attach(
            self.obj().upcast_ref::<gst::Element>(),
            &core.srcpad,
            &in_caps,
            &out_caps,
            Self::cat(),
        )
        .map_err(|err| {
            err.log_with_imp(self);
            core.srcpad.mark_reconfigure();
            if core.srcpad.pad_flags().contains(gst::PadFlags::FLUSHING) {
                gst::FlowError::Flushing
            } else {
                gst::element_imp_error!(
                    self,
                    gst::CoreError::Negotiation,
                    ["Failed to decide attach mode because downstream does not support overlay composition meta"]
                );
                gst::FlowError::NotNegotiated
            }
        })?;

        core.state.lock().unwrap().attach = attach;
        // The cached overlay was built for the old frame size.
        self.clear_overlay_cache();

        Ok(())
    }
}

pub(crate) fn can_handle_caps(in_caps: &gst::Caps) -> bool {
    // First check if it's a video
    let Some(s) = in_caps.structure(0) else {
        return false;
    };
    if s.name() == "video/x-raw" {
        // Then check if it's system memory
        let Some(f) = in_caps.features(0) else {
            return false;
        };
        if f.contains(gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY) {
            // Last check if it's a known raw format
            return gst_video::VideoInfo::from_caps(in_caps).is_ok();
        }
    }
    false
}

/// Pick attach-vs-blend from what downstream accepts and
/// whether we could blend these caps ourselves.
///
/// Err when downstream won't take the meta and we can't blend.
pub(crate) fn decide_attach_mode(
    caps_has_meta: bool,
    alloc_has_meta: bool,
    can_handle: bool,
) -> Result<bool, ()> {
    let attach = caps_has_meta && alloc_has_meta;

    if !attach && !can_handle {
        Err(())
    } else {
        Ok(attach)
    }
}

fn has_meta(caps: &gst::Caps) -> bool {
    caps.features(0)
        .map(|f| f.contains(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION))
        .unwrap_or(false)
}

/// Pick output caps for the given source pad and input caps.
///
/// As in cea608overlay, the overlay-composition feature is added to the caps when
/// downstream accepts it, so a sink that can compose the meta gets the chance to.
/// If upstream has meta but downstream does not accept it, blend instead.
pub(crate) fn pick_output_caps(srcpad: &gst::Pad, in_caps: &gst::Caps) -> gst::Caps {
    let upstream_has_meta = has_meta(in_caps);
    let mut out_caps = in_caps.clone();

    if !upstream_has_meta {
        let mut with_meta = in_caps.clone();
        // gst_caps_features_add() rejects an ANY feature set, which subsumes the
        // meta feature anyway.
        if let Some(features) = with_meta.make_mut().features_mut(0)
            && !features.is_any()
        {
            features.add(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION);
            if !srcpad.peer_query_caps(Some(&with_meta)).is_empty() {
                out_caps = with_meta;
            }
        }
    } else if srcpad.peer_query_caps(Some(in_caps)).is_empty() {
        // Downstream does not accept the meta, so we cannot attach it.
        if let Some(features) = out_caps.make_mut().features_mut(0)
            && !features.is_any()
        {
            features.remove(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION);
        }
    }

    out_caps
}

/// Decide whether to attach the overlay composition meta or blend it.
/// Returns `Ok(true)` if the meta should be attached, `Ok(false)` if it should be blended,
/// and `Err` if neither route is possible.
pub(crate) fn decide_attach(
    element: &gst::Element,
    srcpad: &gst::Pad,
    in_caps: &gst::Caps,
    out_caps: &gst::Caps,
    cat: &gst::DebugCategory,
) -> Result<bool, gst::LoggableError> {
    let caps_has_meta = has_meta(out_caps);
    let mut alloc_has_meta = false;

    if caps_has_meta {
        let mut query = gst::query::Allocation::new(Some(out_caps), false);
        if srcpad.peer_query(&mut query) {
            alloc_has_meta = query
                .find_allocation_meta::<gst_video::VideoOverlayCompositionMeta>()
                .is_some();
        } else if srcpad.pad_flags().contains(gst::PadFlags::FLUSHING) {
            return Err(gst::loggable_error!(
                cat,
                "ALLOCATION query failed while pad is flushing"
            ));
        }
    }

    let can_handle = can_handle_caps(in_caps);
    let attach = decide_attach_mode(caps_has_meta, alloc_has_meta, can_handle)
        .map_err(|()| gst::loggable_error!(cat, "Unsupported caps for blending: {}", in_caps))?;

    gst::debug!(
        cat,
        obj = element,
        "attach mode negotiated: caps_has_meta={}, alloc_has_meta={}, can_handle={}, attach={}",
        caps_has_meta,
        alloc_has_meta,
        can_handle,
        attach,
    );

    Ok(attach)
}

/// Render `commands` into a transparent full-frame BGRA overlay and wrap it
/// as a composition, ready to attach or blend. `Ok(None)` when there is
/// nothing to draw.
pub(crate) fn build_overlay_composition(
    width: u32,
    height: u32,
    commands: &[DrawCommand],
) -> Result<Option<gst_video::VideoOverlayComposition>, gst::FlowError> {
    let frame = Rect::from_xywh(
        0,
        0,
        i32::try_from(width).map_err(|_| gst::FlowError::Error)?,
        i32::try_from(height).map_err(|_| gst::FlowError::Error)?,
    );
    let Some(rectangle) = render_overlay_rectangle(frame, frame, commands)? else {
        return Ok(None);
    };
    gst_video::VideoOverlayComposition::new(Some(&rectangle))
        .map(Some)
        .map_err(|_| gst::FlowError::Error)
}

pub(crate) fn render_overlay_rectangle(
    frame: Rect,
    bounds: Rect,
    commands: &[DrawCommand],
) -> Result<Option<gst_video::VideoOverlayRectangle>, gst::FlowError> {
    if commands.is_empty() {
        return Ok(None);
    }
    let Some(rect) = frame.intersection(bounds) else {
        return Ok(None);
    };

    let width = rect.width() as u32;
    let height = rect.height() as u32;
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or(gst::FlowError::Error)?;
    let size = stride
        .checked_mul(height as usize)
        .ok_or(gst::FlowError::Error)?;

    let mut buffer = gst::Buffer::with_size(size).map_err(|_| gst::FlowError::Error)?;
    let buffer_ref = buffer.get_mut().unwrap();
    gst_video::VideoMeta::add(
        buffer_ref,
        gst_video::VideoFrameFlags::empty(),
        gst_video::VideoFormat::Bgra,
        width,
        height,
    )
    .map_err(|_| gst::FlowError::Error)?;

    {
        let mut map = buffer_ref
            .map_writable()
            .map_err(|_| gst::FlowError::Error)?;
        let pixels = map.as_mut_slice();
        pixels.fill(0);
        let info = skia::ImageInfo::new(
            (rect.width(), rect.height()),
            skia::ColorType::BGRA8888,
            skia::AlphaType::Premul,
            None,
        );
        let mut surface = skia::surfaces::wrap_pixels(&info, pixels, stride, None)
            .ok_or(gst::FlowError::Error)?;
        let canvas = surface.canvas();
        canvas.translate((-(rect.left as f32), -(rect.top as f32)));
        replay_commands(canvas, commands);
    }

    Ok(Some(gst_video::VideoOverlayRectangle::new_raw(
        &buffer,
        rect.left,
        rect.top,
        width,
        height,
        gst_video::VideoOverlayFormatFlags::PREMULTIPLIED_ALPHA,
    )))
}

/// Put `composition` on the buffer the way negotiation decided: attached as a
/// meta for a downstream element to compose, or blended into the frame's own
/// pixels here.
///
/// Only the blend maps the frame, so attaching never pulls GL or other
/// non-system memory down to the CPU.
pub(crate) fn attach_or_blend(
    buffer: &mut gst::BufferRef,
    info: &gst_video::VideoInfo,
    composition: &gst_video::VideoOverlayComposition,
    attach: bool,
) -> Result<(), gst::glib::BoolError> {
    if attach {
        gst_video::VideoOverlayCompositionMeta::add(buffer, composition);
        return Ok(());
    }

    let mut frame = gst_video::VideoFrameRef::from_buffer_ref_writable(buffer, info)?;
    composition.blend(&mut frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_handle_caps_accepts_video_raw_caps() {
        gst::init().unwrap();

        let caps = gst_video::VideoCapsBuilder::new()
            .format(gst_video::VideoFormat::I420)
            .width(8)
            .height(8)
            .framerate(gst::Fraction::new(30, 1))
            .build();
        assert!(can_handle_caps(&caps));
    }

    #[test]
    fn can_handle_caps_rejects_gl_caps() {
        gst::init().unwrap();

        let caps = gst_video::VideoCapsBuilder::new()
            .format(gst_video::VideoFormat::I420)
            .width(8)
            .height(8)
            .framerate(gst::Fraction::new(30, 1))
            .features(["memory:GLMemory"])
            .build();
        assert!(!can_handle_caps(&caps));
    }

    #[test]
    fn can_handle_caps_rejects_gl_with_meta_caps() {
        gst::init().unwrap();

        let caps = gst_video::VideoCapsBuilder::new()
            .format(gst_video::VideoFormat::I420)
            .width(8)
            .height(8)
            .framerate(gst::Fraction::new(30, 1))
            .features([
                "memory:GLMemory",
                gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION,
            ])
            .build();
        assert!(!can_handle_caps(&caps));
    }

    #[test]
    fn can_handle_caps_accepts_video_raw_meta_caps() {
        gst::init().unwrap();

        let caps = gst_video::VideoCapsBuilder::new()
            .format(gst_video::VideoFormat::I420)
            .width(8)
            .height(8)
            .framerate(gst::Fraction::new(30, 1))
            .features([
                gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY,
                gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION,
            ])
            .build();
        assert!(can_handle_caps(&caps));
    }

    #[test]
    fn can_handle_caps_rejects_non_video_caps() {
        gst::init().unwrap();

        let caps = gst::Caps::builder("audio/x-raw").build();
        assert!(!can_handle_caps(&caps));
    }

    #[test]
    fn decide_attach_mode_attaches_even_when_cannot_blend() {
        assert!(decide_attach_mode(true, true, false).unwrap());
    }

    #[test]
    fn decide_attach_mode_blends_without_caps_meta_even_if_alloc_has_it() {
        assert!(!decide_attach_mode(false, true, true).unwrap());
    }

    #[test]
    fn decide_attach_mode_caps_and_alloc_meta_attaches() {
        assert!(decide_attach_mode(true, true, true).unwrap());
    }

    #[test]
    fn decide_attach_mode_caps_meta_without_alloc_prefers_blend() {
        assert!(!decide_attach_mode(true, false, true).unwrap());
    }

    #[test]
    fn decide_attach_mode_caps_meta_without_alloc_fails_when_cannot_blend() {
        assert!(decide_attach_mode(true, false, false).is_err());
    }

    #[test]
    fn decide_attach_mode_without_meta_and_without_blend_support_fails() {
        assert!(decide_attach_mode(false, false, false).is_err());
    }

    #[test]
    fn decide_attach_mode_without_meta_but_with_blend_support_blends() {
        assert!(!decide_attach_mode(false, false, true).unwrap());
    }

    // The composition is handed downstream flagged `PREMULTIPLIED_ALPHA`, so the
    // pixels behind it have to actually be premultiplied. Only the renderer's
    // Skia path does that, and it only takes the format this builds, so a
    // format change here would silently start lying about the contents.
    #[test]
    fn built_composition_is_really_premultiplied() {
        gst::init().unwrap();

        // Half-transparent white: premultiplied gives 0x80 in every color
        // channel, straight alpha leaves them at 0xff.
        let composition = build_overlay_composition(
            8,
            8,
            &[DrawCommand::Rectangle {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
                rotation: 0.0,
                argb: 0x80FF_FFFF,
                stroke_width: None,
            }],
        )
        .expect("render")
        .expect("composition");

        let rectangle = composition.rectangle(0).unwrap();
        assert!(
            rectangle
                .flags()
                .contains(gst_video::VideoOverlayFormatFlags::PREMULTIPLIED_ALPHA),
            "the rectangle claims premultiplied alpha"
        );

        let buffer =
            rectangle.pixels_unscaled_raw(gst_video::VideoOverlayFormatFlags::PREMULTIPLIED_ALPHA);
        let map = buffer.map_readable().unwrap();
        let px = &map.as_slice()[..4];
        assert_eq!(
            px,
            &[0x80, 0x80, 0x80, 0x80],
            "half-transparent white must be stored premultiplied (BGRA), got {px:02x?}"
        );
    }
}
