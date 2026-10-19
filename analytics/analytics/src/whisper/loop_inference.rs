// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// The loop wraps the ONNX decoder in a bin. For each tensor list item on an
// audio buffer, it sends the encoder features and the current token sequence
// to the decoder. The loop receives its output on a private pad, picks the
// next token from the logits at the last filled position and feeds it back in.
// This repeats until the decoder selects EOT or the token tensor is full.
//
// The loop converts the generated tokens into text metadata on the original
// audio buffer and removes the internal decoder group from its metadata and caps.

use std::sync::{Arc, Mutex};

use gst::{prelude::*, subclass::prelude::*};
use gst_analytics::{Tensor, TensorDataType, TensorDimOrder, TensorListMeta};

use super::{
    INFERENCE_CAT, TIMESTAMP_STEP_MSECONDS, TIMESTAMP_TOKEN_COUNT,
    alignment::Alignment,
    inference::WhisperOnnxInference,
    kv_cache::{CacheModel, CachedDecoder},
    model_info::{
        LOGITS_SEQUENCE_AXIS, LOGITS_VOCAB_AXIS, Models, TOKEN_SEQUENCE_AXIS, TensorInfo,
    },
    prompter::{PromptParameters, token_tensor},
    text::{GeneratedTokens, TextDecoder, window_timing},
};

pub(super) struct Config {
    pub models: Models,
    pub logits: TensorInfo,
    pub prompt: PromptParameters,
    pub timestamps: bool,
    pub alignment: Option<Alignment>,
    pub text_decoder: TextDecoder,
}

impl Config {
    fn transform_caps(&self, caps: &gst::CapsRef) -> gst::Caps {
        let mut caps = caps.copy();
        for structure in caps.make_mut().iter_mut() {
            let Ok(mut groups) = structure.get::<gst::Structure>("tensors") else {
                continue;
            };
            groups.remove_field(self.models.decoder_group.as_str());
            if groups.n_fields() == 0 {
                structure.remove_field("tensors");
            } else {
                structure.set("tensors", groups);
            }
        }
        caps
    }
}

pub(super) fn create(
    owner: &super::WhisperOnnxInference,
    decoder: &gst::Element,
    config: Config,
    cached: Option<(gst::Element, CacheModel)>,
) -> Result<gst::Bin, String> {
    if config.logits.dims[LOGITS_SEQUENCE_AXIS] != config.models.tokens.dims[TOKEN_SEQUENCE_AXIS] {
        return Err("Decoder logits sequence dimension does not match the token input".into());
    }

    let bin = gst::Bin::with_name("loop");
    let decoder = Decoder::new(&bin, decoder);
    let cached_dec = cached.map(|(decoder, model)| CachedDecoder::new(&bin, &decoder, model));
    let state = Arc::new(LoopState {
        config,
        decoder,
        cached_dec,
    });

    let owner = owner.downgrade();

    let sink = gst::Pad::builder(gst::PadDirection::Sink)
        .name("sink")
        .query_function({
            let state = state.clone();
            move |pad, parent, query| match query.view_mut() {
                gst::QueryViewMut::Caps(_) | gst::QueryViewMut::AcceptCaps(_) => {
                    state.decoder.sink.query(query)
                }
                _ => gst::Pad::query_default(pad, parent, query),
            }
        })
        .event_function({
            let owner = owner.clone();
            let state = state.clone();
            move |_, parent, event| {
                let Some(owner) = owner.upgrade() else {
                    return false;
                };
                WhisperOnnxInference::catch_panic_pad_function(
                    Some(owner.upcast_ref()),
                    || false,
                    |_| {
                        let bin = parent.unwrap().downcast_ref::<gst::Bin>().unwrap();
                        state.sink_event(bin, event)
                    },
                )
            }
        })
        .chain_function({
            let owner = owner.clone();
            let state = state.clone();
            move |_, parent, buffer| {
                let Some(owner) = owner.upgrade() else {
                    return Err(gst::FlowError::Flushing);
                };
                WhisperOnnxInference::catch_panic_pad_function(
                    Some(owner.upcast_ref()),
                    || Err(gst::FlowError::Error),
                    |_| {
                        let bin = parent.unwrap().downcast_ref::<gst::Bin>().unwrap();
                        state.chain(bin, buffer)
                    },
                )
            }
        })
        .build();

    let src = gst::Pad::builder(gst::PadDirection::Src)
        .name("src")
        .event_function(|_, parent, event| {
            let bin = parent.unwrap().downcast_ref::<gst::Bin>().unwrap();
            bin.static_pad("sink").unwrap().push_event(event)
        })
        .query_function({
            let owner = owner.clone();
            let state = state.clone();
            move |pad, parent, query| {
                let Some(owner) = owner.upgrade() else {
                    return false;
                };
                WhisperOnnxInference::catch_panic_pad_function(
                    Some(owner.upcast_ref()),
                    || false,
                    |_| {
                        let bin = parent.unwrap().downcast_ref::<gst::Bin>().unwrap();
                        let sink = bin.static_pad("sink").unwrap();

                        match query.view_mut() {
                            gst::QueryViewMut::Caps(q) => {
                                let caps = sink.peer_query_caps(None);
                                let mut caps = state.config.transform_caps(&caps);
                                if let Some(filter) = q.filter() {
                                    caps = filter
                                        .intersect_with_mode(&caps, gst::CapsIntersectMode::First);
                                }
                                q.set_result(&caps);
                                true
                            }
                            gst::QueryViewMut::AcceptCaps(q) => {
                                let caps = sink.peer_query_caps(None);
                                q.set_result(
                                    state.config.transform_caps(&caps).can_intersect(q.caps()),
                                );
                                true
                            }
                            gst::QueryViewMut::Scheduling(_) => {
                                gst::Pad::query_default(pad, parent, query)
                            }
                            _ => sink.peer_query(query),
                        }
                    },
                )
            }
        })
        .build();

    bin.add_pad(&sink).unwrap();
    bin.add_pad(&src).unwrap();
    Ok(bin)
}

struct LoopState {
    config: Config,
    decoder: Decoder,
    cached_dec: Option<CachedDecoder>,
}

impl LoopState {
    fn sink_event(&self, bin: &gst::Bin, event: gst::Event) -> bool {
        let mut accepted = true;
        if matches!(
            event.view(),
            gst::EventView::Caps(_)
                | gst::EventView::StreamStart(_)
                | gst::EventView::Segment(_)
                | gst::EventView::FlushStart(_)
                | gst::EventView::FlushStop(_)
                | gst::EventView::Eos(_)
        ) {
            accepted = self.decoder.send_event(event.clone());
            if let Some(cached_dec) = &self.cached_dec {
                accepted &= cached_dec.forward_event(&event);
            }
        }

        let event = if let gst::EventView::Caps(caps) = event.view() {
            gst::event::Caps::new(&self.config.transform_caps(caps.caps()))
        } else {
            event
        };

        let forwarded = bin.static_pad("src").unwrap().push_event(event);
        accepted && forwarded
    }

    fn chain(
        &self,
        bin: &gst::Bin,
        mut buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let config = &self.config;

        let src = bin.static_pad("src").unwrap();
        let group = config.models.decoder_group;
        let Some(input) =
            buffer.find_meta::<TensorListMeta, _>(|meta| meta.group_id() == Some(group))
        else {
            gst::log!(
                INFERENCE_CAT,
                obj = bin,
                "Passing through buffer without TensorListMeta for decoder group {}",
                group.as_str()
            );
            return src.push(buffer);
        };

        let prompt = &config.prompt;
        let timestamp_begin = prompt.timestamp_begin.filter(|_| config.timestamps);
        let mut decoded = Vec::new();
        for item in 0..input.num_items() {
            let timing = window_timing(&buffer, &input, item);
            let tokens = self.decode_item(bin, &input, item, prompt, timing.1)?;
            config
                .text_decoder
                .decode(&tokens, prompt.eot, timestamp_begin, timing, &mut decoded)
                .map_err(|err| stream_error(bin, err))?;
        }

        let carrier = buffer.make_mut();
        if let Some(input) =
            carrier.find_meta_mut::<TensorListMeta, _>(|meta| meta.group_id() == Some(group))
        {
            input.remove().unwrap();
        }

        for text in decoded {
            text.attach(bin, carrier)
                .map_err(|err| stream_error(bin, err))?;
        }

        src.push(buffer)
    }

    fn decode_item(
        &self,
        bin: &gst::Bin,
        input: &TensorListMeta,
        item: usize,
        parameters: &PromptParameters,
        duration: Option<gst::ClockTime>,
    ) -> Result<GeneratedTokens, gst::FlowError> {
        let config = &self.config;
        let group = config.models.decoder_group;

        let features = input
            .typed_tensor(
                item,
                config.models.features.id,
                TensorDataType::Float32,
                TensorDimOrder::RowMajor,
                &config.models.features.dims,
            )
            .ok_or_else(|| stream_error(bin, "Missing Whisper encoder tensor"))?;

        let mut tokens = parameters.tokens.clone();
        let capacity = tokens.len();
        let mut prefix = parameters.prefix;
        let mut cache = Vec::new();
        let final_result = loop {
            if prefix == capacity && (config.alignment.is_none() || self.cached_dec.is_some()) {
                break None;
            }

            let (result, result_group, logits, sequence, row) = match &self.cached_dec {
                Some(cached_dec) if !cache.is_empty() => {
                    let mut tensors = Vec::with_capacity(cache.len() + 1);
                    tensors.push(token_tensor(
                        cached_dec.model.tokens,
                        &tokens[prefix - 1..prefix],
                    ));
                    tensors.extend(cache.iter().cloned());
                    let request = decoder_request(cached_dec.model.group, tensors);
                    let result = cached_dec.run(bin, request)?;

                    (
                        result,
                        cached_dec.model.group,
                        &cached_dec.model.logits,
                        1,
                        0,
                    )
                }
                _ => {
                    let input_tokens = if self.cached_dec.is_some() {
                        &tokens[..prefix]
                    } else {
                        &tokens
                    };
                    let result = self.run_decoder(bin, features, input_tokens)?;
                    (
                        result,
                        group,
                        &config.logits,
                        input_tokens.len(),
                        prefix - 1,
                    )
                }
            };

            if prefix == capacity {
                break Some(result);
            }

            let next = select_token(
                config,
                &result,
                result_group,
                (logits, sequence, row),
                &tokens[..prefix],
                parameters,
            )
            .map_err(|err| stream_error(bin, err))?;
            if next == parameters.eot {
                break Some(result);
            }

            if let Some(cached_dec) = &self.cached_dec
                && prefix + 1 < capacity
            {
                cached_dec
                    .model
                    .update(&result, result_group, prefix, &mut cache)
                    .map_err(|err| stream_error(bin, err))?;
            }
            tokens[prefix] = next;
            prefix += 1;
        };

        let ids = &tokens[parameters.prefix..prefix];
        let mut offsets = Vec::new();
        if let Some(alignment) = &config.alignment
            && ids.iter().any(|&token| token < parameters.eot)
        {
            // Include the last prompt position as an anchor before the generated tokens.
            let start = parameters.prefix - 1;
            let duration = duration
                .ok_or_else(|| stream_error(bin, "Missing Whisper audio window duration"))?;
            // DTW needs attention for the whole sequence, including the last
            // generated token. Collect it in one pass through the first decoder.
            let result = if self.cached_dec.is_some() {
                self.run_decoder(bin, features, &tokens)?
            } else {
                final_result.unwrap()
            };
            offsets = alignment
                .align(&result, &config.models, start..prefix, duration)
                .map_err(|err| stream_error(bin, err))?;

            // Drop the offset for the last prompt token so offsets match the generated tokens.
            offsets.remove(0);

            gst::debug!(
                INFERENCE_CAT,
                obj = bin,
                "Aligned {} Whisper text tokens",
                ids.iter()
                    .zip(&offsets)
                    .filter(|&(&id, offset)| id < parameters.eot && offset.is_some())
                    .count()
            );
        }

        tokens.truncate(prefix);
        tokens.drain(..parameters.prefix);

        Ok(GeneratedTokens {
            ids: tokens,
            offsets,
        })
    }

    fn run_decoder(
        &self,
        bin: &gst::Bin,
        features: &gst_analytics::TensorRef,
        tokens: &[i64],
    ) -> Result<gst::Buffer, gst::FlowError> {
        let request = decoder_request(
            self.config.models.decoder_group,
            vec![
                features.to_owned(),
                token_tensor(self.config.models.tokens.id, tokens),
            ],
        );
        self.decoder.run(bin, request)
    }
}

pub(super) struct Decoder {
    sink: gst::Pad,
    // Unparented pad that receives buffers pushed by the decoder.
    _result_sink: gst::Pad,
    result: Arc<Mutex<Option<gst::Buffer>>>,
}

impl Decoder {
    pub fn new(bin: &gst::Bin, decoder: &gst::Element) -> Self {
        bin.add(decoder).unwrap();

        let result = Arc::new(Mutex::new(None));
        let result_sink = gst::Pad::builder(gst::PadDirection::Sink)
            .chain_function({
                let result = result.clone();
                move |_, _, buffer| {
                    let mut result = result.lock().unwrap();
                    if result.is_some() {
                        return Err(gst::FlowError::Error);
                    }
                    *result = Some(buffer);
                    Ok(gst::FlowSuccess::Ok)
                }
            })
            .build();
        decoder
            .static_pad("src")
            .unwrap()
            .link(&result_sink)
            .unwrap();
        result_sink.set_active(true).unwrap();

        Self {
            sink: decoder.static_pad("sink").unwrap(),
            _result_sink: result_sink,
            result,
        }
    }

    pub fn send_event(&self, event: gst::Event) -> bool {
        self.sink.send_event(event)
    }

    pub fn run(&self, bin: &gst::Bin, request: gst::Buffer) -> Result<gst::Buffer, gst::FlowError> {
        let flow = self.sink.chain(request);
        let result = self.result.lock().unwrap().take();
        flow?;
        result.ok_or_else(|| stream_error(bin, "Decoder returned no result"))
    }
}

fn decoder_request(group: gst::glib::Quark, tensors: Vec<Tensor>) -> gst::Buffer {
    let mut request = gst::Buffer::new();
    TensorListMeta::add(request.get_mut().unwrap(), group)
        .append_item(tensors.into())
        .unwrap();
    request
}

fn stream_error(bin: &gst::Bin, err: impl std::fmt::Display) -> gst::FlowError {
    gst::element_error!(bin, gst::StreamError::Failed, ["{err}"]);
    gst::FlowError::Error
}

fn select_token(
    config: &Config,
    buffer: &gst::BufferRef,
    group: gst::glib::Quark,
    (logits, sequence, row): (&TensorInfo, usize, usize),
    tokens: &[i64],
    parameters: &PromptParameters,
) -> Result<i64, &'static str> {
    let meta = buffer
        .iter_meta::<TensorListMeta>()
        .find(|meta| meta.group_id() == Some(group) && meta.num_items() == 1)
        .ok_or("Missing decoder result item")?;

    let vocab = logits.dims[LOGITS_VOCAB_AXIS];
    let tensor = meta
        .typed_tensor(
            0,
            logits.id,
            TensorDataType::Float32,
            TensorDimOrder::RowMajor,
            &[1, sequence, vocab],
        )
        .ok_or("Missing decoder logits")?;

    let map = tensor
        .data()
        .map_readable()
        .map_err(|_| "Couldn't map decoder logits")?;

    let (values, _) = map.as_chunks::<{ size_of::<f32>() }>();
    let row = values
        .chunks_exact(vocab)
        .nth(row)
        .ok_or("Invalid logits tensor size")?;

    if config.timestamps {
        let begin = parameters.timestamp_begin.unwrap();
        return select_timestamped_token(row, &tokens[parameters.prefix..], parameters.eot, begin)
            .ok_or("No finite decoder logits after applying timestamp rules");
    }

    let best = if let Some(begin) = parameters.timestamp_begin {
        let end = begin + i64::from(TIMESTAMP_TOKEN_COUNT);
        argmax(logits_in_range(row, 0..begin).chain(logits_in_range(row, end..vocab as i64)))
    } else {
        argmax(logits_in_range(row, 0..vocab as i64))
    };

    best.map(|(id, _)| id).ok_or("No finite decoder logits")
}

fn logits_in_range(
    row: &[[u8; size_of::<f32>()]],
    ids: std::ops::Range<i64>,
) -> impl Iterator<Item = (i64, f32)> + '_ {
    let values = &row[ids.start as usize..ids.end as usize];
    ids.zip(values.iter().copied().map(f32::from_ne_bytes))
        .filter(|(_, logit)| logit.is_finite())
}

fn argmax(logits: impl Iterator<Item = (i64, f32)>) -> Option<(i64, f32)> {
    logits.reduce(|best, candidate| {
        if candidate.1 > best.1 {
            candidate
        } else {
            best
        }
    })
}

fn select_timestamped_token(
    row: &[[u8; size_of::<f32>()]],
    generated: &[i64],
    eot: i64,
    begin: i64,
) -> Option<i64> {
    let end = begin + i64::from(TIMESTAMP_TOKEN_COUNT);
    let is_timestamp = |id| (begin..end).contains(&id);
    let last_is_timestamp = generated.last().copied().is_some_and(is_timestamp);
    let previous_is_timestamp = generated.len() < 2 || is_timestamp(generated[generated.len() - 2]);

    // A timestamp after text closes the segment. The next token can start a
    // new segment at the same time or end generation.
    let closed_segment = last_is_timestamp && !previous_is_timestamp;
    let text_start = if closed_segment { eot } else { 0 };
    let text = if generated.is_empty() {
        None
    } else {
        argmax(logits_in_range(row, text_start..eot + 1))
    };

    let timestamps = if generated.is_empty() {
        // Match Whisper's default maximum initial timestamp of one second.
        begin..begin + (1000 / TIMESTAMP_STEP_MSECONDS) as i64 + 1
    } else if last_is_timestamp && previous_is_timestamp {
        // The segment has just started. Require text before its end timestamp.
        begin..begin
    } else {
        let mut minimum = begin;
        for &id in generated.iter().rev() {
            if is_timestamp(id) {
                minimum = if closed_segment { id } else { id + 1 };
                break;
            }
        }
        minimum..end
    };

    match (text, argmax(logits_in_range(row, timestamps.clone()))) {
        // Both candidate groups have valid tokens, so compare their prob
        (Some((text_id, text_logit)), Some((timestamp_id, timestamp_logit))) => {
            // The softmax denominator cancels when comparing the timestamp
            // probability mass to the strongest text or EOT candidate.
            let peak = f64::from(timestamp_logit);
            let mass: f64 = logits_in_range(row, timestamps)
                .map(|(_, logit)| (f64::from(logit) - peak).exp())
                .sum();

            Some(if peak + mass.ln() > f64::from(text_logit) {
                timestamp_id
            } else {
                text_id
            })
        }
        // Only one candidate group has a valid token, so take its best candidate
        (Some((id, _)), None) | (None, Some((id, _))) => Some(id),
        // No valid tokens in either group
        (None, None) => None,
    }
}
