// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::{path::Path, sync::LazyLock};

use gst::{glib, glib::prelude::*};
use tokenizers::Tokenizer;

mod alignment;
mod inference;
mod kv_cache;
mod loop_inference;
mod model_info;
mod preproc;
mod prompter;
mod spectrogram;
mod text;
mod timing;

static INFERENCE_CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "whisperonnxinference",
        gst::DebugColorFlags::empty(),
        Some("Whisper inference"),
    )
});

const DEFAULT_LANGUAGE: &str = "en";
const DEFAULT_ENABLE_TIMESTAMPS: bool = true;
const MAX_CHUNK_DURATION_MS: u32 = 30_000;
const MAX_OVERLAP_DURATION_MS: u32 = (MAX_CHUNK_DURATION_MS - 1) / 2;

// The Whisper tokenizer defines timestamp tokens from 0 to 30 seconds in 20 ms steps
const TIMESTAMP_TOKEN_COUNT: u32 = 1501;
const TIMESTAMP_STEP_MSECONDS: u64 = 20;

fn load_tokenizer(dir: &str) -> Result<Tokenizer, String> {
    let path = Path::new(dir).join("tokenizer.json");
    Tokenizer::from_file(&path).map_err(|err| format!("Couldn't load {}: {err}", path.display()))
}

// Return the <|0.00|> token ID after checking the distance between the endpoint IDs
fn timestamp_token_begin(tokenizer: &Tokenizer) -> Option<u32> {
    let begin = tokenizer.token_to_id("<|0.00|>")?;
    let last = tokenizer.token_to_id("<|30.00|>")?;
    (last.checked_sub(begin) == Some(TIMESTAMP_TOKEN_COUNT - 1)).then_some(begin)
}

glib::wrapper! {
    pub struct WhisperTensorPreproc(ObjectSubclass<preproc::WhisperTensorPreproc>)
        @extends gst_base::BaseTransform, gst::Element, gst::Object;
}

glib::wrapper! {
    pub struct WhisperPrompter(ObjectSubclass<prompter::WhisperPrompter>)
        @extends gst_base::BaseTransform, gst::Element, gst::Object;
}

/**
 * SECTION:element-whisperonnxinference
 *
 * Transcribes raw audio using a Whisper ONNX encoder and an autoregressive
 * decoder. The bin passes the audio through and attaches recognized text to
 * the audio buffers as #GstAnalyticsTextMtd.
 *
 * Example Whisper ONNX models are available on Hugging Face.
 *
 * - [AMD Whisper Small for Ryzen AI NPU](https://huggingface.co/amd/whisper-small-onnx-npu)
 * - [ONNX Community Whisper Small](https://huggingface.co/onnx-community/whisper-small)
 * - [ONNX Community Whisper Small with token alignment outputs](https://huggingface.co/onnx-community/whisper-small_timestamped)
 *
 * Each ONNX model requires a companion file named by appending
 * `.modelinfo` to the model filename.
 *
 * The element looks for these files in the directory set by `tokenizer-dir`:
 *
 * - `tokenizer.json` is required to build the initial prompt and decode token IDs.
 * - `preprocessor_config.json` provides the number of Mel bins and frames when
 *   those encoder input dimensions are dynamic.
 * - `config.json` provides the hidden-state dimensions or vocabulary size when
 *   declared as dynamic. It also supplies settings for token alignment.
 * - `generation_config.json` provides the alignment heads when
 *   `enable-token-timestamps` is enabled.
 *
 * A dynamic decoder token axis uses 128 positions.
 *
 * Set `decoder-with-kv-cache-model-file` to reuse the decoder's KV cache.
 * The decoder models must use matching cache tensor IDs.
 * With some models, execution providers such as MIGraphX may recompile the
 * decoder when the cache length changes, reducing performance.
 *
 * Use `encoder-properties`, `decoder-properties` or `decoder-with-kv-cache-properties`
 * to override common ONNX session settings for a single stage. Each property
 * is a #GstStructure whose field names are ONNX session property names and
 * whose values are strings.
 *
 * With `enable-token-timestamps=true`, the element aligns text tokens to
 * the audio if the decoder exposes the outputs with tensor IDs
 * `whisper-decoder-out-cross-attention-weights.<layer>` selected by
 * `alignment_heads` in `generation_config.json`.
 *
 * The following pipeline transcribes an audio file and logs the recognized text.
 *
 * |[
 * GST_DEBUG=whisperonnxinference:5 gst-launch-1.0 \
 *     filesrc location=speech.wav ! decodebin ! audioconvert ! audioresample \
 *     ! whisperonnxinference encoder-model-file=encoder_model.onnx \
 *         decoder-model-file=decoder_model.onnx tokenizer-dir=processor \
 *     ! fakesink
 * ]|
 *
 * Since: plugins-rs-0.16.0
 */
glib::wrapper! {
    pub struct WhisperOnnxInference(ObjectSubclass<inference::WhisperOnnxInference>)
        @extends gst::Bin, gst::Element, gst::Object;
}

pub(super) fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    #[cfg(feature = "doc")]
    {
        use gst::prelude::*;
        inference::OptimizationLevel::static_type()
            .mark_as_plugin_api(gst::PluginAPIFlags::empty());
    }

    gst::Element::register(
        Some(plugin),
        "whisperonnxinference",
        gst::Rank::NONE,
        WhisperOnnxInference::static_type(),
    )
}
