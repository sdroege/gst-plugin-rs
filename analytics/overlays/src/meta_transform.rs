// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
//
// Coordinate-aware registration for rendered regions, so its rects survive resolution
// and geometry changes between coordinating elements: a `videoscale`, an aspect-ratio
// change with letterbox borders, or a crop.
//
// Modeled on `GstVideoRegionOfInterestMeta`'s transform, handling the same
// transform types:
//   * matrix (`gst-video-matrix`): the full affine map covering scale, crop and
//     letterbox border offsets;
//     rects are clipped to the output frame (dropped if fully outside);
//   * scale (`gst-video-scale`): the simpler in/out-ratio map some scalers use,
//     which never clips;
//   * copy (`gst-copy`): a plain buffer copy; rects are carried verbatim.

use gst::BufferRef;
use gst::meta::{CustomMeta, MetaTransformCopy};
use gst_video::VideoRectangle;
use gst_video::video_meta::{VideoMetaTransformMatrix, VideoMetaTransformScale};

use crate::geometry::Rect;

/// Ratio between a scaler's input and output frame dimensions, from the scale
/// meta transform's in/out `VideoInfo`.
#[derive(Clone, Copy)]
pub(crate) struct ScaleRatio {
    in_w: i32,
    in_h: i32,
    out_w: i32,
    out_h: i32,
}

impl ScaleRatio {
    fn from_transform(scale: &VideoMetaTransformScale) -> Self {
        Self {
            in_w: scale.in_info().width() as i32,
            in_h: scale.in_info().height() as i32,
            out_w: scale.out_info().width() as i32,
            out_h: scale.out_info().height() as i32,
        }
    }

    /// Rescale `rect` from the input to the output coordinate space. A pure scale
    /// never moves a rect outside the frame, so this never drops one.
    pub(crate) fn scale_rect(&self, rect: Rect) -> Rect {
        // i64 math to avoid overflow; guard against a zero input dimension.
        let sx = |v: i32| ((v as i64 * self.out_w as i64) / self.in_w.max(1) as i64) as i32;
        let sy = |v: i32| ((v as i64 * self.out_h as i64) / self.in_h.max(1) as i64) as i32;
        // Scale each edge, rather than the origin plus the width/height because
        // origin plus size truncates twice and can be a pixel short. One division per
        // edge is exact.
        Rect {
            left: sx(rect.left),
            top: sy(rect.top),
            right: sx(rect.right),
            bottom: sy(rect.bottom),
        }
    }
}

/// Map `rect` through the video matrix transform (scale + crop + border offset),
/// clipping it to the output frame. Returns `None` if it clips away entirely.
fn matrix_map_rect(matrix: &VideoMetaTransformMatrix, rect: Rect) -> Option<Rect> {
    let area = VideoRectangle::new(rect.left, rect.top, rect.width(), rect.height());
    matrix
        .rectangle_clipped(&area)
        .map(|area| Rect::from_xywh(area.x, area.y, area.w, area.h))
}

/// Register a custom meta whose pixel rects follow the frame's coordinate space
/// across scale/crop/border transforms.
///
/// `transform` builds the destination meta. It receives a `map`
/// function to run each source rect through: it returns the rect in the output
/// space, or `None` if the rect fell entirely outside the new frame (that region
/// should be dropped). `map` is the identity on a plain copy. The transform is
/// not called for unknown transform types. Idempotent.
pub(crate) fn register_rect_transform<F>(name: &str, tags: &[&str], transform: F)
where
    F: Fn(&CustomMeta, &mut BufferRef, &dyn Fn(Rect) -> Option<Rect>) -> bool
        + Send
        + Sync
        + 'static,
{
    if CustomMeta::is_registered(name) {
        return;
    }

    CustomMeta::register_with_transform(name, tags, move |dest, meta, _src, kind| {
        if let Some(matrix) = kind.get::<VideoMetaTransformMatrix>() {
            transform(meta, dest, &|rect| matrix_map_rect(matrix, rect))
        } else if let Some(scale) = kind.get::<VideoMetaTransformScale>() {
            let ratio = ScaleRatio::from_transform(scale);
            transform(meta, dest, &|rect| Some(ratio.scale_rect(rect)))
        } else if kind.is::<MetaTransformCopy>() {
            transform(meta, dest, &Some)
        } else {
            // Unknown transform: not handled.
            false
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_rect_doubles_on_2x_upscale() {
        let ratio = ScaleRatio {
            in_w: 100,
            in_h: 100,
            out_w: 200,
            out_h: 200,
        };
        assert_eq!(
            ratio.scale_rect(Rect::from_xywh(10, 20, 30, 40)),
            Rect::from_xywh(20, 40, 60, 80)
        );
    }

    #[test]
    fn scale_rect_scales_edges_rather_than_extent() {
        // 3 -> 2 downscale. The right edge at 3 maps exactly onto 2, but
        // scaling the origin and the width separately truncates twice:
        // sx(1) + sx(2) == 0 + 1 == 1, a pixel short.
        let ratio = ScaleRatio {
            in_w: 3,
            in_h: 3,
            out_w: 2,
            out_h: 2,
        };

        let scaled = ratio.scale_rect(Rect {
            left: 1,
            top: 1,
            right: 3,
            bottom: 3,
        });

        assert_eq!(scaled.right, 2, "right edge must map to 2, not 1");
        assert_eq!(scaled.bottom, 2, "bottom edge must map to 2, not 1");
        assert_eq!(scaled.left, 0);
        assert_eq!(scaled.top, 0);
    }

    #[test]
    fn scale_rect_handles_anisotropic_and_zero_input() {
        // Different x/y ratios.
        let ratio = ScaleRatio {
            in_w: 100,
            in_h: 50,
            out_w: 50,
            out_h: 200,
        };
        assert_eq!(
            ratio.scale_rect(Rect::from_xywh(20, 10, 40, 10)),
            Rect::from_xywh(10, 40, 20, 40)
        );

        // A zero input dimension must not divide by zero.
        let degenerate = ScaleRatio {
            in_w: 0,
            in_h: 0,
            out_w: 100,
            out_h: 100,
        };
        let _ = degenerate.scale_rect(Rect::from_xywh(1, 1, 1, 1));
    }
}
