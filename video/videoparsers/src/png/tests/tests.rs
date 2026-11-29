// GStreamer PNG image parser - unit tests
//
// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;

use std::path::PathBuf;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        crate::plugin_register_static().expect("pngparse test");
    });
}

#[derive(Debug, PartialEq)]
enum FileMode {
    Pull,
    Push,
    PushWithCaps(gst::Caps),
    PushWithBlocksize(u32),
}

// Setting blocksize implies forcing filesrc to operate in push mode
fn parse_file(filename: &str, mode: FileMode) -> Vec<gst::Sample> {
    let pipeline = gst::Pipeline::default();

    let input_path = {
        let mut r = PathBuf::new();
        r.push(env!("CARGO_MANIFEST_DIR"));
        r.push("src");
        r.push("png");
        r.push("tests");
        r.push(filename);
        r
    };

    gst::info!(
        crate::png::pngparse::CAT,
        "Test file: {input_path:?}, mode: {mode:?}"
    );

    let blocksize = match mode {
        FileMode::Pull | FileMode::Push => None,
        FileMode::PushWithCaps(_) => None,
        FileMode::PushWithBlocksize(blocksize) => Some(blocksize),
    };

    let src = gst::ElementFactory::make("filesrc")
        .property("location", input_path.to_str().unwrap())
        .property_if_some("blocksize", blocksize)
        .build()
        .unwrap();

    if mode != FileMode::Pull {
        // Drop scheduling queries on filesrc's src pad to force filesrc into push mode
        let src_pad = src.static_pad("src").expect("source pad");
        src_pad.add_probe(gst::PadProbeType::QUERY_UPSTREAM, move |_pad, info| {
            if let Some(gst::PadProbeData::Query(query)) = info.data.as_ref()
                && let gst::QueryView::Scheduling(_) = query.view()
            {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        });
    }

    let caps = match mode {
        FileMode::Pull | FileMode::Push => None,
        FileMode::PushWithCaps(caps) => Some(caps),
        FileMode::PushWithBlocksize(_) => None,
    };

    let filter = gst::ElementFactory::make("capsfilter")
        .property_if_some("caps", caps)
        .build()
        .unwrap();

    let parser = gst::ElementFactory::make("pngparse2").build().unwrap();

    let sink = gst_app::AppSink::builder().build();

    pipeline
        .add_many([&src, &filter, &parser, sink.upcast_ref()])
        .expect("add");

    gst::Element::link_many([&src, &filter, &parser, sink.upcast_ref()]).expect("link");

    pipeline.set_state(gst::State::Playing).unwrap();

    let mut samples = vec![];

    while let Ok(sample) = sink.pull_sample() {
        println!("sample: {sample:?}");
        samples.push(sample);
    }

    pipeline.set_state(gst::State::Null).unwrap();

    samples
}

#[test]
fn test_pngparse_single_image() {
    init();

    for mode in [
        FileMode::Pull,
        FileMode::Push,
        FileMode::PushWithBlocksize(1),
        FileMode::PushWithBlocksize(33),
    ] {
        let samples = parse_file("single-64x48.png", mode);

        assert_eq!(samples.len(), 1);

        let sample = &samples[0];

        let buffer = sample.buffer().unwrap();
        assert_eq!(buffer.size(), 828);
    }
}

#[test]
fn test_pngparse_single_image_with_junk_at_start() {
    init();

    let caps64x48 = gst::Caps::builder("image/png")
        .field("width", 64i32)
        .field("height", 48i32)
        .field("parsed", true)
        .build();

    for mode in [
        FileMode::Pull,
        FileMode::Push,
        FileMode::PushWithBlocksize(1),
        FileMode::PushWithBlocksize(33),
    ] {
        let samples = parse_file("single-64x48-with-junk-at-start.png", mode);

        assert_eq!(samples.len(), 1);

        let sample = &samples[0];

        let buffer = sample.buffer().unwrap();
        assert_eq!(buffer.size(), 828);
        let caps = sample.caps().unwrap();
        assert_eq!(caps, &caps64x48);
    }
}

#[test]
fn test_pngparse_multiple_64x48_with_junk_in_middle_and_end() {
    init();

    let caps64x48 = gst::Caps::builder("image/png")
        .field("width", 64i32)
        .field("height", 48i32)
        .field("parsed", true)
        .build();

    for mode in [
        FileMode::Pull,
        FileMode::Push,
        FileMode::PushWithBlocksize(1),
        FileMode::PushWithBlocksize(33),
    ] {
        let samples = parse_file("multiple-64x48-with-junk-in-middle-and-end.png", mode);

        assert_eq!(samples.len(), 2);

        {
            let buffer1 = samples[0].buffer().unwrap();
            assert_eq!(buffer1.size(), 828);
            let caps1 = samples[0].caps().unwrap();
            assert_eq!(caps1, &caps64x48);
        }
        {
            let buffer2 = &samples[1].buffer().unwrap();
            assert_eq!(buffer2.size(), 828);
            let caps2 = samples[1].caps().unwrap();
            assert_eq!(caps2, &caps64x48);
        }
    }
}

#[test]
fn test_pngparse_resolution_change() {
    init();

    let caps64x48 = gst::Caps::builder("image/png")
        .field("width", 64i32)
        .field("height", 48i32)
        .field("parsed", true)
        .build();

    let caps192x108 = gst::Caps::builder("image/png")
        .field("width", 192i32)
        .field("height", 108i32)
        .field("parsed", true)
        .build();

    for mode in [
        FileMode::Pull,
        FileMode::Push,
        FileMode::PushWithBlocksize(1),
        FileMode::PushWithBlocksize(33),
    ] {
        let samples = parse_file("multiple-64x48-changing-to-192x108.png", mode);

        assert_eq!(samples.len(), 2);

        {
            let buffer1 = samples[0].buffer().unwrap();
            assert_eq!(buffer1.size(), 828);
            let caps1 = samples[0].caps().unwrap();
            assert_eq!(caps1, &caps64x48);
            let pts = buffer1.pts();
            assert_eq!(pts, Some(gst::ClockTime::ZERO));
        }
        {
            let buffer2 = samples[1].buffer().unwrap();
            assert_eq!(buffer2.size(), 3990);
            let caps2 = samples[1].caps().unwrap();
            assert_eq!(caps2, &caps192x108);
            let pts = buffer2.pts();
            assert_eq!(pts, gst::ClockTime::NONE);
        }
    }
}

#[test]
fn test_pngparse_multiple_frames_timestamping_via_framerate() {
    init();

    let caps_25fps = gst::Caps::builder("image/png")
        .field("framerate", gst::Fraction::new(25, 1))
        .build();

    let mode = FileMode::PushWithCaps(caps_25fps);

    let samples = parse_file("multiple-64x48-with-junk-in-middle-and-end.png", mode);

    assert_eq!(samples.len(), 2);

    {
        let buffer = samples[0].buffer().unwrap();
        assert_eq!(buffer.size(), 828);
        let pts = buffer.pts();
        assert_eq!(pts, Some(gst::ClockTime::ZERO));
    }
    {
        let buffer = &samples[1].buffer().unwrap();
        assert_eq!(buffer.size(), 828);
        let pts = buffer.pts();
        assert_eq!(pts, Some(gst::ClockTime::from_mseconds(40)));
    }
}
