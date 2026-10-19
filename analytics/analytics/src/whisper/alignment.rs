// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::mem::size_of;

use gst_analytics::{
    ModelInfoTensorDirection::Output, TensorDataType, TensorDimOrder, TensorListMeta,
};

use super::{
    INFERENCE_CAT, TIMESTAMP_STEP_MSECONDS,
    model_info::{
        HIDDEN_STATES_SEQUENCE_AXIS, ModelFile, Models, TOKEN_SEQUENCE_AXIS, TensorInfo,
        config_dim, read_config,
    },
    timing::{dtw, median_filter},
};

const CROSS_ATTENTION_HEAD_AXIS: usize = 1;
const CROSS_ATTENTION_TOKEN_AXIS: usize = 2;
const CROSS_ATTENTION_FRAME_AXIS: usize = 3;

pub(super) struct Alignment {
    layers: Vec<(TensorInfo, Vec<usize>)>,
    head_count: usize,
    filter_width: usize,
}

impl Alignment {
    pub fn load(dir: &str, decoder: &ModelFile, models: &Models) -> Result<Self, String> {
        let generation = read_config(dir, "generation_config.json")?;

        // alignment_heads lists the decoder cross-attention heads used for
        // token alignment as [layer_index, head_index] pairs.
        let heads: Vec<(usize, usize)> =
            serde_json::from_value(generation["alignment_heads"].clone())
                .map_err(|err| format!("Invalid Whisper alignment_heads: {err}"))?;
        if heads.is_empty() {
            return Err("Missing Whisper alignment heads".into());
        }
        let head_count = heads.len();

        let config = read_config(dir, "config.json")?;

        // An odd width centers the median filter on the current audio frame
        // with the same number of frames on either side. Default to 7 as in
        // OpenAI Whisper's find_alignment().
        let filter_width = match config.get("median_filter_width") {
            Some(value) => value
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .filter(|width| width % 2 == 1)
                .ok_or("Invalid Whisper median_filter_width")?,
            None => 7,
        };

        // Group heads by layer so each cross-attention tensor is mapped once.
        let mut by_layer = std::collections::BTreeMap::<_, Vec<_>>::new();
        for (layer, head) in heads {
            by_layer.entry(layer).or_default().push(head);
        }

        let mut layers = Vec::with_capacity(by_layer.len());
        for (layer, heads) in by_layer {
            let id = format!("whisper-decoder-out-cross-attention-weights.{layer}");
            let name = decoder
                .tensor_name_by_id(Output, &id)
                .ok_or_else(|| format!("Missing decoder output with tensor ID {id}"))?;
            let mut tensor =
                decoder.read_tensor_layout(&name, Output, TensorDataType::Float32, 4)?;

            if tensor.dims[CROSS_ATTENTION_HEAD_AXIS] == 0 {
                tensor.dims[CROSS_ATTENTION_HEAD_AXIS] =
                    config_dim(&config, "decoder_attention_heads")
                        .ok_or("Missing or invalid decoder_attention_heads in config.json")?;
            }

            let token_count = models.tokens.dims[TOKEN_SEQUENCE_AXIS];
            if tensor.dims[CROSS_ATTENTION_TOKEN_AXIS] == 0 {
                tensor.dims[CROSS_ATTENTION_TOKEN_AXIS] = token_count;
            }

            let frame_count = models.features.dims[HIDDEN_STATES_SEQUENCE_AXIS];
            if tensor.dims[CROSS_ATTENTION_FRAME_AXIS] == 0 {
                tensor.dims[CROSS_ATTENTION_FRAME_AXIS] = frame_count;
            }
            tensor.validate_resolved_dims(Output, &name)?;

            if tensor.dims[CROSS_ATTENTION_TOKEN_AXIS] != token_count
                || tensor.dims[CROSS_ATTENTION_FRAME_AXIS] != frame_count
                || heads
                    .iter()
                    .any(|&head| head >= tensor.dims[CROSS_ATTENTION_HEAD_AXIS])
            {
                return Err(format!(
                    "Invalid Whisper alignment tensor dimensions for {name}"
                ));
            }

            layers.push((tensor, heads));
        }

        Ok(Self {
            layers,
            head_count,
            filter_width,
        })
    }

    pub fn align(
        &self,
        result: &gst::BufferRef,
        models: &Models,
        rows: std::ops::Range<usize>,
        duration: gst::ClockTime,
    ) -> Result<Vec<Option<gst::ClockTime>>, String> {
        let step = gst::ClockTime::from_mseconds(TIMESTAMP_STEP_MSECONDS);
        let frames = duration
            .nseconds()
            .div_ceil(step.nseconds())
            .min(models.features.dims[HIDDEN_STATES_SEQUENCE_AXIS] as u64)
            as usize;

        if rows.is_empty() || frames == 0 {
            return Ok(vec![None; rows.len()]);
        }

        let output = result
            .iter_meta::<TensorListMeta>()
            .find(|meta| meta.group_id() == Some(models.decoder_group))
            .ok_or("Missing Whisper decoder output")?;

        let len = rows
            .len()
            .checked_mul(frames)
            .ok_or("Whisper alignment matrix is too large")?;

        let mut matrix = vec![0.0; len];
        let mut weights = Vec::with_capacity(len);
        gst::trace!(
            INFERENCE_CAT,
            "Aligning {} decoder positions across {frames} audio frames using {} attention heads",
            rows.len(),
            self.head_count
        );

        for (info, heads) in &self.layers {
            let tensor = output
                .typed_tensor(
                    0,
                    info.id,
                    TensorDataType::Float32,
                    TensorDimOrder::RowMajor,
                    &info.dims,
                )
                .ok_or_else(|| format!("Missing Whisper alignment tensor {}", info.id.as_str()))?;

            let map = tensor
                .data()
                .map_readable()
                .map_err(|err| err.to_string())?;

            let (values, remainder) = map.as_chunks::<{ size_of::<f32>() }>();
            let expected = info
                .dims
                .iter()
                .try_fold(1usize, |size, &dim| size.checked_mul(dim));
            if expected != Some(values.len()) || !remainder.is_empty() {
                return Err("Invalid Whisper alignment tensor size".into());
            }

            for &head in heads {
                weights.clear();
                for row in rows.clone() {
                    let start = (head * info.dims[CROSS_ATTENTION_TOKEN_AXIS] + row)
                        * info.dims[CROSS_ATTENTION_FRAME_AXIS];
                    weights.extend(
                        values[start..start + frames]
                            .iter()
                            .copied()
                            .map(f32::from_ne_bytes),
                    );
                }

                if weights.iter().any(|value| !value.is_finite()) {
                    return Err("Non-finite Whisper cross-attention weights".into());
                }

                normalize(&mut weights, frames, rows.len());
                median_filter(&mut weights, frames, self.filter_width);

                for (sum, &weight) in matrix.iter_mut().zip(&weights) {
                    *sum += weight;
                }
            }
        }

        for cost in &mut matrix {
            *cost = -(*cost / self.head_count as f32);
        }

        Ok(dtw(&matrix, frames, rows.len())
            .into_iter()
            .map(|frame| {
                Some(gst::ClockTime::from_nseconds(
                    frame as u64 * step.nseconds(),
                ))
            })
            .collect())
    }
}

fn normalize(weights: &mut [f32], frames: usize, tokens: usize) {
    for frame in 0..frames {
        let column = &mut weights[frame..];
        let mean = column.iter().step_by(frames).copied().sum::<f32>() / tokens as f32;
        let variance = column
            .iter()
            .step_by(frames)
            .map(|value| (value - mean).powi(2))
            .sum::<f32>()
            / tokens as f32;
        let std_dev = variance.sqrt();
        for value in column.iter_mut().step_by(frames) {
            *value = if std_dev > f32::EPSILON {
                (*value - mean) / std_dev
            } else {
                0.0
            };
        }
    }
}
