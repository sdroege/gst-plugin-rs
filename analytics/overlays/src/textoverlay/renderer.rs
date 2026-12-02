// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst_analytics::prelude::*;

use super::imp::Settings;
use crate::composition::render_overlay_rectangle;
use crate::geometry::{OccupiedRegionRegistry, Rect};
use crate::placement::{box_label_candidates, place_label};
use crate::render::{DrawCommand, measure_text_block, rectangle_bounds};

const MIN_FALLBACK_FONT_SIZE: f32 = 8.0;

pub(super) fn generate_composition(
    buffer: &gst::BufferRef,
    width: i32,
    height: i32,
    settings: Settings,
) -> Result<Option<gst_video::VideoOverlayComposition>, gst::FlowError> {
    let Some(meta) = buffer.meta::<gst_analytics::AnalyticsRelationMeta>() else {
        return Ok(None);
    };

    let frame = Rect::from_xywh(0, 0, width, height);
    let mut rectangles = Vec::new();
    let mut occupied = OccupiedRegionRegistry::new(width, height);
    let mut fallback = Vec::new();

    for text in meta.iter::<gst_analytics::AnalyticsTextMtd>() {
        let mut detections = meta.iter_direct_related::<gst_analytics::AnalyticsODMtd>(
            text.id(),
            gst_analytics::RelTypes::IS_PART_OF,
        );

        let location = detections.next().and_then(|od| od.oriented_location().ok());
        if let Some(location) = location.filter(|loc| {
            detections.next().is_none() && loc.w > 0 && loc.h > 0 && loc.r.is_finite()
        }) {
            render_detection(
                &mut rectangles,
                frame,
                &mut occupied,
                text.text(),
                location,
                settings,
            )?;
        } else if !text.text().is_empty() {
            fallback.push(text.text().to_owned());
        }
    }

    if !fallback.is_empty() {
        let text = fallback.join("\n");

        let mut font_size = (height as f32 * 0.04).max(MIN_FALLBACK_FONT_SIZE);
        let (mut w, mut h) = measure_text_block(&text, font_size);
        let scale = (width as f32 * 0.8 / w as f32).min(height as f32 * 0.8 / h as f32);
        if scale < 1.0 {
            font_size = (font_size * scale).max(MIN_FALLBACK_FONT_SIZE);
            (w, h) = measure_text_block(&text, font_size);
        }

        // Center fallback text near the bottom of the frame so it looks like subtitles.
        let x = (width - w) / 2;
        let y = height - height / 10 - h;

        rectangles.extend(render_overlay_rectangle(
            frame,
            Rect::from_xywh(x, y, w, h),
            &[DrawCommand::TextBlock {
                center_x: x as f32 + w as f32 / 2.0,
                top: y as f32,
                text,
                argb: settings.labels_color,
                font_size,
            }],
        )?);
    }

    if rectangles.is_empty() {
        return Ok(None);
    }

    gst_video::VideoOverlayComposition::new(&rectangles)
        .map(Some)
        .map_err(|_| gst::FlowError::Error)
}

fn render_detection(
    rectangles: &mut Vec<gst_video::VideoOverlayRectangle>,
    frame: Rect,
    occupied: &mut OccupiedRegionRegistry,
    text: &str,
    location: gst_analytics::AnalyticsODOrientedLocation,
    settings: Settings,
) -> Result<(), gst::FlowError> {
    let x = location.x as f32;
    let y = location.y as f32;
    let w = location.w as f32;
    let h = location.h as f32;
    let bounds = rectangle_bounds(x, y, w, h, location.r);

    if settings.draw_boxes {
        let stroke_width = settings.box_outline_width as f32;
        // A mitered right-angle corner can extend farther than half the stroke width.
        let padding = stroke_width * std::f32::consts::FRAC_1_SQRT_2 + 0.5;
        let rect = Rect {
            left: (bounds.left - padding).floor() as i32,
            top: (bounds.top - padding).floor() as i32,
            right: (bounds.right + padding).ceil() as i32,
            bottom: (bounds.bottom + padding).ceil() as i32,
        };

        rectangles.extend(render_overlay_rectangle(
            frame,
            rect,
            &[DrawCommand::Rectangle {
                x,
                y,
                width: w,
                height: h,
                rotation: location.r,
                argb: settings.box_outline_color,
                stroke_width: Some(stroke_width),
            }],
        )?);
    }

    if text.is_empty() {
        return Ok(());
    }

    // Keep labels readable on small boxes and cap their size on large ones.
    let font_size = (h * 0.65).clamp(10.0, 48.0);
    let (width, height) = measure_text_block(text, font_size);
    let bbox = Rect {
        left: bounds.left.floor() as i32,
        top: bounds.top.floor() as i32,
        right: bounds.right.ceil() as i32,
        bottom: bounds.bottom.ceil() as i32,
    };

    let max_x = (frame.width() - width).max(0);
    let max_y = (frame.height() - height).max(0);
    // Keep edge candidates visible without moving them over the source text.
    let candidates: Vec<_> = box_label_candidates(bbox, width, height)
        .into_iter()
        .map(|rect| {
            Rect::from_xywh(
                rect.left.clamp(0, max_x),
                rect.top.clamp(0, max_y),
                width,
                height,
            )
        })
        .filter(|rect| !rect.intersects(bbox))
        .collect();

    let placement = candidates
        .split_first()
        .and_then(|(&preferred, alternatives)| place_label(occupied, preferred, alternatives));
    let rect = if let Some(placement) = placement {
        placement.rect
    } else {
        let rect = candidates.first().copied().unwrap_or_else(|| {
            Rect::from_xywh(
                bbox.left.clamp(0, max_x),
                bbox.bottom.clamp(0, max_y),
                width,
                height,
            )
        });
        occupied.force_reserve_label(rect);
        rect
    };

    rectangles.extend(render_overlay_rectangle(
        frame,
        rect,
        &[DrawCommand::TextBlock {
            center_x: rect.left as f32 + width as f32 / 2.0,
            top: rect.top as f32,
            text: text.to_owned(),
            argb: settings.labels_color,
            font_size,
        }],
    )?);
    Ok(())
}
