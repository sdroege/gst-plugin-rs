// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
//
// Shared keypoints command generation: turns AnalyticsRelationMeta into a
// list of `DrawCommand`s.

use gst_analytics::{
    AnalyticsGroupMtd, AnalyticsKeypointMtd, AnalyticsMetaRefExt, AnalyticsRelationMeta, RelTypes,
};

use crate::geometry::{FrameBounds, OccupiedRegionRegistry, Rect};
use crate::placement::{
    LabelPlacement, leader_endpoints, place_label, point_label_candidates, push_leader_line,
};
use crate::render::{
    DrawCommand, LABEL_LAYOUT_GAP, LABEL_LAYOUT_HEIGHT, LineRole, measure_centered_label_text_width,
};

use std::sync::LazyLock;

/// Owner tag this element uses when publishing/reading shared regions.
pub(crate) const OVERLAY_OWNER: &str = "keypointsoverlay";

pub(crate) const DEFAULT_KEYPOINT_COLOR: u32 = 0xFFFF_0000;
pub(crate) const DEFAULT_KEYPOINT_RADIUS: f64 = 3.0;
pub(crate) const DEFAULT_DRAW_LABELS: bool = true;
pub(crate) const DEFAULT_LABELS_COLOR: u32 = 0xFFFF_FFFF;
pub(crate) const DEFAULT_DRAW_SKELETON: bool = false;
pub(crate) const DEFAULT_SKELETON_COLOR: u32 = 0xFF00_FF00;
pub(crate) const DEFAULT_SKELETON_LINE_WIDTH: f64 = 2.0;

pub(crate) static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "keypointsoverlay",
        gst::DebugColorFlags::empty(),
        Some("Keypoints overlay"),
    )
});

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) keypoint_color: u32,
    pub(crate) keypoint_radius: f64,
    pub(crate) draw_labels: bool,
    pub(crate) labels_color: u32,
    pub(crate) draw_skeleton: bool,
    pub(crate) skeleton_color: u32,
    pub(crate) skeleton_line_width: f64,
    pub(crate) semantic_tag: Option<String>,
    /// Cross-element priority (see [`crate::coordination`]).
    pub(crate) priority: i32,
    pub(crate) expire_overlay: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            keypoint_color: DEFAULT_KEYPOINT_COLOR,
            keypoint_radius: DEFAULT_KEYPOINT_RADIUS,
            draw_labels: DEFAULT_DRAW_LABELS,
            labels_color: DEFAULT_LABELS_COLOR,
            draw_skeleton: DEFAULT_DRAW_SKELETON,
            skeleton_color: DEFAULT_SKELETON_COLOR,
            skeleton_line_width: DEFAULT_SKELETON_LINE_WIDTH,
            semantic_tag: None,
            priority: crate::coordination::DEFAULT_PRIORITY,
            expire_overlay: crate::lifecycle::DEFAULT_EXPIRE_OVERLAY,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct KeypointSample {
    id: u32,
    x: i32,
    y: i32,
    confidence: f32,
}

fn keypoint_position(
    mtd: &gst_analytics::AnalyticsMtdRef<'_, AnalyticsKeypointMtd>,
) -> Option<(i32, i32)> {
    let pos = mtd.position().ok()?;
    Some((pos.x, pos.y))
}

fn keypoint_confidence(mtd: &gst_analytics::AnalyticsMtdRef<'_, AnalyticsKeypointMtd>) -> f32 {
    mtd.confidence().unwrap_or(1.0)
}

fn confidence_label(confidence: f32) -> String {
    format!("{confidence:.2}")
}

/// A keypoint label's preferred (default) rect: centered horizontally, sitting
/// just above the keypoint.
fn keypoint_label_default(sample: KeypointSample, label_w: i32) -> Rect {
    Rect::from_xywh(
        sample.x.saturating_sub(label_w / 2),
        sample
            .y
            .saturating_sub(LABEL_LAYOUT_HEIGHT)
            .saturating_sub(LABEL_LAYOUT_GAP),
        label_w,
        LABEL_LAYOUT_HEIGHT,
    )
}

/// Place a keypoint's confidence label: preferred just above the keypoint, with
/// fallback candidates around it.
fn place_keypoint_label(
    registry: &mut OccupiedRegionRegistry,
    sample: KeypointSample,
    text: &str,
) -> Option<LabelPlacement> {
    let label_w = measure_centered_label_text_width(text);
    let default = keypoint_label_default(sample, label_w);
    let candidates = point_label_candidates(sample.x, sample.y, label_w, LABEL_LAYOUT_HEIGHT);

    place_label(registry, default, &candidates)
}

/// Draw a keypoint's label at its placed position, with a leader line back to
/// the keypoint when the label was displaced.
fn push_keypoint_label(
    commands: &mut Vec<DrawCommand>,
    placement: LabelPlacement,
    sample: KeypointSample,
    text: String,
    argb: u32,
) {
    let (cx, cy) = placement.rect.center();

    if placement.displaced {
        // The keypoint is a point feature, so use a zero-sized rect at it.
        let keypoint = Rect::from_xywh(sample.x, sample.y, 0, 0);
        let (from, to) = leader_endpoints(keypoint, placement.rect);
        push_leader_line(commands, from, to, argb);
    }

    commands.push(DrawCommand::TextCentered {
        x: cx as f32,
        y: cy as f32,
        text,
        argb,
    });
}

struct KeypointCommandContext<'a> {
    settings: &'a Settings,
    draw_group_label_once: bool,
    meta: &'a gst::MetaRef<'a, AnalyticsRelationMeta>,
    bounds: FrameBounds,
    occupied: &'a mut OccupiedRegionRegistry,
}

fn push_keypoint_commands(
    commands: &mut Vec<DrawCommand>,
    samples: &[KeypointSample],
    ctx: &mut KeypointCommandContext<'_>,
) {
    push_keypoints(commands, samples, ctx);
    push_relation_skeleton(commands, samples, ctx);
}

/// Draw the keypoint markers and their confidence label(s).
fn push_keypoints(
    commands: &mut Vec<DrawCommand>,
    samples: &[KeypointSample],
    ctx: &mut KeypointCommandContext<'_>,
) {
    let mut first_in_frame: Option<KeypointSample> = None;
    let keypoint_radius_px = ctx.settings.keypoint_radius.ceil() as i32;

    // Pass 1: register and draw all markers first, so labels avoid them.
    for sample in samples {
        if !ctx.bounds.contains(sample.x, sample.y) {
            continue;
        }

        if first_in_frame.is_none() {
            first_in_frame = Some(*sample);
        }

        ctx.occupied.reserve_highlight(Rect::from_xywh(
            sample.x.saturating_sub(keypoint_radius_px),
            sample.y.saturating_sub(keypoint_radius_px),
            keypoint_radius_px.saturating_mul(2).saturating_add(1),
            keypoint_radius_px.saturating_mul(2).saturating_add(1),
        ));

        commands.push(DrawCommand::Circle {
            cx: sample.x as f32,
            cy: sample.y as f32,
            radius: ctx.settings.keypoint_radius as f32,
            argb: ctx.settings.keypoint_color,
        });
    }

    if !ctx.settings.draw_labels {
        return;
    }

    // Pass 2: labels, now avoiding every marker registered above.
    let mut emit_label = |ctx: &mut KeypointCommandContext<'_>, sample: KeypointSample| {
        let label = confidence_label(sample.confidence);
        if let Some(placement) = place_keypoint_label(ctx.occupied, sample, &label) {
            push_keypoint_label(
                commands,
                placement,
                sample,
                label,
                ctx.settings.labels_color,
            );
        }
    };

    if ctx.draw_group_label_once {
        if let Some(sample) = first_in_frame {
            emit_label(ctx, sample);
        }
    } else {
        for sample in samples {
            if !ctx.bounds.contains(sample.x, sample.y) {
                continue;
            }
            emit_label(ctx, *sample);
        }
    }
}

/// Generic skeleton: connect keypoints linked by `RELATE_TO` relations.
fn push_relation_skeleton(
    commands: &mut Vec<DrawCommand>,
    samples: &[KeypointSample],
    ctx: &mut KeypointCommandContext<'_>,
) {
    if !ctx.settings.draw_skeleton {
        return;
    }

    for sample in samples {
        for related in ctx
            .meta
            .iter_direct_related::<AnalyticsKeypointMtd>(sample.id, RelTypes::RELATE_TO)
        {
            if sample.id >= related.id() {
                continue;
            }

            if let Some((x2, y2)) = keypoint_position(&related) {
                let (x0, y0) = ctx.bounds.clamp(sample.x, sample.y);
                let (x1, y1) = ctx.bounds.clamp(x2, y2);

                commands.push(DrawCommand::Line {
                    x0: x0 as f32,
                    y0: y0 as f32,
                    x1: x1 as f32,
                    y1: y1 as f32,
                    argb: ctx.settings.skeleton_color,
                    width: ctx.settings.skeleton_line_width as f32,
                    role: LineRole::Skeleton,
                });
            }
        }
    }
}

/// Build the keypoints overlay for `buffer`: the anchored draw commands
/// (markers and skeleton) plus the placed label commands.
pub(crate) fn analytics_to_overlay(
    buffer: &gst::BufferRef,
    settings: &Settings,
    bounds: FrameBounds,
) -> Vec<DrawCommand> {
    let Some(meta) = buffer.meta::<AnalyticsRelationMeta>() else {
        return Vec::new();
    };

    let mut commands = Vec::new();
    let mut occupied = OccupiedRegionRegistry::new(bounds.width, bounds.height);

    // Avoid regions other elements rendered at our priority or higher; lower-
    // priority ones are left out so we draw over them.
    crate::coordination::seed_registry_from_buffer(
        &mut occupied,
        buffer,
        OVERLAY_OWNER,
        settings.priority,
    );

    if let Some(semantic_tag) = settings.semantic_tag.as_deref() {
        for group in meta.iter::<AnalyticsGroupMtd>() {
            if !group.semantic_tag_has_prefix(semantic_tag) {
                continue;
            }

            let mut group_samples = Vec::new();
            for keypoint in group.iter::<AnalyticsKeypointMtd>() {
                let Some((x, y)) = keypoint_position(&keypoint) else {
                    continue;
                };

                group_samples.push(KeypointSample {
                    id: keypoint.id(),
                    x,
                    y,
                    confidence: keypoint_confidence(&keypoint),
                });
            }

            let mut ctx = KeypointCommandContext {
                settings,
                draw_group_label_once: true,
                meta: &meta,
                bounds,
                occupied: &mut occupied,
            };

            // The skeleton comes from the group's RELATE_TO relations, which the producer
            // sets from its own topology, so no model-specific bone table is needed here.
            gst::trace!(
                CAT,
                "rendering keypoint group (tag {:?}) with {} keypoint(s)",
                group.semantic_tag().ok().as_deref(),
                group_samples.len()
            );
            push_keypoint_commands(&mut commands, &group_samples, &mut ctx);
        }
    } else {
        let mut samples = Vec::new();
        for keypoint in meta.iter::<AnalyticsKeypointMtd>() {
            let Some((x, y)) = keypoint_position(&keypoint) else {
                continue;
            };

            samples.push(KeypointSample {
                id: keypoint.id(),
                x,
                y,
                confidence: keypoint_confidence(&keypoint),
            });
        }

        let mut ctx = KeypointCommandContext {
            settings,
            draw_group_label_once: false,
            meta: &meta,
            bounds,
            occupied: &mut occupied,
        };
        push_keypoint_commands(&mut commands, &samples, &mut ctx);
    }

    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use gst_analytics::{
        AnalyticsKeypointDimensions, AnalyticsKeypointPosition, AnalyticsKeypointVisibility,
        AnalyticsRelationMetaGroupExt, AnalyticsRelationMetaKeypointExt,
    };

    fn count_centered_labels(commands: &[DrawCommand]) -> usize {
        commands
            .iter()
            .filter(|command| matches!(command, DrawCommand::TextCentered { .. }))
            .count()
    }

    fn count_circles(commands: &[DrawCommand]) -> usize {
        commands
            .iter()
            .filter(|command| matches!(command, DrawCommand::Circle { .. }))
            .count()
    }

    fn count_lines(commands: &[DrawCommand]) -> usize {
        commands
            .iter()
            .filter(|command| matches!(command, DrawCommand::Line { .. }))
            .count()
    }

    #[test]
    fn grouped_mode_emits_single_label_per_group() {
        gst::init().unwrap();

        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);

            let points = vec![
                AnalyticsKeypointPosition {
                    x: 16,
                    y: 16,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
                AnalyticsKeypointPosition {
                    x: 24,
                    y: 24,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
                AnalyticsKeypointPosition {
                    x: 32,
                    y: 32,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
            ];

            relation
                .add_keypoints_group_from_positions("pose/hand", &points, None, None, &[])
                .unwrap();
        }

        let settings = Settings {
            draw_labels: true,
            semantic_tag: Some("pose/".to_string()),
            ..Default::default()
        };

        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_circles(&commands), 3);
        assert_eq!(count_centered_labels(&commands), 1);
    }

    #[test]
    fn ungrouped_mode_emits_label_per_keypoint() {
        gst::init().unwrap();

        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);

            relation
                .add_keypoint_mtd(
                    AnalyticsKeypointDimensions::_2d,
                    16,
                    16,
                    0,
                    AnalyticsKeypointVisibility::VISIBLE,
                    0.9,
                )
                .unwrap();
            relation
                .add_keypoint_mtd(
                    AnalyticsKeypointDimensions::_2d,
                    24,
                    24,
                    0,
                    AnalyticsKeypointVisibility::VISIBLE,
                    0.8,
                )
                .unwrap();
        }

        let settings = Settings {
            draw_labels: true,
            semantic_tag: None,
            ..Default::default()
        };

        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_circles(&commands), 2);
        assert_eq!(count_centered_labels(&commands), 2);
    }

    #[test]
    fn semantic_tag_filter_skips_non_matching_group() {
        gst::init().unwrap();

        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);

            let points = vec![
                AnalyticsKeypointPosition {
                    x: 16,
                    y: 16,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
                AnalyticsKeypointPosition {
                    x: 24,
                    y: 24,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
            ];

            relation
                .add_keypoints_group_from_positions("hand/left", &points, None, None, &[])
                .unwrap();
        }

        let settings = Settings {
            draw_labels: true,
            semantic_tag: Some("pose/".to_string()),
            ..Default::default()
        };

        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert!(commands.is_empty());
    }

    #[test]
    fn grouped_mode_with_all_points_outside_frame_emits_no_labels() {
        gst::init().unwrap();

        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);

            let points = vec![
                AnalyticsKeypointPosition {
                    x: -10,
                    y: 16,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
                AnalyticsKeypointPosition {
                    x: -20,
                    y: 24,
                    z: 0,
                    dimension: AnalyticsKeypointDimensions::_2d,
                },
            ];

            relation
                .add_keypoints_group_from_positions("pose/hand", &points, None, None, &[])
                .unwrap();
        }

        let settings = Settings {
            draw_labels: true,
            semantic_tag: Some("pose/".to_string()),
            ..Default::default()
        };

        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_circles(&commands), 0);
        assert_eq!(count_centered_labels(&commands), 0);
    }

    #[test]
    fn keypoint_label_falls_back_and_is_displaced_when_default_is_occupied() {
        let mut occupied = OccupiedRegionRegistry::new(128, 128);
        let sample = KeypointSample {
            id: 1,
            x: 30,
            y: 30,
            confidence: 0.9,
        };

        // Occupy the default position (centered just above the keypoint).
        let label_w = measure_centered_label_text_width("0.90");
        let default = Rect::from_xywh(
            sample.x - label_w / 2,
            sample.y - LABEL_LAYOUT_HEIGHT - LABEL_LAYOUT_GAP,
            label_w,
            LABEL_LAYOUT_HEIGHT,
        );
        occupied.reserve_highlight(default);

        let placement =
            place_keypoint_label(&mut occupied, sample, "0.90").expect("expected a placement");

        assert_ne!(placement.rect, default);
        assert!(placement.displaced);
    }

    #[test]
    fn displaced_keypoint_label_emits_a_leader_line() {
        let mut commands = Vec::new();
        let mut occupied = OccupiedRegionRegistry::new(128, 128);
        let sample = KeypointSample {
            id: 1,
            x: 30,
            y: 30,
            confidence: 0.9,
        };

        // Block the default position so the label must be displaced.
        let label_w = measure_centered_label_text_width("0.90");
        occupied.reserve_highlight(Rect::from_xywh(
            sample.x - label_w / 2,
            sample.y - LABEL_LAYOUT_HEIGHT - LABEL_LAYOUT_GAP,
            label_w,
            LABEL_LAYOUT_HEIGHT,
        ));

        let placement =
            place_keypoint_label(&mut occupied, sample, "0.90").expect("expected a placement");
        push_keypoint_label(
            &mut commands,
            placement,
            sample,
            "0.90".to_string(),
            0xFFFF_FFFF,
        );

        assert_eq!(count_centered_labels(&commands), 1);
        assert_eq!(count_lines(&commands), 1);
    }

    #[test]
    fn keypoint_label_at_default_position_has_no_leader_line() {
        let mut commands = Vec::new();
        let mut occupied = OccupiedRegionRegistry::new(128, 128);
        let sample = KeypointSample {
            id: 1,
            x: 30,
            y: 30,
            confidence: 0.9,
        };

        let placement =
            place_keypoint_label(&mut occupied, sample, "0.90").expect("expected a placement");
        assert!(!placement.displaced);
        push_keypoint_label(
            &mut commands,
            placement,
            sample,
            "0.90".to_string(),
            0xFFFF_FFFF,
        );

        assert_eq!(count_centered_labels(&commands), 1);
        assert_eq!(count_lines(&commands), 0);
    }

    /// MediaPipe-style hand topology, as a producer would publish it. Test data
    /// only; the element derives bones from relations, not from a table.
    const HAND_SKELETON_PAIRS: [(i32, i32); 21] = [
        (0, 1),
        (1, 2),
        (2, 3),
        (3, 4),
        (0, 5),
        (5, 6),
        (6, 7),
        (7, 8),
        (5, 9),
        (9, 10),
        (10, 11),
        (11, 12),
        (9, 13),
        (13, 14),
        (14, 15),
        (15, 16),
        (13, 17),
        (17, 18),
        (18, 19),
        (19, 20),
        (0, 17),
    ];

    fn hand_points(count: i32) -> Vec<AnalyticsKeypointPosition> {
        (0..count)
            .map(|i| AnalyticsKeypointPosition {
                x: 5 + i,
                y: 5 + i,
                z: 0,
                dimension: AnalyticsKeypointDimensions::_2d,
            })
            .collect()
    }

    #[test]
    fn group_skeleton_follows_the_producers_relations() {
        gst::init().unwrap();

        // A 21-point hand group, with the producer's own topology supplied as
        // skeleton pairs. `add_keypoints_group_from_positions` turns those into
        // RELATE_TO relations, which is all the overlay needs; it holds no
        // model-specific bone table.
        let pairs: Vec<i32> = HAND_SKELETON_PAIRS
            .iter()
            .flat_map(|(a, b)| [*a, *b])
            .collect();
        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
            relation
                .add_keypoints_group_from_positions(
                    "hand-21-kp",
                    &hand_points(21),
                    None,
                    None,
                    &pairs,
                )
                .unwrap();
        }

        let settings = Settings {
            draw_labels: false,
            draw_skeleton: true,
            semantic_tag: Some("hand-21-kp".to_string()),
            ..Default::default()
        };
        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_lines(&commands), HAND_SKELETON_PAIRS.len());
    }

    #[test]
    fn group_without_relations_draws_no_skeleton() {
        gst::init().unwrap();

        // Same group, but the producer supplied no skeleton pairs: there is
        // nothing to follow, so no bones are drawn.
        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
            relation
                .add_keypoints_group_from_positions("hand-21-kp", &hand_points(21), None, None, &[])
                .unwrap();
        }

        let settings = Settings {
            draw_labels: false,
            draw_skeleton: true,
            semantic_tag: Some("hand-21-kp".to_string()),
            ..Default::default()
        };
        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_lines(&commands), 0);
    }

    #[test]
    fn ungrouped_keypoints_draw_the_skeleton_from_relations() {
        gst::init().unwrap();

        // No semantic-tag, so this takes the ungrouped path. The producer linked
        // the two keypoints, and `draw-skeleton` is on, so the bone is drawn:
        // bones come from relations, and grouping has nothing to do with it.
        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
            let a = relation
                .add_keypoint_mtd(
                    AnalyticsKeypointDimensions::_2d,
                    10,
                    10,
                    0,
                    AnalyticsKeypointVisibility::VISIBLE,
                    0.9,
                )
                .unwrap()
                .id();
            let b = relation
                .add_keypoint_mtd(
                    AnalyticsKeypointDimensions::_2d,
                    40,
                    40,
                    0,
                    AnalyticsKeypointVisibility::VISIBLE,
                    0.9,
                )
                .unwrap()
                .id();
            relation
                .set_relation(gst_analytics::RelTypes::RELATE_TO, a, b)
                .unwrap();
        }

        let settings = Settings {
            draw_labels: false,
            draw_skeleton: true,
            semantic_tag: None,
            ..Default::default()
        };
        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_lines(&commands), 1);
    }

    #[test]
    fn generic_renderer_draws_no_skeleton_without_relations() {
        gst::init().unwrap();

        // Same keypoints, but an unspecialized tag -> generic renderer, which
        // derives the skeleton from relation metadata (there are none here).
        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 64 * 64 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
            relation
                .add_keypoints_group_from_positions("pose/hand", &hand_points(21), None, None, &[])
                .unwrap();
        }

        let settings = Settings {
            draw_labels: false,
            draw_skeleton: true,
            semantic_tag: Some("pose/".to_string()),
            ..Default::default()
        };
        let bounds = FrameBounds {
            width: 64,
            height: 64,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        assert_eq!(count_lines(&commands), 0);
    }

    #[test]
    fn labels_do_not_overlap_keypoint_markers() {
        gst::init().unwrap();

        // Two keypoints close enough that their markers overlap.
        let mut buffer = gst::Buffer::from_mut_slice(vec![0_u8; 128 * 128 * 4]);
        {
            let buffer_ref = buffer.get_mut().unwrap();
            let mut relation = gst_analytics::AnalyticsRelationMeta::add(buffer_ref);
            relation
                .add_keypoint_mtd(
                    AnalyticsKeypointDimensions::_2d,
                    50,
                    50,
                    0,
                    AnalyticsKeypointVisibility::VISIBLE,
                    0.9,
                )
                .unwrap();
            relation
                .add_keypoint_mtd(
                    AnalyticsKeypointDimensions::_2d,
                    54,
                    52,
                    0,
                    AnalyticsKeypointVisibility::VISIBLE,
                    0.9,
                )
                .unwrap();
        }

        // Ungrouped mode (no semantic tag) draws a label per keypoint.
        let settings = Settings {
            draw_labels: true,
            ..Default::default()
        };
        let bounds = FrameBounds {
            width: 128,
            height: 128,
        };
        let commands = analytics_to_overlay(buffer.as_ref(), &settings, bounds);

        let markers: Vec<Rect> = commands
            .iter()
            .filter(|c| matches!(c, DrawCommand::Circle { .. }))
            .filter_map(crate::render::content_bounds)
            .collect();
        let labels: Vec<Rect> = commands
            .iter()
            .filter(|c| matches!(c, DrawCommand::TextCentered { .. }))
            .filter_map(crate::render::content_bounds)
            .collect();

        assert_eq!(markers.len(), 2);
        assert_eq!(labels.len(), 2);
        for label in &labels {
            for marker in &markers {
                assert!(
                    !label.intersects(*marker),
                    "label {label:?} overlaps keypoint marker {marker:?}"
                );
            }
        }
    }
}
