// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

#![cfg(target_os = "windows")]

use std::io::{BufReader, BufWriter};
use std::path::Path;

use gst_analytics::prelude::*;
use gst_analytics::{AnalyticsRelationMeta, RelTypes};

const WIDTH: usize = 320;
const HEIGHT: usize = 240;
const PIXEL_TOLERANCE: u8 = 8;

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // SAFETY: All tests in this binary run this before starting any pipeline.
        unsafe { std::env::set_var("GST_OVERLAYS_EMBEDDED_FONT", "1") };
        gst::init().unwrap();
        gstoverlays::plugin_register_static().expect("overlays test");
    });
}

fn render_scene(build_meta: impl FnOnce(&mut gst::BufferRef)) -> Vec<u8> {
    init();

    let caps = format!("video/x-raw,format=BGRA,width={WIDTH},height={HEIGHT},framerate=1/1");
    let mut harness = gst_check::Harness::new("analyticstextoverlay");
    harness.set_src_caps_str(&caps);
    harness.set_sink_caps_str(&caps);

    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    assert!(harness.push_event(gst::event::Segment::builder(&segment).build()));

    let mut data = vec![0; WIDTH * HEIGHT * 4];
    for (i, pixel) in data.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i % WIDTH, i / WIDTH);
        pixel.copy_from_slice(&[
            (x * 255 / (WIDTH - 1)) as u8,
            (y * 255 / (HEIGHT - 1)) as u8,
            128,
            255,
        ]);
    }
    let mut buffer = gst::Buffer::from_mut_slice(data);
    let input = buffer.get_mut().unwrap();
    input.set_pts(gst::ClockTime::ZERO);
    build_meta(input);

    let output = harness.push_and_pull(buffer).unwrap();
    let mut rgba = output.map_readable().unwrap().as_slice().to_vec();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    rgba
}

fn assert_matches_golden(name: &str, actual: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(format!("{name}.png"));
    if std::env::var_os("BLESS_GOLDEN").is_some() {
        let file = BufWriter::new(std::fs::File::create(path).unwrap());
        let mut encoder = png::Encoder::new(file, WIDTH as u32, HEIGHT as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(actual)
            .unwrap();
        return;
    }

    let file = std::fs::File::open(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let mut reader = png::Decoder::new(BufReader::new(file)).read_info().unwrap();
    let mut golden = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut golden).unwrap();
    assert_eq!((info.width as usize, info.height as usize), (WIDTH, HEIGHT));
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    assert_eq!(actual.len(), info.buffer_size());

    let max_diff = actual
        .iter()
        .zip(&golden)
        .map(|(actual, expected)| actual.abs_diff(*expected))
        .max()
        .unwrap();
    assert!(
        max_diff <= PIXEL_TOLERANCE,
        "{name}: maximum channel difference {max_diff}"
    );
}

#[test]
fn golden_textoverlay_rotated_box() {
    let rgba = render_scene(|buffer| {
        let mut meta = AnalyticsRelationMeta::add(buffer);
        let detection = meta
            .add_oriented_od_mtd(glib::Quark::from_str("text"), 96, 80, 120, 34, -0.22, 0.98)
            .unwrap()
            .id();
        let text = meta.add_text_mtd("Serial 204", 0.97).unwrap().id();
        meta.set_relation(RelTypes::IS_PART_OF, text, detection)
            .unwrap();
    });
    assert_matches_golden("textoverlay_rotated_box_windows", &rgba);
}

#[test]
fn golden_textoverlay_fallback() {
    let rgba = render_scene(|buffer| {
        let mut meta = AnalyticsRelationMeta::add(buffer);
        meta.add_text_mtd("A longer line of text without a detected region", 0.95)
            .unwrap();
        meta.add_text_mtd("Second line", 0.99).unwrap();
    });
    assert_matches_golden("textoverlay_fallback_windows", &rgba);
}
