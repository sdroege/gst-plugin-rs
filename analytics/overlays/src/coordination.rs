// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! Cross-element rendered-region coordination.
//!
//! Overlay elements need to avoid drawing on top of each other: if
//! some other element has already drawn content into part of the frame
//! this overlay should not place its labels there.
//!
//! The mechanism is a per-buffer custom meta, [`RENDERED_REGIONS_META`], that
//! carries a list of [`RenderedRegion`]s. Each element that draws into the frame
//! publishes the regions it drew; downstream overlay elements read them
//! and seed their [`OccupiedRegionRegistry`] so placement steers clear.
//!
//! The rules are simple:
//!   * regions are expressed in the negotiated frame's pixel coordinate space;
//!   * an element publishes after drawing and reads what is already there.
//!   * the meta is registered by a well-known name so any plugin can produce
//!     or consume it without a compile-time dependency on this crate.
//!
//! The meta carries a coordinate-aware transform (see [`crate::meta_transform`]),
//! modeled on `GstVideoRegionOfInterestMeta`: a scale/crop/letterbox transform
//! between coordinating elements (`ours ! videoscale ! ours`) maps the regions
//! into the downstream coordinate space automatically; plain copies carry them
//! verbatim.

use gst::glib;
use gst::meta::CustomMeta;
use gst::prelude::*;

use std::sync::LazyLock;

use crate::geometry::{OccupiedRegionRegistry, Rect};
use crate::meta_transform::register_rect_transform;
use crate::render::{DrawCommand, content_bounds};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "overlaycoordination",
        gst::DebugColorFlags::empty(),
        Some("Cross-element rendered-region coordination"),
    )
});

/// Name of the rendered regions meta.
pub const RENDERED_REGIONS_META: &str = "GstAnalyticsRenderedRegions";

/// Default element priority. All overlays default to the same value, so out of
/// the box every element respects every other (equal priorities mutually avoid).
/// An application raises priority on the elements whose content should win
/// conflicts.
pub(crate) const DEFAULT_PRIORITY: i32 = 0;

/// The shared `priority` GObject property, installed by every overlay element.
pub(crate) fn priority_param_spec() -> glib::ParamSpec {
    glib::ParamSpecInt::builder("priority")
        .nick("Priority")
        .blurb(
            "Cross-element priority: an overlay respects rendered regions of priority >= its own \
             and overdraws lower-priority ones. Higher wins; equal priorities mutually avoid.",
        )
        .default_value(DEFAULT_PRIORITY)
        .mutable_playing()
        .build()
}

/// How solidly a command fills the space it occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// Solid content: downstream must not draw over this region.
    Solid,
    /// Soft hint: avoid drawing here if an alternative placement exists.
    Sparse,
}

impl Coverage {
    fn as_i32(self) -> i32 {
        match self {
            Coverage::Solid => 0,
            Coverage::Sparse => 1,
        }
    }

    fn from_i32(value: i32) -> Self {
        match value {
            1 => Coverage::Sparse,
            _ => Coverage::Solid,
        }
    }
}

/// A region of the frame an element has rendered into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedRegion {
    pub rect: Rect,
    pub coverage: Coverage,
    /// Identifier of the rendering element (factory or instance name).
    pub owner: String,
    /// Higher = more important; consumers draw over lower-priority regions.
    pub priority: i32,
}

impl RenderedRegion {
    /// A hard [`Coverage::Solid`] region at the given priority.
    pub fn solid(rect: Rect, owner: impl Into<String>, priority: i32) -> Self {
        Self {
            rect,
            coverage: Coverage::Solid,
            owner: owner.into(),
            priority,
        }
    }

    /// A soft [`Coverage::Sparse`] region at the given priority.
    pub fn sparse(rect: Rect, owner: impl Into<String>, priority: i32) -> Self {
        Self {
            rect,
            coverage: Coverage::Sparse,
            owner: owner.into(),
            priority,
        }
    }
}

/// Register the rendered-regions meta. Idempotent; call once at plugin init.
pub fn register() {
    // Tagged `video`+`size` so a scaler/cropper (`videoconvertscale`,
    // `glcolorscale`, …) invokes our transform to map the regions into its output
    // coordinate space; on a plain copy they are carried verbatim. A
    // region cropped entirely out of frame is dropped.
    register_rect_transform(
        RENDERED_REGIONS_META,
        &["video", "size"],
        |src_meta, dest, map| {
            let regions: Vec<RenderedRegion> = decode(src_meta.structure())
                .into_iter()
                .filter_map(|mut region| {
                    region.rect = map(region.rect)?;
                    Some(region)
                })
                .collect();
            if let Ok(mut dest_meta) = CustomMeta::add(dest, RENDERED_REGIONS_META) {
                encode(dest_meta.mut_structure(), &regions);
            }
            true
        },
    );
}

/// Publish the regions an element rendered (derived from its draw commands),
/// so downstream elements avoid occluding them.
pub fn publish_rendered_regions(
    buffer: &mut gst::BufferRef,
    commands: &[DrawCommand],
    owner: &str,
    priority: i32,
) {
    add_rendered_regions(buffer, &regions_for_commands(commands, owner, priority));
}

/// The regions a set of draw commands occupies, ready to publish.
fn regions_for_commands(
    commands: &[DrawCommand],
    owner: &str,
    priority: i32,
) -> Vec<RenderedRegion> {
    commands
        .iter()
        .filter_map(|command| {
            let rect = content_bounds(command)?;
            Some(match command_coverage(command) {
                Coverage::Solid => RenderedRegion::solid(rect, owner, priority),
                Coverage::Sparse => RenderedRegion::sparse(rect, owner, priority),
            })
        })
        .collect()
}

/// The coverage a drawn command warrants. Outline boxes and skeleton lines are
/// [`Coverage::Sparse`] and everything else is [`Coverage::Solid`].
fn command_coverage(command: &DrawCommand) -> Coverage {
    match command {
        DrawCommand::Rectangle {
            stroke_width: Some(_),
            ..
        } => Coverage::Sparse,
        DrawCommand::Line { .. } => Coverage::Sparse,
        _ => Coverage::Solid,
    }
}

/// Append rendered regions to `buffer`, merging with any already present.
pub fn add_rendered_regions(buffer: &mut gst::BufferRef, regions: &[RenderedRegion]) {
    if regions.is_empty() {
        return;
    }

    let mut all = rendered_regions(buffer);
    all.extend_from_slice(regions);

    let exists = CustomMeta::from_buffer(buffer, RENDERED_REGIONS_META).is_ok();
    let meta = if exists {
        CustomMeta::from_mut_buffer(buffer, RENDERED_REGIONS_META)
    } else {
        CustomMeta::add(buffer, RENDERED_REGIONS_META)
    };

    // `Err` means the meta type is not registered (see `register`); skip rather
    // than panic so a misconfigured pipeline degrades gracefully.
    if let Ok(mut meta) = meta {
        encode(meta.mut_structure(), &all);
    }
}

/// Read every rendered region currently attached to `buffer`.
pub fn rendered_regions(buffer: &gst::BufferRef) -> Vec<RenderedRegion> {
    match CustomMeta::from_buffer(buffer, RENDERED_REGIONS_META) {
        Ok(meta) => decode(meta.structure()),
        Err(_) => Vec::new(),
    }
}

/// Seed `registry` with the rendered regions on `buffer` that this element must
/// respect.
///
/// The rules are that Solid becomes a hard region to never overlap and Sparse
/// are soft and can be overlapped. Skip our regions and anything at lower priority.
pub fn seed_registry_from_buffer(
    registry: &mut OccupiedRegionRegistry,
    buffer: &gst::BufferRef,
    skip_owner: &str,
    self_priority: i32,
) {
    seed_registry_from_regions(
        registry,
        &rendered_regions(buffer),
        skip_owner,
        self_priority,
    );
}

/// Like [`seed_registry_from_buffer`] but seeds from an already-read slice of
/// regions.
pub fn seed_registry_from_regions(
    registry: &mut OccupiedRegionRegistry,
    regions: &[RenderedRegion],
    skip_owner: &str,
    self_priority: i32,
) {
    for region in regions {
        if region.owner == skip_owner || region.priority < self_priority {
            continue;
        }
        match region.coverage {
            Coverage::Solid => registry.reserve_highlight(region.rect),
            Coverage::Sparse => registry.reserve_avoid(region.rect),
        };
    }
}

/// Number of `i32` values packed per region in the meta's `coords` array.
const COORDS_PER_REGION: usize = 6;

// The regions are stored in the meta's `gst::Structure` as two parallel arrays:
// `coords` ([`COORDS_PER_REGION`] i32 per region: x, y, w, h, coverage, priority)
// and `owners` (one string per region). Uses arrays so C code can easily read
// and write them.
fn encode(structure: &mut gst::StructureRef, regions: &[RenderedRegion]) {
    let mut coords: Vec<i32> = Vec::with_capacity(regions.len() * COORDS_PER_REGION);
    let mut owners: Vec<String> = Vec::with_capacity(regions.len());
    for region in regions {
        coords.extend_from_slice(&[
            region.rect.left,
            region.rect.top,
            region.rect.width(),
            region.rect.height(),
            region.coverage.as_i32(),
            region.priority,
        ]);
        owners.push(region.owner.clone());
    }
    structure.set("coords", gst::Array::new(coords));
    structure.set("owners", gst::Array::new(owners));
}

fn decode(structure: &gst::StructureRef) -> Vec<RenderedRegion> {
    let Ok(coords) = structure.get::<gst::Array>("coords") else {
        return Vec::new();
    };
    let owners = structure.get::<gst::Array>("owners").ok();
    let coords = coords.as_slice();
    let owners = owners.as_ref().map(gst::Array::as_slice).unwrap_or(&[]);

    let (regions, trailing) = coords.as_chunks::<COORDS_PER_REGION>();
    if !trailing.is_empty() {
        gst::warning!(
            CAT,
            "{} trailing value(s) in {RENDERED_REGIONS_META}: not a whole number of regions",
            trailing.len()
        );
    }

    regions
        .iter()
        .enumerate()
        .filter_map(|(index, chunk)| {
            // Drop a region we can't read completely. A missing owner defaults
            // to empty.
            let value = |i: usize| chunk[i].get::<i32>().ok();
            let region = RenderedRegion {
                rect: Rect::from_xywh(value(0)?, value(1)?, value(2)?, value(3)?),
                coverage: Coverage::from_i32(value(4)?),
                owner: owners
                    .get(index)
                    .and_then(|v| v.get::<String>().ok())
                    .unwrap_or_default(),
                priority: value(5)?,
            };
            Some(region)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::RegionPriority;
    use crate::render::{BOX_STROKE_WIDTH, LineRole};

    #[test]
    fn round_trip_preserves_regions() {
        gst::init().unwrap();
        register();

        let input = vec![
            RenderedRegion::solid(Rect::from_xywh(10, 20, 30, 40), "hair-spikes", 5),
            RenderedRegion {
                rect: Rect::from_xywh(100, 5, 50, 12),
                coverage: Coverage::Sparse,
                owner: "saliency".to_string(),
                priority: 7,
            },
        ];

        let mut buffer = gst::Buffer::new();
        add_rendered_regions(buffer.make_mut(), &input);

        // Round-trips rect, coverage, owner and priority.
        assert_eq!(rendered_regions(buffer.as_ref()), input);
    }

    #[test]
    fn a_trailing_partial_region_is_dropped() {
        gst::init().unwrap();
        register();

        let coords: Vec<glib::SendValue> = [10i32, 20, 30, 40, 0, 0, 99]
            .iter()
            .map(|v| v.to_send_value())
            .collect();
        let mut structure = gst::Structure::new_empty("test");
        structure.set("coords", gst::Array::new(coords));
        structure.set("owners", gst::Array::new(["a".to_send_value()]));

        let regions = decode(structure.as_ref());

        assert_eq!(regions.len(), 1, "the whole region survives");
        assert_eq!(regions[0].rect, Rect::from_xywh(10, 20, 30, 40));
        assert_eq!(regions[0].owner, "a");
    }

    #[test]
    fn rendered_regions_rescale_across_videoscale() {
        gst::init().unwrap();
        register();

        let mut h = gst_check::Harness::new("videoscale");
        h.set_caps_str(
            "video/x-raw,format=RGBA,width=100,height=100,framerate=30/1",
            "video/x-raw,format=RGBA,width=200,height=200,framerate=30/1",
        );

        let mut buffer = gst::Buffer::with_size(100 * 100 * 4).unwrap();
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::solid(
                Rect::from_xywh(10, 20, 30, 40),
                "od",
                4,
            )],
        );

        let out = h
            .push_and_pull(buffer)
            .expect("videoscale should output a scaled buffer");

        let regions = rendered_regions(out.as_ref());
        assert_eq!(regions.len(), 1);
        // 100x100 -> 200x200 doubles every coordinate; coverage/owner/priority survive.
        assert_eq!(regions[0].rect, Rect::from_xywh(20, 40, 60, 80));
        assert_eq!(regions[0].coverage, Coverage::Solid);
        assert_eq!(regions[0].owner, "od");
        assert_eq!(regions[0].priority, 4);
    }

    // With letterbox borders (aspect change + add-borders), the matrix transform
    // offsets the regions by the border, not just a stretch, like the ROI meta.
    #[test]
    fn rendered_regions_offset_by_letterbox_borders() {
        gst::init().unwrap();
        register();

        let mut h = gst_check::Harness::new("videoscale");
        h.element().unwrap().set_property("add-borders", true);
        h.set_caps_str(
            "video/x-raw,format=RGBA,width=100,height=100,framerate=30/1,pixel-aspect-ratio=1/1",
            "video/x-raw,format=RGBA,width=300,height=100,framerate=30/1,pixel-aspect-ratio=1/1",
        );

        let mut buffer = gst::Buffer::with_size(100 * 100 * 4).unwrap();
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::solid(
                Rect::from_xywh(10, 20, 30, 40),
                "od",
                0,
            )],
        );

        let out = h
            .push_and_pull(buffer)
            .expect("videoscale should output a letterboxed buffer");

        let regions = rendered_regions(out.as_ref());
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].rect, Rect::from_xywh(110, 20, 30, 40));
    }

    // A plain copy (no scaling) carries the regions verbatim.
    #[test]
    fn rendered_regions_copy_verbatim_on_deep_copy() {
        gst::init().unwrap();
        register();

        let input = vec![RenderedRegion::solid(
            Rect::from_xywh(10, 20, 30, 40),
            "od",
            4,
        )];
        let mut buffer = gst::Buffer::new();
        add_rendered_regions(buffer.make_mut(), &input);

        // A deep copy invokes the meta transform with the copy quark → verbatim.
        let copied = buffer.copy_deep().unwrap();
        assert_eq!(rendered_regions(copied.as_ref()), input);
    }

    #[test]
    fn add_rendered_regions_merges_successive_producers() {
        gst::init().unwrap();
        register();

        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::solid(Rect::from_xywh(0, 0, 10, 10), "a", 0)],
        );
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::solid(
                Rect::from_xywh(20, 20, 10, 10),
                "b",
                0,
            )],
        );

        let regions = rendered_regions(buffer.as_ref());
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].owner, "a");
        assert_eq!(regions[1].owner, "b");
    }

    #[test]
    fn seeding_makes_the_registry_treat_regions_as_occupied() {
        gst::init().unwrap();
        register();

        let rect = Rect::from_xywh(40, 40, 60, 30);
        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::solid(rect, "hair-spikes", 0)],
        );

        let mut registry = OccupiedRegionRegistry::new(200, 200);
        seed_registry_from_buffer(&mut registry, buffer.as_ref(), "objectdetectionoverlay2", 0);

        // The rendered area is now occupied, so a label cannot be reserved there.
        assert!(registry.is_occupied(RegionPriority::Label, rect));
        assert!(!registry.reserve_label(Rect::from_xywh(50, 50, 20, 10)));
        // Elsewhere is still free.
        assert!(registry.reserve_label(Rect::from_xywh(150, 150, 20, 10)));
    }

    #[test]
    fn sparse_regions_are_seeded_as_soft_regions() {
        gst::init().unwrap();
        register();

        let rect = Rect::from_xywh(40, 40, 60, 30);
        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::sparse(rect, "segmentationoverlay2", 0)],
        );

        let mut registry = OccupiedRegionRegistry::new(200, 200);
        seed_registry_from_buffer(&mut registry, buffer.as_ref(), "objectdetectionoverlay2", 0);

        // Unlike a Solid region, a Sparse one is soft: it does not block a
        // label (so the label may still be placed there when forced) ...
        assert!(!registry.is_occupied(RegionPriority::Label, rect));
        assert!(registry.reserve_label(Rect::from_xywh(50, 50, 20, 10)));

        assert!(registry.avoid_overlap_area(rect).unwrap() > 0);
    }

    #[test]
    fn publishes_solid_content_only() {
        gst::init().unwrap();
        register();

        let commands = vec![
            DrawCommand::Rectangle {
                x: 10.0,
                y: 20.0,
                width: 40.0,
                height: 30.0,
                rotation: 0.0,
                argb: 0,
                stroke_width: Some(BOX_STROKE_WIDTH),
            },
            DrawCommand::Text {
                x: 10.0,
                y: 20.0,
                text: "person".to_string(),
                argb: 0,
            },
            // A leader line: must NOT be published.
            DrawCommand::Line {
                x0: 0.0,
                y0: 0.0,
                x1: 9.0,
                y1: 9.0,
                argb: 0,
                width: 1.0,
                role: LineRole::Leader,
            },
        ];

        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &regions_for_commands(&commands, "objectdetectionoverlay2", 0),
        );

        let regions = rendered_regions(buffer.as_ref());
        // Rectangle + Text are published; the leader line is not.
        assert_eq!(regions.len(), 2);
        assert!(regions.iter().all(|r| r.owner == "objectdetectionoverlay2"));

        // The outlined rectangle is a soft Sparse; the text label is a
        // hard Solid.
        let box_region = regions
            .iter()
            .find(|r| r.rect == Rect::from_xywh(10, 20, 40, 30))
            .expect("box region published");
        assert_eq!(box_region.coverage, Coverage::Sparse);
        let text_region = regions
            .iter()
            .find(|r| r.rect != Rect::from_xywh(10, 20, 40, 30))
            .expect("text region published");
        assert_eq!(text_region.coverage, Coverage::Solid);
    }

    #[test]
    fn publishes_skeleton_bones_as_sparse() {
        gst::init().unwrap();
        register();

        let commands = vec![
            // A skeleton bone: published as a soft Sparse region.
            DrawCommand::Line {
                x0: 10.0,
                y0: 10.0,
                x1: 30.0,
                y1: 10.0,
                argb: 0,
                width: 2.0,
                role: LineRole::Skeleton,
            },
            // A leader line: not published.
            DrawCommand::Line {
                x0: 0.0,
                y0: 0.0,
                x1: 9.0,
                y1: 9.0,
                argb: 0,
                width: 1.0,
                role: LineRole::Leader,
            },
        ];

        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &regions_for_commands(&commands, "keypointsoverlay", 0),
        );

        let regions = rendered_regions(buffer.as_ref());
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].coverage, Coverage::Sparse);
    }

    #[test]
    fn marks_filled_boxes_as_solid() {
        gst::init().unwrap();
        register();

        let commands = vec![DrawCommand::Rectangle {
            x: 0.0,
            y: 0.0,
            width: 20.0,
            height: 20.0,
            rotation: 0.0,
            argb: 0,
            stroke_width: None,
        }];

        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &regions_for_commands(&commands, "objectdetectionoverlay2", 3),
        );

        let regions = rendered_regions(buffer.as_ref());
        assert_eq!(regions.len(), 1);
        // A filled box is opaque, so it is a hard Solid.
        assert_eq!(regions[0].coverage, Coverage::Solid);
        // All regions carry the element priority passed to publish_rendered_regions.
        assert_eq!(regions[0].priority, 3);
    }

    #[test]
    fn seeding_skips_the_consumers_own_regions() {
        gst::init().unwrap();
        register();

        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &[RenderedRegion::solid(
                Rect::from_xywh(10, 10, 40, 40),
                "objectdetectionoverlay2",
                0,
            )],
        );

        let mut registry = OccupiedRegionRegistry::new(200, 200);
        seed_registry_from_buffer(&mut registry, buffer.as_ref(), "objectdetectionoverlay2", 0);

        // Our own prior region must not block our placement.
        assert!(registry.is_empty());
    }

    #[test]
    fn seeding_ignores_lower_priority_regions_but_honors_higher() {
        gst::init().unwrap();
        register();

        let low = Rect::from_xywh(10, 10, 40, 40);
        let high = Rect::from_xywh(120, 120, 40, 40);
        let mut buffer = gst::Buffer::new();
        add_rendered_regions(
            buffer.make_mut(),
            &[
                RenderedRegion::solid(low, "label-overlay", 1),
                RenderedRegion::solid(high, "keypoint-overlay", 9),
            ],
        );

        // We place content at priority 5: we must respect the priority-9 region
        // (avoid it) but overdraw the priority-1 region (it is not seeded).
        let mut registry = OccupiedRegionRegistry::new(200, 200);
        seed_registry_from_buffer(&mut registry, buffer.as_ref(), "ours", 5);

        assert!(
            !registry.is_occupied(RegionPriority::Label, low),
            "lower-priority region should be overdrawn, not avoided"
        );
        assert!(
            registry.is_occupied(RegionPriority::Label, high),
            "higher-priority region must still be avoided"
        );
    }
}
