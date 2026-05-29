// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
//

use gst::glib;
use gst_analytics::{
    AnalyticsClassificationMtd, AnalyticsMetaRefExt, AnalyticsRelationMeta,
    AnalyticsSegmentationMtd, RelTypes,
};

use gst_video::prelude::VideoFrameExt;

use super::mask_value::MaskDepth;

use std::sync::Arc;

/// Owner tag this element publishes.
pub(crate) const OVERLAY_OWNER: &str = "segmentationoverlay2";

pub(crate) const DEFAULT_HINT_MAXIMUM_SEGMENT_TYPE: u32 = 10;
const MASK_ALPHA: u8 = 0x80;

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) hint_maximum_segment_type: u32,
    pub(crate) selected_types: Option<String>,
    /// Cross-element priority (see [`crate::coordination`]).
    pub(crate) priority: i32,
    pub(crate) expire_overlay: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hint_maximum_segment_type: DEFAULT_HINT_MAXIMUM_SEGMENT_TYPE,
            selected_types: None,
            priority: crate::coordination::DEFAULT_PRIORITY,
            expire_overlay: crate::lifecycle::DEFAULT_EXPIRE_OVERLAY,
        }
    }
}

/// Per-segment colors indexed directly by mask values 0..=255.
struct SegmentColorTable([Option<u32>; 256]);

impl Default for SegmentColorTable {
    fn default() -> Self {
        Self([None; 256])
    }
}

impl SegmentColorTable {
    fn clear(&mut self) {
        self.0 = [None; 256];
    }
}

#[derive(Default)]
pub(crate) struct State {
    /// Cache of computed segment colors.
    segment_colors: SegmentColorTable,
    composition: Option<gst_video::VideoOverlayComposition>,
    last_update_running_time: Option<gst::ClockTime>,
    selected_types_source: Option<String>,
    selected_type_quarks: Option<Vec<glib::Quark>>,
    mask_filter_cache: Option<MaskFilterCache>,
}

impl State {
    pub(crate) fn reset(&mut self) {
        self.segment_colors.clear();
        self.composition = None;
        self.last_update_running_time = None;
        self.mask_filter_cache = None;
    }

    pub(crate) fn clear_segment_colors(&mut self) {
        self.segment_colors.clear();
    }

    pub(crate) fn selected_type_quarks(&self) -> Option<Vec<glib::Quark>> {
        self.selected_type_quarks.clone()
    }

    pub(crate) fn composition(&self) -> Option<gst_video::VideoOverlayComposition> {
        self.composition.clone()
    }

    pub(crate) fn set_composition(
        &mut self,
        composition: Option<gst_video::VideoOverlayComposition>,
    ) {
        self.composition = composition;
    }

    pub(crate) fn last_update_running_time(&self) -> Option<gst::ClockTime> {
        self.last_update_running_time
    }

    pub(crate) fn set_last_update_running_time(
        &mut self,
        last_update_running_time: Option<gst::ClockTime>,
    ) {
        self.last_update_running_time = last_update_running_time;
    }
}

struct MaskFilterCache {
    selected_types: Option<Vec<glib::Quark>>,
    cls_quarks: Vec<glib::Quark>,
    filter: Arc<[bool]>,
}

fn hue_to_rgb(mut hue: f64) -> u32 {
    hue %= 360.0;
    if hue < 0.0 {
        hue += 360.0;
    }
    let x = ((1.0 - ((hue / 60.0) % 2.0 - 1.0).abs()) * 255.0).round() as u32;

    if (0.0..60.0).contains(&hue) {
        (255 << 16) | (x << 8)
    } else if (60.0..120.0).contains(&hue) {
        (x << 16) | (255 << 8)
    } else if (120.0..180.0).contains(&hue) {
        (255 << 8) | x
    } else if (180.0..240.0).contains(&hue) {
        (x << 8) | 255
    } else if (240.0..300.0).contains(&hue) {
        (x << 16) | 255
    } else {
        (255 << 16) | x
    }
}

/// Color depends only on the segment value for stability across frames.
fn generate_segment_color(segment_value: usize, hint_maximum_segment_type: u32) -> u32 {
    let hint = hint_maximum_segment_type.max(1) as f64;
    let seed = 360.0 / hint;
    let hue = (seed + segment_value as f64 * 137.507_764_050_037_85) % 360.0;
    hue_to_rgb(hue)
}

pub(crate) fn color_for_segment(
    state: &mut State,
    segment_value: usize,
    hint_maximum_segment_type: u32,
) -> Option<u32> {
    if segment_value == 0 {
        return None;
    }

    // Values above 255 are not cached.
    let Some(slot) = state.segment_colors.0.get_mut(segment_value) else {
        return Some(generate_segment_color(
            segment_value,
            hint_maximum_segment_type,
        ));
    };
    if slot.is_none() {
        *slot = Some(generate_segment_color(
            segment_value,
            hint_maximum_segment_type,
        ));
    }
    *slot
}

fn selected_type_quarks(selected_types: Option<&str>) -> Option<Vec<glib::Quark>> {
    let selected = selected_types?;
    let quarks: Vec<_> = selected
        .split(';')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(glib::Quark::from_str)
        .collect();
    if quarks.is_empty() {
        None
    } else {
        Some(quarks)
    }
}

pub(crate) fn related_classification<'a>(
    meta: &'a gst::MetaRef<'a, AnalyticsRelationMeta>,
    seg_mtd: &gst_analytics::AnalyticsMtdRef<'a, AnalyticsSegmentationMtd>,
) -> Option<gst_analytics::AnalyticsMtdRef<'a, AnalyticsClassificationMtd>> {
    meta.iter_direct_related::<AnalyticsClassificationMtd>(seg_mtd.id(), RelTypes::N_TO_N)
        .next()
        .or_else(|| {
            meta.iter_direct_related::<AnalyticsClassificationMtd>(
                seg_mtd.id(),
                RelTypes::RELATE_TO,
            )
            .next()
        })
}

fn build_mask_filter(
    cls_mtd: Option<&gst_analytics::AnalyticsMtdRef<'_, AnalyticsClassificationMtd>>,
    selected_types: Option<&[glib::Quark]>,
) -> Option<Vec<bool>> {
    let selected_types = selected_types?;
    let cls_mtd = cls_mtd?;

    let mut filter = vec![false; cls_mtd.len()];
    for (index, allowed) in filter.iter_mut().enumerate() {
        *allowed = selected_types.contains(&cls_mtd.quark(index));
    }
    Some(filter)
}

pub(crate) fn update_selected_type_cache(state: &mut State, selected_types: Option<&str>) {
    let selected_types_owned = selected_types.map(str::to_owned);
    if state.selected_types_source == selected_types_owned {
        return;
    }

    state.selected_types_source = selected_types_owned;
    state.selected_type_quarks = selected_type_quarks(selected_types);
    state.mask_filter_cache = None;
}

pub(crate) fn cached_mask_filter(
    state: &mut State,
    cls_mtd: Option<&gst_analytics::AnalyticsMtdRef<'_, AnalyticsClassificationMtd>>,
    selected_types: Option<&[glib::Quark]>,
) -> Option<Arc<[bool]>> {
    let selected_types = selected_types?;
    let cls_mtd = cls_mtd?;

    let cls_quarks: Vec<_> = (0..cls_mtd.len())
        .map(|index| cls_mtd.quark(index))
        .collect();

    if let Some(cache) = state.mask_filter_cache.as_ref()
        && cache.selected_types.as_deref() == Some(selected_types)
        && cache.cls_quarks == cls_quarks
    {
        return Some(cache.filter.clone());
    }

    let filter_vec = build_mask_filter(Some(cls_mtd), Some(selected_types))?;
    let filter = Arc::<[bool]>::from(filter_vec);
    state.mask_filter_cache = Some(MaskFilterCache {
        selected_types: Some(selected_types.to_vec()),
        cls_quarks,
        filter: filter.clone(),
    });

    Some(filter)
}

fn write_premultiplied_bgra(pixel: &mut [u8], rgb: u32, alpha: u8) {
    let r = ((rgb >> 16) & 0xFF) as u16;
    let g = ((rgb >> 8) & 0xFF) as u16;
    let b = (rgb & 0xFF) as u16;
    let a = alpha as u16;

    let r_p = ((r * a + 127) / 255) as u8;
    let g_p = ((g * a + 127) / 255) as u8;
    let b_p = ((b * a + 127) / 255) as u8;

    pixel[0] = b_p;
    pixel[1] = g_p;
    pixel[2] = r_p;
    pixel[3] = alpha;
}

pub(crate) fn render_mask_canvas(
    mask: gst::Buffer,
    canvas_w: u32,
    canvas_h: u32,
    mask_filter: Option<&[bool]>,
    mut color_for_segment: impl FnMut(usize) -> Option<u32>,
) -> Result<Option<gst::Buffer>, gst::FlowError> {
    if canvas_w == 0 || canvas_h == 0 {
        return Ok(None);
    }

    // A mask that cannot be read is upstream's malformed metadata: skip that
    // segment. Failing to allocate or map our own canvas is an error.
    let Some(mask_meta) = mask.meta::<gst_video::VideoMeta>() else {
        return Ok(None);
    };

    let Ok(mask_info) =
        gst_video::VideoInfo::builder(mask_meta.format(), mask_meta.width(), mask_meta.height())
            .build()
    else {
        return Ok(None);
    };
    let Some(depth) = MaskDepth::from_format(mask_meta.format()) else {
        return Ok(None);
    };
    let mask_size = mask.size();
    let mask_offset = mask_meta.offset()[0];
    let Ok(mask_frame) = gst_video::VideoFrame::from_buffer_readable(mask, &mask_info) else {
        return Ok(None);
    };
    let Ok(mask_data) = mask_frame.plane_data(0) else {
        return Ok(None);
    };
    let mask_stride = mask_frame.plane_stride()[0].unsigned_abs() as usize;
    let mask_w = mask_frame.width() as usize;
    let row_bytes = mask_w * depth.bytes_per_pixel();
    if mask_stride < row_bytes {
        return Ok(None);
    }
    let mask_h = mask_frame.height() as usize;
    if mask_w == 0 || mask_h == 0 {
        return Ok(None);
    }
    let Some(last_row_ends) = mask_stride
        .checked_mul(mask_h - 1)
        .and_then(|v| v.checked_add(mask_offset))
        .and_then(|v| v.checked_add(row_bytes))
    else {
        return Ok(None);
    };
    if last_row_ends > mask_size {
        return Ok(None);
    }

    let mut canvas = gst::Buffer::with_size((canvas_w as usize) * (canvas_h as usize) * 4)
        .map_err(|_| gst::FlowError::Error)?;
    gst_video::VideoMeta::add(
        canvas.get_mut().unwrap(),
        gst_video::VideoFrameFlags::empty(),
        gst_video::VideoFormat::Bgra,
        canvas_w,
        canvas_h,
    )
    .map_err(|_| gst::FlowError::Error)?;

    let canvas_info =
        gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgra, canvas_w, canvas_h)
            .build()
            .map_err(|_| gst::FlowError::Error)?;
    let mut canvas_frame =
        gst_video::VideoFrameRef::from_buffer_ref_writable(canvas.make_mut(), &canvas_info)
            .map_err(|_| gst::FlowError::Error)?;
    let canvas_stride = canvas_frame.plane_stride()[0].unsigned_abs() as usize;
    let canvas_data = canvas_frame
        .plane_data_mut(0)
        .map_err(|_| gst::FlowError::Error)?;

    let canvas_w = canvas_w as usize;
    let canvas_h = canvas_h as usize;
    for y in 0..canvas_h {
        let src_y = (y * mask_h) / canvas_h;
        let src_row =
            &mask_data[src_y * mask_stride..src_y * mask_stride + mask_w * depth.bytes_per_pixel()];
        let dst_row = &mut canvas_data[y * canvas_stride..y * canvas_stride + canvas_w * 4];

        // Nearest-neighbor source column `floor(x * mask_w / canvas_w)` computed
        // incrementally via an accumulator, avoiding an integer divide per output
        // pixel.
        let mut src_x = 0usize;
        let mut acc = 0usize;
        for dst_px in dst_row.as_chunks_mut::<4>().0 {
            let value = depth.value(src_row, src_x);
            let allowed = mask_filter
                .map(|filter| value < filter.len() && filter[value])
                .unwrap_or(true);

            if value != 0 && allowed {
                if let Some(rgb) = color_for_segment(value) {
                    write_premultiplied_bgra(dst_px, rgb, MASK_ALPHA);
                } else {
                    dst_px.copy_from_slice(&[0, 0, 0, 0]);
                }
            } else {
                dst_px.copy_from_slice(&[0, 0, 0, 0]);
            }

            acc += mask_w;
            while acc >= canvas_w {
                src_x += 1;
                acc -= canvas_w;
            }
        }
    }

    drop(canvas_frame);

    Ok(Some(canvas))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hue_to_rgb_produces_distinct_primary_colors() {
        assert_eq!(hue_to_rgb(0.0), 0x00FF_0000);
        assert_eq!(hue_to_rgb(120.0), 0x0000_FF00);
        assert_eq!(hue_to_rgb(240.0), 0x0000_00FF);
    }

    #[test]
    fn selected_type_parser_ignores_empty_tokens() {
        let parsed = selected_type_quarks(Some(" person ; ;car;"));
        let parsed = parsed.unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], glib::Quark::from_str("person"));
        assert_eq!(parsed[1], glib::Quark::from_str("car"));
    }

    #[test]
    fn existing_segment_color_persists_after_hint_change() {
        let mut state = State::default();

        let first = color_for_segment(&mut state, 5, 10).unwrap();
        let _new_color_after_change = color_for_segment(&mut state, 11, 100).unwrap();
        let second = color_for_segment(&mut state, 5, 100).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn update_selected_type_cache_invalidates_mask_filter_cache_on_change() {
        let mut state = State {
            mask_filter_cache: Some(MaskFilterCache {
                selected_types: Some(vec![glib::Quark::from_str("person")]),
                cls_quarks: vec![glib::Quark::from_str("person")],
                filter: Arc::<[bool]>::from(vec![true]),
            }),
            ..Default::default()
        };

        update_selected_type_cache(&mut state, Some("car"));

        assert!(state.mask_filter_cache.is_none());
        assert_eq!(
            state.selected_type_quarks,
            Some(vec![glib::Quark::from_str("car")])
        );
    }

    fn make_gray8_mask_with_stride(
        width: u32,
        height: u32,
        stride: i32,
        values: Vec<u8>,
    ) -> gst::Buffer {
        let mut mask = gst::Buffer::from_mut_slice(values);
        gst_video::VideoMeta::add_full(
            mask.get_mut().unwrap(),
            gst_video::VideoFrameFlags::empty(),
            gst_video::VideoFormat::Gray8,
            width,
            height,
            &[0],
            &[stride],
        )
        .unwrap();
        mask
    }

    fn canvas_alpha(canvas: &gst::Buffer) -> Vec<u8> {
        let map = canvas.map_readable().unwrap();
        map.as_chunks::<4>().0.iter().map(|px| px[3]).collect()
    }

    #[test]
    fn render_mask_canvas_skips_zero_stride_mask() {
        gst::init().unwrap();

        let mask = make_gray8_mask_with_stride(2, 2, 0, vec![1, 1, 1, 1]);
        let canvas = render_mask_canvas(mask, 2, 2, None, |_| Some(0x00FF_0000)).unwrap();

        assert!(canvas.is_none());
    }

    #[test]
    fn render_mask_canvas_skips_mask_with_stride_past_buffer_end() {
        gst::init().unwrap();

        // Row 1 would start at byte 8 of a 4-byte buffer.
        let mask = make_gray8_mask_with_stride(2, 2, 8, vec![1, 1, 1, 1]);
        let canvas = render_mask_canvas(mask, 2, 2, None, |_| Some(0x00FF_0000)).unwrap();

        assert!(canvas.is_none());
    }

    #[test]
    fn render_mask_canvas_ignores_labels_past_mask_filter_end() {
        gst::init().unwrap();

        // Label 5 has no entry in a two-entry filter.
        let mask = make_gray8_mask_with_stride(2, 1, 2, vec![1, 5]);
        let canvas = render_mask_canvas(mask, 2, 1, Some(&[false, true]), |_| Some(0x00FF_0000))
            .unwrap()
            .unwrap();

        assert_eq!(canvas_alpha(&canvas), vec![MASK_ALPHA, 0]);
    }
}
