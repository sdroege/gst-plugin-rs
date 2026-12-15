// Copyright (C) 2026 Collabora
//  @author: Daniel Morin <daniel.morin@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;
use gst_analytics::*;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstanalyticsconverters::plugin_register_static().unwrap();
    });
}

fn harness(fields: Option<&str>) -> gst_check::Harness {
    let mut h = gst_check::Harness::new("clsmtd2text");
    if let Some(fields) = fields {
        let element = h.element().unwrap();
        element.set_property_from_str("common-fields", fields);
    }
    h.set_src_caps_str("video/x-raw,format=GRAY8,width=2,height=2,framerate=25/1");
    h
}

fn input_buffer(
    add: impl FnOnce(&mut gst::MetaRefMut<AnalyticsRelationMeta, gst::meta::Standalone>),
) -> gst::Buffer {
    let mut buffer = gst::Buffer::with_size(4).unwrap();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(gst::ClockTime::from_mseconds(40));
        buffer.set_duration(gst::ClockTime::from_mseconds(20));
        let mut rmeta = AnalyticsRelationMeta::add(buffer);
        add(&mut rmeta);
    }
    buffer
}

fn text(buffer: &gst::Buffer) -> String {
    let map = buffer.map_readable().unwrap();
    String::from_utf8(map.to_vec()).unwrap()
}

#[test]
fn test_classification() {
    init();
    let mut h = harness(None);

    let input = input_buffer(|rmeta| {
        rmeta
            .add_one_cls_mtd(0.9, glib::Quark::from_str("cat"))
            .unwrap();
    });
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(text(&out), "cat,0.900\n");
    assert_eq!(out.pts(), Some(gst::ClockTime::from_mseconds(40)));
    assert_eq!(out.duration(), Some(gst::ClockTime::from_mseconds(20)));

    let caps = h.sinkpad().unwrap().current_caps().unwrap();
    assert_eq!(
        caps,
        gst::Caps::builder("text/x-raw")
            .field("format", "utf8")
            .build()
    );
}

#[test]
fn test_quoting() {
    init();
    let mut h = harness(None);

    let input = input_buffer(|rmeta| {
        rmeta
            .add_one_cls_mtd(0.9, glib::Quark::from_str("cat, \"the\" cat"))
            .unwrap();
    });
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(text(&out), "\"cat, \"\"the\"\" cat\",0.900\n");
}

#[test]
fn test_quoting_surrounding_whitespace() {
    init();
    let mut h = harness(None);

    let input = input_buffer(|rmeta| {
        rmeta
            .add_cls_mtd(
                &[0.6, 0.3, 0.1],
                &[
                    glib::Quark::from_str(" cat"),
                    glib::Quark::from_str("dog\t"),
                    glib::Quark::from_str("dog cat"),
                ],
            )
            .unwrap();
    });
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(text(&out), "\" cat\",0.600,\"dog\t\",0.300,dog cat,0.100\n");
}

#[test]
fn test_all_fields() {
    init();
    let mut h = harness(Some("pts+type+id"));

    let mut id = 0;
    let input = input_buffer(|rmeta| {
        id = rmeta
            .add_one_cls_mtd(0.9, glib::Quark::from_str("cat"))
            .unwrap()
            .id();
    });
    let type_name = {
        let rmeta = input.meta::<AnalyticsRelationMeta>().unwrap();
        rmeta
            .iter::<AnalyticsClassificationMtd>()
            .next()
            .unwrap()
            .type_name()
    };
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(
        text(&out),
        format!(
            "{},{type_name},{id},cat,0.900\n",
            gst::ClockTime::from_mseconds(40).nseconds()
        )
    );
}

#[test]
fn test_delimiter_escaping() {
    init();
    let mut h = harness(Some("pts+id"));
    h.element().unwrap().set_property("delimiter", ";");
    assert_eq!(h.element().unwrap().property::<String>("delimiter"), ";");

    let mut id = 0;
    let input = input_buffer(|rmeta| {
        id = rmeta
            .add_cls_mtd(
                &[0.6, 0.3],
                &[
                    glib::Quark::from_str("dog, cat"),
                    glib::Quark::from_str("a;b"),
                ],
            )
            .unwrap()
            .id();
    });
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(
        text(&out),
        format!(
            "{};{id};dog, cat;0.600;\"a;b\";0.300\n",
            gst::ClockTime::from_mseconds(40).nseconds()
        )
    );
}

#[test]
fn test_delimiter_validation() {
    init();
    let h = harness(None);
    let element = h.element().unwrap();

    for valid in [";", "\t", "|", ","] {
        element.set_property("delimiter", valid);
        assert_eq!(element.property::<String>("delimiter"), valid);
    }

    // Invalid values keep the previous delimiter
    for invalid in ["", ";;", "1", "a", ".", " ", "\"", "\r", "\n"] {
        element.set_property("delimiter", invalid);
        assert_eq!(element.property::<String>("delimiter"), ",");
    }
}

#[test]
fn test_multi_class() {
    init();
    let mut h = harness(None);

    let input = input_buffer(|rmeta| {
        rmeta
            .add_cls_mtd(
                &[0.6, 0.3],
                &[glib::Quark::from_str("cat"), glib::Quark::from_str("dog")],
            )
            .unwrap();
    });
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(text(&out), "cat,0.600,dog,0.300\n");
}

#[test]
fn test_multiple_mtds() {
    init();
    let mut h = harness(None);

    let input = input_buffer(|rmeta| {
        rmeta
            .add_one_cls_mtd(0.9, glib::Quark::from_str("cat"))
            .unwrap();
        rmeta
            .add_one_cls_mtd(0.8, glib::Quark::from_str("dog"))
            .unwrap();
    });
    h.push(input).unwrap();

    let out = h.pull().unwrap();
    assert_eq!(text(&out), "cat,0.900\ndog,0.800\n");
    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
fn test_gap_without_mtd() {
    init();
    let mut h = harness(None);

    let mut input = gst::Buffer::with_size(4).unwrap();
    {
        let input = input.get_mut().unwrap();
        input.set_pts(gst::ClockTime::from_mseconds(40));
        input.set_duration(gst::ClockTime::from_mseconds(20));
    }
    h.push(input).unwrap();
    assert_eq!(h.buffers_in_queue(), 0);

    let gap = loop {
        let event = h.pull_event().unwrap();
        if let gst::EventView::Gap(gap) = event.view() {
            break gap.get();
        }
    };
    assert_eq!(
        gap,
        (
            gst::ClockTime::from_mseconds(40),
            Some(gst::ClockTime::from_mseconds(20))
        )
    );
}
