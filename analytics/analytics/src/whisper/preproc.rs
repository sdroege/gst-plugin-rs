// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use byte_slice_cast::AsByteSlice;
use gst::{glib, prelude::*, subclass::prelude::*};
use gst_analytics::{
    AnalyticsRelationMeta, AnalyticsTensorProvenanceMtd, ModelInfoTensorDirection::Input, Tensor,
    TensorDataType, TensorDimOrder, TensorListMeta, TensorProvenance, prelude::*,
};
use gst_base::{prelude::*, subclass::prelude::*};
use std::sync::{LazyLock, Mutex};

use super::{
    MAX_CHUNK_DURATION_MS, MAX_OVERLAP_DURATION_MS,
    model_info::{ModelFile, resolve_dynamic_dims_from_config},
    spectrogram::{HOP, LogMel},
};

const SAMPLE_RATE: i32 = 16_000;
const SAMPLES_PER_MS: u64 = SAMPLE_RATE as u64 / 1_000;
const MEL_BINS_AXIS: usize = 1;
const MEL_FRAMES_AXIS: usize = 2;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "whispertensorpreproc",
        gst::DebugColorFlags::empty(),
        Some("Whisper audio tensor preprocessing"),
    )
});

struct Model {
    group_id: glib::Quark,
    input_id: glib::Quark,
    tensor_caps: gst::Caps,
    dims: [usize; 3],
    window_samples: usize,
}

impl Model {
    fn load(path: &str, config_dir: Option<&str>) -> Result<Self, String> {
        let model = ModelFile::load(path)?;
        let inputs = model.tensor_names(Input);
        let [name] = inputs.as_slice() else {
            return Err("Expected one encoder input tensor".into());
        };

        let mut tensor = model.read_tensor_layout(name, Input, TensorDataType::Float32, 3)?;
        if tensor.dims.contains(&0) {
            let dir =
                config_dir.ok_or("Missing config-dir for the dynamic Whisper encoder input")?;
            resolve_dynamic_dims_from_config(
                dir,
                "preprocessor_config.json",
                &[
                    (MEL_BINS_AXIS, "feature_size"),
                    (MEL_FRAMES_AXIS, "nb_max_frames"),
                ],
                &mut tensor.dims,
            )?;
        }
        tensor.validate_resolved_dims(Input, name)?;

        let input_dims: [usize; 3] = tensor.dims.try_into().unwrap();
        let window_samples = input_dims[MEL_FRAMES_AXIS]
            .checked_mul(HOP)
            .ok_or("Audio window size overflow")?;

        input_dims[MEL_BINS_AXIS]
            .checked_mul(input_dims[MEL_FRAMES_AXIS])
            .and_then(|size| size.checked_mul(size_of::<f32>()))
            .filter(|&size| size <= isize::MAX as usize)
            .ok_or("Tensor size overflow")?;

        Ok(Self {
            group_id: model.group_id,
            input_id: tensor.id,
            tensor_caps: tensor.caps,
            dims: input_dims,
            window_samples,
        })
    }
}

#[derive(Default)]
struct Settings {
    model_info: Option<String>,
    config_dir: Option<String>,
    chunk_duration_ms: u32,
    overlap_duration_ms: u32,
}

struct State {
    model: Model,
    chunk_samples: usize,
    overlap_samples: usize,
    // Number of samples at the start of pcm already used in the previous inference
    retained_samples: usize,
    info: Option<gst_audio::AudioInfo>,
    pcm: Vec<f32>,
    pcm_pts: Option<gst::ClockTime>,
    log_mel: LogMel,
    last_end_pts: Option<gst::ClockTime>,
}

impl State {
    fn reset(&mut self) {
        self.pcm.clear();
        self.pcm_pts = None;
        self.retained_samples = 0;
    }

    fn retain_overlap(&mut self) {
        if self.overlap_samples == 0 {
            self.reset();
            return;
        }

        let len = self.pcm.len();
        self.retained_samples = self.overlap_samples.min(len);
        let start = len - self.retained_samples;
        self.pcm.copy_within(start.., 0);
        self.pcm.truncate(self.retained_samples);
        self.pcm_pts = self
            .pcm_pts
            .zip(samples_to_duration(start))
            .and_then(|(pts, offset)| pts.checked_add(offset));
    }
}

struct TensorOutput {
    tensor: Tensor,
    pts: Option<gst::ClockTime>,
    duration: Option<gst::ClockTime>,
}

#[derive(Default)]
pub struct WhisperTensorPreproc {
    settings: Mutex<Settings>,
    state: Mutex<Option<State>>,
}

#[glib::object_subclass]
impl ObjectSubclass for WhisperTensorPreproc {
    const NAME: &'static str = "GstWhisperTensorPreproc";
    type Type = super::WhisperTensorPreproc;
    type ParentType = gst_base::BaseTransform;
}

impl ObjectImpl for WhisperTensorPreproc {
    fn constructed(&self) {
        self.parent_constructed();
        self.obj().set_gap_aware(true);
        self.obj().set_prefer_passthrough(false);
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("model-info")
                    .nick("Model Info")
                    .blurb("Path to the .modelinfo file describing the Whisper encoder input")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("config-dir")
                    .blurb("Directory containing preprocessor_config.json for dynamic encoder inputs")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("chunk-duration")
                    .nick("Chunk Duration")
                    .blurb("Audio to accumulate per inference in milliseconds, capped at the model window duration (0 uses the full window)")
                    .maximum(MAX_CHUNK_DURATION_MS)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("overlap-duration")
                    .nick("Overlap Duration")
                    .blurb("Previous audio to include per inference in milliseconds (must be shorter than the chunk, and both must fit in the model window)")
                    .maximum(MAX_OVERLAP_DURATION_MS)
                    .mutable_ready()
                    .build(),
            ]
        });
        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = self.settings.lock().unwrap();
        match pspec.name() {
            "model-info" => {
                settings.model_info = value.get().expect("type checked upstream");
            }
            "config-dir" => {
                settings.config_dir = value.get().expect("type checked upstream");
            }
            "chunk-duration" => {
                settings.chunk_duration_ms = value.get().expect("type checked upstream");
            }
            "overlap-duration" => {
                settings.overlap_duration_ms = value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "model-info" => settings.model_info.to_value(),
            "config-dir" => settings.config_dir.to_value(),
            "chunk-duration" => settings.chunk_duration_ms.to_value(),
            "overlap-duration" => settings.overlap_duration_ms.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for WhisperTensorPreproc {}

impl ElementImpl for WhisperTensorPreproc {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Whisper Tensor Preprocessor",
                "Filter/Audio",
                "Preprocesses audio for Whisper tensor inference",
                "Seungha Yang <seungha@centricular.com>",
            )
        });
        Some(&*METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst_audio::AudioCapsBuilder::new()
                .format(gst_audio::AudioFormat::F32le)
                .rate(SAMPLE_RATE)
                .channels(1)
                .layout(gst_audio::AudioLayout::Interleaved)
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
        TEMPLATES.as_ref()
    }
}

impl BaseTransformImpl for WhisperTensorPreproc {
    const MODE: gst_base::subclass::BaseTransformMode =
        gst_base::subclass::BaseTransformMode::AlwaysInPlace;
    const PASSTHROUGH_ON_SAME_CAPS: bool = false;
    const TRANSFORM_IP_ON_PASSTHROUGH: bool = true;

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let (path, config_dir, chunk_duration_ms, overlap_duration_ms) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.model_info.clone(),
                settings.config_dir.clone(),
                settings.chunk_duration_ms,
                settings.overlap_duration_ms,
            )
        };
        let path = path.filter(|path| !path.is_empty()).ok_or_else(|| {
            gst::error_msg!(
                gst::ResourceError::Settings,
                ["No model-info file configured"]
            )
        })?;

        let model = Model::load(&path, config_dir.as_deref()).map_err(|e| {
            gst::error_msg!(
                gst::ResourceError::Settings,
                ["Failed to load model-info '{path}': {e}"]
            )
        })?;

        let chunk_samples = if chunk_duration_ms == 0 {
            model.window_samples
        } else {
            let samples = u64::from(chunk_duration_ms) * SAMPLES_PER_MS;
            samples.min(model.window_samples as u64) as usize
        };

        let overlap_samples = u64::from(overlap_duration_ms) * SAMPLES_PER_MS;
        if overlap_samples >= chunk_samples as u64 {
            return Err(gst::error_msg!(
                gst::ResourceError::Settings,
                ["overlap-duration must be shorter than the effective chunk duration"]
            ));
        }
        if overlap_samples > (model.window_samples - chunk_samples) as u64 {
            return Err(gst::error_msg!(
                gst::ResourceError::Settings,
                ["chunk-duration and overlap-duration exceed the model window"]
            ));
        }

        *self.state.lock().unwrap() = Some(State {
            chunk_samples,
            overlap_samples: overlap_samples as usize,
            retained_samples: 0,
            pcm: Vec::with_capacity(model.window_samples),
            pcm_pts: None,
            log_mel: LogMel::new(model.dims[MEL_BINS_AXIS], model.dims[MEL_FRAMES_AXIS]),
            model,
            info: None,
            last_end_pts: None,
        });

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

        match direction {
            gst::PadDirection::Src => {
                for structure in caps.make_mut().iter_mut() {
                    structure.remove_field("tensors");
                }
            }
            gst::PadDirection::Sink => {
                if let Some(state) = self.state.lock().unwrap().as_ref() {
                    let group_id = state.model.group_id.as_str();
                    for structure in caps.make_mut().iter_mut() {
                        let mut groups = structure
                            .get::<gst::Structure>("tensors")
                            .unwrap_or_else(|_| gst::Structure::new_empty("tensorgroups"));
                        groups.set(
                            group_id,
                            gst::UniqueList::new([state.model.tensor_caps.clone()]),
                        );
                        structure.set("tensors", groups);
                    }
                }
            }
            _ => unreachable!(),
        }

        if let Some(filter) = filter {
            caps = filter.intersect_with_mode(&caps, gst::CapsIntersectMode::First);
        }

        Some(caps)
    }

    fn set_caps(&self, incaps: &gst::Caps, _outcaps: &gst::Caps) -> Result<(), gst::LoggableError> {
        gst::debug!(CAT, imp = self, "Input caps {incaps}");

        let info = gst_audio::AudioInfo::from_caps(incaps)
            .map_err(|err| gst::loggable_error!(CAT, "Invalid audio caps: {err}"))?;

        let mut state = self.state.lock().unwrap();
        let state = state
            .as_mut()
            .ok_or_else(|| gst::loggable_error!(CAT, "Model info not loaded"))?;

        state.reset();
        state.info = Some(info);

        Ok(())
    }

    fn sink_event(&self, event: gst::Event) -> bool {
        if matches!(
            event.view(),
            gst::EventView::Eos(_) | gst::EventView::StreamStart(_) | gst::EventView::Segment(_)
        ) {
            gst::debug!(CAT, imp = self, "Draining before {:?}", event.type_());
            self.drain();
        }

        {
            let mut state = self.state.lock().unwrap();
            if let Some(state) = state.as_mut() {
                match event.view() {
                    gst::EventView::FlushStop(_) | gst::EventView::StreamStart(_) => {
                        state.reset();
                        state.last_end_pts = None;
                    }
                    gst::EventView::Segment(event) => {
                        state.reset();
                        state.last_end_pts = event
                            .segment()
                            .downcast_ref::<gst::ClockTime>()
                            .and_then(|segment| segment.start());
                    }
                    _ => (),
                }
            }
        }

        self.parent_sink_event(event)
    }

    fn transform_ip(
        &self,
        buffer: &mut gst::BufferRef,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.lock().unwrap();
        let state = state.as_mut().ok_or(gst::FlowError::NotNegotiated)?;

        self.process(state, buffer).map_err(|e| {
            gst::element_error!(
                self.obj(),
                gst::StreamError::Failed,
                ["Preprocessing failed: {e}"]
            );
            gst::FlowError::Error
        })?;

        Ok(gst::FlowSuccess::Ok)
    }
}

impl WhisperTensorPreproc {
    fn drain(&self) {
        let buffer = {
            let mut state = self.state.lock().unwrap();
            let Some(state) = state.as_mut() else {
                return;
            };

            let Some(tensor) = self.drain_tensor(state) else {
                return;
            };

            let mut buffer = gst::Buffer::new();
            let buffer_ref = buffer.get_mut().unwrap();
            buffer_ref.set_pts(state.last_end_pts);
            buffer_ref.set_duration(gst::ClockTime::ZERO);
            if let Err(err) = self.attach_tensors(buffer_ref, state.model.group_id, vec![tensor]) {
                gst::element_error!(
                    self.obj(),
                    gst::StreamError::Failed,
                    ["Failed to attach drain tensor: {err}"]
                );
                return;
            }

            buffer
        };

        if let Err(err) = self.obj().src_pad().push(buffer) {
            gst::warning!(CAT, imp = self, "Failed to push drain buffer: {err}");
        }
    }

    fn drain_tensor(&self, state: &mut State) -> Option<TensorOutput> {
        let tensor = if state.pcm.len() > state.retained_samples {
            gst::debug!(CAT, imp = self, "Draining {} samples", state.pcm.len());
            Some(self.create_tensor(state))
        } else {
            None
        };
        state.reset();
        tensor
    }

    fn create_tensor(&self, state: &mut State) -> TensorOutput {
        let pts = state.pcm_pts;
        let samples = state.pcm.len();
        let duration = samples_to_duration(samples);

        state.pcm.resize(state.model.window_samples, 0.0);

        let mel = state.log_mel.log_mel_spectrogram(&state.pcm);
        state.pcm.truncate(samples);
        let data = gst::Buffer::from_mut_slice(mel.as_byte_slice().to_vec());

        let tensor = Tensor::new_simple(
            state.model.input_id,
            TensorDataType::Float32,
            data,
            TensorDimOrder::RowMajor,
            &state.model.dims,
        );

        TensorOutput {
            tensor,
            pts,
            duration,
        }
    }

    fn attach_tensors(
        &self,
        buffer: &mut gst::BufferRef,
        group_id: glib::Quark,
        tensors: Vec<TensorOutput>,
    ) -> Result<(), String> {
        let mut items = Vec::with_capacity(tensors.len());
        for output in tensors {
            let mut rmeta = AnalyticsRelationMeta::add(buffer);
            let (id, correlation) = {
                let provenance = rmeta
                    .add_tensor_provenance_mtd(group_id, &output.tensor)
                    .map_err(|err| err.to_string())?;
                (
                    provenance.id(),
                    std::num::NonZeroI64::new(provenance.correlation_id()).unwrap(),
                )
            };

            rmeta
                .mtd_mut::<AnalyticsTensorProvenanceMtd>(id)
                .unwrap()
                .set_timestamp(output.pts, output.duration)
                .unwrap();

            items.push((output.tensor, correlation));
        }

        let mut meta = TensorListMeta::add(buffer, group_id);
        for (tensor, correlation) in items {
            let key = tensor.id();
            meta.append_item_full(
                [tensor].into(),
                &[TensorProvenance {
                    key,
                    correlation_ids: &[correlation],
                }],
            )
            .map_err(|err| err.to_string())?;
        }

        Ok(())
    }

    fn process(&self, state: &mut State, buffer: &mut gst::BufferRef) -> Result<(), String> {
        let mut tensors = Vec::new();

        // Drain window on discont buffers
        if buffer.flags().contains(gst::BufferFlags::DISCONT) {
            tensors.extend(self.drain_tensor(state));
        }

        let info = state.info.as_ref().unwrap();
        let is_gap = buffer.flags().contains(gst::BufferFlags::GAP);
        let audio = if is_gap {
            None
        } else {
            Some(
                gst_audio::AudioBufferRef::from_buffer_ref_readable(buffer, info)
                    .map_err(|err| err.to_string())?,
            )
        };

        let n_samples = if let Some(audio) = audio.as_ref() {
            audio.n_samples()
        } else if let Some(meta) = buffer.meta::<gst_audio::AudioMeta>() {
            if meta.info() != info || meta.samples() > buffer.size() / info.bpf() as usize {
                return Err("Invalid GAP audio metadata".into());
            }
            meta.samples()
        } else if buffer.size() != 0 {
            buffer.size() / info.bpf() as usize
        } else if let Some(duration) = buffer.duration() {
            let samples =
                duration.nseconds() / (gst::ClockTime::SECOND.nseconds() / SAMPLE_RATE as u64);
            usize::try_from(samples).map_err(|_| "GAP duration exceeds sample count limit")?
        } else {
            0
        };

        let plane = match audio.as_ref() {
            Some(audio) => audio.plane_data(0).map_err(|err| err.to_string())?,
            None => &[],
        };

        let mut samples = plane.as_chunks::<{ size_of::<f32>() }>().0.iter();
        let mut processed = 0;

        while processed < n_samples {
            if state.pcm.is_empty() {
                let offset = samples_to_duration(processed);

                // Remember start PTS of the window, then set it via TensorProvenanceMtd
                // so that tensor decoder can resolve the correct timestamp for the window
                state.pcm_pts = buffer
                    .pts()
                    .or(state.last_end_pts)
                    .zip(offset)
                    .and_then(|(pts, offset)| pts.checked_add(offset));
            }

            let window_samples = state.chunk_samples + state.retained_samples;
            let count = (n_samples - processed).min(window_samples - state.pcm.len());

            if is_gap {
                state.pcm.resize(state.pcm.len() + count, 0.0);
            } else {
                state.pcm.extend(
                    samples
                        .by_ref()
                        .take(count)
                        .copied()
                        .map(f32::from_le_bytes),
                );
            }
            processed += count;

            if state.pcm.len() == window_samples {
                tensors.push(self.create_tensor(state));
                state.retain_overlap();
            }
        }

        drop(audio);

        if !tensors.is_empty() {
            self.attach_tensors(buffer, state.model.group_id, tensors)?;
        }

        let duration = buffer.duration().or_else(|| samples_to_duration(n_samples));

        state.last_end_pts = buffer
            .pts()
            .or(state.last_end_pts)
            .and_then(|pts| pts.checked_add(duration.unwrap_or(gst::ClockTime::ZERO)));

        Ok(())
    }
}

fn samples_to_duration(samples: usize) -> Option<gst::ClockTime> {
    (samples as u64)
        .checked_mul(gst::ClockTime::SECOND.nseconds() / SAMPLE_RATE as u64)
        .map(gst::ClockTime::from_nseconds)
}
