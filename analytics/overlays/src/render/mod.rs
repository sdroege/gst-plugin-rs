// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::sync::LazyLock;

use crate::geometry::Rect;

#[derive(Debug, Clone, PartialEq)]
pub enum DrawCommand {
    Rectangle {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        rotation: f32,
        argb: u32,
        stroke_width: Option<f32>,
    },
    Circle {
        cx: f32,
        cy: f32,
        radius: f32,
        argb: u32,
    },
    Line {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        argb: u32,
        width: f32,
        role: LineRole,
    },
    Text {
        x: f32,
        y: f32,
        text: String,
        argb: u32,
    },
    TextCentered {
        x: f32,
        y: f32,
        text: String,
        argb: u32,
    },
    TextBlock {
        center_x: f32,
        top: f32,
        text: String,
        argb: u32,
        font_size: f32,
    },
}

/// Skeleton lines are soft regions while leader lines are not published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRole {
    /// A skeleton bone between two keypoints.
    Skeleton,
    /// A leader line from a displaced label back to its feature.
    Leader,
}

const LABEL_FONT_SIZE: f32 = 10.5;
const LABEL_STROKE_WIDTH: f32 = 0.6;
const KEYPOINT_LABEL_STROKE_WIDTH: f32 = 1.0;
/// Width of the dark contrast outline drawn behind filled label glyphs.
const LABEL_OUTLINE_WIDTH: f32 = 2.0;
pub(crate) const BOX_STROKE_WIDTH: f32 = 2.0;
const TEXT_BLOCK_PADDING: f32 = 2.0;
const LABEL_EXTRA_VERTICAL_GAP: f32 = 1.5;
const ROTATION_EPSILON: f32 = 0.001;
pub(crate) const LABEL_LAYOUT_HEIGHT: i32 = 12;
pub(crate) const LABEL_LAYOUT_GAP: i32 = 2;
/// Width of the leader line drawn from a feature to a displaced label.
pub(crate) const LEADER_LINE_WIDTH: f32 = 1.0;

fn label_outline_offset(font_size: f32) -> f32 {
    (font_size / 15.0).max(1.0)
}

/// Fallback label font, for systems without a usable font such as CI runs.
/// See `fonts/README.md`.
const LABEL_FONT_DATA: &[u8] = include_bytes!("../../fonts/DejaVuSans-subset.ttf");

/// Forces use of the embedded font. Used by golden tests for identical text.
const FORCE_EMBEDDED_FONT_ENV: &str = "GST_OVERLAYS_EMBEDDED_FONT";

/// The label typeface, resolved once: the system's default sans-serif where one
/// is available, otherwise [`LABEL_FONT_DATA`].
static LABEL_TYPEFACE: LazyLock<skia::Typeface> = LazyLock::new(|| {
    let font_mgr = skia::FontMgr::new();

    if std::env::var_os(FORCE_EMBEDDED_FONT_ENV).is_none() {
        // "sans-serif" is a fontconfig alias, so this follows whatever the host
        // is configured to use rather than pinning one family.
        if let Some(typeface) = font_mgr.match_family_style("sans-serif", skia::FontStyle::normal())
        {
            return typeface;
        }
    }

    font_mgr
        .new_from_data(skia::Data::new_copy(LABEL_FONT_DATA), None)
        .expect("embedded label font failed to parse")
});

pub(crate) fn make_label_font() -> skia::Font {
    let mut font = skia::Font::from_typeface(LABEL_TYPEFACE.clone(), LABEL_FONT_SIZE);
    font.set_subpixel(true);
    font.set_edging(skia::font::Edging::AntiAlias);
    font.set_linear_metrics(true);
    font.set_hinting(skia::FontHinting::Normal);
    font
}

thread_local! {
    /// Label font, built once per thread and reused.
    static LABEL_FONT: skia::Font = make_label_font();
}

/// Run `f` with the cached label font.
pub(crate) fn with_label_font<R>(f: impl FnOnce(&skia::Font) -> R) -> R {
    LABEL_FONT.with(|font| f(font))
}

fn measure_text_width_with_stroke(text: &str, stroke_width: f32) -> i32 {
    let mut paint = skia::Paint::default();
    paint.set_style(skia::paint::Style::Stroke);
    paint.set_stroke_width(stroke_width);

    let width = with_label_font(|font| font.measure_str(text, Some(&paint)).1.width());
    let outline = label_outline_offset(LABEL_FONT_SIZE);
    (width + outline * 2.0).ceil().max(1.0) as i32
}

pub(crate) fn measure_label_text_width(text: &str) -> i32 {
    measure_text_width_with_stroke(text, LABEL_STROKE_WIDTH)
}

pub(crate) fn measure_centered_label_text_width(text: &str) -> i32 {
    measure_text_width_with_stroke(text, KEYPOINT_LABEL_STROKE_WIDTH)
}

/// Draw a label as solid (filled) glyphs with a dark outline behind them for
/// contrast on any background.
fn draw_outlined_label(
    canvas: &skia::Canvas,
    font: &skia::Font,
    text: &str,
    origin: impl Into<skia::Point>,
    argb: u32,
    stroke_join: skia::paint::Join,
) {
    let origin = origin.into();

    let mut outline = skia::Paint::default();
    outline.set_anti_alias(true);
    outline.set_style(skia::paint::Style::Stroke);
    outline.set_stroke_width(LABEL_OUTLINE_WIDTH);
    outline.set_stroke_join(stroke_join);
    outline.set_color(skia::Color::BLACK);
    canvas.draw_str(text, origin, font, &outline);

    let mut fill = skia::Paint::default();
    fill.set_anti_alias(true);
    fill.set_style(skia::paint::Style::Fill);
    fill.set_color(argb_to_skia_color(argb));
    canvas.draw_str(text, origin, font, &fill);
}

fn rotated_rectangle(x: f32, y: f32, width: f32, height: f32, rotation: f32) -> skia::Path {
    let (half_w, half_h) = (width / 2.0, height / 2.0);
    let (center_x, center_y) = (x + half_w, y + half_h);
    let (sin, cos) = rotation.sin_cos();
    let corners = [
        (-half_w, -half_h),
        (half_w, -half_h),
        (half_w, half_h),
        (-half_w, half_h),
    ]
    .map(|(dx, dy)| {
        skia::Point::new(
            dx * cos - dy * sin + center_x,
            dx * sin + dy * cos + center_y,
        )
    });
    skia::Path::polygon(&corners, true, None, None)
}

pub(crate) fn rectangle_bounds(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    rotation: f32,
) -> skia::Rect {
    if rotation.abs() < ROTATION_EPSILON {
        skia::Rect::from_xywh(x, y, width, height)
    } else {
        *rotated_rectangle(x, y, width, height, rotation).bounds()
    }
}

/// Draw a DrawCommand list onto a skia canvas.
pub(crate) fn replay_commands(canvas: &skia::Canvas, commands: &[DrawCommand]) {
    let font = with_label_font(|font| font.clone());
    let outline_ofs = label_outline_offset(LABEL_FONT_SIZE);

    for command in commands {
        match command {
            DrawCommand::Rectangle {
                x,
                y,
                width,
                height,
                rotation,
                argb,
                stroke_width,
            } => {
                let mut paint = skia::Paint::default();
                paint.set_anti_alias(true);
                paint.set_color(argb_to_skia_color(*argb));
                if let Some(stroke_width) = stroke_width {
                    paint.set_style(skia::paint::Style::Stroke);
                    paint.set_stroke_width(*stroke_width);
                } else {
                    paint.set_style(skia::paint::Style::Fill);
                }

                if rotation.abs() < ROTATION_EPSILON {
                    let rect = skia::Rect::from_xywh(*x, *y, *width, *height);
                    canvas.draw_rect(rect, &paint);
                } else {
                    let path = rotated_rectangle(*x, *y, *width, *height, *rotation);
                    canvas.draw_path(&path, &paint);
                }
            }
            DrawCommand::Circle {
                cx,
                cy,
                radius,
                argb,
            } => {
                let mut paint = skia::Paint::default();
                paint.set_anti_alias(true);
                paint.set_color(argb_to_skia_color(*argb));
                paint.set_style(skia::paint::Style::Fill);
                canvas.draw_circle(skia::Point::new(*cx, *cy), *radius, &paint);
            }
            DrawCommand::Line {
                x0,
                y0,
                x1,
                y1,
                argb,
                width,
                role: _,
            } => {
                let mut paint = skia::Paint::default();
                paint.set_anti_alias(true);
                paint.set_color(argb_to_skia_color(*argb));
                paint.set_style(skia::paint::Style::Stroke);
                paint.set_stroke_width(*width);
                canvas.draw_line(
                    skia::Point::new(*x0, *y0),
                    skia::Point::new(*x1, *y1),
                    &paint,
                );
            }
            DrawCommand::Text { x, y, text, argb } => {
                // Measures with a stroke paint because `measure_label_text_width`
                // measures with the stroke width.
                let mut measure_paint = skia::Paint::default();
                measure_paint.set_style(skia::paint::Style::Stroke);
                measure_paint.set_stroke_width(LABEL_STROKE_WIDTH);

                // Place text so its bottom sits just above the provided anchor y.
                let (_, bounds) = font.measure_str(text, Some(&measure_paint));
                let draw_x = *x + outline_ofs;
                let baseline_y = *y - outline_ofs - LABEL_EXTRA_VERTICAL_GAP - bounds.bottom();

                draw_outlined_label(
                    canvas,
                    &font,
                    text,
                    (draw_x, baseline_y),
                    *argb,
                    skia::paint::Join::Miter,
                );
            }
            DrawCommand::TextCentered { x, y, text, argb } => {
                let mut measure_paint = skia::Paint::default();
                measure_paint.set_style(skia::paint::Style::Stroke);
                measure_paint.set_stroke_width(KEYPOINT_LABEL_STROKE_WIDTH);

                let (_, bounds) = font.measure_str(text, Some(&measure_paint));
                let draw_x = *x + outline_ofs;
                let baseline_y = *y - (bounds.top() + bounds.bottom()) / 2.0;

                draw_outlined_label(
                    canvas,
                    &font,
                    text,
                    (draw_x, baseline_y),
                    *argb,
                    skia::paint::Join::Miter,
                );
            }
            DrawCommand::TextBlock {
                center_x,
                top,
                text,
                argb,
                font_size,
            } => {
                let mut font = font.clone();
                font.set_size(*font_size);
                let (line_height, metrics) = font.metrics();
                let mut baseline = top + TEXT_BLOCK_PADDING - metrics.ascent;
                for line in text.split('\n') {
                    let (advance, _) = font.measure_str(line, None);
                    draw_outlined_label(
                        canvas,
                        &font,
                        line,
                        (center_x - advance / 2.0, baseline),
                        *argb,
                        skia::paint::Join::Round,
                    );
                    baseline += line_height;
                }
            }
        }
    }
}

pub(crate) fn measure_text_block(text: &str, font_size: f32) -> (i32, i32) {
    let mut font = with_label_font(Clone::clone);
    font.set_size(font_size);
    let line_height = font.metrics().0;
    let mut width: f32 = 0.0;
    let mut height = 0.0;

    for line in text.split('\n') {
        let (advance, ink) = font.measure_str(line, None);
        // Center by advance and leave space for ink extending beyond it.
        let half_width = (advance / 2.0 - ink.left).max(ink.right - advance / 2.0);
        width = width.max(half_width * 2.0);
        height += line_height;
    }

    (
        (width + TEXT_BLOCK_PADDING * 2.0).ceil() as i32,
        (height + TEXT_BLOCK_PADDING * 2.0).ceil() as i32,
    )
}

/// Bounding box of a command's visible content, used to publish rendered regions
/// for cross-element coordination. A rotated box reports the bounding box of its
/// rotated corners.
pub(crate) fn content_bounds(command: &DrawCommand) -> Option<Rect> {
    match command {
        DrawCommand::Rectangle {
            x,
            y,
            width,
            height,
            rotation,
            ..
        } if rotation.abs() < ROTATION_EPSILON => Some(Rect::from_xywh(
            x.floor() as i32,
            y.floor() as i32,
            width.ceil() as i32,
            height.ceil() as i32,
        )),
        DrawCommand::Rectangle {
            x,
            y,
            width,
            height,
            rotation,
            ..
        } => {
            // Axis-aligned bounding box of the rectangle rotated about its center
            // (matching the renderer). Half-extents of the rotated box:
            //   ext_x = |hw·cos| + |hh·sin|,  ext_y = |hw·sin| + |hh·cos|.
            let xc = x + width / 2.0;
            let yc = y + height / 2.0;
            let (hw, hh) = (width / 2.0, height / 2.0);
            let (cos, sin) = (rotation.cos().abs(), rotation.sin().abs());
            let ext_x = hw * cos + hh * sin;
            let ext_y = hw * sin + hh * cos;
            Some(Rect::from_xywh(
                (xc - ext_x).floor() as i32,
                (yc - ext_y).floor() as i32,
                (2.0 * ext_x).ceil() as i32,
                (2.0 * ext_y).ceil() as i32,
            ))
        }
        DrawCommand::Circle { cx, cy, radius, .. } => {
            let r = radius.ceil() as i32;
            Some(Rect::from_xywh(
                (*cx as i32).saturating_sub(r),
                (*cy as i32).saturating_sub(r),
                r.saturating_mul(2).saturating_add(1),
                r.saturating_mul(2).saturating_add(1),
            ))
        }
        // Left-aligned label, anchored at its bottom-left (see `push_od_label`).
        DrawCommand::Text { x, y, text, .. } => {
            let w = measure_label_text_width(text);
            Some(Rect::from_xywh(
                *x as i32,
                (*y as i32) - LABEL_LAYOUT_HEIGHT,
                w,
                LABEL_LAYOUT_HEIGHT,
            ))
        }
        // Centered label, anchored at its center (see `push_keypoint_label`).
        DrawCommand::TextCentered { x, y, text, .. } => {
            let w = measure_centered_label_text_width(text);
            Some(Rect::from_xywh(
                (*x as i32) - w / 2,
                (*y as i32) - LABEL_LAYOUT_HEIGHT / 2,
                w,
                LABEL_LAYOUT_HEIGHT,
            ))
        }
        DrawCommand::TextBlock { .. } => None,
        // A skeleton bone: the bounding box of the segment, inflated by half the
        // stroke width. Published as a soft region (see `command_coverage`).
        DrawCommand::Line {
            x0,
            y0,
            x1,
            y1,
            width,
            role: LineRole::Skeleton,
            ..
        } => {
            let half = (width / 2.0).ceil() as i32;
            let left = x0.min(*x1).floor() as i32 - half;
            let top = y0.min(*y1).floor() as i32 - half;
            let right = x0.max(*x1).ceil() as i32 + half;
            let bottom = y0.max(*y1).ceil() as i32 + half;
            Some(Rect::from_xywh(left, top, right - left, bottom - top))
        }
        // Leader lines are not published.
        DrawCommand::Line {
            role: LineRole::Leader,
            ..
        } => None,
    }
}

fn argb_to_skia_color(argb: u32) -> skia::Color {
    let alpha = ((argb >> 24) & 0xFF) as u8;
    let red = ((argb >> 16) & 0xFF) as u8;
    let green = ((argb >> 8) & 0xFF) as u8;
    let blue = (argb & 0xFF) as u8;
    skia::Color::from_argb(alpha, red, green, blue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_bounds_covers_solid_commands_and_skips_strokes() {
        // Rectangle: axis-aligned extent.
        assert_eq!(
            content_bounds(&DrawCommand::Rectangle {
                x: 10.0,
                y: 20.0,
                width: 40.0,
                height: 30.0,
                rotation: 0.0,
                argb: 0,
                stroke_width: Some(BOX_STROKE_WIDTH),
            }),
            Some(Rect::from_xywh(10, 20, 40, 30))
        );

        // Circle: bounding box around the center.
        assert_eq!(
            content_bounds(&DrawCommand::Circle {
                cx: 50.0,
                cy: 60.0,
                radius: 3.0,
                argb: 0,
            }),
            Some(Rect::from_xywh(47, 57, 7, 7))
        );

        // Left-aligned label: anchored bottom-left, so the rect sits above y.
        let text = DrawCommand::Text {
            x: 12.0,
            y: 24.0,
            text: "hi".to_string(),
            argb: 0,
        };
        let bounds = content_bounds(&text).expect("text has bounds");
        assert_eq!((bounds.left, bounds.bottom), (12, 24));
        assert_eq!(bounds.height(), LABEL_LAYOUT_HEIGHT);
        assert!(bounds.width() > 0);

        // Leader lines are not published.
        assert_eq!(
            content_bounds(&DrawCommand::Line {
                x0: 0.0,
                y0: 0.0,
                x1: 9.0,
                y1: 9.0,
                argb: 0,
                width: 1.0,
                role: LineRole::Leader,
            }),
            None
        );

        // A skeleton bone is published: the segment box inflated by half the stroke.
        assert_eq!(
            content_bounds(&DrawCommand::Line {
                x0: 2.0,
                y0: 4.0,
                x1: 12.0,
                y1: 4.0,
                argb: 0,
                width: 4.0,
                role: LineRole::Skeleton,
            }),
            Some(Rect::from_xywh(0, 2, 14, 4))
        );
    }

    #[test]
    fn rotated_box_reports_its_rotated_bounding_box() {
        // A 40x20 box rotated 90° about its center spans ~20 wide by ~40 tall,
        // centered on the same point, not the unrotated 40x20 extent. (Exact 90°
        // is off by <1px from float rounding, so allow a 1px tolerance.)
        let bounds = content_bounds(&DrawCommand::Rectangle {
            x: 100.0,
            y: 100.0,
            width: 40.0,
            height: 20.0,
            rotation: std::f32::consts::FRAC_PI_2,
            argb: 0,
            stroke_width: Some(BOX_STROKE_WIDTH),
        })
        .expect("a rotated box has bounds");

        let cx = bounds.left + bounds.width() / 2;
        let cy = bounds.top + bounds.height() / 2;
        assert!((bounds.width() - 20).abs() <= 1, "width {}", bounds.width());
        assert!(
            (bounds.height() - 40).abs() <= 1,
            "height {}",
            bounds.height()
        );
        assert!((cx - 120).abs() <= 1 && (cy - 110).abs() <= 1);
        // The extent follows the rotation: taller than the unrotated 20px height.
        assert!(bounds.height() > 20);
    }
}
