// GStreamer RTP LDAC Payloader - unit tests
//
// Copyright (C) 2026 François Laignel <francois@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;

use crate::ldac::pay::imp::{Channels, Eqmid};

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        crate::plugin_register_static().expect("rtpldacpay2 test");
    });
}

// Size of the buffers emitted by the LDAC encoder for a full packet
const LDAC_PACKET_SIZE: usize = 660;

fn make_sink_caps(rate: i32, channels: Channels, eqmid: Eqmid) -> gst::Caps {
    gst::Caps::builder("audio/x-ldac")
        .field("rate", rate)
        .field("channels", channels.count() as i32)
        .field("eqmid", eqmid.into_caps_field())
        .build()
}

fn make_buffer(data: u8, pts: gst::ClockTime, discont: bool) -> gst::Buffer {
    let mut buf = gst::Buffer::from_slice([data; LDAC_PACKET_SIZE]);

    let buf_ref = buf.get_mut().unwrap();
    buf_ref.set_pts(pts);
    buf_ref.set_duration(gst::ClockTime::from_mseconds(20));

    if discont {
        buf_ref.set_flags(gst::BufferFlags::DISCONT);
    }

    buf
}

#[track_caller]
fn run_payloader<B>(
    sink_caps: &gst::Caps,
    buffers: B,
    mtu: Option<u32>,
) -> (gst::Caps, Vec<gst::Buffer>)
where
    B: IntoIterator<Item = gst::Buffer> + Send + 'static,
    <B as IntoIterator>::IntoIter: Send,
{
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

    init();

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
                        // Errors are collected from the bus below
                        let _ = appsrc.push_buffer(buffer);
                    }
                })
                .build(),
        )
        .build()
        .upcast();

    let pipeline = gst::Pipeline::new();
    let pay = gst::ElementFactory::make("rtpldacpay2")
        .property_if_some("mtu", mtu)
        .build()
        .unwrap();
    let appsink = gst_app::AppSink::builder()
        .sync(false)
        .buffer_list(true)
        .build();

    pipeline
        .add_many([&appsrc, &pay, appsink.upcast_ref()])
        .unwrap();
    gst::Element::link_many([&appsrc, &pay, appsink.upcast_ref()]).unwrap();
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

    let caps = out_caps.expect("no caps on payloader src pad");

    (caps, out_bufs)
}

#[test]
fn test_pay_basic() {
    init();

    let sink_caps = make_sink_caps(48_000, Channels::Stereo, Eqmid::Hq);

    let input_buffers = [
        make_buffer(0x11, gst::ClockTime::ZERO, true),
        make_buffer(0x22, gst::ClockTime::from_mseconds(20), false),
        make_buffer(0x33, gst::ClockTime::from_mseconds(40), false),
    ];

    let (src_caps, out_bufs) = run_payloader(&sink_caps, input_buffers.clone(), None);

    let s = src_caps.structure(0).unwrap();
    assert_eq!(s.name(), "application/x-rtp");
    assert_eq!(s.get::<&str>("media").unwrap(), "audio");
    assert_eq!(s.get::<&str>("encoding-name").unwrap(), "X-GST-LDAC");
    assert_eq!(s.get::<i32>("clock-rate").unwrap(), 48_000);

    // One packet per input buffer
    assert_eq!(out_bufs.len(), input_buffers.len());

    let (initial_rtp_time, initial_seqnum) = {
        let map = out_bufs[0].map_readable().unwrap();
        let packet = rtp_types::RtpPacket::parse(&map).expect("invalid RTP packet");
        (packet.timestamp(), packet.sequence_number())
    };

    for (i, out_buf) in out_bufs.iter().enumerate() {
        let map = out_buf.map_readable().unwrap();
        let packet = rtp_types::RtpPacket::parse(&map).expect("invalid RTP packet");

        let input = input_buffers[i].map_readable().unwrap();

        // Default payload type
        assert_eq!(packet.payload_type(), 96);
        assert_eq!(
            packet.sequence_number(),
            initial_seqnum.wrapping_add(i as u16)
        );
        // 20ms at 48kHz clock-rate
        assert_eq!(
            packet.timestamp(),
            initial_rtp_time.wrapping_add(i as u32 * 20 * 48_000 / 1_000)
        );
        // Marker bit on the first packet only
        assert_eq!(packet.marker_bit(), i == 0);

        // One byte header with the frame count (eqmid 0, 2 channels -> 2 frames per packet)
        // followed by the input data
        let payload = packet.payload();
        assert_eq!(payload.len(), 1 + LDAC_PACKET_SIZE);
        assert_eq!(payload[0], 2);
        assert_eq!(&payload[1..], input.as_slice());

        assert_eq!(out_buf.pts(), input_buffers[i].pts());
        assert_eq!(out_buf.flags().contains(gst::BufferFlags::DISCONT), i == 0);
    }
}

// The frame count in the packet header depends on eqmid and channels.
#[test]
fn test_pay_frame_count() {
    init();

    for (eqmid, channels, expected_frame_count) in [
        (Eqmid::Hq, Channels::Mono, 4u8),
        (Eqmid::Hq, Channels::Stereo, 2),
        (Eqmid::Sq, Channels::Mono, 6),
        (Eqmid::Sq, Channels::Stereo, 3),
        (Eqmid::Mq, Channels::Mono, 12),
        (Eqmid::Mq, Channels::Stereo, 6),
    ] {
        let sink_caps = make_sink_caps(44100, channels, eqmid);
        let input = make_buffer(0xa5, gst::ClockTime::ZERO, true);

        let (_, out_bufs) = run_payloader(&sink_caps, [input], None);

        assert_eq!(out_bufs.len(), 1);
        let map = out_bufs[0].map_readable().unwrap();

        let packet = rtp_types::RtpPacket::parse(&map).expect("invalid RTP packet");
        let payload = packet.payload();
        assert_eq!(
            payload[0], expected_frame_count,
            "unexpected frame count for {eqmid:?}, {channels:?}"
        );
        assert_eq!(&payload[1..], &[0xa5; LDAC_PACKET_SIZE][..]);
    }
}

// The clock-rate in the src caps follows the sink rate.
#[test]
fn test_pay_src_caps_clock_rate() {
    init();

    for rate in [44_100i32, 48_000, 88_200, 96_000] {
        let sink_caps = make_sink_caps(rate, Channels::Mono, Eqmid::Sq);
        let input = make_buffer(0x00, gst::ClockTime::ZERO, true);

        let (src_caps, out_bufs) = run_payloader(&sink_caps, [input], None);

        let s = src_caps.structure(0).unwrap();
        assert_eq!(s.get::<i32>("clock-rate").unwrap(), rate);

        assert_eq!(out_bufs.len(), 1);
        let map = out_bufs[0].map_readable().unwrap();
        // The initial RTP timestamp is random, only check the packet parses
        rtp_types::RtpPacket::parse(&map).expect("invalid RTP packet");
    }
}

// Buffers whose size does not match the packet unit implied by the negotiated
// caps (eqmid 0, 2 channels: 2 frames of 330 bytes = one 660 byte unit) must be
// rejected instead of being payloaded with a wrong frame count header.
#[test]
#[should_panic]
fn test_pay_invalid_buffer_size() {
    init();

    let sink_caps = make_sink_caps(48000, Channels::Stereo, Eqmid::Hq);

    for bad_size in [0usize, 330, 661, 1320] {
        let mut buf = gst::Buffer::from_slice(vec![0x00; bad_size]);
        {
            let buf_ref = buf.get_mut().unwrap();
            buf_ref.set_pts(gst::ClockTime::ZERO);
            buf_ref.set_flags(gst::BufferFlags::DISCONT);
        }

        let _ = run_payloader(&sink_caps, vec![buf], None);
    }
}

// The MTU must be at least 679 bytes for LDAC A2DP streaming, and 679 is the default
#[test]
fn test_pay_mtu() {
    init();

    // Default MTU is the 679 bytes required for LDAC A2DP streaming
    let pay = gst::ElementFactory::make("rtpldacpay2").build().unwrap();
    assert_eq!(pay.property::<u32>("mtu"), 679);

    let sink_caps = make_sink_caps(48000, Channels::Stereo, Eqmid::Hq);
    let input = make_buffer(0x00, gst::ClockTime::ZERO, true);

    // MTU too small: caps must be rejected and the pipeline must error out.
    // The caps event never reaches the src pad, so check the error on the
    // bus instead of going through run_pay_only's event expectations.
    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .caps(&sink_caps)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data({
                    let mut input = Some(input.clone());
                    move |appsrc, _offset| {
                        if let Some(buf) = input.take() {
                            let _ = appsrc.push_buffer(buf);
                        } else {
                            let _ = appsrc.end_of_stream();
                        }
                    }
                })
                .build(),
        )
        .build()
        .upcast();
    let pipeline = gst::Pipeline::new();
    let pay = gst::ElementFactory::make("rtpldacpay2")
        .property("mtu", 600u32)
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.add_many([&appsrc, &pay, &sink]).unwrap();
    gst::Element::link_many([&appsrc, &pay, &sink]).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();

    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(10),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .expect("no EOS/error from pay pipeline");
    let _ = pipeline.set_state(gst::State::Null);
    assert_eq!(
        msg.type_(),
        gst::MessageType::Error,
        "pipeline with mtu=600 should have failed, got {msg:?}"
    );

    // The required MTU is accepted
    let (_, out_bufs) = run_payloader(&sink_caps, [input], Some(679));
    assert_eq!(out_bufs.len(), 1);
}
