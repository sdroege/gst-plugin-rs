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
