// Copyright (C) 2026 Collabora Ltd
//  @author: Olivier Crête <olivier.crete@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// https://mozilla.org/MPL/2.0/.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-l2cstensordec
 * @see_also: onnxinference, objectdetectionoverlay.
 *
 * Tensor decoder element for L2CS-Net and related gaze-estimation models. The decoder
 * consumes the `l2cs-net-out` tensor group, containing the Hopenet fine-grained
 * classification outputs for yaw and pitch, and adds an orientation metadata item to
 * the buffer.
 *
 * The decoder expects the model input to already be a cropped face image occupying the
 * full video frame.
 *
 * The yaw and pitch tensors contain one score per angle bin. The `angle-span` property is
 * the total angular span in degrees covered by the bins and the width of a bin is that span
 * divided by the number of bins of the tensor. Bin 0 corresponds to the angle 0 before the
 * `angle-offset` is subtracted. The offset defaults to half of the span.
 *
 * |[
 * gst-launch-1.0 -v filesrc location=face.jpg ! jpegdec ! videoconvertscale \
 *     ! onnxinference model-file=mobilenetv2_gaze.onnx \
 *     ! l2cstensordec ! fakesink
 * ]|
 *
 * Since: plugins-rs-0.16.0
 */
use byte_slice_cast::AsSliceOf;
use gst::prelude::*;
use gst::{glib, subclass::prelude::*};
use gst_analytics::prelude::*;
use gst_video::prelude::*;

use std::sync::{LazyLock, Mutex};

const L2CS_ID: &str = "l2cs-net-out";
const YAW_ID: &str = "hopenet-out-yaw";
const PITCH_ID: &str = "hopenet-out-pitch";
const L2CS_SOFTMAXED_ID: &str = "l2cs-net-softmaxed-out";
const YAW_SOFTMAXED_ID: &str = "hopenet-softmaxed-out-yaw";
const PITCH_SOFTMAXED_ID: &str = "hopenet-softmaxed-out-pitch";
const DEFAULT_ANGLE_SPAN: f32 = 360.0;
const DEFAULT_ANGLE_OFFSET: f32 = DEFAULT_ANGLE_SPAN / 2.0;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "l2cstensordec",
        gst::DebugColorFlags::empty(),
        Some("L2CS-Net gaze tensor decoder element"),
    )
});

#[derive(Clone)]
struct Settings {
    angle_span: f32,
    angle_offset: Option<f32>,
}

impl Settings {
    fn angle_offset(&self) -> f32 {
        self.angle_offset.unwrap_or(self.angle_span / 2.0)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            angle_span: DEFAULT_ANGLE_SPAN,
            angle_offset: None,
        }
    }
}

#[derive(Default)]
pub struct L2csTensorDec {
    settings: Mutex<Settings>,
}

#[glib::object_subclass]
impl ObjectSubclass for L2csTensorDec {
    const NAME: &'static str = "GstL2csTensorDec";
    type Type = super::L2csTensorDec;
    type ParentType = gst_base::BaseTransform;
}

impl ObjectImpl for L2csTensorDec {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecFloat::builder("angle-span")
                    .nick("Angle Span")
                    .blurb("Total angular span in degrees covered by the bins")
                    .minimum(f32::MIN_POSITIVE)
                    .maximum(360.0)
                    .default_value(DEFAULT_ANGLE_SPAN)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecFloat::builder("angle-offset")
                    .nick("Angle Offset")
                    .blurb("Angle in degrees subtracted from the decoded angle")
                    .minimum(-3600.0)
                    .maximum(3600.0)
                    .default_value(DEFAULT_ANGLE_OFFSET)
                    .mutable_playing()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let value = value.get::<f32>().expect("type checked upstream");
        if !value.is_finite() {
            gst::glib::g_critical!(
                "gstrsanalytics",
                "{} must be finite, got {value}",
                pspec.name()
            );
            return;
        }

        let mut settings = self.settings.lock().unwrap();
        match pspec.name() {
            "angle-span" => settings.angle_span = value,
            "angle-offset" => settings.angle_offset = Some(value),
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();

        match pspec.name() {
            "angle-span" => settings.angle_span.to_value(),
            "angle-offset" => settings.angle_offset().to_value(),
            _ => unimplemented!(),
        }
    }

    fn constructed(&self) {
        self.parent_constructed();

        self.obj()
            .sink_pad()
            .unset_pad_flags(gst::PadFlags::ACCEPT_INTERSECT);
    }
}

impl GstObjectImpl for L2csTensorDec {}

impl ElementImpl for L2csTensorDec {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "L2CS-Net Tensor Decoder Element",
                "Tensordecoder/Video",
                "Decodes L2CS-Net gaze tensors into orientation metadata",
                "Olivier Crête <olivier.crete@collabora.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            fn strided_tensor(tensor_id: &str) -> gst::Caps {
                gst::Caps::builder("tensor/strided")
                    .field("tensor-id", tensor_id)
                    .field(
                        "dims",
                        gst::Array::from_values([
                            1i32.to_send_value(),
                            gst::IntRange::<i32>::new(1, i32::MAX).to_send_value(),
                        ]),
                    )
                    .field("dims-order", "row-major")
                    .field("type", "float32")
                    .build()
            }

            let sink_caps = {
                fn group_caps(group_id: &str, yaw_id: &str, pitch_id: &str) -> gst::Caps {
                    gst::Caps::builder("video/x-raw")
                        .field(
                            "tensors",
                            gst::Structure::builder("tensorgroups")
                                .field(
                                    group_id,
                                    gst::UniqueList::new([
                                        strided_tensor(yaw_id),
                                        strided_tensor(pitch_id),
                                    ]),
                                )
                                .build(),
                        )
                        .any_features()
                        .build()
                }

                let mut caps = group_caps(L2CS_ID, YAW_ID, PITCH_ID);
                caps.merge(group_caps(
                    L2CS_SOFTMAXED_ID,
                    YAW_SOFTMAXED_ID,
                    PITCH_SOFTMAXED_ID,
                ));
                caps
            };

            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &sink_caps,
            )
            .unwrap();
            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::builder("video/x-raw").any_features().build(),
            )
            .unwrap();

            vec![sink_pad_template, src_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl gst_base::subclass::prelude::BaseTransformImpl for L2csTensorDec {
    const MODE: gst_base::subclass::BaseTransformMode =
        gst_base::subclass::BaseTransformMode::AlwaysInPlace;
    const PASSTHROUGH_ON_SAME_CAPS: bool = false;
    const TRANSFORM_IP_ON_PASSTHROUGH: bool = true;

    fn transform_ip(
        &self,
        buffer: &mut gst::BufferRef,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let settings = self.settings.lock().unwrap().clone();

        // Select the variant from the tensor identity present on the buffer: the
        // `l2cs-net-out` group carries raw classification logits that still need a
        // softmax, while the `l2cs-net-softmaxed-out` group already carries
        // normalized probabilities.
        let (yaw_values, pitch_values, apply_softmax) = if let (Some(yaw), Some(pitch)) = (
            find_f32_tensor(buffer, YAW_ID),
            find_f32_tensor(buffer, PITCH_ID),
        ) {
            (yaw, pitch, true)
        } else if let (Some(yaw), Some(pitch)) = (
            find_f32_tensor(buffer, YAW_SOFTMAXED_ID),
            find_f32_tensor(buffer, PITCH_SOFTMAXED_ID),
        ) {
            (yaw, pitch, false)
        } else {
            gst::trace!(CAT, imp = self, "No yaw/pitch tensor pair found");
            return Ok(gst::FlowSuccess::Ok);
        };

        if yaw_values.len() != pitch_values.len() {
            gst::warning!(CAT, imp = self, "Yaw and pitch have different bin counts");
            return Ok(gst::FlowSuccess::Ok);
        }

        let Some(yaw) = softmax_expectation(
            &yaw_values,
            settings.angle_span,
            settings.angle_offset(),
            apply_softmax,
        ) else {
            gst::warning!(CAT, imp = self, "Invalid yaw values");
            return Ok(gst::FlowSuccess::Ok);
        };
        let Some(pitch) = softmax_expectation(
            &pitch_values,
            settings.angle_span,
            settings.angle_offset(),
            apply_softmax,
        ) else {
            gst::warning!(CAT, imp = self, "Invalid pitch values");
            return Ok(gst::FlowSuccess::Ok);
        };

        // L2CS yaw increases towards image left, unlike orientation metadata.
        let yaw = -yaw;
        let mut rmeta = gst_analytics::AnalyticsRelationMeta::add(buffer);
        if let Err(err) = rmeta.add_orientation_mtd(yaw, pitch, 1.0) {
            gst::warning!(
                CAT,
                imp = self,
                "Failed to add orientation metadata: {}",
                err
            );
        }

        gst::log!(
            CAT,
            imp = self,
            "Added orientation yaw={} pitch={}",
            yaw,
            pitch
        );

        Ok(gst::FlowSuccess::Ok)
    }
}

fn find_f32_tensor(buffer: &gst::BufferRef, tensor_id: &str) -> Option<Vec<f32>> {
    for meta in buffer.iter_meta::<gst_analytics::TensorMeta>() {
        let Some(tensor) = meta.as_slice().iter().find(|tensor| {
            tensor.id() == glib::Quark::from_str(tensor_id)
                && tensor.data_type() == gst_analytics::TensorDataType::Float32
                && tensor.dims_order() == gst_analytics::TensorDimOrder::RowMajor
                && matches!(tensor.dims(), [1, num_bins] if *num_bins > 0)
        }) else {
            continue;
        };

        let Ok(map) = tensor.data().map_readable() else {
            continue;
        };
        let Ok(data) = map.as_slice_of::<f32>() else {
            continue;
        };
        if data.len() != tensor.dims()[1] {
            continue;
        }

        return Some(data.to_vec());
    }

    None
}

/// Maps logits or probabilities to their expected angle.
fn softmax_expectation(
    values: &[f32],
    angle_span: f32,
    angle_offset: f32,
    apply_softmax: bool,
) -> Option<f32> {
    if values.is_empty() {
        return None;
    }

    let weights: Vec<f32> = if apply_softmax {
        let max_value = values.iter().copied().reduce(f32::max)?;
        values
            .iter()
            .map(|&value| {
                if !value.is_finite() {
                    f32::NAN
                } else {
                    (value - max_value).exp()
                }
            })
            .collect()
    } else {
        values.to_vec()
    };

    if weights
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        return None;
    }

    let sum = weights.iter().sum::<f32>();
    if !(sum > 0.0 && sum.is_finite()) {
        return None;
    }

    let weighted_sum = weights
        .iter()
        .enumerate()
        .map(|(index, probability)| probability * index as f32)
        .sum::<f32>();

    let bin_width = angle_span / values.len() as f32;

    Some(weighted_sum / sum * bin_width - angle_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logits_decode_to_their_angle() {
        let logits = [-100.0, -100.0, 100.0, -100.0];
        let angle = softmax_expectation(&logits, 360.0, 180.0, true).unwrap();

        assert!(angle.abs() < 1e-5);
    }

    #[test]
    fn probabilities_decode_without_softmax() {
        let angle = softmax_expectation(&[0.0, 0.0, 1.0, 0.0], 360.0, 180.0, false).unwrap();

        assert!(angle.abs() < 1e-5);
    }

    #[test]
    fn equal_logits_decode_to_center_bin() {
        let angle = softmax_expectation(&[0.0; 90], 360.0, 180.0, true).unwrap();

        assert!((angle - -2.0).abs() < 1e-5);
    }

    #[test]
    fn angle_span_sets_the_bin_width() {
        // 28 bins of 3 degrees spanning 84 degrees, bin 20 is at 20 * 3
        // angle-offset is (28 * 3) / 2 = 42
        let mut probabilities = [0.0; 28];
        probabilities[20] = 1.0;
        let angle = softmax_expectation(&probabilities, 84.0, 42.0, false).unwrap();

        assert!((angle - 18.0).abs() < 1e-5);
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(softmax_expectation(&[], 360.0, 180.0, true).is_none());
        assert!(softmax_expectation(&[0.0, f32::NAN], 360.0, 180.0, true).is_none());
        assert!(softmax_expectation(&[0.0, -1.0], 360.0, 180.0, false).is_none());
    }
}
