// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::sync::{LazyLock, Mutex};

use gst::{glib, prelude::*, subclass::prelude::*};
use gst_analytics::{ModelInfoTensorDirection::Output, TensorDataType};

use super::{
    DEFAULT_ENABLE_TIMESTAMPS, DEFAULT_LANGUAGE, MAX_CHUNK_DURATION_MS, MAX_OVERLAP_DURATION_MS,
    TIMESTAMP_TOKEN_COUNT,
    alignment::Alignment,
    kv_cache::CacheModel,
    load_tokenizer, loop_inference,
    model_info::{
        LOGITS_SEQUENCE_AXIS, LOGITS_VOCAB_AXIS, ModelFile, Models, TOKEN_SEQUENCE_AXIS,
        config_dim, read_config,
    },
    prompter::{prepare_prompt, token_tensor},
    text::TextDecoder,
};

// To proxy onnx element's "optimization-level" property
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "GstWhisperOnnxInferenceOptimizationLevel")]
pub(super) enum OptimizationLevel {
    #[enum_value(name = "Disable all optimizations", nick = "disable-all")]
    DisableAll,
    #[enum_value(name = "Enable basic optimizations", nick = "enable-basic")]
    EnableBasic,
    #[default]
    #[enum_value(name = "Enable extended optimizations", nick = "enable-extended")]
    EnableExtended,
    #[enum_value(name = "Enable all optimizations", nick = "enable-all")]
    EnableAll,
}

const DEFAULT_USE_DEVICE_TENSORS: bool = true;

enum DeviceOutput {
    All,
    KvCache,
}

#[derive(Clone)]
struct Settings {
    encoder_model_file: Option<String>,
    decoder_model_file: Option<String>,
    decoder_with_kv_cache_model_file: Option<String>,
    encoder_props: Option<gst::Structure>,
    decoder_props: Option<gst::Structure>,
    decoder_with_kv_cache_props: Option<gst::Structure>,
    tokenizer_dir: Option<String>,
    chunk_duration_ms: u32,
    overlap_duration_ms: u32,
    language: Option<String>,
    enable_timestamps: bool,
    enable_token_timestamps: bool,
    use_device_tensors: bool,
    device: Option<String>,
    execution_provider: Option<String>,
    model_cache_dir: Option<String>,
    optimization_level: OptimizationLevel,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            encoder_model_file: None,
            decoder_model_file: None,
            decoder_with_kv_cache_model_file: None,
            encoder_props: None,
            decoder_props: None,
            decoder_with_kv_cache_props: None,
            tokenizer_dir: None,
            chunk_duration_ms: 0,
            overlap_duration_ms: 0,
            language: None,
            enable_timestamps: DEFAULT_ENABLE_TIMESTAMPS,
            enable_token_timestamps: false,
            use_device_tensors: DEFAULT_USE_DEVICE_TENSORS,
            device: None,
            execution_provider: None,
            model_cache_dir: None,
            optimization_level: OptimizationLevel::default(),
        }
    }
}

impl Settings {
    fn make_inference(
        &self,
        name: &str,
        model_file: &str,
        device_output: DeviceOutput,
        props: Option<&gst::Structure>,
    ) -> Result<gst::Element, String> {
        let inference = gst::ElementFactory::make("onnxtensorinference")
            .name(name)
            .property("model-file", model_file)
            .build()
            .map_err(|err| err.to_string())?;

        let level = self.optimization_level.to_value();
        let (_, level) = glib::EnumValue::from_value(&level).unwrap();

        for (property, value) in [
            ("execution-provider", self.execution_provider.as_deref()),
            ("optimization-level", Some(level.nick())),
        ] {
            if let Some(value) = value {
                let pspec = inference
                    .find_property(property)
                    .ok_or_else(|| format!("onnxtensorinference has no {property} property"))?;
                let value = glib::Value::deserialize_with_pspec(value, &pspec)
                    .map_err(|_| format!("Invalid {property} value '{value}'"))?;
                inference.set_property_from_value(property, &value);
            }
        }

        for (property, value) in [
            ("device", self.device.as_deref()),
            ("model-cache-dir", self.model_cache_dir.as_deref()),
        ] {
            if let Some(value) = value {
                inference.set_property(property, value);
            }
        }

        if self.use_device_tensors && inference.has_property("output-tensors-on-device") {
            let mode = match device_output {
                DeviceOutput::All => "enabled",
                DeviceOutput::KvCache => "signal",
            };
            inference.set_property_from_str("output-tensors-on-device", mode);

            if matches!(device_output, DeviceOutput::KvCache) {
                inference.connect("output-tensor-on-device", false, |values| {
                    let id = values[1].get::<&str>().expect("type checked upstream");
                    Some(id.starts_with("whisper-decoder-inout-").to_value())
                });
            }
        }

        if let Some(props) = props {
            let session_type = inference.type_().parent();

            for (property, value) in props.iter() {
                let property = property.as_str();

                let Some(pspec) = inference.find_property(property).filter(|pspec| {
                    property != "model-file"
                        && Some(pspec.owner_type()) == session_type
                        && pspec.flags().contains(glib::ParamFlags::WRITABLE)
                        && !pspec.flags().contains(glib::ParamFlags::CONSTRUCT_ONLY)
                }) else {
                    return Err(format!(
                        "{name}: unsupported ONNX session property '{property}'"
                    ));
                };

                let value = value.get::<&str>().map_err(|_| {
                    format!("{name}: ONNX session property '{property}' must be a string")
                })?;

                let value = if pspec.value_type() == String::static_type() {
                    value.to_value()
                } else {
                    glib::Value::deserialize_with_pspec(value, &pspec)
                        .map_err(|_| format!("{name}: invalid value '{value}' for '{property}'"))?
                };

                inference.set_property_from_value(property, &value);
            }
        }

        Ok(inference)
    }
}

pub struct WhisperOnnxInference {
    settings: Mutex<Settings>,
    preproc: gst::Element,
    inference_bin: Mutex<Option<gst::Bin>>,
    sink: gst::GhostPad,
    src: gst::GhostPad,
}

#[glib::object_subclass]
impl ObjectSubclass for WhisperOnnxInference {
    const NAME: &'static str = "GstWhisperOnnxInference";
    type Type = super::WhisperOnnxInference;
    type ParentType = gst::Bin;

    fn with_class(klass: &Self::Class) -> Self {
        let preproc = glib::Object::builder::<super::WhisperTensorPreproc>()
            .property("name", "preproc")
            .build();
        let sink = gst::GhostPad::from_template(&klass.pad_template("sink").unwrap());
        let src = gst::GhostPad::from_template(&klass.pad_template("src").unwrap());

        Self {
            settings: Mutex::default(),
            preproc: preproc.upcast(),
            inference_bin: Mutex::default(),
            sink,
            src,
        }
    }
}

impl ObjectImpl for WhisperOnnxInference {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("encoder-model-file")
                    .blurb("Path to the Whisper encoder ONNX model")
                    .build(),
                glib::ParamSpecString::builder("decoder-model-file")
                    .blurb("Path to the Whisper decoder ONNX model")
                    .build(),
                glib::ParamSpecString::builder("decoder-with-kv-cache-model-file")
                    .blurb("Path to the ONNX decoder model that takes one token and the KV cache as inputs")
                    .build(),
                glib::ParamSpecBoxed::builder::<gst::Structure>("encoder-properties")
                    .blurb("ONNX session properties for the encoder, with string values")
                    .build(),
                glib::ParamSpecBoxed::builder::<gst::Structure>("decoder-properties")
                    .blurb("ONNX session properties for the decoder, with string values")
                    .build(),
                glib::ParamSpecBoxed::builder::<gst::Structure>("decoder-with-kv-cache-properties")
                    .blurb("ONNX session properties for the decoder with KV cache, with string values")
                    .build(),
                glib::ParamSpecString::builder("tokenizer-dir")
                    .blurb("Directory containing a Hugging Face tokenizer.json")
                    .build(),
                glib::ParamSpecString::builder("device")
                    .blurb("Device identifier for the ONNX inference elements")
                    .build(),
                glib::ParamSpecBoolean::builder("use-device-tensors")
                    .blurb("Keep intermediate tensors in device memory when supported")
                    .default_value(DEFAULT_USE_DEVICE_TENSORS)
                    .build(),
                glib::ParamSpecString::builder("execution-provider")
                    .blurb("ONNX execution provider for both models (NULL uses the ONNX default)")
                    .build(),
                glib::ParamSpecString::builder("model-cache-dir")
                    .blurb("Directory used to cache compiled ONNX models")
                    .build(),
                glib::ParamSpecString::builder("language")
                    .blurb("Whisper language code for transcription")
                    .default_value(DEFAULT_LANGUAGE)
                    .build(),
                glib::ParamSpecBoolean::builder("enable-timestamps")
                    .blurb("Generate Whisper timestamp tokens for speech segment boundaries")
                    .default_value(DEFAULT_ENABLE_TIMESTAMPS)
                    .build(),
                glib::ParamSpecBoolean::builder("enable-token-timestamps")
                    .blurb("Align individual text tokens to the audio using decoder cross-attention")
                    .build(),
                glib::ParamSpecUInt::builder("chunk-duration")
                    .nick("Chunk Duration")
                    .blurb("Audio to accumulate per inference in milliseconds, capped at the model window duration (0 uses the full window)")
                    .maximum(MAX_CHUNK_DURATION_MS)
                    .build(),
                glib::ParamSpecUInt::builder("overlap-duration")
                    .nick("Overlap Duration")
                    .blurb("Previous audio to include per inference in milliseconds (must be shorter than the chunk, and both must fit in the model window)")
                    .maximum(MAX_OVERLAP_DURATION_MS)
                    .build(),
                glib::ParamSpecEnum::builder::<OptimizationLevel>("optimization-level")
                    .blurb("ONNX optimization level for both models")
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
            "enable-token-timestamps" => {
                settings.enable_token_timestamps = value.get().expect("type checked upstream");
            }
            "chunk-duration" => {
                settings.chunk_duration_ms = value.get().expect("type checked upstream");
            }
            "overlap-duration" => {
                settings.overlap_duration_ms = value.get().expect("type checked upstream");
            }
            "optimization-level" => {
                settings.optimization_level = value.get().expect("type checked upstream");
            }
            "encoder-model-file" => {
                settings.encoder_model_file = value.get().expect("type checked upstream");
            }
            "decoder-model-file" => {
                settings.decoder_model_file = value.get().expect("type checked upstream");
            }
            "decoder-with-kv-cache-model-file" => {
                settings.decoder_with_kv_cache_model_file =
                    value.get().expect("type checked upstream");
            }
            "encoder-properties" => {
                settings.encoder_props = value.get().expect("type checked upstream");
            }
            "decoder-properties" => {
                settings.decoder_props = value.get().expect("type checked upstream");
            }
            "decoder-with-kv-cache-properties" => {
                settings.decoder_with_kv_cache_props = value.get().expect("type checked upstream");
            }
            "tokenizer-dir" => {
                settings.tokenizer_dir = value.get().expect("type checked upstream");
            }
            "language" => {
                settings.language = value.get().expect("type checked upstream");
            }
            "device" => {
                settings.device = value.get().expect("type checked upstream");
            }
            "use-device-tensors" => {
                settings.use_device_tensors = value.get().expect("type checked upstream");
            }
            "execution-provider" => {
                settings.execution_provider = value.get().expect("type checked upstream");
            }
            "model-cache-dir" => {
                settings.model_cache_dir = value.get().expect("type checked upstream");
            }
            _ => unreachable!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "enable-timestamps" => settings.enable_timestamps.to_value(),
            "enable-token-timestamps" => settings.enable_token_timestamps.to_value(),
            "chunk-duration" => settings.chunk_duration_ms.to_value(),
            "overlap-duration" => settings.overlap_duration_ms.to_value(),
            "encoder-model-file" => settings.encoder_model_file.to_value(),
            "decoder-model-file" => settings.decoder_model_file.to_value(),
            "decoder-with-kv-cache-model-file" => {
                settings.decoder_with_kv_cache_model_file.to_value()
            }
            "encoder-properties" => settings.encoder_props.to_value(),
            "decoder-properties" => settings.decoder_props.to_value(),
            "decoder-with-kv-cache-properties" => settings.decoder_with_kv_cache_props.to_value(),
            "tokenizer-dir" => settings.tokenizer_dir.to_value(),
            "language" => settings
                .language
                .as_deref()
                .unwrap_or(DEFAULT_LANGUAGE)
                .to_value(),
            "device" => settings.device.to_value(),
            "use-device-tensors" => settings.use_device_tensors.to_value(),
            "execution-provider" => settings.execution_provider.to_value(),
            "model-cache-dir" => settings.model_cache_dir.to_value(),
            "optimization-level" => settings.optimization_level.to_value(),
            _ => unreachable!(),
        }
    }

    fn constructed(&self) {
        self.parent_constructed();

        let obj = self.obj();
        obj.add(&self.preproc).unwrap();
        let preproc_sink = self.preproc.static_pad("sink").unwrap();
        self.sink.set_target(Some(&preproc_sink)).unwrap();
        obj.add_pad(&self.sink).unwrap();
        obj.add_pad(&self.src).unwrap();
    }
}

impl GstObjectImpl for WhisperOnnxInference {}
impl BinImpl for WhisperOnnxInference {}

impl ElementImpl for WhisperOnnxInference {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Whisper Inference",
                "Filter/Audio",
                "Transcribes audio using Whisper ONNX models",
                "Seungha Yang <seungha@centricular.com>",
            )
        });
        Some(&*METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("rate", 16_000i32)
                .field("channels", 1i32)
                .field("layout", "interleaved")
                .build();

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

    #[allow(clippy::single_match)]
    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        match transition {
            gst::StateChange::NullToReady => {
                if let Err(err) = self.setup() {
                    self.teardown();
                    gst::element_error!(self.obj(), gst::CoreError::Failed, ("{err}"));
                    return Err(gst::StateChangeError);
                }
            }
            _ => (),
        }

        let result = self.parent_change_state(transition);

        match transition {
            gst::StateChange::ReadyToNull => self.teardown(),
            gst::StateChange::NullToReady if result.is_err() => self.teardown(),
            _ => (),
        }

        result
    }
}

impl WhisperOnnxInference {
    fn setup(&self) -> Result<(), String> {
        let settings = self.settings.lock().unwrap().clone();
        let encoder: &str = settings
            .encoder_model_file
            .as_deref()
            .ok_or("Missing encoder-model-file")?;

        let decoder = settings
            .decoder_model_file
            .as_deref()
            .ok_or("Missing decoder-model-file")?;

        let tokenizer_dir = settings
            .tokenizer_dir
            .as_deref()
            .ok_or("Missing tokenizer-dir")?;

        let encoder_info = format!("{encoder}.modelinfo");
        let decoder_info = format!("{decoder}.modelinfo");

        let encoder_model_info = ModelFile::load(&encoder_info)?;
        let decoder_model_info = ModelFile::load(&decoder_info)?;
        let models = Models::new(&encoder_model_info, &decoder_model_info, tokenizer_dir)?;
        let logits_name = decoder_model_info
            .tensor_name_by_id(Output, "whisper-decoder-out-logits")
            .ok_or("Missing decoder output with tensor ID whisper-decoder-out-logits")?;

        let mut logits = decoder_model_info.read_tensor_layout(
            &logits_name,
            Output,
            TensorDataType::Float32,
            3,
        )?;

        if logits.dims[LOGITS_SEQUENCE_AXIS] == 0 {
            logits.dims[LOGITS_SEQUENCE_AXIS] = models.tokens.dims[TOKEN_SEQUENCE_AXIS];
        }

        if logits.dims[LOGITS_VOCAB_AXIS] == 0 {
            let config = read_config(tokenizer_dir, "config.json")?;
            logits.dims[LOGITS_VOCAB_AXIS] = config_dim(&config, "vocab_size")
                .ok_or("Missing or invalid vocab_size in config.json")?;
        }

        logits.validate_resolved_dims(Output, &logits_name)?;

        let tokenizer = load_tokenizer(tokenizer_dir)?;
        let language = settings.language.as_deref().unwrap_or(DEFAULT_LANGUAGE);
        let mut prompt = prepare_prompt(
            models.tokens.dims[TOKEN_SEQUENCE_AXIS],
            &tokenizer,
            language,
            settings.enable_timestamps,
        )?;

        let vocab_size = logits.dims[LOGITS_VOCAB_AXIS] as i64;
        if prompt.tokens.iter().any(|id| !(0..vocab_size).contains(id)) {
            return Err("Whisper prompt token is outside the decoder vocabulary".into());
        }

        prompt.timestamp_begin = prompt.timestamp_begin.filter(|&begin| {
            begin > prompt.eot && begin <= vocab_size - i64::from(TIMESTAMP_TOKEN_COUNT)
        });
        if settings.enable_timestamps && prompt.timestamp_begin.is_none() {
            return Err(
                "Whisper timestamp tokens are incompatible with the decoder vocabulary".into(),
            );
        }

        let cached = if let Some(path) = &settings.decoder_with_kv_cache_model_file {
            let info = ModelFile::load(&format!("{path}.modelinfo"))?;
            let cache =
                CacheModel::new(&decoder_model_info, &info, &models, &logits).map_err(|err| {
                    format!("Incompatible decoder-with-kv-cache-model-file '{path}': {err}")
                })?;
            Some((
                settings.make_inference(
                    "decoder-with-kv-cache",
                    path,
                    DeviceOutput::KvCache,
                    settings.decoder_with_kv_cache_props.as_ref(),
                )?,
                cache,
            ))
        } else {
            None
        };
        let alignment = if settings.enable_token_timestamps {
            match Alignment::load(tokenizer_dir, &decoder_model_info, &models) {
                Ok(alignment) => Some(alignment),
                Err(err) => {
                    gst::element_warning!(
                        self.obj(),
                        gst::StreamError::Failed,
                        ("Whisper token alignment is unavailable. Continuing without it: {err}")
                    );
                    None
                }
            }
        } else {
            None
        };

        self.preproc.set_property("model-info", &encoder_info);
        self.preproc.set_property("config-dir", tokenizer_dir);
        self.preproc
            .set_property("chunk-duration", settings.chunk_duration_ms);
        self.preproc
            .set_property("overlap-duration", settings.overlap_duration_ms);

        let encoder = settings.make_inference(
            "encoder",
            encoder,
            DeviceOutput::All,
            settings.encoder_props.as_ref(),
        )?;
        let queue = gst::ElementFactory::make("queue")
            .name("encoder-queue")
            .property("max-size-buffers", 3u32)
            .property("max-size-bytes", 0u32)
            .property("max-size-time", 0u64)
            .build()
            .map_err(|err| err.to_string())?;
        let prompter = glib::Object::builder::<super::WhisperPrompter>()
            .property("name", "prompter")
            .property("encoder-model-info", &encoder_info)
            .property("decoder-model-info", &decoder_info)
            .property("tokenizer-dir", tokenizer_dir)
            .property("enable-timestamps", settings.enable_timestamps)
            .property("language", language)
            .build();
        prompter.imp().configure(
            models.clone(),
            token_tensor(models.tokens.id, &prompt.tokens),
        );

        let decoder = settings.make_inference(
            "decoder",
            decoder,
            DeviceOutput::KvCache,
            settings.decoder_props.as_ref(),
        )?;
        let loop_bin = loop_inference::create(
            &self.obj(),
            &decoder,
            loop_inference::Config {
                models,
                logits,
                prompt,
                timestamps: settings.enable_timestamps,
                alignment,
                text_decoder: TextDecoder::new(tokenizer),
            },
            cached,
        )?;

        let inference_bin = gst::Bin::with_name("inference");
        let children = [
            &encoder,
            &queue,
            prompter.upcast_ref(),
            loop_bin.upcast_ref(),
        ];
        inference_bin.add_many(children).unwrap();
        gst::Element::link_many(children).unwrap();

        let encoder_sink = encoder.static_pad("sink").unwrap();
        let loop_src = loop_bin.static_pad("src").unwrap();
        let sink = gst::GhostPad::with_target(&encoder_sink).unwrap();
        let src = gst::GhostPad::with_target(&loop_src).unwrap();
        inference_bin.add_pad(&sink).unwrap();
        inference_bin.add_pad(&src).unwrap();

        self.obj().add(&inference_bin).unwrap();
        *self.inference_bin.lock().unwrap() = Some(inference_bin.clone());

        self.preproc.link(&inference_bin).unwrap();
        self.src.set_target(Some(&src)).unwrap();
        Ok(())
    }

    fn teardown(&self) {
        self.src.set_target(gst::Pad::NONE).unwrap();
        let inference_bin = self.inference_bin.lock().unwrap().take();
        if let Some(inference_bin) = inference_bin {
            let _ = inference_bin.set_state(gst::State::Null);
            self.obj().remove(&inference_bin).unwrap();
        }
    }
}
