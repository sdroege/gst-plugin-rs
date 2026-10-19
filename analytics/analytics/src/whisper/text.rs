// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;
use gst_analytics::{AnalyticsRelationMeta, AnalyticsTextMtd, TensorListMeta, prelude::*};
use tokenizers::Tokenizer;

use super::{INFERENCE_CAT, TIMESTAMP_STEP_MSECONDS, TIMESTAMP_TOKEN_COUNT};

pub(super) type WindowTiming = (Option<gst::ClockTime>, Option<gst::ClockTime>);

pub(super) fn window_timing(
    buffer: &gst::BufferRef,
    input: &TensorListMeta,
    item: usize,
) -> WindowTiming {
    let Some(meta) = buffer.meta::<AnalyticsRelationMeta>() else {
        return (None, None);
    };

    for entry in input.provenance(item) {
        for &correlation in entry.correlation_ids {
            if let Some(origin) = meta.find_tensor_provenance(entry.key, correlation) {
                return origin.timestamp().unwrap_or_default();
            }
        }
    }

    (None, None)
}

pub(super) struct DecodedText {
    text: String,
    pts: Option<gst::ClockTime>,
    duration: Option<gst::ClockTime>,
}

impl DecodedText {
    pub(super) fn attach(self, bin: &gst::Bin, buffer: &mut gst::BufferRef) -> Result<(), String> {
        if self.text.is_empty() {
            return Ok(());
        }

        let buffer_pts = buffer.pts();
        let mut meta = AnalyticsRelationMeta::add(buffer);
        // Whisper decoding does not compute a confidence score.
        let text_id = meta
            .add_text_mtd(&self.text, 0.0)
            .map_err(|err| err.to_string())?
            .id();
        if self.pts.is_some() || self.duration.is_some() {
            meta.mtd_mut::<AnalyticsTextMtd>(text_id)
                .unwrap()
                .set_timestamp(self.pts, self.duration)
                .unwrap();
        }

        gst::debug!(
            INFERENCE_CAT,
            obj = bin,
            "Buffer PTS {}, TextMtd PTS {}, duration {}, recognized '{}'",
            buffer_pts.display(),
            self.pts.display(),
            self.duration.display(),
            self.text,
        );
        Ok(())
    }
}

pub(super) struct GeneratedTokens {
    pub(super) ids: Vec<i64>,
    pub(super) offsets: Vec<Option<gst::ClockTime>>,
}

pub(super) struct TextDecoder {
    tokenizer: Tokenizer,
}

impl TextDecoder {
    pub(super) fn new(tokenizer: Tokenizer) -> Self {
        Self { tokenizer }
    }

    pub(super) fn decode(
        &self,
        tokens: &GeneratedTokens,
        eot: i64,
        timestamp_begin: Option<i64>,
        window_timing: WindowTiming,
        decoded: &mut Vec<DecodedText>,
    ) -> Result<(), String> {
        let mut segment_tokens = Vec::new();
        let mut segment_start_offset = None;
        let mut aligned_start_offset = None;

        for (index, &id) in tokens.ids.iter().enumerate() {
            let token = u32::try_from(id)
                .ok()
                .filter(|&id| self.tokenizer.id_to_token(id).is_some())
                .ok_or_else(|| format!("Invalid Whisper token ID {id}"))?;

            let Some(offset) = timestamp_token_offset(id, timestamp_begin) else {
                if timestamp_begin.is_none() || id < eot {
                    // Accumulate non-timestamp tokens
                    segment_tokens.push(token);
                }
                if id < eot && aligned_start_offset.is_none() {
                    aligned_start_offset = tokens.offsets.get(index).copied().flatten();
                }
                continue;
            };

            if segment_tokens.is_empty() {
                segment_start_offset = Some(offset);
                continue;
            }

            let timing = segment_timing(
                window_timing,
                segment_start_offset.take(),
                Some(offset),
                aligned_start_offset.take(),
            );
            decoded.push(self.decode_text(&segment_tokens, timing)?);
            segment_tokens.clear();
        }

        // Emit any remaining text if timestamps are disabled or the segment has no closing timestamp.
        if !segment_tokens.is_empty() {
            let timing = if timestamp_begin.is_some() {
                segment_timing(
                    window_timing,
                    segment_start_offset,
                    None,
                    aligned_start_offset,
                )
            } else if aligned_start_offset.is_some() {
                segment_timing(window_timing, None, window_timing.1, aligned_start_offset)
            } else {
                window_timing
            };
            decoded.push(self.decode_text(&segment_tokens, timing)?);
        }

        Ok(())
    }

    fn decode_text(
        &self,
        ids: &[u32],
        (pts, duration): WindowTiming,
    ) -> Result<DecodedText, String> {
        let text = self
            .tokenizer
            .decode(ids, true)
            .map_err(|err| format!("Failed to decode Whisper tokens: {err}"))?;

        Ok(DecodedText {
            text,
            pts,
            duration,
        })
    }
}

fn timestamp_token_offset(id: i64, timestamp_begin: Option<i64>) -> Option<gst::ClockTime> {
    let tick = id.checked_sub(timestamp_begin?)?;
    if !(0..i64::from(TIMESTAMP_TOKEN_COUNT)).contains(&tick) {
        return None;
    }

    Some(gst::ClockTime::from_mseconds(
        tick as u64 * TIMESTAMP_STEP_MSECONDS,
    ))
}

fn segment_timing(
    (window_pts, window_duration): WindowTiming,
    start_offset: Option<gst::ClockTime>,
    end_offset: Option<gst::ClockTime>,
    aligned_start_offset: Option<gst::ClockTime>,
) -> WindowTiming {
    let clamp_to_window =
        |offset| window_duration.map_or(offset, |duration| std::cmp::min(offset, duration));
    let start_offset = clamp_to_window(start_offset.unwrap_or(gst::ClockTime::ZERO));
    let end_offset = end_offset.map(clamp_to_window);

    // Use the first aligned text token as the start when it falls within the segment.
    let start_offset = aligned_start_offset
        .filter(|&aligned| {
            aligned >= start_offset
                && end_offset
                    .or(window_duration)
                    .is_none_or(|end| aligned < end)
        })
        .unwrap_or(start_offset);

    let pts = window_pts.and_then(|pts| pts.checked_add(start_offset));
    let duration = end_offset
        .and_then(|end| end.checked_sub(start_offset))
        .filter(|&duration| duration > gst::ClockTime::ZERO);
    (pts, duration)
}
