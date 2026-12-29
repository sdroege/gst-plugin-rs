// Copyright (C) 2022 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
//

use std::{
    fs::File,
    path::Path,
    sync::{Arc, Mutex},
};
#[cfg(feature = "v1_28")]
use std::{io::Seek as _, sync::LazyLock};

use gst::format::DefaultFormatConstructor;
#[cfg(feature = "v1_28")]
use gst::{ClockTime, ReferenceTimestampMeta};
use gst_audio::AudioClippingMeta;
use gst_pbutils::prelude::*;
use mp4_atom::{Atom, ReadAtom as _, ReadFrom as _};
use tempfile::tempdir;

pub mod support;
use support::{ExpectedConfiguration, check_ftyp_output, check_mvhd_sanity, check_trak_sanity};

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstisobmff::plugin_register_static().unwrap();
    });
}

#[cfg(feature = "v1_28")]
static TAI1958_CAPS: LazyLock<gst::Caps> =
    LazyLock::new(|| gst::Caps::builder("timestamp/x-tai1958").build());

struct Pipeline(gst::Pipeline);
impl std::ops::Deref for Pipeline {
    type Target = gst::Pipeline;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

impl Pipeline {
    fn into_completion(self) {
        self.set_state(gst::State::Playing)
            .expect("Unable to set the pipeline to the `Playing` state");

        for msg in self.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
            use gst::MessageView;

            match msg.view() {
                MessageView::Eos(..) => break,
                MessageView::Error(err) => {
                    panic!(
                        "Error from {:?}: {} ({:?})",
                        err.src().map(|s| s.path_string()),
                        err.error(),
                        err.debug()
                    );
                }
                _ => (),
            }
        }

        self.set_state(gst::State::Null)
            .expect("Unable to set the pipeline to the `Null` state");
    }
}

fn test_basic_with(video_enc: &str, audio_enc: &str, cb: impl FnOnce(&Path)) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=99 ! {video_enc} ! mux. \
         audiotestsrc num-buffers=140 ! {audio_enc} ! mux. \
         isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build encoding pipeline");
        return;
    };
    run_pipeline(pipeline, cb);
}

fn test_short_basic_with(video_enc: &str, audio_enc: &str, cb: impl FnOnce(&Path)) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=9 ! {video_enc} ! mux. \
         audiotestsrc num-buffers=13 ! {audio_enc} ! mux. \
         isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build encoding pipeline");
        return;
    };
    run_pipeline(pipeline, cb);
}

fn run_pipeline(pipeline: gst::Element, cb: impl FnOnce(&Path)) {
    let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());

    let dir = tempfile::TempDir::new().unwrap();
    let mut location = dir.path().to_owned();
    location.push("test.mp4");

    let sink = pipeline.by_name("sink").unwrap();
    sink.set_property("location", location.to_str().expect("Non-UTF8 filename"));
    pipeline.into_completion();

    cb(&location)
}

fn read_moov(location: &Path) -> mp4_atom::Moov {
    let mut input = File::open(location).unwrap();
    while let Ok(atom) = mp4_atom::Any::read_from(&mut input) {
        if let mp4_atom::Any::Moov(moov) = atom {
            return moov;
        }
    }
    panic!("MP4 file has no moov box");
}

#[test]
fn test_basic_x264_aac() {
    init();
    test_basic_with("x264enc", "fdkaacenc", |location| {
        let discoverer = gst_pbutils::Discoverer::new(gst::ClockTime::from_seconds(5))
            .expect("Failed to create discoverer");
        let info = discoverer
            .discover_uri(
                url::Url::from_file_path(location)
                    .expect("Failed to convert filename to URL")
                    .as_str(),
            )
            .expect("Failed to discover MP4 file");

        assert_eq!(info.duration(), Some(gst::ClockTime::from_mseconds(3_300)));

        let audio_streams = info.audio_streams();
        assert_eq!(audio_streams.len(), 1);
        let audio_stream = &audio_streams[0];
        assert_eq!(audio_stream.channels(), 1);
        assert_eq!(audio_stream.sample_rate(), 44_100);
        let caps = audio_stream.caps().unwrap();
        assert!(
            caps.can_intersect(
                &gst::Caps::builder("audio/mpeg")
                    .any_features()
                    .field("mpegversion", 4i32)
                    .build()
            ),
            "Unexpected audio caps {caps:?}"
        );

        let video_streams = info.video_streams();
        assert_eq!(video_streams.len(), 1);
        let video_stream = &video_streams[0];
        assert_eq!(video_stream.width(), 320);
        assert_eq!(video_stream.height(), 240);
        assert_eq!(video_stream.framerate(), gst::Fraction::new(30, 1));
        assert_eq!(video_stream.par(), gst::Fraction::new(1, 1));
        assert!(!video_stream.is_interlaced());
        let caps = video_stream.caps().unwrap();
        assert!(
            caps.can_intersect(&gst::Caps::builder("video/x-h264").any_features().build()),
            "Unexpected video caps {caps:?}"
        );
    })
}

#[test]
fn test_aac_clipping_edit_and_roll() {
    init();
    let pipeline = gst::parse::launch(
        "audiotestsrc num-buffers=100 ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! \
         fdkaacenc bitrate=128000 ! audio/mpeg,mpegversion=4 ! aacparse ! mux. \
         isomp4mux name=mux ! filesink name=sink",
    )
    .unwrap();

    run_pipeline(pipeline, |location| {
        let moov = read_moov(location);
        let trak = &moov.trak[0];
        let elst = trak
            .edts
            .as_ref()
            .and_then(|edts| edts.elst.as_ref())
            .unwrap();
        assert_eq!(elst.entries.len(), 1);
        assert_eq!(elst.entries[0].media_time, Some(2048));

        let stbl = &trak.mdia.minf.stbl;
        let sgpd = stbl
            .sgpd
            .iter()
            .find(|sgpd| sgpd.grouping_type == mp4_atom::FourCC::from(b"roll"))
            .unwrap();
        assert_eq!(sgpd.default_length, Some(2));
        assert_eq!(sgpd.entries.len(), 1);
        match &sgpd.entries[0].entry {
            mp4_atom::AnySampleGroupEntry::UnknownGroupingType(kind, data) => {
                assert_eq!(kind, &mp4_atom::FourCC::from(b"roll"));
                assert_eq!(data, &[0xff, 0xff]);
            }
            entry => panic!("unexpected roll description: {entry:?}"),
        }

        let sbgp = stbl
            .sbgp
            .iter()
            .find(|sbgp| sbgp.grouping_type == mp4_atom::FourCC::from(b"roll"))
            .unwrap();
        assert_eq!(sbgp.entries.len(), 1);
        assert_eq!(sbgp.entries[0].group_description_index, 1);
        let sample_count = stbl
            .stts
            .entries
            .iter()
            .map(|entry| entry.sample_count)
            .sum::<u32>();
        assert_eq!(sbgp.entries[0].sample_count, sample_count);
    });
}

#[test]
fn test_aac_nondefault_timescale() {
    init();
    let track_timescale = 44_100;
    let moov = audio_moov(
        "isomp4mux",
        "",
        102,
        false,
        Some(track_timescale),
        aac_caps(),
        gst::ClockTime::ZERO,
    );
    let trak = &moov.trak[0];
    assert_eq!(trak.mdia.mdhd.timescale, track_timescale);

    let duration = trak
        .mdia
        .minf
        .stbl
        .stts
        .entries
        .iter()
        .map(|entry| u64::from(entry.sample_count) * u64::from(entry.sample_delta))
        .sum::<u64>();
    // Each frame contains 1024 samples at 48 kHz. The expected total is 95,962 ticks at 44,100 Hz.
    assert_eq!(duration, 95_962);
}

fn aac_caps() -> gst::Caps {
    gst::Caps::builder("audio/mpeg")
        .field("mpegversion", 4i32)
        .field("stream-format", "raw")
        .field("rate", 48_000i32)
        .field("channels", 2i32)
        .field("codec_data", gst::Buffer::from_slice([0x11, 0x90]))
        .build()
}

fn audio_moov(
    element: &str,
    extra_properties: &str,
    buffer_count: u64,
    add_clipping: bool,
    track_timescale: Option<u32>,
    caps: gst::Caps,
    pts_offset: gst::ClockTime,
) -> mp4_atom::Moov {
    let dir = tempdir().unwrap();
    let location = dir.path().join("test.mp4");
    let pipeline = gst::parse::launch(&format!(
        "appsrc name=src ! mux. \
         {element} name=mux movie-timescale=48000 {extra_properties} ! filesink name=sink"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    pipeline
        .by_name("sink")
        .unwrap()
        .set_property("location", location.to_str().unwrap());
    if let Some(track_timescale) = track_timescale {
        pipeline
            .by_name("mux")
            .unwrap()
            .static_pad("sink_0")
            .unwrap()
            .set_property("trak-timescale", track_timescale);
    }
    let src = pipeline.by_name("src").unwrap();
    src.set_property("caps", caps);
    pipeline.set_state(gst::State::Playing).unwrap();

    let duration = gst::ClockTime::from_nseconds(1024 * 1_000_000_000 / 48_000);
    for i in 0..buffer_count {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(duration * i + pts_offset);
            buffer.set_duration(duration);
            if add_clipping {
                match i {
                    0 | 1 => {
                        AudioClippingMeta::add(
                            buffer,
                            100u64.default_format(),
                            0u64.default_format(),
                        );
                    }
                    3 => {
                        AudioClippingMeta::add(
                            buffer,
                            0u64.default_format(),
                            100u64.default_format(),
                        );
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(
            src.emit_by_name::<gst::FlowReturn>("push-buffer", &[&buffer]),
            gst::FlowReturn::Ok
        );
    }
    assert_eq!(
        src.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]),
        gst::FlowReturn::Ok
    );

    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;
        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => panic!("Pipeline error: {:?}", err.error()),
            _ => {}
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    read_moov(&location)
}

fn audio_clipping_meta_moov(element: &str, extra_properties: &str) -> mp4_atom::Moov {
    audio_moov(
        element,
        extra_properties,
        4,
        true,
        None,
        aac_caps(),
        gst::ClockTime::ZERO,
    )
}

fn assert_audio_clipping_meta_elst(moov: &mp4_atom::Moov) -> u64 {
    let elst = moov.trak[0]
        .edts
        .as_ref()
        .and_then(|edts| edts.elst.as_ref())
        .unwrap();
    assert_eq!(elst.entries.len(), 2);
    assert_eq!(elst.entries[0].media_time, Some(100));
    assert_eq!(elst.entries[0].segment_duration, 1024);
    assert_eq!(elst.entries[1].media_time, Some(1224));
    assert_eq!(elst.entries[1].segment_duration, 2972);
    elst.entries
        .iter()
        .map(|entry| entry.segment_duration)
        .sum()
}

#[test]
fn test_aac_audio_clipping_meta_multiple_buffers() {
    init();
    let moov = audio_clipping_meta_moov("isomp4mux", "");
    assert_audio_clipping_meta_elst(&moov);
}

#[test]
fn test_fmp4_aac_audio_clipping_meta_multiple_buffers() {
    init();
    let moov = audio_clipping_meta_moov("isofmp4mux", "header-update-mode=rewrite write-mehd=true");
    let edit_duration = assert_audio_clipping_meta_elst(&moov);
    let mehd = moov
        .mvex
        .as_ref()
        .and_then(|mvex| mvex.mehd.as_ref())
        .unwrap();
    assert_eq!(mehd.fragment_duration, edit_duration);
}

#[test]
fn test_fmp4_rewrite_omits_mehd_by_default() {
    init();
    let moov = audio_clipping_meta_moov("isofmp4mux", "header-update-mode=rewrite");
    assert!(moov.mvex.as_ref().is_some_and(|mvex| mvex.mehd.is_none()));
}

#[test]
fn test_fmp4_offset_to_zero_uses_media_relative_audio_edits() {
    init();
    let moov = audio_moov(
        "isofmp4mux",
        "header-update-mode=rewrite offset-to-zero=true",
        4,
        true,
        None,
        aac_caps(),
        gst::ClockTime::from_seconds(2),
    );
    assert_audio_clipping_meta_elst(&moov);
}

fn assert_delayed_audio_edit(element: &str, extra_properties: &str, expect_empty_edit: bool) {
    init();
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers=30 ! x264enc ! mux. \
         audiotestsrc num-buffers=100 timestamp-offset=1000000000 ! \
         audio/x-raw,rate=48000,channels=2 ! audioconvert ! \
         fdkaacenc bitrate=128000 ! audio/mpeg,mpegversion=4 ! aacparse ! mux. \
         {element} name=mux {extra_properties} ! filesink name=sink"
    ))
    .unwrap();

    run_pipeline(pipeline, |location| {
        let moov = read_moov(location);
        let audio_trak = moov
            .trak
            .iter()
            .find(|trak| trak.mdia.hdlr.handler == mp4_atom::FourCC::new(b"soun"))
            .unwrap();
        let elst = audio_trak.edts.as_ref().and_then(|edts| edts.elst.as_ref());
        if expect_empty_edit {
            let elst = elst.as_ref().unwrap();
            assert_eq!(elst.entries[0].media_time, None);
            assert_eq!(
                elst.entries[0].segment_duration,
                u64::from(moov.mvhd.timescale)
            );
        } else if let Some(elst) = elst.as_ref() {
            assert!(elst.entries.iter().all(|entry| entry.media_time.is_some()));
        }
        if let Some(elst) = elst.as_ref() {
            assert!(elst.entries.iter().any(|entry| entry.media_time.is_some()));
        }

        if element == "isofmp4mux" {
            let mut input = File::open(location).unwrap();
            let mut first_audio_tfdt = None;
            while let Ok(atom) = mp4_atom::Any::read_from(&mut input) {
                if let mp4_atom::Any::Moof(moof) = atom {
                    for traf in moof.traf {
                        if traf.tfhd.track_id == audio_trak.tkhd.track_id {
                            first_audio_tfdt =
                                traf.tfdt.as_ref().map(|tfdt| tfdt.base_media_decode_time);
                            break;
                        }
                    }
                }
                if first_audio_tfdt.is_some() {
                    break;
                }
            }
            let expected = if expect_empty_edit {
                0
            } else {
                u64::from(audio_trak.mdia.mdhd.timescale)
            };
            assert_eq!(first_audio_tfdt, Some(expected));
        }
    });
}

#[test]
fn test_fmp4_opus_audio_clipping_meta_multiple_buffers() {
    init();
    let caps = gst::Caps::builder("audio/x-opus")
        .field("channel-mapping-family", 0i32)
        .field("channels", 2i32)
        .field("rate", 48_000i32)
        .build();
    let moov = audio_moov(
        "isofmp4mux",
        "header-update-mode=rewrite",
        4,
        true,
        None,
        caps,
        gst::ClockTime::ZERO,
    );
    assert_audio_clipping_meta_elst(&moov);
}

#[test]
fn test_aac_delayed_audio_edit() {
    assert_delayed_audio_edit("isomp4mux", "", true);
}

#[test]
fn test_fmp4_aac_delayed_audio_edit() {
    assert_delayed_audio_edit("isofmp4mux", "header-update-mode=rewrite", true);
}

#[test]
fn test_fmp4_delayed_audio_without_edit_list() {
    assert_delayed_audio_edit(
        "isofmp4mux",
        "header-update-mode=rewrite write-edts-mode=never",
        false,
    );
}

#[test]
fn test_fmp4_initial_audio_edit_has_zero_unknown_duration() {
    init();
    let moov = audio_moov(
        "isofmp4mux",
        "header-update-mode=none write-edts-mode=always",
        4,
        false,
        None,
        aac_caps(),
        gst::ClockTime::ZERO,
    );
    let elst = moov.trak[0]
        .edts
        .as_ref()
        .and_then(|edts| edts.elst.as_ref())
        .unwrap();
    let last = elst.entries.last().unwrap();
    assert_eq!(last.segment_duration, 0);
    assert!(last.media_time.is_some());
    assert!(
        elst.entries[..elst.entries.len() - 1]
            .iter()
            .all(|entry| entry.segment_duration != 0)
    );
}

#[test]
fn test_opus_clipping_edit_and_roll() {
    init();
    let pipeline = gst::parse::launch(
        "audiotestsrc num-buffers=100 ! audioconvert ! opusenc ! mux. \
         isomp4mux name=mux ! filesink name=sink",
    )
    .unwrap();

    run_pipeline(pipeline, |location| {
        let moov = read_moov(location);
        let trak = &moov.trak[0];
        let stbl = &trak.mdia.minf.stbl;
        let opus = stbl
            .stsd
            .codecs
            .iter()
            .find_map(|codec| match codec {
                mp4_atom::Codec::Opus(opus) => Some(opus),
                _ => None,
            })
            .unwrap();
        assert!(opus.dops.pre_skip > 0);

        let elst = trak
            .edts
            .as_ref()
            .and_then(|edts| edts.elst.as_ref())
            .unwrap();
        assert_eq!(
            elst.entries[0].media_time,
            Some(u64::from(opus.dops.pre_skip))
        );

        let sgpd = stbl
            .sgpd
            .iter()
            .find(|sgpd| sgpd.grouping_type == mp4_atom::FourCC::from(b"roll"))
            .unwrap();
        assert_eq!(sgpd.default_length, Some(2));
        assert!(!sgpd.entries.is_empty());
        for entry in &sgpd.entries {
            let mp4_atom::AnySampleGroupEntry::UnknownGroupingType(kind, data) = &entry.entry
            else {
                panic!("unexpected Opus roll description");
            };
            assert_eq!(kind, &mp4_atom::FourCC::from(b"roll"));
            assert_eq!(data.len(), 2);
            assert!(i16::from_be_bytes([data[0], data[1]]) < 0);
        }

        let sbgp = stbl
            .sbgp
            .iter()
            .find(|sbgp| sbgp.grouping_type == mp4_atom::FourCC::from(b"roll"))
            .unwrap();
        assert_eq!(sbgp.entries[0].group_description_index, 0);
        assert!(
            sbgp.entries
                .iter()
                .any(|entry| entry.group_description_index > 0)
        );
    });
}

#[test]
fn test_roundtrip_vp9_flac() {
    init();
    test_short_basic_with("vp9enc ! vp9parse", "flacenc ! flacparse", |location| {
        let Ok(pipeline) = gst::parse::launch(
            "filesrc name=src ! qtdemux name=demux \
             demux.audio_0 ! queue ! flacdec ! fakesink \
             demux.video_0 ! queue ! vp9dec ! fakesink",
        ) else {
            panic!("could not build decoding pipeline")
        };
        let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
        pipeline
            .by_name("src")
            .unwrap()
            .set_property("location", location.display().to_string());
        pipeline.into_completion();
    })
}

#[test]
fn test_roundtrip_av1_aac() {
    init();
    test_short_basic_with("av1enc ! av1parse", "avenc_aac ! aacparse", |location| {
        let Ok(pipeline) = gst::parse::launch(
            "filesrc name=src ! qtdemux name=demux \
             demux.audio_0 ! queue ! avdec_aac ! fakesink \
             demux.video_0 ! queue ! av1dec ! fakesink",
        ) else {
            panic!("could not build decoding pipeline")
        };
        let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
        pipeline
            .by_name("src")
            .unwrap()
            .set_property("location", location.display().to_string());
        pipeline.into_completion();
    })
}

fn test_uncompressed_with(format: &str, width: u32, height: u32, cb: impl FnOnce(&Path)) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=34 ! video/x-raw,format={format},width={width},height={height} ! mux. \
         isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build encoding pipeline");
        return;
    };
    let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());

    let dir = tempdir().unwrap();
    let mut location = dir.path().to_owned();
    location.push("test.mp4");

    let sink = pipeline.by_name("sink").unwrap();
    sink.set_property("location", location.to_str().expect("Non-UTF8 filename"));
    pipeline.into_completion();

    cb(&location)
}

fn test_roundtrip_uncompressed(video_format: &str, width: u32, height: u32) {
    test_uncompressed_with(video_format, width, height, |location| {
        let Ok(pipeline) = gst::parse::launch(
            "filesrc name=src ! qtdemux name=demux \
             demux.video_0 ! queue ! fakesink",
        ) else {
            panic!("could not build decoding pipeline")
        };
        let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
        pipeline
            .by_name("src")
            .unwrap()
            .set_property("location", location.display().to_string());
        pipeline.into_completion();
    })
}

fn test_encode_uncompressed(video_format: &str, width: u32, height: u32) {
    let filename = format!("{video_format}_{width}x{height}.mp4");
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=34 ! video/x-raw,format={video_format},width={width},height={height} ! isomp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    test_expected_uncompressed_output(location, width, height);
}

fn test_expected_uncompressed_output(location: &Path, width: u32, height: u32) {
    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"iso4".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
        ],
        ExpectedConfiguration {
            width,
            height,
            ..Default::default()
        },
    );
}

fn check_generic_single_trak_file_structure(
    location: &Path,
    expected_major_brand: mp4_atom::FourCC,
    expected_minor_version: u32,
    expected_compatible_brands: Vec<mp4_atom::FourCC>,
    expected_config: ExpectedConfiguration,
) {
    let mut required_top_level_boxes: Vec<mp4_atom::FourCC> = vec![
        b"ftyp".into(),
        b"free".into(),
        b"mdat".into(),
        b"moov".into(),
    ];

    let mut input = File::open(location).unwrap();
    while let Ok(header) = mp4_atom::Header::read_from(&mut input) {
        assert!(required_top_level_boxes.contains(&header.kind));
        let pos = required_top_level_boxes
            .iter()
            .position(|&fourcc| fourcc == header.kind)
            .unwrap_or_else(|| panic!("expected to find a matching fourcc {:?}", header.kind));
        required_top_level_boxes.remove(pos);
        match header.kind {
            mp4_atom::Ftyp::KIND => {
                let ftyp = mp4_atom::Ftyp::read_atom(&header, &mut input).unwrap();
                check_ftyp_output(
                    expected_major_brand,
                    expected_minor_version,
                    &expected_compatible_brands,
                    ftyp,
                );
            }
            mp4_atom::Moov::KIND => {
                let moov = mp4_atom::Moov::read_atom(&header, &mut input).unwrap();
                assert!(moov.meta.is_none());
                assert!(moov.mvex.is_none());
                assert!(moov.udta.is_none());
                check_mvhd_sanity(&moov.mvhd, &expected_config);
                check_trak_sanity(&moov.trak, &expected_config);
            }
            mp4_atom::Free::KIND => {
                let free = mp4_atom::Free::read_atom(&header, &mut input).unwrap();
                assert_eq!(free.zeroed.size, 0);
            }
            mp4_atom::Mdat::KIND => {
                let mdat = mp4_atom::Mdat::read_atom(&header, &mut input).unwrap();
                assert!(!mdat.data.is_empty());
            }
            _ => {
                panic!("Unexpected top level box: {:?}", header.kind);
            }
        }
    }
    assert!(
        required_top_level_boxes.is_empty(),
        "expected all top level boxes to be found, but these were missed: {required_top_level_boxes:?}"
    );
}

#[test]
fn encode_uncompressed_iyu2() {
    init();
    test_encode_uncompressed("IYU2", 1275, 713);
}

#[test]
fn encode_uncompressed_rgb() {
    init();
    test_encode_uncompressed("RGB", 1275, 713);
}

#[test]
fn encode_uncompressed_rgb_row_align_0() {
    init();
    test_encode_uncompressed("RGB", 1280, 720);
    test_roundtrip_uncompressed("RGB", 1280, 720);
}

#[test]
fn encode_uncompressed_bgr() {
    init();
    test_encode_uncompressed("BGR", 1275, 713);
}

#[test]
fn encode_uncompressed_bgr_row_align_0() {
    init();
    test_encode_uncompressed("BGR", 1280, 720);
    test_roundtrip_uncompressed("BGR", 1280, 720);
}

#[test]
fn encode_uncompressed_nv12() {
    init();
    test_encode_uncompressed("NV12", 1275, 714);
}

#[test]
fn encode_uncompressed_nv21() {
    init();
    test_encode_uncompressed("NV21", 1275, 714);
}

#[test]
fn encode_uncompressed_rgba() {
    init();
    test_encode_uncompressed("RGBA", 1275, 713);
}

#[test]
fn encode_uncompressed_rgba_row_align_0() {
    init();
    test_encode_uncompressed("RGBA", 1280, 720);
    test_roundtrip_uncompressed("RGBA", 1280, 720);
}

#[test]
fn encode_uncompressed_argb() {
    init();
    test_encode_uncompressed("ARGB", 1275, 713);
}

#[test]
fn encode_uncompressed_abgr() {
    init();
    test_encode_uncompressed("ABGR", 1275, 713);
}

#[test]
fn encode_uncompressed_abgr_row_align_0() {
    init();
    test_encode_uncompressed("ABGR", 1280, 720);
    test_roundtrip_uncompressed("ABGR", 1280, 720);
}

#[test]
fn encode_uncompressed_bgra() {
    init();
    test_encode_uncompressed("BGRA", 1275, 713);
}

#[test]
fn encode_uncompressed_rgbx() {
    init();
    test_encode_uncompressed("RGBx", 1275, 713);
}

#[test]
fn encode_uncompressed_bgrx() {
    init();
    test_encode_uncompressed("BGRx", 1275, 713);
}

#[test]
fn encode_uncompressed_y444() {
    init();
    test_encode_uncompressed("Y444", 1275, 713);
}

#[test]
fn encode_uncompressed_i420() {
    init();
    test_encode_uncompressed("I420", 1280, 720);
}

#[test]
fn encode_uncompressed_yv12() {
    init();
    test_encode_uncompressed("YV12", 1280, 720);
}

#[test]
fn encode_uncompressed_yuy2() {
    init();
    test_encode_uncompressed("YUY2", 320, 120);
}

#[test]
fn encode_uncompressed_yvyu() {
    init();
    test_encode_uncompressed("YVYU", 320, 120);
}

#[test]
fn encode_uncompressed_vyuy() {
    init();
    test_encode_uncompressed("VYUY", 320, 120);
}

#[test]
fn encode_uncompressed_uyvy() {
    init();
    test_encode_uncompressed("UYVY", 320, 120);
}

/*
TODO: report YA4p unknown pixel format to GPAC
*/
#[test]
fn encode_uncompressed_ayuv() {
    init();
    test_encode_uncompressed("AYUV", 1275, 713);
}

#[test]
fn encode_uncompressed_y41b() {
    init();
    test_encode_uncompressed("Y41B", 1280, 713);
}

#[test]
fn encode_uncompressed_y42b() {
    init();
    test_encode_uncompressed("Y42B", 1280, 713);
}

#[test]
fn encode_uncompressed_v308() {
    init();
    test_encode_uncompressed("v308", 1275, 713);
}

#[test]
fn encode_uncompressed_gray8() {
    init();
    test_encode_uncompressed("GRAY8", 1275, 713);
}

#[test]
fn encode_uncompressed_gray8_row_align_0() {
    init();
    test_encode_uncompressed("GRAY8", 1280, 720);
    test_roundtrip_uncompressed("GRAY8", 1280, 720);
}

#[test]
fn encode_uncompressed_gray16_be() {
    init();
    test_encode_uncompressed("GRAY16_BE", 1275, 713);
}

#[test]
fn encode_uncompressed_r210() {
    init();
    test_encode_uncompressed("r210", 1275, 713);
}

#[test]
fn encode_uncompressed_nv16() {
    init();
    test_encode_uncompressed("NV16", 1280, 713);
}

#[test]
fn encode_uncompressed_nv61() {
    init();
    test_encode_uncompressed("NV61", 1280, 713);
}

#[test]
fn encode_uncompressed_gbr() {
    init();
    test_encode_uncompressed("GBR", 1275, 713);
}

#[test]
fn encode_uncompressed_rgbp() {
    init();
    test_encode_uncompressed("RGBP", 1275, 713);
}

#[test]
fn encode_uncompressed_bgrp() {
    init();
    test_encode_uncompressed("BGRP", 1275, 713);
}

fn test_encode_uncompressed_image_sequence(video_format: &str, width: u32, height: u32) {
    let filename = format!("{video_format}_{width}x{height}.heifs");
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=10 ! video/x-raw,format={video_format},width={width},height={height} ! isomp4mux name=mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
    let mux = pipeline.by_name("mux").unwrap();
    let sink_pad = &mux.sink_pads()[0];
    sink_pad.set_property("image-sequence", true);
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    test_expected_image_sequence_output(location, width, height);
}

fn test_expected_image_sequence_output(location: &Path, width: u32, height: u32) {
    check_generic_single_trak_file_structure(
        location,
        b"msf1".into(),
        0,
        vec![b"iso8".into(), b"msf1".into(), b"unif".into()],
        ExpectedConfiguration {
            width,
            height,
            ..Default::default()
        },
    );
}

#[test]
fn encode_uncompressed_image_sequence_rgb() {
    init();
    test_encode_uncompressed_image_sequence("RGB", 1275, 713);
}

#[test]
fn encode_uncompressed_image_sequence_nv12() {
    init();
    test_encode_uncompressed_image_sequence("NV12", 1275, 714);
}

#[test]
fn test_encode_audio_trak() {
    init();
    let filename = "audio_only.mp4";
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=100 ! audioconvert ! opusenc ! isomp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    test_audio_only_output(location);
}

fn test_audio_only_output(location: &Path) {
    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"iso4".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
            b"opus".into(),
        ],
        ExpectedConfiguration {
            is_audio: true,
            ..Default::default()
        },
    );
}

#[cfg(feature = "v1_28")]
fn test_taic_encode(video_enc: &str) {
    let filename = format!("taic_{video_enc}.mp4").to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=250 ! {video_enc} ! taginject tags=\"precision-clock-type=can-sync-to-tai,precision-clock-time-uncertainty-nanoseconds=(guint64)100000\" scope=stream ! isomp4mux tai-precision-timestamps=true ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"iso4".into(),
            b"iso6".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
        ],
        ExpectedConfiguration {
            has_ctts: true,
            has_stss: true,
            has_taic: true,
            taic_time_uncertainty: 100_000,
            taic_clock_type: 2,
            num_tai_chunks: 1,
            num_tai_timestamps: 250,
            ..Default::default()
        },
    );
}

#[cfg(feature = "v1_28")]
fn test_taic_stai_encode(video_enc: &str, enabled: bool) {
    let filename = format!("taic_{video_enc}.mp4").to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let number_of_frames = 12;
    let pipeline = gst::Pipeline::builder()
        .name(format!("stai-{video_enc}"))
        .build();
    let videotestsrc = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", number_of_frames as i32)
        .property("is-live", true)
        .build()
        .unwrap();
    let Ok(encoder) = gst::ElementFactory::make(video_enc)
        .name("video encoder")
        .property("bframes", 0u32)
        .build()
    else {
        println!("could not build encoding pipeline");
        return;
    };
    let taginject = gst::ElementFactory::make("taginject")
        .property_from_str("tags", "precision-clock-type=can-sync-to-tai,precision-clock-time-uncertainty-nanoseconds=(guint64)100000")
        .property_from_str("scope", "stream")
        .build().unwrap();
    let mux = gst::ElementFactory::make("isomp4mux")
        .property("tai-precision-timestamps", enabled)
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("filesink")
        .property("location", location)
        .build()
        .unwrap();
    pipeline
        .add_many([&videotestsrc, &encoder, &taginject, &mux, &sink])
        .unwrap();

    gst::Element::link_many([&videotestsrc, &encoder, &taginject, &mux, &sink]).unwrap();

    let tai_nanos_initial_offset: u64 = 100_000_000_000;
    let tai_nanos_per_frame_step = 20_000_000; // 20 milliseconds.
    let tai_nanos = std::sync::atomic::AtomicU64::new(tai_nanos_initial_offset);
    videotestsrc.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::BUFFER,
        move |_pad, info| {
            if let Some(buffer) = info.buffer_mut() {
                let timestamp: ClockTime =
                    ClockTime::from_nseconds(tai_nanos.load(std::sync::atomic::Ordering::Acquire));
                let mut meta =
                    ReferenceTimestampMeta::add(buffer.make_mut(), &TAI1958_CAPS, timestamp, None);
                let s = gst::Structure::builder("iso23001-17-timestamp")
                    .field("synchronization-state", true)
                    .field("timestamp-generation-failure", false)
                    .field("timestamp-is-modified", false)
                    .build();
                meta.set_info(s);
                tai_nanos.fetch_add(
                    tai_nanos_per_frame_step,
                    std::sync::atomic::Ordering::AcqRel,
                );
            }
            gst::PadProbeReturn::Ok
        },
    );

    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        if enabled {
            vec![
                b"iso4".into(),
                b"isom".into(),
                b"mp41".into(),
                b"mp42".into(),
                b"iso6".into(),
            ]
        } else {
            vec![
                b"iso4".into(),
                b"isom".into(),
                b"mp41".into(),
                b"mp42".into(),
            ]
        },
        ExpectedConfiguration {
            is_audio: false,
            width: 320,
            height: 240,
            has_ctts: false,
            has_stss: true,
            has_taic: enabled,
            taic_time_uncertainty: 100_000,
            taic_clock_type: 2,
            num_tai_chunks: if enabled { 1 } else { 0 },
            num_tai_timestamps: if enabled { number_of_frames } else { 0 },
            is_fragmented: false,
            ..Default::default()
        },
    );
    if enabled {
        let mut input = File::open(location).unwrap();
        let mut mdat_data: Option<Vec<u8>> = None;
        let mut mdat_offset: u64 = 0;
        while let Ok(header) = mp4_atom::Header::read_from(&mut input) {
            match header.kind {
                mp4_atom::Moov::KIND => {
                    let moov = mp4_atom::Moov::read_atom(&header, &mut input).unwrap();
                    let stbl = &moov.trak.first().unwrap().mdia.minf.stbl;
                    assert_eq!(stbl.saio.len(), 1);
                    let saio = stbl.saio.first().unwrap();
                    assert_eq!(stbl.saiz.len(), 1);
                    let saiz = stbl.saiz.first().unwrap();
                    if let Some(ref mdat_data) = mdat_data {
                        assert_eq!(
                            saio.aux_info.as_ref().unwrap().aux_info_type,
                            b"stai".into()
                        );
                        assert_eq!(saio.aux_info.as_ref().unwrap().aux_info_type_parameter, 0);
                        assert_eq!(
                            saiz.aux_info.as_ref().unwrap().aux_info_type,
                            b"stai".into()
                        );
                        assert_eq!(saiz.aux_info.as_ref().unwrap().aux_info_type_parameter, 0);
                        for (i, &offset) in saio.offsets.iter().enumerate() {
                            let len = saiz.default_sample_info_size as u64;
                            let offset_into_mdat_start = (offset - mdat_offset) as usize;
                            let offset_into_mdat_end = offset_into_mdat_start + len as usize;
                            let slice = &mdat_data[offset_into_mdat_start..offset_into_mdat_end];
                            assert_eq!(slice.len(), 9);
                            let mut timestamp_bytes: [u8; 8] = [0; 8];
                            timestamp_bytes.copy_from_slice(&slice[0..8]);
                            let timestamp = u64::from_be_bytes(timestamp_bytes);
                            assert_eq!(
                                timestamp,
                                tai_nanos_initial_offset + (i as u64) * tai_nanos_per_frame_step
                            );
                            assert_eq!(slice[8], 0x80);
                        }
                    } else {
                        panic!("mdat should not be none");
                    }
                }
                mp4_atom::Mdat::KIND => {
                    mdat_offset = input.stream_position().unwrap();
                    let mdat = mp4_atom::Mdat::read_atom(&header, &mut input).unwrap();
                    mdat_data = Some(mdat.data);
                }
                _ => {}
            }
        }
    }
}

#[cfg(feature = "v1_28")]
fn test_taic_encode_cannot_sync(video_enc: &str) {
    let filename = format!("taic_{video_enc}_cannot_sync.mp4").to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=250 ! {video_enc} ! taginject tags=\"precision-clock-type=cannot-sync-to-tai\" scope=stream ! isomp4mux tai-precision-timestamp=true ! filesink location={location:?}"
    );
    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"iso4".into(),
            b"iso6".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
        ],
        ExpectedConfiguration {
            has_ctts: true,
            has_stss: true,
            has_taic: true,
            taic_time_uncertainty: 0xFFFF_FFFF_FFFF_FFFF,
            taic_clock_type: 1,
            num_tai_chunks: 1,
            num_tai_timestamps: 250,
            ..Default::default()
        },
    );
}

#[test]
fn test_flac_mux_boxes() {
    init();

    let filename = "flac_mp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=10 ! flacenc ! flacparse ! isomp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
    let s = location.to_str().unwrap();
    println!("s = {s:?}");
    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"iso4".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
        ],
        ExpectedConfiguration {
            is_audio: true,
            audio_channel_count: 1,
            audio_sample_rate: 44100.into(),
            audio_sample_size: 8,
            ..Default::default()
        },
    );
}

#[test]
fn test_ac3_mux_boxes() {
    init();

    let filename = "ac3_mp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=10 ! audio/x-raw,channels=2 ! avenc_ac3 bitrate=192000 ! isomp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
    let s = location.to_str().unwrap();
    println!("s = {s:?}");
    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"dby1".into(),
            b"iso4".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
        ],
        ExpectedConfiguration {
            is_audio: true,
            audio_channel_count: 2,
            audio_sample_rate: 44100.into(),
            audio_sample_size: 16,
            ..Default::default()
        },
    );
}

#[test]
fn test_eac3_mux_boxes() {
    init();

    let filename = "eac3_mp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=10 ! audio/x-raw,channels=2 ! avenc_eac3 bitrate=192000 ! isomp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
    let s = location.to_str().unwrap();
    println!("s = {s:?}");
    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![
            b"dby1".into(),
            b"iso4".into(),
            b"isom".into(),
            b"mp41".into(),
            b"mp42".into(),
        ],
        ExpectedConfiguration {
            is_audio: true,
            audio_channel_count: 2,
            audio_sample_rate: 44100.into(),
            audio_sample_size: 16,
            ..Default::default()
        },
    );
}

#[test]
#[cfg(feature = "v1_28")]
fn test_taic_x264() {
    init();
    test_taic_encode("x264enc");
}

#[test]
#[cfg(feature = "v1_28")]
fn test_taic_stai_x264() {
    init();
    test_taic_stai_encode("x264enc", true);
}

#[test]
#[cfg(feature = "v1_28")]
fn test_taic_stai_x264_not_enabled() {
    init();
    test_taic_stai_encode("x264enc", false);
}

#[test]
#[cfg(feature = "v1_28")]
fn test_taic_x264_no_sync() {
    init();
    test_taic_encode_cannot_sync("x264enc");
}

fn build_codecs(encoder: &gst::Element) -> Vec<mp4_atom::Codec> {
    [(320, 240), (640, 480), (1080, 720), (1920, 1080)]
        .iter()
        .map(|(width, height)| {
            if encoder
                .factory()
                .is_some_and(|f| f.name().starts_with("vp8"))
            {
                mp4_atom::Codec::Vp08(mp4_atom::Vp08 {
                    visual: mp4_atom::Visual {
                        width: *width as u16,
                        height: *height as u16,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            } else if encoder
                .factory()
                .is_some_and(|f| f.name().starts_with("vp9"))
            {
                mp4_atom::Codec::Vp09(mp4_atom::Vp09 {
                    visual: mp4_atom::Visual {
                        width: *width as u16,
                        height: *height as u16,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            } else if encoder
                .factory()
                .is_some_and(|f| f.name().starts_with("x265"))
            {
                mp4_atom::Codec::Hvc1(mp4_atom::Hvc1 {
                    visual: mp4_atom::Visual {
                        width: *width as u16,
                        height: *height as u16,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            } else {
                mp4_atom::Codec::Avc1(mp4_atom::Avc1 {
                    visual: mp4_atom::Visual {
                        width: *width as u16,
                        height: *height as u16,
                        ..Default::default()
                    },
                    avcc: mp4_atom::Avcc::default(),
                    ..Default::default()
                })
            }
        })
        .collect::<Vec<mp4_atom::Codec>>()
}

fn test_video_caps_change_with_encoder(
    encoder: gst::Element,
    parser: gst::Element,
    mux_caps: gst::Caps,
) {
    let get_caps = |width: i32, height: i32| -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", width)
            .field("height", height)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .field("multiview-mode", "mono")
            .field("interlace-mode", "progressive")
            .build()
    };

    let filename = "caps_change_mp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let number_of_frames = 60i32;

    let pipeline = gst::Pipeline::builder().name("caps-change-test").build();

    let videotestsrc = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", number_of_frames)
        .property("is-live", true)
        .build()
        .unwrap();

    let capsfilter = gst::ElementFactory::make("capsfilter")
        .name("capsf")
        .property("caps", get_caps(320, 240))
        .build()
        .unwrap();

    // This is primarily used for H265/x265enc. x265enc gives
    // stream-format as byte-stream and while we have h265parse
    // downstream to provide isomp4mux with stream-format as
    // hvc1 or hev1, we seem to need this without which we get
    // a not-negotiated error.
    let caps_for_mux = gst::ElementFactory::make("capsfilter")
        .name("capsf-mux")
        .property("caps", mux_caps)
        .build()
        .unwrap();

    let mux = gst::ElementFactory::make("isomp4mux").build().unwrap();
    let sink = gst::ElementFactory::make("filesink")
        .property("location", location)
        .build()
        .unwrap();

    pipeline
        .add_many([
            &videotestsrc,
            &capsfilter,
            &encoder,
            &parser,
            &caps_for_mux,
            &mux,
            &sink,
        ])
        .unwrap();

    gst::Element::link_many([
        &videotestsrc,
        &capsfilter,
        &encoder,
        &parser,
        &caps_for_mux,
        &mux,
        &sink,
    ])
    .unwrap();

    let buffer_count = Arc::new(Mutex::new(1u32));
    let next_resolutions = [(640, 480), (1080, 720), (1920, 1080)];

    capsfilter.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::BUFFER,
        move |pad, _info| {
            let mut buffer_count = buffer_count.lock().unwrap();

            // Check if we need to change resolution (every 10 buffers)
            if (*buffer_count).is_multiple_of(10) {
                let resolution_index = (*buffer_count / 10 - 1) as usize;

                if let Some(&(w, h)) = next_resolutions.get(resolution_index) {
                    let capsfilter = pad
                        .parent()
                        .and_then(|p| p.downcast::<gst::Element>().ok())
                        .unwrap();
                    let caps = get_caps(w, h);

                    capsfilter.set_property("caps", caps);
                }
            }

            *buffer_count += 1;

            gst::PadProbeReturn::Ok
        },
    );

    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");

    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }

    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    let codecs = build_codecs(&encoder);
    let has_ctts = encoder
        .factory()
        .is_some_and(|f| f.name().starts_with("x265"));

    let compatible_brands = vec![
        b"iso4".into(),
        b"isom".into(),
        b"mp41".into(),
        b"mp42".into(),
    ];

    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        compatible_brands,
        ExpectedConfiguration {
            is_audio: false,
            width: 1920,
            height: 1080,
            has_ctts,
            has_stss: true,
            is_fragmented: false,
            codecs_len: 4,
            codecs,
            ..Default::default()
        },
    );
}

#[test]
fn test_caps_change_with_h264() {
    init();

    let Ok(encoder) = gst::ElementFactory::make("x264enc")
        .name("video_encoder")
        .property_from_str("speed-preset", "ultrafast")
        .property("bframes", 0u32)
        .build()
    else {
        println!("could not find encoder");
        return;
    };

    let Ok(parser) = gst::ElementFactory::make("h264parse")
        .name("video_parser")
        .build()
    else {
        println!("could not find parser");
        return;
    };

    let caps = gst::Caps::builder("video/x-h264").build();

    test_video_caps_change_with_encoder(encoder, parser, caps);
}

#[test]
fn test_caps_change_with_h265() {
    init();

    let Ok(encoder) = gst::ElementFactory::make("x265enc")
        .name("video_encoder")
        .property_from_str("speed-preset", "ultrafast")
        .build()
    else {
        println!("could not find encoder");
        return;
    };

    let Ok(parser) = gst::ElementFactory::make("h265parse")
        .name("video_parser")
        .property("disable-passthrough", true)
        .property("config-interval", -1)
        .build()
    else {
        println!("could not find parser");
        return;
    };

    let caps = gst::Caps::builder("video/x-h265")
        .field("stream-format", "hvc1")
        .build();

    test_video_caps_change_with_encoder(encoder, parser, caps);
}

#[test]
fn test_caps_change_with_vp8() {
    init();

    let Ok(encoder) = gst::ElementFactory::make("vp8enc")
        .name("video_encoder")
        .build()
    else {
        println!("could not find encoder");
        return;
    };

    let Ok(parser) = gst::ElementFactory::make("identity")
        .name("video_parser")
        .build()
    else {
        println!("could not find parser");
        return;
    };

    let caps = gst::Caps::builder("video/x-vp8").build();

    test_video_caps_change_with_encoder(encoder, parser, caps);
}

#[test]
fn test_caps_change_with_vp9() {
    init();

    let Ok(encoder) = gst::ElementFactory::make("vp9enc")
        .name("video_encoder")
        .build()
    else {
        println!("could not find encoder");
        return;
    };

    let Ok(parser) = gst::ElementFactory::make("vp9parse")
        .name("video_parser")
        .build()
    else {
        println!("could not find parser");
        return;
    };

    let caps = gst::Caps::builder("video/x-vp9").build();

    test_video_caps_change_with_encoder(encoder, parser, caps);
}

fn test_uncompressed_audio_with(format: &str, rate: u16, channels: u16, cb: impl FnOnce(&Path)) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "audiotestsrc num-buffers=34 ! audio/x-raw,format={format},rate={rate},channels={channels} ! mux. \
         isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build encoding pipeline");
        return;
    };
    let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());

    let dir = tempdir().unwrap();
    let mut location = dir.path().to_owned();
    location.push("test.mp4");

    let sink = pipeline.by_name("sink").unwrap();
    sink.set_property("location", location.to_str().expect("Non-UTF8 filename"));
    pipeline.into_completion();

    cb(&location)
}

fn test_roundtrip_uncompressed_audio(audio_format: &str, rate: u16, channels: u16) {
    test_uncompressed_audio_with(audio_format, rate, channels, |location| {
        let Ok(pipeline) = gst::parse::launch(
            "filesrc name=src ! qtdemux name=demux \
             demux.audio_0 ! queue ! fakesink",
        ) else {
            panic!("could not build decoding pipeline")
        };
        let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
        pipeline
            .by_name("src")
            .unwrap()
            .set_property("location", location.display().to_string());
        pipeline.into_completion();
    })
}

fn test_encode_uncompressed_audio(audio_format: &str, rate: u16, channels: u16) {
    let filename = format!("{audio_format}_{rate}x{channels}.mp4");
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=34 ! audio/x-raw,format={audio_format},rate={rate},channels={channels} ! isomp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    let sample_size: u16 = match audio_format {
        "F32LE" => 32,
        "F64LE" => 64,
        "S16LE" => 16,
        "S24LE" => 24,
        "S32LE" => 32,
        _ => unimplemented!(),
    };
    test_expected_uncompressed_audio_output(location, rate, channels, sample_size);
}

fn test_expected_uncompressed_audio_output(
    location: &Path,
    rate: u16,
    channels: u16,
    sample_size: u16,
) {
    let layout = match channels {
        2 => 2,
        8 => 12,
        _ => unimplemented!(),
    };
    check_generic_single_trak_file_structure(
        location,
        b"iso4".into(),
        0,
        vec![b"iso4".into()],
        ExpectedConfiguration {
            is_audio: true,
            audio_channel_count: channels,
            audio_sample_rate: rate.into(),
            audio_sample_size: sample_size,
            audio_channel_layout: layout,
            ..Default::default()
        },
    );
}

#[test]
fn encode_uncompressed_audio_s16() {
    init();
    test_encode_uncompressed_audio("S16LE", 8000, 2);
    test_roundtrip_uncompressed_audio("S16LE", 8000, 2);
}

#[test]
fn encode_uncompressed_audio_s24() {
    init();
    test_encode_uncompressed_audio("S24LE", 44100, 8);
    test_roundtrip_uncompressed_audio("S24LE", 44100, 8);
}

#[test]
fn encode_uncompressed_audio_s32() {
    init();
    test_encode_uncompressed_audio("S32LE", 48000, 8);
    test_roundtrip_uncompressed_audio("S32LE", 48000, 16);
}

#[test]
fn encode_uncompressed_audio_f32() {
    init();
    test_encode_uncompressed_audio("F32LE", 44100, 8);
    test_roundtrip_uncompressed_audio("F32LE", 44100, 8);
}

#[test]
fn encode_uncompressed_audio_f64() {
    init();
    test_encode_uncompressed_audio("F64LE", 48000, 8);
    test_roundtrip_uncompressed_audio("F64LE", 48000, 16);
}

fn test_bayer_roundtrip(bayer_format: &str) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=10 ! rgb2bayer ! video/x-bayer,format={bayer_format} ! mux. \
         isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build muxing pipeline");
        return;
    };
    let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());

    let dir = tempdir().unwrap();
    let mut location = dir.path().to_owned();
    location.push("test.mp4");

    let sink = pipeline.by_name("sink").unwrap();
    sink.set_property("location", location.to_str().expect("Unexpected filename"));
    pipeline.into_completion();

    // Now demux and decode
    let Ok(pipeline) = gst::parse::launch(
        "filesrc name=src ! qtdemux name=demux \
         demux.video_0 ! queue ! bayer2rgb ! fakesink",
    ) else {
        panic!("could not build demuxing pipeline")
    };
    let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", location.display().to_string());
    pipeline.into_completion();
}

// 8-bit formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr() {
    init();
    test_bayer_roundtrip("bggr");
}

#[test]
fn bayer_roundtrip_gbrg() {
    init();
    test_bayer_roundtrip("gbrg");
}

#[test]
fn bayer_roundtrip_grbg() {
    init();
    test_bayer_roundtrip("grbg");
}

#[test]
fn bayer_roundtrip_rggb() {
    init();
    test_bayer_roundtrip("rggb");
}

// 10-bit LE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr10le() {
    init();
    test_bayer_roundtrip("bggr10le");
}

#[test]
fn bayer_roundtrip_gbrg10le() {
    init();
    test_bayer_roundtrip("gbrg10le");
}

#[test]
fn bayer_roundtrip_grbg10le() {
    init();
    test_bayer_roundtrip("grbg10le");
}

#[test]
fn bayer_roundtrip_rggb10le() {
    init();
    test_bayer_roundtrip("rggb10le");
}

// 10-bit BE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr10be() {
    init();
    test_bayer_roundtrip("bggr10be");
}

#[test]
fn bayer_roundtrip_gbrg10be() {
    init();
    test_bayer_roundtrip("gbrg10be");
}

#[test]
fn bayer_roundtrip_grbg10be() {
    init();
    test_bayer_roundtrip("grbg10be");
}

#[test]
fn bayer_roundtrip_rggb10be() {
    init();
    test_bayer_roundtrip("rggb10be");
}

// 12-bit LE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr12le() {
    init();
    test_bayer_roundtrip("bggr12le");
}

#[test]
fn bayer_roundtrip_gbrg12le() {
    init();
    test_bayer_roundtrip("gbrg12le");
}

#[test]
fn bayer_roundtrip_grbg12le() {
    init();
    test_bayer_roundtrip("grbg12le");
}

#[test]
fn bayer_roundtrip_rggb12le() {
    init();
    test_bayer_roundtrip("rggb12le");
}

// 12-bit BE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr12be() {
    init();
    test_bayer_roundtrip("bggr12be");
}

#[test]
fn bayer_roundtrip_gbrg12be() {
    init();
    test_bayer_roundtrip("gbrg12be");
}

#[test]
fn bayer_roundtrip_grbg12be() {
    init();
    test_bayer_roundtrip("grbg12be");
}

#[test]
fn bayer_roundtrip_rggb12be() {
    init();
    test_bayer_roundtrip("rggb12be");
}

// 14-bit LE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr14le() {
    init();
    test_bayer_roundtrip("bggr14le");
}

#[test]
fn bayer_roundtrip_gbrg14le() {
    init();
    test_bayer_roundtrip("gbrg14le");
}

#[test]
fn bayer_roundtrip_grbg14le() {
    init();
    test_bayer_roundtrip("grbg14le");
}

#[test]
fn bayer_roundtrip_rggb14le() {
    init();
    test_bayer_roundtrip("rggb14le");
}

// 14-bit BE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr14be() {
    init();
    test_bayer_roundtrip("bggr14be");
}

#[test]
fn bayer_roundtrip_gbrg14be() {
    init();
    test_bayer_roundtrip("gbrg14be");
}

#[test]
fn bayer_roundtrip_grbg14be() {
    init();
    test_bayer_roundtrip("grbg14be");
}

#[test]
fn bayer_roundtrip_rggb14be() {
    init();
    test_bayer_roundtrip("rggb14be");
}

// 16-bit LE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr16le() {
    init();
    test_bayer_roundtrip("bggr16le");
}

#[test]
fn bayer_roundtrip_gbrg16le() {
    init();
    test_bayer_roundtrip("gbrg16le");
}

#[test]
fn bayer_roundtrip_grbg16le() {
    init();
    test_bayer_roundtrip("grbg16le");
}

#[test]
fn bayer_roundtrip_rggb16le() {
    init();
    test_bayer_roundtrip("rggb16le");
}

// 16-bit BE formats (4 patterns)
#[test]
fn bayer_roundtrip_bggr16be() {
    init();
    test_bayer_roundtrip("bggr16be");
}

#[test]
fn bayer_roundtrip_gbrg16be() {
    init();
    test_bayer_roundtrip("gbrg16be");
}

#[test]
fn bayer_roundtrip_grbg16be() {
    init();
    test_bayer_roundtrip("grbg16be");
}

#[test]
fn bayer_roundtrip_rggb16be() {
    init();
    test_bayer_roundtrip("rggb16be");
}

fn test_encode_compressed_raw_video(
    compressor: &str,
    video_format: &str,
    width: u32,
    height: u32,
    num_buffers: u32,
    cb: impl FnOnce(&Path),
) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers={num_buffers} ! video/x-raw,format={video_format},width={width},height={height} ! {compressor} ! isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build encoding pipeline");
        return;
    };

    run_pipeline(pipeline, cb);
}

fn test_encode_compressed_bayer(compressor: &str, bayer_format: &str, cb: impl FnOnce(&Path)) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=10 ! rgb2bayer ! video/x-bayer,format={bayer_format} ! {compressor} ! isomp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build encoding pipeline");
        return;
    };

    run_pipeline(pipeline, cb);
}

#[test]
fn encode_compressed_raw_rgb_zlib() {
    init();
    test_encode_compressed_raw_video("zlibcompress", "RGB", 320, 240, 10, |_| {});
}

#[test]
fn encode_compressed_raw_nv12_zlib() {
    init();
    test_encode_compressed_raw_video("zlibcompress", "NV12", 320, 240, 10, |_| {});
}

#[test]
fn encode_compressed_raw_i420_zlib() {
    init();
    test_encode_compressed_raw_video("zlibcompress", "I420", 320, 240, 10, |_| {});
}

#[test]
fn encode_compressed_raw_rgb_deflate() {
    init();
    test_encode_compressed_raw_video("deflatecompress", "RGB", 320, 240, 10, |_| {});
}

#[test]
fn encode_compressed_raw_rgb_brotli() {
    init();
    test_encode_compressed_raw_video("brotlicompress", "RGB", 320, 240, 10, |_| {});
}

#[test]
fn encode_compressed_bayer_zlib() {
    init();
    test_encode_compressed_bayer("zlibcompress", "rggb", |_| {});
}

fn test_roundtrip_compressed_raw_video(
    compressor: &str,
    decompressor: &str,
    video_format: &str,
    width: u32,
    height: u32,
) {
    test_encode_compressed_raw_video(compressor, video_format, width, height, 10, |location| {
        let Ok(pipeline) = gst::parse::launch(&format!(
            "filesrc name=src ! qtdemux name=demux \
             demux.video_0 ! queue ! {decompressor} ! fakesink"
        )) else {
            println!("could not build demux pipeline for compressed video roundtrip");
            return;
        };
        let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
        pipeline
            .by_name("src")
            .unwrap()
            .set_property("location", location.display().to_string());
        pipeline.into_completion();
    });
}

fn test_roundtrip_compressed_bayer(compressor: &str, decompressor: &str, bayer_format: &str) {
    test_encode_compressed_bayer(compressor, bayer_format, |location| {
        let Ok(pipeline) = gst::parse::launch(&format!(
            "filesrc name=src ! qtdemux name=demux \
             demux.video_0 ! queue ! {decompressor} ! fakesink"
        )) else {
            println!("could not build demux pipeline for compressed bayer roundtrip");
            return;
        };
        let pipeline = Pipeline(pipeline.downcast::<gst::Pipeline>().unwrap());
        pipeline
            .by_name("src")
            .unwrap()
            .set_property("location", location.display().to_string());
        pipeline.into_completion();
    });
}

#[test]
fn roundtrip_compressed_raw_rgb_zlib() {
    init();
    test_roundtrip_compressed_raw_video("zlibcompress", "zlibdecompress", "RGB", 320, 240);
}

#[test]
fn roundtrip_compressed_raw_nv12_zlib() {
    init();
    test_roundtrip_compressed_raw_video("zlibcompress", "zlibdecompress", "NV12", 320, 240);
}

#[test]
fn roundtrip_compressed_raw_i420_zlib() {
    init();
    test_roundtrip_compressed_raw_video("zlibcompress", "zlibdecompress", "I420", 320, 240);
}

#[test]
fn roundtrip_compressed_raw_rgb_deflate() {
    init();
    test_roundtrip_compressed_raw_video("deflatecompress", "deflatedecompress", "RGB", 320, 240);
}

#[test]
fn roundtrip_compressed_raw_rgb_brotli() {
    init();
    test_roundtrip_compressed_raw_video("brotlicompress", "brotlidecompress", "RGB", 320, 240);
}

#[test]
fn roundtrip_compressed_bayer_zlib() {
    init();
    test_roundtrip_compressed_bayer("zlibcompress", "zlibdecompress", "rggb");
}
