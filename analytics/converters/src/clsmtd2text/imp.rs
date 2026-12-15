// Copyright (C) 2026 Collabora
//  @author: Daniel Morin <daniel.morin@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/**
 * SECTION:element-clsmtd2text
 * @see_also: classifiertensordec
 *
 * `clsmtd2text` converts classification metadata (`GstAnalyticsClsMtd`) into text, where default
 * format is CSV line per classification Mtd. The metadata is read from the
 * `GstAnalyticsRelationMeta` attached to buffers of any media type.
 *
 * Each line is written as `label,confidence[,label,confidence...]`. The `common-fields` property
 * adds columns in front of it: the buffer PTS in nanoseconds, the Mtd type name and the Mtd id, in
 * that order.
 *
 * Columns are separated by a comma by default. The `delimiter` property can
 * also be set to `;`, `|` or a tab. Other values are rejected.
 *
 * Input buffers without any classification Mtd produce no text, a GAP event is pushed downstream
 * instead.
 *
 * ## Example launch line
 *
 * ```shell
 * gst-launch-1.0 filesrc location=cat.jpg ! jpegdec ! videoconvertscale ! \
 *   onnxinference model-file=mobilenet_v2.onnx ! \
 *   classifiertensordec labels-file=synset.txt ! \
 *   clsmtd2text ! filesink location=labels.csv
 * ```
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_analytics::*;
use std::fmt::Write;
use std::sync::LazyLock;
use std::sync::Mutex;

#[glib::flags(name = "GstClsMtd2TextCommonFields")]
pub enum ClsMtd2TextCommonFields {
    #[flags_value(name = "Buffer PTS in nanoseconds", nick = "pts")]
    PTS = 0b0000_0001,
    #[flags_value(name = "Analytics Mtd type name", nick = "type")]
    TYPE = 0b0000_0010,
    #[flags_value(name = "Analytics Mtd id", nick = "id")]
    ID = 0b0000_0100,
}

const DEFAULT_COMMON_FIELDS: ClsMtd2TextCommonFields = ClsMtd2TextCommonFields::empty();

const DEFAULT_DELIMITER: char = ',';
const VALID_DELIMITERS: [char; 4] = [',', ';', '\t', '|'];

#[derive(Debug, Clone, Copy)]
struct Settings {
    common_fields: ClsMtd2TextCommonFields,
    delimiter: char,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            common_fields: DEFAULT_COMMON_FIELDS,
            delimiter: DEFAULT_DELIMITER,
        }
    }
}

pub struct ClsMtd2Text {
    sinkpad: gst::Pad,
    srcpad: gst::Pad,
    settings: Mutex<Settings>,
}

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "clsmtd2text",
        gst::DebugColorFlags::empty(),
        Some("ClsMtd metadata to text"),
    )
});

static SRC_CAPS: LazyLock<gst::Caps> = LazyLock::new(|| {
    gst::Caps::builder("text/x-raw")
        .field("format", "utf8")
        .build()
});

#[glib::object_subclass]
impl ObjectSubclass for ClsMtd2Text {
    const NAME: &'static str = "GstClsMtd2Text";
    type Type = super::ClsMtd2Text;
    type ParentType = gst::Element;

    fn with_class(klass: &Self::Class) -> Self {
        let templ = klass.pad_template("sink").unwrap();
        let sinkpad = gst::Pad::builder_from_template(&templ)
            .chain_function(|pad, parent, buffer| {
                ClsMtd2Text::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |this| this.sink_chain(pad, buffer),
                )
            })
            .event_function(|pad, parent, event| {
                ClsMtd2Text::catch_panic_pad_function(
                    parent,
                    || false,
                    |this| this.sink_event(pad, event),
                )
            })
            .query_function(|pad, parent, query| {
                ClsMtd2Text::catch_panic_pad_function(
                    parent,
                    || false,
                    |this| this.sink_query(pad, query),
                )
            })
            .build();
        let templ = klass.pad_template("src").unwrap();
        let srcpad = gst::Pad::builder_from_template(&templ).build();

        Self {
            sinkpad,
            srcpad,
            settings: Mutex::new(Settings::default()),
        }
    }
}

impl ObjectImpl for ClsMtd2Text {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecFlags::builder::<ClsMtd2TextCommonFields>("common-fields")
                    .default_value(DEFAULT_COMMON_FIELDS)
                    .nick("Common fields")
                    .blurb("Extra fields to write before the labels and confidences")
                    .mutable_playing()
                    .build(),
                glib::ParamSpecString::builder("delimiter")
                    .nick("Delimiter")
                    .blurb("Character used to separate the columns: ',', ';', '|' or a tab")
                    .default_value(Some(","))
                    .mutable_playing()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "common-fields" => {
                let mut settings = self.settings.lock().unwrap();
                settings.common_fields = value.get().expect("type checked upstream");
            }
            "delimiter" => {
                let delimiter = value
                    .get::<Option<&str>>()
                    .expect("type checked upstream")
                    .unwrap_or(",");
                match delimiter.parse::<char>() {
                    Ok(c) if VALID_DELIMITERS.contains(&c) => {
                        self.settings.lock().unwrap().delimiter = c;
                    }
                    _ => {
                        gst::warning!(
                            CAT,
                            imp = self,
                            "Invalid delimiter {delimiter:?}, it must be one of {VALID_DELIMITERS:?}"
                        );
                    }
                }
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "common-fields" => self.settings.lock().unwrap().common_fields.to_value(),
            "delimiter" => self
                .settings
                .lock()
                .unwrap()
                .delimiter
                .to_string()
                .to_value(),
            _ => unimplemented!(),
        }
    }

    fn constructed(&self) {
        self.parent_constructed();

        let obj = self.obj();
        obj.add_pad(&self.sinkpad).unwrap();
        obj.add_pad(&self.srcpad).unwrap();
    }
}

impl GstObjectImpl for ClsMtd2Text {}

impl ElementImpl for ClsMtd2Text {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Classification metadata to text",
                "Converter/Analytics/Text",
                "Convert classification metadata to text",
                "Daniel Morin <daniel.morin@collabora.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::new_any(),
            )
            .unwrap();

            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &SRC_CAPS,
            )
            .unwrap();

            vec![src_pad_template, sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

fn write_csv_field(out: &mut String, s: &str, delimiter: char) {
    if s.contains([delimiter, '"', '\n', '\r']) || s.trim() != s {
        out.push('"');
        for c in s.chars() {
            if c == '"' {
                out.push('"');
            }
            out.push(c);
        }
        out.push('"');
    } else {
        out.push_str(s);
    }
}

fn write_cls(
    out: &mut String,
    cls: &AnalyticsMtdRef<'_, AnalyticsClassificationMtd>,
    delimiter: char,
) {
    for i in 0..cls.len() {
        if i > 0 {
            out.push(delimiter);
        }
        write_csv_field(out, cls.quark(i).as_str(), delimiter);
        write!(out, "{delimiter}{:.3}", cls.level(i)).unwrap();
    }
}

impl ClsMtd2Text {
    fn sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        use gst::EventView;

        gst::log!(CAT, obj = pad, "Handling event {event:?}");

        match event.view() {
            EventView::Caps(_) => {
                if self.srcpad.current_caps().is_none() {
                    self.srcpad.push_event(gst::event::Caps::new(&SRC_CAPS))
                } else {
                    true
                }
            }
            _ => gst::Pad::event_default(pad, Some(&*self.obj()), event),
        }
    }

    fn sink_query(&self, pad: &gst::Pad, query: &mut gst::QueryRef) -> bool {
        use gst::QueryViewMut;

        match query.view_mut() {
            QueryViewMut::Allocation(_) => false,
            _ => gst::Pad::query_default(pad, Some(&*self.obj()), query),
        }
    }

    fn sink_chain(
        &self,
        _pad: &gst::Pad,
        buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let (fields, delimiter) = {
            let settings = self.settings.lock().unwrap();
            (settings.common_fields, settings.delimiter)
        };
        let delim = delimiter.to_string();
        let mut text = String::new();

        if let Some(rmeta) = buffer.meta::<AnalyticsRelationMeta>() {
            for cls in rmeta.iter::<AnalyticsClassificationMtd>() {
                let mut sep = "";
                if fields.contains(ClsMtd2TextCommonFields::PTS) {
                    if let Some(pts) = buffer.pts() {
                        write!(text, "{}", pts.nseconds()).unwrap();
                    }
                    sep = &delim;
                }
                if fields.contains(ClsMtd2TextCommonFields::TYPE) {
                    text.push_str(sep);
                    write_csv_field(&mut text, cls.type_name(), delimiter);
                    sep = &delim;
                }
                if fields.contains(ClsMtd2TextCommonFields::ID) {
                    write!(text, "{sep}{}", cls.id()).unwrap();
                    sep = &delim;
                }
                text.push_str(sep);
                write_cls(&mut text, &cls, delimiter);
                text.push('\n');
            }
        }

        if text.is_empty() {
            if let Some(pts) = buffer.pts() {
                gst::trace!(CAT, imp = self, "No supported Mtd, pushing gap at {pts}");
                self.srcpad.push_event(
                    gst::event::Gap::builder(pts)
                        .duration(buffer.duration())
                        .build(),
                );
            }
            return Ok(gst::FlowSuccess::Ok);
        }

        gst::trace!(CAT, imp = self, "Pushing text {text:?}");

        let mut out = gst::Buffer::from_mut_slice(text.into_bytes());
        {
            let out = out.get_mut().unwrap();
            out.set_pts(buffer.pts());
            out.set_dts(buffer.dts());
            out.set_duration(buffer.duration());
        }

        self.srcpad.push(out)
    }
}
