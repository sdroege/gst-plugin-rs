// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! Reading region ids out of segmentation mask pixels.
//!
//! `GstAnalyticsSegmentationMtd` masks are GRAY8, or GRAY16 in either byte
//! order so a mask can carry more than 255 region ids.

/// How a mask stores one region id per pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaskDepth {
    Gray8,
    Gray16Le,
    Gray16Be,
}

impl MaskDepth {
    /// The depth of a mask in `format`, or `None` for a format the segmentation
    /// meta does not allow.
    pub(crate) fn from_format(format: gst_video::VideoFormat) -> Option<Self> {
        match format {
            gst_video::VideoFormat::Gray8 => Some(Self::Gray8),
            gst_video::VideoFormat::Gray16Le => Some(Self::Gray16Le),
            gst_video::VideoFormat::Gray16Be => Some(Self::Gray16Be),
            _ => None,
        }
    }

    /// Bytes each pixel takes in a mask row.
    pub(crate) fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Gray8 => 1,
            Self::Gray16Le | Self::Gray16Be => 2,
        }
    }

    /// The region id of pixel `x` in `row`.
    pub(crate) fn value(self, row: &[u8], x: usize) -> usize {
        match self {
            Self::Gray8 => row[x] as usize,
            Self::Gray16Le => u16::from_le_bytes([row[2 * x], row[2 * x + 1]]) as usize,
            Self::Gray16Be => u16::from_be_bytes([row[2 * x], row[2 * x + 1]]) as usize,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_segmentation_mask_formats_are_accepted() {
        use gst_video::VideoFormat;

        assert_eq!(
            MaskDepth::from_format(VideoFormat::Gray8),
            Some(MaskDepth::Gray8)
        );
        assert_eq!(
            MaskDepth::from_format(VideoFormat::Gray16Le),
            Some(MaskDepth::Gray16Le)
        );
        assert_eq!(
            MaskDepth::from_format(VideoFormat::Gray16Be),
            Some(MaskDepth::Gray16Be)
        );
        assert_eq!(MaskDepth::from_format(VideoFormat::Bgra), None);
    }

    #[test]
    fn values_are_read_in_the_mask_byte_order() {
        // Pixel 1 is region 300 (0x012c) in each depth.
        assert_eq!(MaskDepth::Gray8.value(&[7, 44], 1), 44);
        assert_eq!(MaskDepth::Gray16Le.value(&[7, 0, 0x2c, 0x01], 1), 300);
        assert_eq!(MaskDepth::Gray16Be.value(&[0, 7, 0x01, 0x2c], 1), 300);
    }
}
