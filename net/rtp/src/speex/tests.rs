// GStreamer RTP Speex Payloader - unit tests
//
// Copyright (C) 2026 François Laignel <francois@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        crate::plugin_register_static().expect("rtpspeexpay2 test");
    });
}

fn speex_caps(rate: i32) -> gst::Caps {
    gst::Caps::builder("audio/x-speex")
        .field("rate", rate)
        .field("channels", 1i32)
        .build()
}

fn make_buffer(
    data: impl AsRef<[u8]> + Send + 'static,
    pts: gst::ClockTime,
    flags: gst::BufferFlags,
) -> gst::Buffer {
    let mut buffer = gst::Buffer::from_slice(data);
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(pts);
        buffer.set_flags(flags);
    }
    buffer
}

#[track_caller]
fn run_pay_only<B>(sink_caps: &gst::Caps, buffers: B) -> (Option<gst::Caps>, Vec<gst::Buffer>)
where
    B: IntoIterator<Item = gst::Buffer> + Send + 'static,
    <B as IntoIterator>::IntoIter: Send,
{
    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .caps(sink_caps)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data({
                    let mut buffers = buffers.into_iter();
                    move |appsrc, _offset| {
                        let Some(buffer) = buffers.next() else {
                            let _ = appsrc.end_of_stream();
                            return;
                        };
                        // Errors are collected from the bus below.
                        let _ = appsrc.push_buffer(buffer);
                    }
                })
                .build(),
        )
        .build();

    run_pay_with_src(appsrc)
}

#[track_caller]
fn run_pay_with_src(src: impl AsRef<gst::Element>) -> (Option<gst::Caps>, Vec<gst::Buffer>) {
    #[track_caller]
    fn pull_event(appsink: &gst_app::AppSink) -> Option<gst::Event> {
        let obj = appsink.try_pull_object(gst::ClockTime::from_seconds(10))?;
        Some(
            obj.downcast::<gst::Event>()
                .expect("expected an event on payloader src pad"),
        )
    }

    #[track_caller]
    fn expect_event(appsink: &gst_app::AppSink, expected: gst::EventType) -> gst::Event {
        let ev = pull_event(appsink)
            .unwrap_or_else(|| panic!("missing {expected:?} event on payloader src pad"));
        assert_eq!(
            ev.type_(),
            expected,
            "unexpected event on payloader src pad"
        );
        ev
    }

    let src = src.as_ref();
    let pipeline = gst::Pipeline::new();
    let pay = gst::ElementFactory::make("rtpspeexpay2")
        // Deterministic RTP timestamps for the assertions below
        .property("timestamp-offset", 0i64)
        .build()
        .unwrap();
    let appsink = gst_app::AppSink::builder()
        .sync(false)
        .buffer_list(true)
        .build();
    pipeline
        .add_many([src, &pay, appsink.upcast_ref()])
        .unwrap();
    src.link(&pay).unwrap();
    pay.link(appsink.upcast_ref::<gst::Element>()).unwrap();
    let bus = pipeline.bus().unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();

    expect_event(&appsink, gst::EventType::StreamStart);
    expect_event(&appsink, gst::EventType::Caps);
    expect_event(&appsink, gst::EventType::Segment);

    let mut out_caps = None::<gst::Caps>;
    let mut out_bufs = Vec::<gst::Buffer>::new();
    while let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_seconds(10)) {
        if out_caps.is_none() {
            out_caps = sample.caps().map(|c| c.to_owned());
        }

        if let Some(list) = sample.buffer_list() {
            out_bufs.extend(list.iter().map(|buf| buf.to_owned()));
        } else if let Some(buf) = sample.buffer() {
            out_bufs.push(buf.to_owned());
        }
    }

    let eos = appsink.is_eos();
    let error = bus.pop_filtered(&[gst::MessageType::Error]).or_else(|| {
        if eos {
            None
        } else {
            bus.timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Error])
        }
    });

    let _ = pipeline.set_state(gst::State::Null);

    if let Some(msg) = error {
        panic!("pay pipeline failed: {msg:?}");
    }
    if !eos {
        panic!("pay pipeline stopped without EOS or error");
    }

    (out_caps, out_bufs)
}

/// Each input buffer is payloaded verbatim as a single RTP packet (RFC 5574 sections 3.2-3.5),
/// the marker bit is set on the first packet (RFC 5574 section 3.1) and
/// the RTP timestamp is the sampling instant of the first frame in the packet.
#[test]
fn test_speex_pay_basic() {
    init();

    let frames = [&[0x11u8; 20][..], &[0x22; 40], &[0x33; 30]];
    let buffers: Vec<gst::Buffer> = frames
        .iter()
        .enumerate()
        .map(|(i, &frame)| {
            make_buffer(
                frame,
                gst::ClockTime::from_mseconds(i as u64 * 20),
                gst::BufferFlags::empty(),
            )
        })
        .collect();

    let (src_caps, packets) = run_pay_only(&speex_caps(8_000), buffers);

    let src_caps = src_caps.expect("src caps negotiated");
    let s = src_caps.structure(0).unwrap();
    assert_eq!(s.get::<&str>("media").unwrap(), "audio");
    assert_eq!(s.get::<&str>("encoding-name").unwrap(), "SPEEX");
    assert_eq!(s.get::<i32>("clock-rate").unwrap(), 8_000);
    assert_eq!(s.get::<&str>("encoding-params").unwrap(), "1");

    assert_eq!(packets.len(), 3);
    for (i, buf) in packets.iter().enumerate() {
        assert_eq!(
            buf.pts(),
            Some(gst::ClockTime::from_mseconds(i as u64 * 20)),
            "packet {i} pts"
        );

        let map = buf.map_readable().unwrap();
        let packet = rtp_types::RtpPacket::parse(&map).unwrap();
        assert_eq!(packet.payload(), frames[i], "packet {i} payload");
        assert_eq!(packet.marker_bit(), i == 0, "packet {i} marker bit");
        assert_eq!(packet.timestamp(), (i as u32) * 160, "packet {i} rtp time");
    }
}

/// All sampling rates allowed by RFC 5574
#[test]
fn test_speex_pay_rates() {
    init();

    for (rate, samples_per_frame) in [(8_000, 160u32), (16_000, 320), (32_000, 640)] {
        let frame = [0x42u8; 38];
        let buffer = make_buffer(frame, gst::ClockTime::ZERO, gst::BufferFlags::empty());
        let (src_caps, packets) = run_pay_only(&speex_caps(rate), [buffer]);

        let src_caps = src_caps.expect("src caps negotiated");
        let s = src_caps.structure(0).unwrap();
        assert_eq!(s.get::<i32>("clock-rate").unwrap(), rate);

        assert_eq!(packets.len(), 1);
        {
            let map = packets[0].map_readable().unwrap();
            let packet = rtp_types::RtpPacket::parse(&map).unwrap();
            assert_eq!(packet.payload(), frame.as_slice());
            assert!(packet.marker_bit());
            assert_eq!(packet.timestamp(), 0);
        }

        // A second packet 20ms later gets the sampling instant of its first frame
        let buffers = [
            make_buffer(
                vec![0x42; 38],
                gst::ClockTime::ZERO,
                gst::BufferFlags::empty(),
            ),
            make_buffer(
                vec![0x43; 38],
                gst::ClockTime::from_mseconds(20),
                gst::BufferFlags::empty(),
            ),
        ];
        let (_, packets) = run_pay_only(&speex_caps(rate), buffers);

        assert_eq!(packets.len(), 2);
        let map = packets[1].map_readable().unwrap();
        let packet = rtp_types::RtpPacket::parse(&map).unwrap();
        assert!(!packet.marker_bit());
        assert_eq!(packet.timestamp(), samples_per_frame);
    }
}

/// The marker bit is set on the first packet sent after a discontinuity or a gap
/// (silence period), and gap buffers are not payloaded (RFC 5574 section 3.1).
#[test]
fn test_speex_pay_marker_on_discont_and_gap() {
    init();

    let buffers = [
        make_buffer(
            vec![0x01; 20],
            gst::ClockTime::ZERO,
            gst::BufferFlags::empty(),
        ),
        make_buffer(
            vec![0x02; 20],
            gst::ClockTime::from_mseconds(20),
            gst::BufferFlags::DISCONT,
        ),
        make_buffer(
            vec![0x03; 20],
            gst::ClockTime::from_mseconds(40),
            gst::BufferFlags::empty(),
        ),
        make_buffer(
            vec![0x04; 20],
            gst::ClockTime::from_mseconds(60),
            gst::BufferFlags::GAP,
        ),
        make_buffer(
            vec![0x05; 20],
            gst::ClockTime::from_mseconds(80),
            gst::BufferFlags::empty(),
        ),
    ];

    let (_, packets) = run_pay_only(&speex_caps(8_000), buffers);

    // The gap buffer is dropped
    assert_eq!(packets.len(), 4);

    let payloads: Vec<Vec<u8>> = packets
        .iter()
        .map(|p| {
            let map = p.map_readable().unwrap();
            rtp_types::RtpPacket::parse(&map)
                .unwrap()
                .payload()
                .to_vec()
        })
        .collect();
    assert_eq!(
        payloads,
        vec![
            vec![0x01; 20],
            vec![0x02; 20],
            vec![0x03; 20],
            vec![0x05; 20]
        ]
    );

    let markers: Vec<bool> = packets
        .iter()
        .map(|p| {
            let map = p.map_readable().unwrap();
            rtp_types::RtpPacket::parse(&map).unwrap().marker_bit()
        })
        .collect();
    assert_eq!(markers, vec![true, true, false, true]);

    let timestamps: Vec<u32> = packets
        .iter()
        .map(|p| {
            let map = p.map_readable().unwrap();
            rtp_types::RtpPacket::parse(&map).unwrap().timestamp()
        })
        .collect();
    assert_eq!(timestamps, vec![0, 160, 320, 640]);
}

/// Buffers flagged as HEADER (e.g. Speex stream headers) are not payloaded:
/// per RFC 5574 section 3.3, the RTP payload consists only of Speex frames.
#[test]
fn test_speex_pay_drops_header_buffers() {
    init();

    let buffers = [
        make_buffer(
            b"Speex   ".to_vec(),
            gst::ClockTime::ZERO,
            gst::BufferFlags::HEADER,
        ),
        make_buffer(
            vec![0x42; 38],
            gst::ClockTime::ZERO,
            gst::BufferFlags::empty(),
        ),
    ];

    let (_, packets) = run_pay_only(&speex_caps(8_000), buffers);

    assert_eq!(packets.len(), 1);
    let map = packets[0].map_readable().unwrap();
    let packet = rtp_types::RtpPacket::parse(&map).unwrap();
    assert_eq!(packet.payload(), &[0x42; 38]);
    assert!(packet.marker_bit());
}

/// End-to-end with the real `speexenc`: encoded frames are payloaded as-is,
/// the first packet is marked and RTP timestamps advance by 160 samples
/// (20 ms at 8 kHz) per frame.
#[test]
fn test_speex_pay_with_encoder() {
    init();

    if gst::ElementFactory::find("audiotestsrc").is_none()
        || gst::ElementFactory::find("speexenc").is_none()
    {
        // encoder not available in this environment
        return;
    }

    let src = gst::parse::bin_from_description_with_name(
        "audiotestsrc is-live=true num-buffers=20 samplesperbuffer=160 wave=ticks
         ! audio/x-raw,rate=8000,channels=1 ! speexenc",
        true,
        "rtpspeextestsrc",
    )
    .expect("failed to build source bin");
    let (src_caps, packets) = run_pay_with_src(src);

    let src_caps = src_caps.expect("src caps negotiated");
    let s = src_caps.structure(0).unwrap();
    assert_eq!(s.get::<&str>("media").unwrap(), "audio");
    assert_eq!(s.get::<&str>("encoding-name").unwrap(), "SPEEX");
    assert_eq!(s.get::<i32>("clock-rate").unwrap(), 8_000);

    // 20 buffers of 160 samples = 20 Speex frames of 20 ms each
    assert_eq!(packets.len(), 20);

    let mut prev_ts = None;
    for (i, buf) in packets.iter().enumerate() {
        let map = buf.map_readable().unwrap();
        let packet = rtp_types::RtpPacket::parse(&map).unwrap();
        assert!(!packet.payload().is_empty(), "packet {i} payload empty");
        assert_eq!(packet.marker_bit(), i == 0, "packet {i} marker bit");

        if let Some(prev_ts) = prev_ts {
            // The first frame is shorter because of the encoder lookahead,
            // subsequent frames are 20 ms = 160 samples at 8 kHz
            if i >= 2 {
                assert_eq!(
                    packet.timestamp().wrapping_sub(prev_ts),
                    160,
                    "packet {i} rtp time delta"
                );
            }
        }
        prev_ts = Some(packet.timestamp());
    }
}

fn rtp_caps(clock_rate: i32) -> gst::Caps {
    gst::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "SPEEX")
        .field("clock-rate", clock_rate)
        .field("encoding-params", "1")
        .build()
}

/// Reads the `idx`-th little-endian u32 field of an 80-byte Speex identification header
/// (fields start after the 8-byte magic and the 20-byte version string).
fn ident_field(ident: &[u8], idx: usize) -> u32 {
    let start = 8 + 20 + idx * 4;
    u32::from_le_bytes(ident[start..start + 4].try_into().unwrap())
}

#[track_caller]
fn run_depay(
    sink_caps: &gst::Caps,
    packets: &[(&[u8], bool, u32, bool)],
) -> Vec<(Vec<u8>, gst::BufferFlags)> {
    #[track_caller]
    fn pull_event(appsink: &gst_app::AppSink) -> Option<gst::Event> {
        let obj = appsink.try_pull_object(gst::ClockTime::from_seconds(10))?;
        Some(
            obj.downcast::<gst::Event>()
                .expect("expected an event on depayloader src pad"),
        )
    }

    #[track_caller]
    fn expect_event(appsink: &gst_app::AppSink, expected: gst::EventType) -> gst::Event {
        let ev = pull_event(appsink)
            .unwrap_or_else(|| panic!("missing {expected:?} event on depayloader src pad"));
        assert_eq!(
            ev.type_(),
            expected,
            "unexpected event on depayloader src pad"
        );
        ev
    }

    let buffers: Vec<gst::Buffer> = packets
        .iter()
        .enumerate()
        .map(|(i, (payload, marker, ts, discont))| {
            let bytes = rtp_types::RtpPacketBuilder::new()
                .payload_type(96)
                .sequence_number(i as u16)
                .timestamp(*ts)
                .ssrc(0x1234)
                .marker_bit(*marker)
                .payload(*payload)
                .write_vec()
                .unwrap();
            let mut buffer = gst::Buffer::from_slice(bytes);
            if *discont {
                buffer
                    .get_mut()
                    .unwrap()
                    .set_flags(gst::BufferFlags::DISCONT);
            }

            buffer
        })
        .collect();

    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .caps(sink_caps)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data({
                    let mut buffers = buffers.into_iter();
                    move |appsrc, _offset| {
                        let Some(buffer) = buffers.next() else {
                            let _ = appsrc.end_of_stream();
                            return;
                        };
                        // Errors are collected from the bus below.
                        let _ = appsrc.push_buffer(buffer);
                    }
                })
                .build(),
        )
        .build();

    let pipeline = gst::Pipeline::new();
    let depay = gst::ElementFactory::make("rtpspeexdepay2").build().unwrap();
    let appsink = gst_app::AppSink::builder()
        .sync(false)
        .buffer_list(true)
        .build();
    let appsrc = appsrc.upcast::<gst::Element>();
    pipeline
        .add_many([&appsrc, &depay, appsink.upcast_ref()])
        .unwrap();
    appsrc.link(&depay).unwrap();
    depay.link(appsink.upcast_ref::<gst::Element>()).unwrap();
    let bus = pipeline.bus().unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();

    expect_event(&appsink, gst::EventType::StreamStart);
    expect_event(&appsink, gst::EventType::Caps);
    expect_event(&appsink, gst::EventType::Segment);

    let mut out_caps = None::<gst::Caps>;
    let mut out = vec![];
    while let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_seconds(10)) {
        if out_caps.is_none() {
            out_caps = sample.caps().map(|c| c.to_owned());
        }

        let bufs = if let Some(list) = sample.buffer_list() {
            list.iter().map(|buf| buf.to_owned()).collect()
        } else {
            sample
                .buffer()
                .map(|buf| vec![buf.to_owned()])
                .unwrap_or_default()
        };
        for buf in bufs {
            let flags = buf.flags();
            out.push((buf.map_readable().unwrap().as_slice().to_vec(), flags));
        }
    }

    let eos = appsink.is_eos();
    let error = bus.pop_filtered(&[gst::MessageType::Error]).or_else(|| {
        if eos {
            None
        } else {
            bus.timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Error])
        }
    });

    let _ = pipeline.set_state(gst::State::Null);

    if let Some(msg) = error {
        panic!("depay pipeline failed: {msg:?}");
    }
    if !eos {
        panic!("depay pipeline stopped without EOS or error");
    }

    let out_caps = out_caps.expect("src caps negotiated");
    let s = out_caps.structure(0).unwrap();
    assert_eq!(s.name(), "audio/x-speex");
    assert!(s.get::<gst::ArrayRef>("streamheader").is_ok());

    out
}

/// The payload of each packet is passed through verbatim (RFC 5574 sections 3.2-3.5),
/// preceded by the two synthetic stream headers, and the marker bit results in a RESYNC
/// flag on the output buffer (RFC 5574 section 3.1).
#[test]
fn test_speex_depay_basic() {
    init();

    let payloads = [&[1, 2, 3][..], &[4, 5], &[6]];
    let packets = [
        (payloads[0], true, 0, false),
        (payloads[1], false, 160, false),
        (payloads[2], false, 320, false),
    ];

    let out = run_depay(&rtp_caps(8_000), &packets);

    // Two synthetic stream headers, then the payloads verbatim
    assert_eq!(out.len(), 2 + payloads.len());

    let (ident, ident_flags) = &out[0];
    assert_eq!(ident.len(), 80);
    assert!(ident.starts_with(b"Speex   "));
    assert!(ident_flags.contains(gst::BufferFlags::HEADER));
    assert_eq!(ident_field(ident, 2), 8_000);
    assert_eq!(ident_field(ident, 3), 0);

    let (comment, comment_flags) = &out[1];
    assert!(comment_flags.contains(gst::BufferFlags::HEADER));
    assert!(comment.len() > 4);

    for (i, payload) in payloads.iter().enumerate() {
        let (bytes, flags) = &out[2 + i];
        assert_eq!(bytes, payload, "payload {i}");
        // marker bit on the first packet -> RESYNC on the first payload buffer
        assert_eq!(
            flags.contains(gst::BufferFlags::RESYNC),
            i == 0,
            "payload {i} RESYNC flag"
        );
    }
}

/// Non RFC 5574 compliant clock-rates are accepted (lenient) and passed through
/// to the output caps, with a warning.
#[test]
fn test_speex_depay_lenient_clock_rate() {
    init();

    let packets = [(&[0xaau8, 0xbb][..], true, 0, false)];

    let out = run_depay(&rtp_caps(6000), &packets);

    // 2 headers + 1 payload
    assert_eq!(out.len(), 3);
    assert_eq!(out[2].0, packets[0].0);
}

/// Packets with an empty payload are dropped.
#[test]
fn test_speex_depay_drops_empty_payload() {
    init();

    let packets = [(&[][..], true, 0, false), (&[0x42], false, 160, false)];

    let out = run_depay(&rtp_caps(8_000), &packets);

    // 2 headers + 1 payload, the empty packet is dropped
    assert_eq!(out.len(), 3);
    assert_eq!(out[2].0, packets[1].0);
}

/// Roundtrip: rtpspeexpay2 ! rtpspeexdepay2 passes the Speex frames through unchanged.
#[test]
fn test_speex_pay_depay_roundtrip() {
    use crate::tests::{ExpectedBuffer, ExpectedPacket, Source, run_test_pipeline};

    init();

    let frames = [&[0x11u8; 20][..], &[0x22; 40], &[0x33; 30]];
    let buffers: Vec<gst::Buffer> = frames
        .iter()
        .enumerate()
        .map(|(i, &frame)| {
            make_buffer(
                frame,
                gst::ClockTime::from_mseconds(i as u64 * 20),
                if i == 0 {
                    gst::BufferFlags::DISCONT
                } else {
                    gst::BufferFlags::empty()
                },
            )
        })
        .collect();

    let mut expected_pay = Vec::with_capacity(3);
    for (i, frame) in frames.iter().enumerate() {
        expected_pay.push(vec![
            ExpectedPacket::builder()
                .pts(gst::ClockTime::from_mseconds(i as u64 * 20))
                .flags(if i == 0 {
                    gst::BufferFlags::DISCONT | gst::BufferFlags::MARKER
                } else {
                    gst::BufferFlags::empty()
                })
                .pt(96)
                .rtp_time((i as u32) * 160)
                .marker_bit(i == 0)
                .size(12 + frame.len())
                .build(),
        ]);
    }

    // The depayloader outputs the two synthetic stream headers out-of-band, right before
    // the first payload buffer (same buffer list), then one buffer per packet
    let mut expected_depay = vec![vec![
        ExpectedBuffer::builder()
            .pts(gst::ClockTime::ZERO)
            .flags(gst::BufferFlags::HEADER)
            .ignore_flags(gst::BufferFlags::DISCONT)
            .size(80)
            .build(),
        ExpectedBuffer::builder()
            .pts(gst::ClockTime::ZERO)
            .flags(gst::BufferFlags::HEADER)
            .ignore_flags(gst::BufferFlags::DISCONT)
            .build(),
        ExpectedBuffer::builder()
            .pts(gst::ClockTime::ZERO)
            .size(frames[0].len())
            .flags(gst::BufferFlags::RESYNC)
            .build(),
    ]];
    for (i, frame) in frames.iter().enumerate().skip(1) {
        expected_depay.push(vec![
            ExpectedBuffer::builder()
                .pts(gst::ClockTime::from_mseconds(i as u64 * 20))
                .size(frame.len())
                .flags(gst::BufferFlags::empty())
                .build(),
        ]);
    }

    run_test_pipeline(
        Source::Buffers(speex_caps(8000), buffers),
        "rtpspeexpay2 timestamp-offset=0",
        "rtpspeexdepay2",
        expected_pay,
        expected_depay,
    );
}

/// The wideband/ultra-wideband modes and frame sizes are selected from the clock-rate in
/// the synthetic identification header (same thresholds as the C implementation),
/// and the rate is passed through to the output caps.
#[test]
fn test_speex_depay_modes() {
    init();

    for (clock_rate, mode, frame_size) in [(8_000, 0, 160), (16_000, 1, 320), (32_000, 2, 640)] {
        let packets = [(&[0x01u8][..], true, 0, false)];

        let out = run_depay(&rtp_caps(clock_rate), &packets);

        let (ident, ident_flags) = &out[0];
        assert_eq!(ident.len(), 80);
        assert!(ident.starts_with(b"Speex   "));
        assert!(ident_flags.contains(gst::BufferFlags::HEADER));
        assert_eq!(ident_field(ident, 1), 80, "header_size");
        assert_eq!(ident_field(ident, 2), clock_rate as u32, "rate");
        assert_eq!(ident_field(ident, 3), mode, "mode");
        assert_eq!(ident_field(ident, 5), 1, "nb_channels");
        assert_eq!(ident_field(ident, 7), frame_size, "frame_size");
        assert_eq!(ident_field(ident, 9), 1, "frames_per_packet");

        assert_eq!(out.len(), 3);
        assert_eq!(out[2].0, packets[0].0);
    }
}

/// encoding-params drives the channels field of the output caps and the nb_channels field
/// of the synthetic header; a missing encoding-params defaults to mono.
/// Non-mono streams are not RFC 5574 compliant but are accepted (with a warning),
/// like non-compliant rates.
#[test]
fn test_speex_depay_encoding_params() {
    init();

    let packets = [(&[0x01u8][..], true, 0, false)];

    // stereo: accepted leniently, passed through
    let caps = gst::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "SPEEX")
        .field("clock-rate", 8000i32)
        .field("encoding-params", "2")
        .build();
    let out = run_depay(&caps, &packets);
    assert_eq!(ident_field(&out[0].0, 5), 2, "nb_channels");
    assert_eq!(out[2].0, packets[0].0);

    // missing encoding-params: defaults to mono
    let caps = gst::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "SPEEX")
        .field("clock-rate", 8_000i32)
        .build();
    let out = run_depay(&caps, &packets);
    assert_eq!(ident_field(&out[0].0, 5), 1, "nb_channels");
}

/// The marker bit on any packet (not just the first) results in a RESYNC flag on the
/// corresponding output buffer (RFC 5574 section 3.1: first packet after a silence period).
#[test]
fn test_speex_depay_marker_on_later_packet() {
    init();

    let packets = [
        (&[0x01u8][..], false, 0, false),
        (&[0x02], true, 160, false),
        (&[0x03], false, 320, false),
    ];

    let out = run_depay(&rtp_caps(8_000), &packets);

    assert_eq!(out.len(), 2 + 3);
    for (i, expected_resync) in [false, true, false].iter().enumerate() {
        assert_eq!(
            out[2 + i].1.contains(gst::BufferFlags::RESYNC),
            *expected_resync,
            "payload {i} RESYNC flag"
        );
    }
}

/// The payloader is strict about what it produces: a non RFC 5574 compliant sink rate
/// (e.g. 6000 Hz as emitted by speexenc) does not negotiate.
#[test]
#[should_panic]
fn test_speex_pay_rejects_non_compliant_rate() {
    init();

    let buffer = make_buffer([0x42; 38], gst::ClockTime::ZERO, gst::BufferFlags::empty());

    let _ = run_pay_only(&speex_caps(6_000), [buffer]);
}
