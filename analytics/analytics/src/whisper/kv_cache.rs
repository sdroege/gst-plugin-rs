// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::collections::BTreeMap;

use gst::glib;
use gst_analytics::{
    ModelInfoTensorDirection::{self, Input, Output},
    Tensor, TensorDataType, TensorDimOrder, TensorListMeta,
};

use super::{
    loop_inference::Decoder,
    model_info::{
        HIDDEN_STATES_SEQUENCE_AXIS, LOGITS_SEQUENCE_AXIS, LOGITS_VOCAB_AXIS, ModelFile, Models,
        TOKEN_SEQUENCE_AXIS, TensorInfo,
    },
};

const CACHE_HEAD_AXIS: usize = 1;
const CACHE_SEQUENCE_AXIS: usize = 2;
const CACHE_HEAD_SIZE_AXIS: usize = 3;

glib::bitflags::bitflags! {
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    struct CacheSlots: u8 {
        const SELF_KEY = 1 << 0;
        const SELF_VALUE = 1 << 1;
        const CROSS_KEY = 1 << 2;
        const CROSS_VALUE = 1 << 3;
    }
}

struct CacheTensor {
    id: glib::Quark,
    dims: [usize; 4],
    self_attention: bool,
}

pub(super) struct CacheModel {
    pub group: glib::Quark,
    pub tokens: glib::Quark,
    pub logits: TensorInfo,
    inputs: gst::UniqueList,
    cache: Vec<CacheTensor>,
}

impl CacheModel {
    pub fn new(
        decoder: &ModelFile,
        cached: &ModelFile,
        models: &Models,
        logits: &TensorInfo,
    ) -> Result<Self, String> {
        if [models.encoder_group, models.decoder_group].contains(&cached.group_id) {
            return Err("Expected a distinct group ID for the cached decoder".into());
        }

        let tokens_id = models.tokens.id.as_str();
        let logits_id = logits.id.as_str();

        // The first decoder runs on the unpadded prompt to initialize the cache.
        let initial_tokens = require_layout(decoder, Input, tokens_id, TensorDataType::Int64, 2)?;
        let initial_logits =
            require_layout(decoder, Output, logits_id, TensorDataType::Float32, 3)?;
        if initial_tokens.dims[TOKEN_SEQUENCE_AXIS] != 0
            || initial_logits.dims[LOGITS_SEQUENCE_AXIS] != 0
        {
            return Err(
                "The first decoder must support a dynamic token axis when using a KV cache".into(),
            );
        }

        // The cached decoder takes one new token and returns one row of logits.
        let tokens = require_layout(cached, Input, tokens_id, TensorDataType::Int64, 2)?;
        let mut cached_logits =
            require_layout(cached, Output, logits_id, TensorDataType::Float32, 3)?;
        let vocab = logits.dims[LOGITS_VOCAB_AXIS];
        fixate_dims(&mut cached_logits, &[1, 1, vocab])?;

        if tokens.dims[TOKEN_SEQUENCE_AXIS] > 1 {
            return Err("The cached decoder must accept a single token".into());
        }

        let mut inputs = vec![tokens.caps];
        let mut cache = Vec::new();
        let mut layers = BTreeMap::<usize, CacheSlots>::new();
        // Match each cache input to the first decoder's output by tensor ID.
        for name in cached.tensor_names(Input) {
            let id = cached.tensor_id(&name)?;
            if id == tokens.id {
                continue;
            }

            let id_str = id.as_str();
            let (kind, layer) = id_str
                .split_once('.')
                .ok_or_else(|| format!("Unrecognized cached decoder input {name} ({id_str})"))?;

            let layer = layer
                .parse::<usize>()
                .map_err(|_| format!("Invalid layer in cache tensor ID {id_str}"))?;
            let (slot, self_attention) = match kind {
                "whisper-decoder-inout-self-attention-key" => (CacheSlots::SELF_KEY, true),
                "whisper-decoder-inout-self-attention-value" => (CacheSlots::SELF_VALUE, true),
                "whisper-decoder-inout-cross-attention-key" => (CacheSlots::CROSS_KEY, false),
                "whisper-decoder-inout-cross-attention-value" => (CacheSlots::CROSS_VALUE, false),
                _ => return Err(format!("Invalid cache tensor ID {id_str}")),
            };

            let layer_slots = layers.entry(layer).or_default();
            if layer_slots.contains(slot) {
                return Err(format!("Duplicate cached decoder input {id_str}"));
            }
            layer_slots.insert(slot);

            let mut input = cached.read_tensor_layout(&name, Input, TensorDataType::Float32, 4)?;
            let mut first =
                require_layout(decoder, Output, id.as_str(), TensorDataType::Float32, 4)?;
            // Self-attention grows with the token sequence. Cross-attention
            // reuses the initial K/V tensors at the encoder sequence length.
            let dims = [
                1,
                first.dims[CACHE_HEAD_AXIS],
                if self_attention {
                    0
                } else {
                    models.features.dims[HIDDEN_STATES_SEQUENCE_AXIS]
                },
                first.dims[CACHE_HEAD_SIZE_AXIS],
            ];

            fixate_dims(&mut first, &dims)?;
            fixate_dims(&mut input, &dims)?;

            // Each cached step produces new self-attention K/V for the next step.
            if self_attention {
                let mut next =
                    require_layout(cached, Output, id.as_str(), TensorDataType::Float32, 4)?;
                fixate_dims(&mut next, &dims)?;
            }

            inputs.push(input.caps);
            cache.push(CacheTensor {
                id,
                dims,
                self_attention,
            });
        }

        if layers.is_empty() || layers.values().any(|&slots| slots != CacheSlots::all()) {
            return Err(
                "Expected self- and cross-attention key/value inputs for each cache layer".into(),
            );
        }

        Ok(Self {
            group: cached.group_id,
            tokens: tokens.id,
            logits: cached_logits,
            inputs: gst::UniqueList::new(inputs),
            cache,
        })
    }

    pub fn update(
        &self,
        result: &gst::BufferRef,
        group: glib::Quark,
        prefix: usize,
        tensors: &mut Vec<Tensor>,
    ) -> Result<(), String> {
        let output = result
            .iter_meta::<TensorListMeta>()
            .find(|list| list.group_id() == Some(group) && list.num_items() == 1)
            .ok_or("Missing KV cache decoder output group")?;

        let initial = tensors.is_empty();
        for (index, spec) in self.cache.iter().enumerate() {
            if !initial && !spec.self_attention {
                continue;
            }

            let mut dims = spec.dims.map(|dim| if dim == 0 { usize::MAX } else { dim });
            if spec.self_attention {
                dims[CACHE_SEQUENCE_AXIS] = prefix;
                if !initial {
                    let previous_dims = tensors[index].dims();
                    dims[CACHE_HEAD_AXIS] = previous_dims[CACHE_HEAD_AXIS];
                    dims[CACHE_HEAD_SIZE_AXIS] = previous_dims[CACHE_HEAD_SIZE_AXIS];
                }
            }

            let tensor = output
                .typed_tensor(
                    0,
                    spec.id,
                    TensorDataType::Float32,
                    TensorDimOrder::RowMajor,
                    &dims,
                )
                .ok_or_else(|| {
                    format!(
                        "Missing or incompatible KV cache tensor {} for prefix length {prefix}",
                        spec.id.as_str()
                    )
                })?;

            if initial {
                tensors.push(tensor.to_owned());
            } else {
                tensors[index] = tensor.to_owned();
            }
        }
        Ok(())
    }
}

fn require_layout(
    model: &ModelFile,
    direction: ModelInfoTensorDirection,
    id: &str,
    data_type: TensorDataType,
    rank: usize,
) -> Result<TensorInfo, String> {
    let name = model.tensor_name_by_id(direction, id).ok_or_else(|| {
        format!(
            "Missing {direction:?} tensor {id} in group {}",
            model.group_id.as_str()
        )
    })?;
    model.read_tensor_layout(&name, direction, data_type, rank)
}

// A zero in the reference requires that axis to remain dynamic.
fn fixate_dims(tensor: &mut TensorInfo, reference: &[usize]) -> Result<(), String> {
    for (axis, (dim, &expected)) in tensor.dims.iter_mut().zip(reference).enumerate() {
        if *dim != 0 && *dim != expected {
            return Err(format!(
                "Incompatible dimensions for tensor {} at axis {axis}",
                tensor.id.as_str()
            ));
        }
        *dim = expected;
    }

    Ok(())
}

pub(super) struct CachedDecoder {
    pub model: CacheModel,
    decoder: Decoder,
}

impl CachedDecoder {
    pub fn new(bin: &gst::Bin, decoder: &gst::Element, model: CacheModel) -> Self {
        Self {
            model,
            decoder: Decoder::new(bin, decoder),
        }
    }

    pub fn forward_event(&self, event: &gst::Event) -> bool {
        match event.view() {
            gst::EventView::Caps(caps) => {
                let mut caps = caps.caps().to_owned();
                for structure in caps.make_mut().iter_mut() {
                    let mut groups = gst::Structure::new_empty("tensorgroups");
                    groups.set(self.model.group.as_str(), self.model.inputs.clone());
                    structure.set("tensors", groups);
                }
                self.decoder.send_event(gst::event::Caps::new(&caps))
            }
            gst::EventView::StreamStart(_)
            | gst::EventView::Segment(_)
            | gst::EventView::FlushStart(_)
            | gst::EventView::FlushStop(_)
            | gst::EventView::Eos(_) => self.decoder.send_event(event.clone()),
            _ => true,
        }
    }

    pub fn run(&self, bin: &gst::Bin, request: gst::Buffer) -> Result<gst::Buffer, gst::FlowError> {
        self.decoder.run(bin, request)
    }
}
