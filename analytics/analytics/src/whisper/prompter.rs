// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use byte_slice_cast::AsByteSlice;
use gst::{glib, subclass::prelude::*};
use gst_analytics::{Tensor, TensorDataType, TensorDimOrder, TensorListMeta, TensorProvenance};
use gst_base::{prelude::*, subclass::prelude::*};
use tokenizers::Tokenizer;

use super::{
    DEFAULT_ENABLE_TIMESTAMPS, DEFAULT_LANGUAGE, load_tokenizer,
    model_info::{ModelFile, Models, TOKEN_SEQUENCE_AXIS},
    timestamp_token_begin,
};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "whisperprompter",
        gst::DebugColorFlags::empty(),
        Some("Whisper prompt preparation"),
    )
});

struct Settings {
    encoder_model_info: Option<String>,
    decoder_model_info: Option<String>,
    tokenizer_dir: Option<String>,
    language: Option<String>,
    enable_timestamps: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            encoder_model_info: None,
            decoder_model_info: None,
            tokenizer_dir: None,
            language: None,
            enable_timestamps: DEFAULT_ENABLE_TIMESTAMPS,
        }
    }
}

struct State {
    models: Models,
    prompt: Tensor,
}

impl State {
    fn load(settings: &Settings) -> Result<Self, String> {
        let encoder = ModelFile::load(
            settings
                .encoder_model_info
                .as_deref()
                .ok_or("Missing encoder-model-info")?,
        )?;

        let decoder = ModelFile::load(
            settings
                .decoder_model_info
                .as_deref()
                .ok_or("Missing decoder-model-info")?,
        )?;

        let dir = settings
            .tokenizer_dir
            .as_deref()
            .ok_or("Missing tokenizer-dir")?;
        let models = Models::new(&encoder, &decoder, dir)?;

        let tokenizer = load_tokenizer(dir)?;
        let language = settings.language.as_deref().unwrap_or(DEFAULT_LANGUAGE);
        let parameters = prepare_prompt(
            models.tokens.dims[TOKEN_SEQUENCE_AXIS],
            &tokenizer,
            language,
            settings.enable_timestamps,
        )?;

        let prompt = token_tensor(models.tokens.id, &parameters.tokens);

        Ok(Self { models, prompt })
    }
}

pub(super) struct PromptParameters {
    pub tokens: Vec<i64>,
    pub prefix: usize,
    pub eot: i64,
    pub timestamp_begin: Option<i64>,
}

pub(super) fn prepare_prompt(
    capacity: usize,
    tokenizer: &Tokenizer,
    language: &str,
    enable_timestamps: bool,
) -> Result<PromptParameters, String> {
    let token_id = |token: &str| {
        tokenizer
            .token_to_id(token)
            .map(i64::from)
            .ok_or_else(|| format!("Missing Whisper token {token}"))
    };

    if !(2..=3).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(format!("Invalid Whisper language code '{language}'"));
    }
    let language_token = format!("<|{language}|>");
    let mut prefix = vec![
        "<|startoftranscript|>",
        language_token.as_str(),
        "<|transcribe|>",
    ];

    if !enable_timestamps {
        prefix.push("<|notimestamps|>");
    }

    if capacity <= prefix.len() {
        return Err("Token tensor has no room beyond the initial prefix".into());
    }

    if capacity > isize::MAX as usize / size_of::<i64>() {
        return Err("Token tensor size overflow".into());
    }
    let eot = token_id("<|endoftext|>")?;
    let mut tokens = vec![eot; capacity];
    for (dst, token) in tokens.iter_mut().zip(&prefix) {
        *dst = token_id(token)?;
    }

    let timestamp_begin = timestamp_token_begin(tokenizer).map(i64::from);
    if enable_timestamps && timestamp_begin.is_none() {
        return Err("Missing Whisper timestamp tokens".into());
    }

    Ok(PromptParameters {
        tokens,
        prefix: prefix.len(),
        eot,
        timestamp_begin,
    })
}

pub(super) fn token_tensor(id: glib::Quark, tokens: &[i64]) -> Tensor {
    Tensor::new_simple(
        id,
        TensorDataType::Int64,
        gst::Buffer::from_slice(tokens.as_byte_slice().to_vec()),
        TensorDimOrder::RowMajor,
        &[1, tokens.len()],
    )
}

#[derive(Default)]
pub struct WhisperPrompter {
    settings: Mutex<Settings>,
    configured_state: OnceLock<Arc<State>>,
    state: Mutex<Option<Arc<State>>>,
}

impl WhisperPrompter {
    pub(super) fn configure(&self, models: Models, prompt: Tensor) {
        assert!(
            self.configured_state
                .set(Arc::new(State { models, prompt }))
                .is_ok()
        );
    }
}

#[glib::object_subclass]
impl ObjectSubclass for WhisperPrompter {
    const NAME: &'static str = "GstWhisperPrompter";
    type Type = super::WhisperPrompter;
    type ParentType = gst_base::BaseTransform;
}

impl ObjectImpl for WhisperPrompter {
    fn constructed(&self) {
        self.parent_constructed();
        self.obj().set_prefer_passthrough(false);
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("encoder-model-info")
                    .blurb("Path to the encoder .modelinfo file")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("decoder-model-info")
                    .blurb("Path to the decoder .modelinfo file")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("tokenizer-dir")
                    .blurb("Directory containing a Hugging Face tokenizer.json")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("language")
                    .blurb("Whisper language code for transcription")
                    .default_value(DEFAULT_LANGUAGE)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("enable-timestamps")
                    .blurb("Generate Whisper timestamp tokens for speech segment boundaries")
                    .default_value(DEFAULT_ENABLE_TIMESTAMPS)
                    .mutable_ready()
                    .build(),
            ]
        });
        &PROPERTIES
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = self.settings.lock().unwrap();
        match pspec.name() {
            "enable-timestamps" => {
                settings.enable_timestamps = value.get().expect("type checked upstream");
            }
            "encoder-model-info" => {
                settings.encoder_model_info = value.get().expect("type checked upstream");
            }
            "decoder-model-info" => {
                settings.decoder_model_info = value.get().expect("type checked upstream");
            }
            "tokenizer-dir" => {
                settings.tokenizer_dir = value.get().expect("type checked upstream");
            }
            "language" => {
                settings.language = value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "enable-timestamps" => settings.enable_timestamps.to_value(),
            "encoder-model-info" => settings.encoder_model_info.to_value(),
            "decoder-model-info" => settings.decoder_model_info.to_value(),
            "tokenizer-dir" => settings.tokenizer_dir.to_value(),
            "language" => settings
                .language
                .as_deref()
                .unwrap_or(DEFAULT_LANGUAGE)
                .to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for WhisperPrompter {}

impl ElementImpl for WhisperPrompter {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Whisper Prompter",
                "Filter/Audio",
                "Adds an initial token tensor to Whisper encoder output",
                "Seungha Yang <seungha@centricular.com>",
            )
        });
        Some(&METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::new_any();
            vec![
                gst::PadTemplate::new(
                    "sink",
                    gst::PadDirection::Sink,
                    gst::PadPresence::Always,
                    &caps,
                )
                .unwrap(),
                gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &caps,
                )
                .unwrap(),
            ]
        });
        &TEMPLATES
    }
}

impl BaseTransformImpl for WhisperPrompter {
    const MODE: gst_base::subclass::BaseTransformMode =
        gst_base::subclass::BaseTransformMode::AlwaysInPlace;
    const PASSTHROUGH_ON_SAME_CAPS: bool = false;
    const TRANSFORM_IP_ON_PASSTHROUGH: bool = false;

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let state = if let Some(state) = self.configured_state.get() {
            state.clone()
        } else {
            Arc::new(
                State::load(&self.settings.lock().unwrap())
                    .map_err(|err| gst::error_msg!(gst::ResourceError::Settings, ["{err}"]))?,
            )
        };
        *self.state.lock().unwrap() = Some(state);
        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        *self.state.lock().unwrap() = None;
        Ok(())
    }

    fn transform_caps(
        &self,
        direction: gst::PadDirection,
        caps: &gst::Caps,
        filter: Option<&gst::Caps>,
    ) -> Option<gst::Caps> {
        let mut caps = caps.copy();
        if let Some(state) = self.state.lock().unwrap().as_ref() {
            let models = &state.models;
            let (from, to, tensors) = match direction {
                gst::PadDirection::Sink => (
                    models.encoder_group,
                    models.decoder_group,
                    gst::UniqueList::new([
                        models.features.caps.clone(),
                        models.tokens.caps.clone(),
                    ]),
                ),
                gst::PadDirection::Src => (
                    models.decoder_group,
                    models.encoder_group,
                    gst::UniqueList::new([models.encoder_caps.clone()]),
                ),
                _ => unreachable!(),
            };

            for structure in caps.make_mut().iter_mut() {
                let mut groups = structure
                    .get::<gst::Structure>("tensors")
                    .unwrap_or_else(|_| gst::Structure::new_empty("tensorgroups"));
                groups.remove_field(from.as_str());
                groups.set(to.as_str(), tensors.clone());
                structure.set("tensors", groups);
            }
        }

        if let Some(filter) = filter {
            caps = filter.intersect_with_mode(&caps, gst::CapsIntersectMode::First);
        }

        Some(caps)
    }

    fn set_caps(&self, incaps: &gst::Caps, outcaps: &gst::Caps) -> Result<(), gst::LoggableError> {
        let state = self.state.lock().unwrap();
        let state = state
            .as_ref()
            .ok_or_else(|| gst::loggable_error!(CAT, "Model info not loaded"))?;

        let models = &state.models;
        if !has_tensor_caps(incaps, models.encoder_group, &models.encoder_caps) {
            return Err(gst::loggable_error!(
                CAT,
                "Missing encoder output tensor caps"
            ));
        }

        if !has_tensor_caps(outcaps, models.decoder_group, &models.features.caps)
            || !has_tensor_caps(outcaps, models.decoder_group, &models.tokens.caps)
        {
            return Err(gst::loggable_error!(
                CAT,
                "Missing decoder input tensor caps"
            ));
        }

        Ok(())
    }

    fn transform_ip(
        &self,
        buffer: &mut gst::BufferRef,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let state = self.state.lock().unwrap();
        let state = state.as_ref().ok_or(gst::FlowError::NotNegotiated)?;

        prepare_inputs(buffer, state).map_err(|err| {
            gst::element_error!(self.obj(), gst::StreamError::Failed, ["{err}"]);
            gst::FlowError::Error
        })?;

        Ok(gst::FlowSuccess::Ok)
    }
}

fn has_tensor_caps(caps: &gst::CapsRef, group: glib::Quark, expected: &gst::CapsRef) -> bool {
    caps.structure(0)
        .and_then(|s| s.get::<gst::Structure>("tensors").ok())
        .and_then(|groups| groups.get::<gst::UniqueList>(group.as_str()).ok())
        .is_some_and(|tensors| {
            tensors.as_slice().iter().any(|tensor| {
                tensor
                    .get::<gst::Caps>()
                    .is_ok_and(|caps| caps.is_subset(expected))
            })
        })
}

fn prepare_inputs(buffer: &mut gst::BufferRef, state: &State) -> Result<(), String> {
    let models = &state.models;
    let Some(input) = buffer
        .find_meta_mut::<TensorListMeta, _>(|meta| meta.group_id() == Some(models.encoder_group))
    else {
        return Ok(());
    };

    // Usually one item, but a DISCONT buffer can carry a drained window as an extra item.
    let mut items = Vec::with_capacity(input.num_items());
    for item in 0..input.num_items() {
        let features = input
            .typed_tensor(
                item,
                models.features.id,
                TensorDataType::Float32,
                TensorDimOrder::RowMajor,
                &models.features.dims,
            )
            .ok_or_else(|| format!("Invalid encoder output tensor in item {item}"))?;

        let provenance: Vec<_> = input
            .provenance(item)
            .map(|entry| (entry.key, entry.correlation_ids.to_vec()))
            .collect();

        items.push((features.to_owned(), provenance));
    }

    // The decoder input will carry the copied features and provenance.
    input.remove().unwrap();

    let mut output = TensorListMeta::add(buffer, models.decoder_group);
    for (features, provenance) in items {
        let provenance: Vec<_> = provenance
            .iter()
            .map(|(key, ids)| TensorProvenance {
                key: *key,
                correlation_ids: ids,
            })
            .collect();

        output
            .append_item_full([features, state.prompt.clone()].into(), &provenance)
            .map_err(|err| err.to_string())?;
    }

    Ok(())
}
