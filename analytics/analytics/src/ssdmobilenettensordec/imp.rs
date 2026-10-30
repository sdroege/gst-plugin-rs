// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-ssdmobilenettensordec
 * @see_also: objectdetectionoverlay.
 *
 * Tensor decoder element for [SSD MobileNet](https://arxiv.org/abs/1512.02325) object
 * detection models. The model's own post-processing produces the detection count, boxes,
 * scores and (optionally) classes, so this element only filters them by score and size and
 * attaches the result as object detection metadata.
 *
 * Test image file, model file and labels file can be found here : https://gitlab.collabora.com/gstreamer/onnx-models
 *
 * |[
 * gst-launch-1.0 multifilesrc location=onnx-models/images/bus.jpg \
 *  ! jpegdec ! videoconvertscale \
 *  ! onnxinference execution-provider=cpu model-file=onnx-models/models/ssd_mobilenet_v1_coco.onnx \
 *  ! ssdmobilenettensordec label-file=onnx-models/labels/COCO_classes.txt \
 *  ! objectdetectionoverlay ! videoconvert ! autovideosink
 * ]| This takes a JPEG, performs object detection via `onnxinference` on it, decodes the
 * inferred tensors with `ssdmobilenettensordec` and then overlays the detected objects on the frame
 * via `objectdetectionoverlay`.
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::subclass::prelude::*;
use gst_analytics::prelude::*;
use gst_base::subclass::prelude::*;
use gst_video::{VideoInfo, prelude::*};

use crate::helpers::load_labels;

use std::sync::{Arc, LazyLock, Mutex};

const GROUP_ID: &str = "ssd-mobilenet-v1-variant-1-out";
const BOXES_ID: &str = "ssd-mobilenet-v1-variant-1-out-boxes";
const SCORES_ID: &str = "ssd-mobilenet-v1-variant-1-out-scores";
const NUM_DETECTIONS_ID: &str = "generic-variant-1-out-count";
const CLASSES_ID: &str = "ssd-mobilenet-v1-variant-1-out-classes";

const DEFAULT_SCORE_THRESHOLD: f32 = 0.3;
const DEFAULT_SIZE_THRESHOLD: f32 = 0.9;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "ssdmobilenettensordec",
        gst::DebugColorFlags::empty(),
        Some("SSD mobilenet tensor decoder element"),
    )
});

#[derive(Clone)]
struct Settings {
    label_file: Option<String>,
    labels: Arc<Vec<glib::Quark>>,
    score_threshold: f32,
    size_threshold: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            label_file: None,
            labels: Arc::new(Vec::new()),
            score_threshold: DEFAULT_SCORE_THRESHOLD,
            size_threshold: DEFAULT_SIZE_THRESHOLD,
        }
    }
}

#[derive(Default)]
pub struct SsdMobileNetTensorDec {
    settings: Mutex<Settings>,
    video_info: Mutex<Option<VideoInfo>>,
}

#[glib::object_subclass]
impl ObjectSubclass for SsdMobileNetTensorDec {
    const NAME: &'static str = "GstRsSsdMobileNetTensorDec";
    type Type = super::SsdMobileNetTensorDec;
    type ParentType = gst_base::BaseTransform;
}

impl ObjectImpl for SsdMobileNetTensorDec {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("label-file")
                    .nick("Label file")
                    .blurb("Label file")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecFloat::builder("score-threshold")
                    .nick("Score threshold")
                    .blurb("Threshold for deciding when to remove boxes based on score")
                    .minimum(0.0)
                    .maximum(1.0)
                    .default_value(DEFAULT_SCORE_THRESHOLD)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecFloat::builder("size-threshold")
                    .nick("Size threshold")
                    .blurb("Threshold for deciding when to remove boxes based on proportion of the image")
                    .minimum(0.0)
                    .maximum(1.0)
                    .default_value(DEFAULT_SIZE_THRESHOLD)
                    .mutable_playing()
                    .build(),
            ]
        });

        &PROPERTIES
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "label-file" => {
                let filename = value
                    .get::<Option<String>>()
                    .expect("type checked upstream");
                match filename.as_deref().map(load_labels) {
                    Some(Ok(labels)) => {
                        let mut settings = self.settings.lock().unwrap();
                        settings.label_file = filename;
                        settings.labels = Arc::new(labels);
                    }
                    Some(Err(err)) => {
                        gst::warning!(
                            CAT,
                            imp = self,
                            "Failed to load label file '{filename:?}': {err}"
                        );
                    }
                    None => {
                        gst::warning!(CAT, imp = self, "Label file '{filename:?}' not found!");
                    }
                }
            }
            "score-threshold" => {
                let mut settings = self.settings.lock().unwrap();
                settings.score_threshold = value.get().expect("type checked upstream");
            }
            "size-threshold" => {
                let mut settings = self.settings.lock().unwrap();
                settings.size_threshold = value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "label-file" => settings.label_file.to_value(),
            "score-threshold" => settings.score_threshold.to_value(),
            "size-threshold" => settings.size_threshold.to_value(),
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

impl GstObjectImpl for SsdMobileNetTensorDec {}

impl ElementImpl for SsdMobileNetTensorDec {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "SSD MobileNet Object Detector tensor decoder",
                "Tensordecoder/Video",
                "Apply tensor output from inference to detect objects in video frames",
                "Jeremy Whiting <jeremy.whiting@collabora.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            fn strided_tensor(tensor_id: &str, dims: &[glib::SendValue]) -> gst::Caps {
                gst::Caps::builder("tensor/strided")
                    .field("tensor-id", tensor_id)
                    .field("dims", gst::Array::from_values(dims.iter().cloned()))
                    .field("dims-order", "row-major")
                    .field("type", gst::List::new(["float32", "uint32"]))
                    .build()
            }

            let any = || gst::IntRange::<i32>::new(0, i32::MAX).to_send_value();
            let dynamic_or_one = || gst::IntRange::<i32>::new(0, 1).to_send_value();

            let sink_caps = gst::Caps::builder("video/x-raw")
                .any_features()
                .field(
                    "tensors",
                    gst::Structure::builder("tensorgroups")
                        .field(
                            GROUP_ID,
                            gst::UniqueList::new([
                                strided_tensor(NUM_DETECTIONS_ID, &[dynamic_or_one()]),
                                strided_tensor(SCORES_ID, &[dynamic_or_one(), any()]),
                                strided_tensor(
                                    BOXES_ID,
                                    &[dynamic_or_one(), any(), 4i32.to_send_value()],
                                ),
                                strided_tensor(CLASSES_ID, &[dynamic_or_one(), any()]),
                            ]),
                        )
                        .build(),
                )
                .build();
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &sink_caps,
            )
            .unwrap();

            let src_caps = gst::Caps::builder("video/x-raw").any_features().build();
            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &src_caps,
            )
            .unwrap();

            vec![sink_pad_template, src_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl BaseTransformImpl for SsdMobileNetTensorDec {
    const MODE: gst_base::subclass::BaseTransformMode =
        gst_base::subclass::BaseTransformMode::AlwaysInPlace;
    const PASSTHROUGH_ON_SAME_CAPS: bool = false;
    const TRANSFORM_IP_ON_PASSTHROUGH: bool = true;

    fn set_caps(&self, incaps: &gst::Caps, _outcaps: &gst::Caps) -> Result<(), gst::LoggableError> {
        let info = VideoInfo::from_caps(incaps)
            .map_err(|_| gst::loggable_error!(CAT, "Failed to parse caps {incaps:?}"))?;

        let structure = incaps.structure(0).ok_or_else(|| {
            gst::loggable_error!(CAT, "Failed to get structure from caps {incaps:?}")
        })?;
        let tensorgroups = structure
            .get::<gst::Structure>("tensors")
            .map_err(|_| gst::loggable_error!(CAT, "Failed to get 'tensors' from structure"))?;
        let tensors = tensorgroups
            .get::<gst::UniqueList>(GROUP_ID)
            .map_err(|_| gst::loggable_error!(CAT, "Failed to get 'groups' from tensorgroups"))?;
        // iterate the groups and check the N matches previous values except for num_detections
        let mut n_value = None;
        for tensor in tensors.iter() {
            let data = tensor
                .get::<gst::Caps>()
                .map_err(|_| gst::loggable_error!(CAT, "Failed to get caps from group"))?;
            let data = data
                .structure(0)
                .ok_or_else(|| gst::loggable_error!(CAT, "Failed to get structure from group"))?;
            let tensor_id = data
                .get::<String>("tensor-id")
                .map_err(|_| gst::loggable_error!(CAT, "Failed to get 'tensor-id' from group"))?;
            let shape = data
                .get::<gst::Array>("dims")
                .map_err(|_| gst::loggable_error!(CAT, "Failed to get 'dims' from group"))?;

            if tensor_id == CLASSES_ID || tensor_id == SCORES_ID || tensor_id == BOXES_ID {
                let current_n = shape.get(1).and_then(|v| v.get::<i32>().ok()).unwrap_or(0);
                if current_n == 0 {
                    continue;
                }

                if let Some(n) = n_value {
                    // if n_value is already set check this one against it
                    if current_n != n {
                        return Err(gst::loggable_error!(
                            CAT,
                            "Mismatch in N dimension for group"
                        ));
                    }
                } else {
                    // Keep n_value if it's not 0 or a range
                    n_value = Some(current_n);
                }
            }
        }
        *self.video_info.lock().unwrap() = Some(info);
        Ok(())
    }

    fn transform_ip(
        &self,
        buffer: &mut gst::BufferRef,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let settings = self.settings.lock().unwrap().clone();

        let video_size = self
            .video_info
            .lock()
            .unwrap()
            .as_ref()
            .map(|info| (info.width(), info.height()));

        let Some((width, height)) = video_size else {
            gst::warning!(CAT, imp = self, "No video info");
            return Err(gst::FlowError::NotNegotiated);
        };

        let Some(detections) = with_ssd_tensors(buffer, |tensors| {
            decode_ssd(
                tensors,
                &settings.labels,
                settings.score_threshold,
                settings.size_threshold,
                width,
                height,
            )
        }) else {
            gst::warning!(CAT, imp = self, "missing tensor meta");
            return Ok(gst::FlowSuccess::Ok);
        };

        let mut rmeta = gst_analytics::AnalyticsRelationMeta::add(buffer);
        for d in &detections {
            if rmeta
                .add_od_mtd(d.label, d.x, d.y, d.width, d.height, d.score)
                .is_ok()
            {
                gst::debug!(
                    CAT,
                    imp = self,
                    "Object detected with label : {}, score: {}, bound box: {}x{} at ({},{})",
                    d.label.as_str(),
                    d.score,
                    d.width,
                    d.height,
                    d.x,
                    d.y
                );
            } else {
                gst::warning!(CAT, imp = self, "Could not add detection to meta");
            }
        }

        Ok(gst::FlowSuccess::Ok)
    }
}

struct SsdMobileNetTensors<'a> {
    num_detections: &'a gst_analytics::Tensor,
    scores: &'a gst_analytics::Tensor,
    boxes: &'a gst_analytics::Tensor,
    classes: Option<&'a gst_analytics::Tensor>,
}

/// Call `f` with the SSD tensors of the first tensor meta carrying the boxes, scores and
/// detection count tensors, as either float32 or uint32. The classes tensor is optional.
fn with_ssd_tensors<R>(
    buffer: &gst::BufferRef,
    f: impl FnOnce(&SsdMobileNetTensors<'_>) -> R,
) -> Option<R> {
    for meta in buffer.iter_meta::<gst_analytics::TensorMeta>() {
        if let Some(tensors) = ssd_tensors(&meta) {
            return Some(f(&tensors));
        }
    }

    None
}

fn ssd_tensors(meta: &gst_analytics::TensorMeta) -> Option<SsdMobileNetTensors<'_>> {
    const NUM_DETECTIONS_DIMS: &[usize] = &[1];
    const SCORES_CLASSES_DIMS: &[usize] = &[1, usize::MAX];
    const BOXES_DIMS: &[usize] = &[1, usize::MAX, 4];

    let find = |id: &str, dims: &[usize]| {
        let quark = glib::Quark::from_str(id);
        let tensor = meta.as_slice().iter().find(|t| t.id() == quark)?;
        if tensor.dims().first() != Some(&1) {
            gst::error!(
                CAT,
                "Tensor {id} has unexpected first dimension: {:?}",
                tensor.dims().first()
            );
            return None;
        }

        if [
            gst_analytics::TensorDataType::Float32,
            gst_analytics::TensorDataType::Uint32,
        ]
        .into_iter()
        .any(|data_type| {
            tensor.check_type(data_type, gst_analytics::TensorDimOrder::RowMajor, dims)
        }) {
            Some(tensor)
        } else {
            gst::error!(CAT, "Tensor {id} has unexpected type or dimensions");
            None
        }
    };
    let classes = find(CLASSES_ID, SCORES_CLASSES_DIMS);
    // find() returns None both when a tensor is absent and when it failed
    // validation. Classes are optional, so absence is fine, but a classes
    // tensor that is present and invalid must reject the frame.
    let classes_id = glib::Quark::from_str(CLASSES_ID);
    if classes.is_none() && meta.as_slice().iter().any(|t| t.id() == classes_id) {
        return None;
    }

    Some(SsdMobileNetTensors {
        boxes: find(BOXES_ID, BOXES_DIMS)?,
        scores: find(SCORES_ID, SCORES_CLASSES_DIMS)?,
        num_detections: find(NUM_DETECTIONS_ID, NUM_DETECTIONS_DIMS)?,
        classes,
    })
}

/// A tensor's data mapped for reading, with element access converting between float32 and
/// uint32 as the caller asks.
struct TensorView<'a> {
    data_type: gst_analytics::TensorDataType,
    map: gst::BufferMap<'a, gst::buffer::Readable>,
}

impl<'a> TensorView<'a> {
    fn map(tensor: &'a gst_analytics::Tensor, name: &str) -> Option<Self> {
        let map = tensor
            .data()
            .map_readable()
            .inspect_err(|_| gst::error!(CAT, "Failed to map {name} tensor memory"))
            .ok()?;

        Some(Self {
            data_type: tensor.data_type(),
            map,
        })
    }

    fn bytes_at(&self, index: usize) -> Option<[u8; 4]> {
        let start = index.checked_mul(4)?;
        self.map.get(start..start + 4)?.try_into().ok()
    }

    /// Return all elements of the tensor as f32 values, converting from uint32 if necessary.
    fn f32_all(&self) -> Option<Vec<f32>> {
        if self.data_type != gst_analytics::TensorDataType::Float32
            && self.data_type != gst_analytics::TensorDataType::Uint32
        {
            gst::error!(CAT, "Only float32 or uint32 tensors are understood");
            return None;
        }
        Some(
            self.map
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| {
                    if self.data_type == gst_analytics::TensorDataType::Float32 {
                        f32::from_ne_bytes(*bytes)
                    } else {
                        u32::from_ne_bytes(*bytes) as f32
                    }
                })
                .collect(),
        )
    }

    fn u32_at(&self, index: usize) -> Option<u32> {
        let bytes = self.bytes_at(index)?;
        match self.data_type {
            gst_analytics::TensorDataType::Float32 => Some(f32::from_ne_bytes(bytes) as u32),
            gst_analytics::TensorDataType::Uint32 => Some(u32::from_ne_bytes(bytes)),
            _ => {
                gst::error!(CAT, "Only float32 and uint32 tensors are understood");
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Detection {
    label: glib::Quark,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    score: f32,
}

/// Decode the detections in `tensors` into pixel coordinates for a `width`x`height` frame.
///
/// Boxes are `[ymin, xmin, ymax, xmax]` normalised to the frame. Class ids are 1-based, so
/// class `n` is `labels[n - 1]` and class 0 has the label "0" and classes past the end of
/// the list are now "n" but if no classes are provided, all detections are considered "unknown".
fn decode_ssd(
    tensors: &SsdMobileNetTensors<'_>,
    labels: &[glib::Quark],
    score_threshold: f32,
    size_threshold: f32,
    width: u32,
    height: u32,
) -> Vec<Detection> {
    let Some(num_detections_view) = TensorView::map(tensors.num_detections, "numdetect") else {
        return Vec::new();
    };
    let Some(boxes) = TensorView::map(tensors.boxes, "boxes") else {
        return Vec::new();
    };
    let Some(scores) = TensorView::map(tensors.scores, "scores") else {
        return Vec::new();
    };
    let classes = match tensors.classes {
        Some(classes) => match TensorView::map(classes, "classes") {
            Some(view) => Some(view),
            None => return Vec::new(),
        },
        None => None,
    };

    let Some(claimed) = num_detections_view.u32_at(0) else {
        gst::error!(CAT, "Failed to get the number of detections");
        return Vec::new();
    };

    gst::log!(CAT, "Model claims {claimed} detections");
    let mut num_detections = (claimed as usize)
        .min(tensors.scores.dims()[1])
        .min(tensors.boxes.dims()[1]);
    if let Some(classes) = tensors.classes {
        num_detections = num_detections.min(classes.dims()[1]);
    }
    gst::log!(
        CAT,
        "Model really has {num_detections} detections ({} scores, {} boxes, {} classes)",
        tensors.scores.dims()[1],
        tensors.boxes.dims()[1],
        tensors.classes.map_or(0, |c| c.dims()[1]),
    );

    let w = width as f32;
    let h = height as f32;
    let mut detections = Vec::new();

    let Some(score_values) = scores.f32_all() else {
        return Vec::new();
    };
    let Some(box_values) = boxes.f32_all() else {
        return Vec::new();
    };
    for (i, (chunk, score)) in box_values
        .as_chunks::<4>()
        .0
        .iter()
        .zip(score_values.iter().copied())
        .take(num_detections)
        .enumerate()
    {
        gst::log!(CAT, "Detection {i} score is {score}");
        if score < score_threshold {
            continue;
        }

        let [ymin, xmin, ymax, xmax] = *chunk;

        // The box is given by its corners, so its proportion of the image is the area between
        // them, not the product of the bottom-right corner's coordinates.
        let box_width = (xmax.clamp(0.0, 1.0) - xmin.clamp(0.0, 1.0)).max(0.0);
        let box_height = (ymax.clamp(0.0, 1.0) - ymin.clamp(0.0, 1.0)).max(0.0);
        let size = box_width * box_height;
        if size > size_threshold {
            gst::log!(
                CAT,
                "Object at ({box_width}x{box_height})={size} > {size_threshold}, skipping",
            );
            continue;
        }

        let class_number = classes.as_ref().and_then(|classes| classes.u32_at(i));

        let label = match class_number {
            Some(class) => {
                let index = class.checked_sub(1);
                let found = index.and_then(|i| labels.get(i as usize));
                found
                    .copied()
                    .unwrap_or_else(|| glib::Quark::from_str(class.to_string()))
            }
            None => glib::Quark::from_static_str(glib::gstr!("unknown")),
        };

        let x = (xmin * w) as i32;
        let y = (ymin * h) as i32;

        detections.push(Detection {
            label,
            x,
            y,
            width: (xmax * w - x as f32) as i32,
            height: (ymax * h - y as f32) as i32,
            score,
        });
    }

    detections
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Once;

    fn ensure_gstreamer_initialized() {
        static GST_INIT: Once = Once::new();
        GST_INIT.call_once(|| {
            gst::init().expect("Failed to initialize GStreamer for tests");
        });
    }

    fn f32_tensor(id: &'static str, dims: &[usize], values: &[f32]) -> gst_analytics::Tensor {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
        gst_analytics::Tensor::new_simple(
            glib::Quark::from_str(id),
            gst_analytics::TensorDataType::Float32,
            gst::Buffer::from_mut_slice(bytes),
            gst_analytics::TensorDimOrder::RowMajor,
            dims,
        )
    }

    fn u32_tensor(id: &'static str, dims: &[usize], values: &[u32]) -> gst_analytics::Tensor {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
        gst_analytics::Tensor::new_simple(
            glib::Quark::from_str(id),
            gst_analytics::TensorDataType::Uint32,
            gst::Buffer::from_mut_slice(bytes),
            gst_analytics::TensorDimOrder::RowMajor,
            dims,
        )
    }

    /// Owns a full set of float32 SSD tensors for `boxes.len()` detections.
    struct Fixture {
        num_detections: gst_analytics::Tensor,
        scores: gst_analytics::Tensor,
        boxes: gst_analytics::Tensor,
        classes: gst_analytics::Tensor,
    }

    impl Fixture {
        fn new(count: f32, scores: &[f32], boxes: &[[f32; 4]], classes: &[f32]) -> Self {
            let n = scores.len();
            let boxes: Vec<f32> = boxes.iter().flatten().copied().collect();
            Self {
                num_detections: f32_tensor(NUM_DETECTIONS_ID, &[1], &[count]),
                scores: f32_tensor(SCORES_ID, &[1, n], scores),
                boxes: f32_tensor(BOXES_ID, &[1, n, 4], &boxes),
                classes: f32_tensor(CLASSES_ID, &[1, n], classes),
            }
        }

        fn tensors(&self) -> SsdMobileNetTensors<'_> {
            SsdMobileNetTensors {
                num_detections: &self.num_detections,
                scores: &self.scores,
                boxes: &self.boxes,
                classes: Some(&self.classes),
            }
        }
    }

    fn labels() -> Vec<glib::Quark> {
        ["person", "bicycle", "car"]
            .into_iter()
            .map(glib::Quark::from_str)
            .collect()
    }

    #[test]
    fn decodes_box_and_label() {
        ensure_gstreamer_initialized();
        let f = Fixture::new(1.0, &[0.8], &[[0.25, 0.1, 0.75, 0.5]], &[3.0]);

        let detections = decode_ssd(&f.tensors(), &labels(), 0.3, 0.9, 640, 480);

        assert_eq!(
            detections,
            vec![Detection {
                label: glib::Quark::from_str("car"),
                x: 64,
                y: 120,
                width: 256,
                height: 240,
                score: 0.8,
            }]
        );
    }

    #[test]
    fn score_threshold_is_inclusive() {
        ensure_gstreamer_initialized();
        let b = [0.1, 0.1, 0.2, 0.2];
        let f = Fixture::new(3.0, &[0.29, 0.3, 0.31], &[b, b, b], &[1.0, 1.0, 1.0]);

        let detections = decode_ssd(&f.tensors(), &labels(), 0.3, 0.9, 100, 100);

        let scores: Vec<f32> = detections.iter().map(|d| d.score).collect();
        assert_eq!(scores, vec![0.3, 0.31]);
    }

    #[test]
    fn size_threshold_drops_large_boxes() {
        ensure_gstreamer_initialized();
        let f = Fixture::new(
            2.0,
            &[0.9, 0.9],
            &[[0.0, 0.0, 0.97, 0.97], [0.1, 0.1, 0.2, 0.2]],
            &[1.0, 2.0],
        );

        let detections = decode_ssd(&f.tensors(), &labels(), 0.3, 0.9, 100, 100);

        assert_eq!(detections.len(), 1);
        assert_eq!(detections[0].label, glib::Quark::from_str("bicycle"));
    }

    #[test]
    fn size_threshold_keeps_small_box_in_bottom_right_corner() {
        ensure_gstreamer_initialized();
        // Covers under 1% of the image, but xmax * ymax is 0.96.
        let f = Fixture::new(1.0, &[0.9], &[[0.9, 0.9, 0.98, 0.98]], &[1.0]);

        let detections = decode_ssd(&f.tensors(), &labels(), 0.3, 0.9, 100, 100);

        assert_eq!(detections.len(), 1);
        assert_eq!(detections[0].label, glib::Quark::from_str("person"));
    }

    #[test]
    fn count_is_clamped_to_tensor_size() {
        ensure_gstreamer_initialized();
        let b = [0.1, 0.1, 0.2, 0.2];
        let f = Fixture::new(100.0, &[0.9, 0.9], &[b, b], &[1.0, 1.0]);

        let detections = decode_ssd(&f.tensors(), &labels(), 0.3, 0.9, 100, 100);

        assert_eq!(detections.len(), 2);
    }

    #[test]
    fn unknown_classes_and_missing_labels_are_correct() {
        ensure_gstreamer_initialized();
        let b = [0.1, 0.1, 0.2, 0.2];
        let f = Fixture::new(3.0, &[0.9, 0.9, 0.9], &[b, b, b], &[0.0, 4.0, 1.0]);

        let with_labels = decode_ssd(&f.tensors(), &labels(), 0.3, 0.9, 100, 100);
        let label_list: Vec<_> = with_labels.iter().map(|d| d.label).collect();
        assert_eq!(
            label_list,
            vec![
                glib::Quark::from_str("0"),
                glib::Quark::from_str("4"),
                glib::Quark::from_str("person")
            ]
        );

        let without_labels = decode_ssd(&f.tensors(), &[], 0.3, 0.9, 100, 100);
        let label_list: Vec<_> = without_labels.iter().map(|d| d.label).collect();
        assert_eq!(
            label_list,
            vec![
                glib::Quark::from_str("0"),
                glib::Quark::from_str("4"),
                glib::Quark::from_str("1")
            ]
        );

        let mut no_classes = f.tensors();
        no_classes.classes = None;
        let without_classes = decode_ssd(&no_classes, &labels(), 0.3, 0.9, 100, 100);
        assert_eq!(without_classes.len(), 3);
        assert!(
            without_classes
                .iter()
                .all(|d| d.label == glib::Quark::from_str("unknown"))
        );
    }

    #[test]
    fn uint32_count_and_classes() {
        ensure_gstreamer_initialized();
        let f = Fixture::new(0.0, &[0.9], &[[0.1, 0.1, 0.2, 0.2]], &[0.0]);
        let num_detections = u32_tensor(NUM_DETECTIONS_ID, &[1], &[1]);
        let classes = u32_tensor(CLASSES_ID, &[1, 1], &[2]);

        let tensors = SsdMobileNetTensors {
            num_detections: &num_detections,
            classes: Some(&classes),
            ..f.tensors()
        };
        let detections = decode_ssd(&tensors, &labels(), 0.3, 0.9, 100, 100);

        assert_eq!(detections.len(), 1);
        assert_eq!(detections[0].label, glib::Quark::from_str("bicycle"));
    }

    #[test]
    fn finds_tensors_in_meta() {
        ensure_gstreamer_initialized();
        let f = Fixture::new(1.0, &[0.9], &[[0.1, 0.1, 0.2, 0.2]], &[1.0]);

        let mut buffer = gst::Buffer::new();
        {
            let buffer = buffer.get_mut().unwrap();
            let mut meta = gst_analytics::TensorMeta::add(buffer);
            meta.set(glib::Slice::from(vec![
                f.boxes.clone(),
                f.scores.clone(),
                f.num_detections.clone(),
            ]));
        }

        assert_eq!(
            with_ssd_tensors(&buffer, |tensors| tensors.classes.is_none()),
            Some(true)
        );

        let mut incomplete = gst::Buffer::new();
        {
            let incomplete = incomplete.get_mut().unwrap();
            let mut meta = gst_analytics::TensorMeta::add(incomplete);
            meta.set(glib::Slice::from(vec![f.boxes.clone(), f.scores.clone()]));
        }
        assert!(with_ssd_tensors(&incomplete, |_| ()).is_none());
    }
}
