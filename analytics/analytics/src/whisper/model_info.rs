// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::{fs, path::Path};

use gst::glib;
use gst_analytics::{
    ModelInfo,
    ModelInfoTensorDirection::{self, Input, Output},
    TensorDataType, TensorDimOrder,
};

const DEFAULT_DECODER_TOKEN_COUNT: usize = 128;
pub(super) const HIDDEN_STATES_SEQUENCE_AXIS: usize = 1;
const HIDDEN_STATES_WIDTH_AXIS: usize = 2;
pub(super) const TOKEN_SEQUENCE_AXIS: usize = 1;
pub(super) const LOGITS_SEQUENCE_AXIS: usize = 1;
pub(super) const LOGITS_VOCAB_AXIS: usize = 2;

pub(super) fn read_config(dir: &str, name: &str) -> Result<serde_json::Value, String> {
    let path = Path::new(dir).join(name);
    let contents =
        fs::read(&path).map_err(|err| format!("Couldn't read {}: {err}", path.display()))?;
    serde_json::from_slice(&contents).map_err(|err| format!("Invalid {}: {err}", path.display()))
}

// Resolve dynamic dimensions declared in the .modelinfo file using fixed
// sizes from the Whisper JSON configuration.
pub(super) fn resolve_dynamic_dims_from_config(
    dir: &str,
    name: &str,
    fields: &[(usize, &str)],
    dims: &mut [usize],
) -> Result<(), String> {
    if fields.iter().all(|&(axis, _)| dims[axis] != 0) {
        return Ok(());
    }

    let config = read_config(dir, name)?;
    for &(axis, field) in fields {
        if dims[axis] == 0 {
            dims[axis] = config_dim(&config, field)
                .ok_or_else(|| format!("Missing or invalid {field} in {name}"))?;
        }
    }

    Ok(())
}

pub(super) fn config_dim(config: &serde_json::Value, field: &str) -> Option<usize> {
    config[field]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|&value| value > 0)
}

#[derive(Clone)]
pub(super) struct TensorInfo {
    pub id: glib::Quark,
    pub dims: Vec<usize>,
    pub caps: gst::Caps,
}

impl TensorInfo {
    pub fn validate_resolved_dims(
        &self,
        direction: ModelInfoTensorDirection,
        name: &str,
    ) -> Result<(), String> {
        if self
            .dims
            .iter()
            .any(|&dim| dim == 0 || dim > i32::MAX as usize)
        {
            return Err(format!(
                "Invalid resolved dimensions for {direction:?} tensor {name}"
            ));
        }

        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Models {
    pub encoder_group: glib::Quark,
    pub encoder_caps: gst::Caps,
    pub decoder_group: glib::Quark,
    pub features: TensorInfo,
    pub tokens: TensorInfo,
}

impl Models {
    pub fn new(encoder: &ModelFile, decoder: &ModelFile, config_dir: &str) -> Result<Self, String> {
        if encoder.group_id == decoder.group_id {
            return Err("Expected distinct encoder and decoder group IDs".into());
        }

        let encoder_outputs: Vec<_> = encoder
            .tensor_names(Output)
            .into_iter()
            .filter_map(|name| encoder.info.quark_id(&name).map(|id| (name, id)))
            .collect();

        let mut feature_names = None;
        let mut token_name = None;
        for name in decoder.tensor_names(Input) {
            let id = decoder.tensor_id(&name)?;

            let mut matches = encoder_outputs
                .iter()
                .filter(|(_, output_id)| *output_id == id);

            if let Some((output_name, _)) = matches.next() {
                if matches.next().is_some() || feature_names.is_some() {
                    return Err("Expected exactly one encoder output to decoder input match".into());
                }
                feature_names = Some((name, output_name));
            } else {
                if token_name.is_some() {
                    return Err("Expected exactly one decoder input for prompt tokens".into());
                }
                token_name = Some(name);
            }
        }

        let (feature_name, output_name) =
            feature_names.ok_or("No decoder input matches an encoder output")?;

        let token_name = token_name.ok_or("Missing decoder input for prompt tokens")?;
        let hidden_state_dims = [
            (HIDDEN_STATES_SEQUENCE_AXIS, "max_source_positions"),
            (HIDDEN_STATES_WIDTH_AXIS, "d_model"),
        ];

        let mut features =
            decoder.read_tensor_layout(&feature_name, Input, TensorDataType::Float32, 3)?;
        resolve_dynamic_dims_from_config(
            config_dir,
            "config.json",
            &hidden_state_dims,
            &mut features.dims,
        )?;
        features.validate_resolved_dims(Input, &feature_name)?;

        let mut output =
            encoder.read_tensor_layout(output_name, Output, TensorDataType::Float32, 3)?;
        resolve_dynamic_dims_from_config(
            config_dir,
            "config.json",
            &hidden_state_dims,
            &mut output.dims,
        )?;
        output.validate_resolved_dims(Output, output_name)?;

        let mut tokens =
            decoder.read_tensor_layout(&token_name, Input, TensorDataType::Int64, 2)?;
        if tokens.dims[TOKEN_SEQUENCE_AXIS] == 0 {
            tokens.dims[TOKEN_SEQUENCE_AXIS] = DEFAULT_DECODER_TOKEN_COUNT;
        }
        tokens.validate_resolved_dims(Input, &token_name)?;

        if output.dims != features.dims {
            return Err(format!(
                "Encoder output {output_name} dimensions do not match decoder input {feature_name}"
            ));
        }

        let mut encoder_caps = output.caps;
        let structure = encoder_caps.make_mut().structure_mut(0).unwrap();
        let declared_dims = structure.get::<gst::Array>("dims").unwrap();
        // Keep the advertised batch axis while fixing the hidden-state shape.
        structure.set(
            "dims",
            gst::Array::new([
                declared_dims[0].get::<i32>().unwrap(),
                output.dims[HIDDEN_STATES_SEQUENCE_AXIS] as i32,
                output.dims[HIDDEN_STATES_WIDTH_AXIS] as i32,
            ]),
        );

        Ok(Self {
            encoder_group: encoder.group_id,
            encoder_caps,
            decoder_group: decoder.group_id,
            features,
            tokens,
        })
    }
}

pub(super) struct ModelFile {
    info: ModelInfo,
    pub group_id: glib::Quark,
}

impl ModelFile {
    pub fn load(path: &str) -> Result<Self, String> {
        if !path
            .strip_suffix(".modelinfo")
            .is_some_and(|stem| !stem.is_empty())
        {
            return Err("Expected a path ending in .modelinfo".into());
        }

        let info =
            ModelInfo::load_from_file(path).ok_or_else(|| format!("Couldn't load {path}"))?;
        let group_id = info
            .quark_group_id()
            .filter(|id| !id.as_str().is_empty())
            .ok_or_else(|| format!("Missing tensor group-id in {path}"))?;

        Ok(Self { info, group_id })
    }

    pub fn tensor_names(&self, direction: ModelInfoTensorDirection) -> Vec<glib::GString> {
        self.info.tensor_names(direction)
    }

    pub fn tensor_name_by_id(
        &self,
        direction: ModelInfoTensorDirection,
        id: &str,
    ) -> Option<glib::GString> {
        self.tensor_names(direction).into_iter().find(|name| {
            self.info
                .quark_id(name)
                .is_some_and(|quark| quark.as_str() == id)
        })
    }

    pub fn tensor_id(&self, name: &str) -> Result<glib::Quark, String> {
        self.info
            .quark_id(name)
            .filter(|id| !id.as_str().is_empty())
            .ok_or_else(|| format!("Missing tensor ID for {name}"))
    }

    pub fn read_tensor_layout(
        &self,
        name: &str,
        direction: ModelInfoTensorDirection,
        data_type: TensorDataType,
        rank: usize,
    ) -> Result<TensorInfo, String> {
        let declared_dims = self
            .info
            .tensor_dims(name)
            .ok_or_else(|| format!("Missing or invalid tensor dimensions for {name}"))?;
        if declared_dims.len() != rank
            || declared_dims.contains(&0)
            || !self
                .tensor_names(direction)
                .iter()
                .any(|entry| entry.as_str() == name)
            || self.info.tensor_data_type(name) != Some(data_type)
            || self.info.dims_order(name) != TensorDimOrder::RowMajor
        {
            return Err(format!(
                "Invalid {direction:?} tensor {name}, expected row-major {} with {rank} dimensions",
                data_type.name()
            ));
        }

        // Keep dynamic axes as zero in caps and resolve them as needed during setup.
        let mut dims = declared_dims
            .iter()
            .map(|&dim| dim.max(0) as usize)
            .collect::<Vec<_>>();

        // The inference loop processes one audio window at a time.
        if dims[0] == 0 {
            dims[0] = 1;
        }

        if dims[0] != 1 {
            return Err(format!(
                "Invalid resolved dimensions for {direction:?} tensor {name}"
            ));
        }

        let id = self.tensor_id(name)?;
        let caps = gst::Caps::builder("tensor/strided")
            .field("tensor-id", id.as_str())
            .field("type", data_type.name())
            .field("dims-order", "row-major")
            .field(
                "dims",
                gst::Array::new(declared_dims.iter().map(|&dim| dim.max(0))),
            )
            .build();

        Ok(TensorInfo { id, dims, caps })
    }
}
