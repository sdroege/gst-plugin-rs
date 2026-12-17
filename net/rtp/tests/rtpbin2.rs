//
// Copyright (C) 2023 Matthew Waters <matthew@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU16, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use gst::{Caps, prelude::*};
use gst_check::Harness;
use rtcp_types::{Compound, Packet, RtcpPacketWriter, RtcpPacketWriterExt};
use rtp_types::*;

static ELEMENT_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn next_element_counter() -> usize {
    ELEMENT_COUNTER.fetch_add(1, Ordering::SeqCst)
}

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstrsrtp::plugin_register_static().expect("rtpbin2 test");
    });
}

const TEST_DEFAULT_SSRC: u32 = 0x12345678;
const TEST_PT: u8 = 96;
const TEST_CLOCK_RATE: u32 = 48000;

fn generate_rtp_buffer(ssrc: u32, seqno: u16, rtpts: u32, payload_len: usize) -> gst::Buffer {
    generate_rtp_buffer_with_pt(TEST_PT, ssrc, seqno, rtpts, payload_len)
}

fn generate_rtp_buffer_with_pt(
    pt: u8,
    ssrc: u32,
    seqno: u16,
    rtpts: u32,
    payload_len: usize,
) -> gst::Buffer {
    let payload = vec![4; payload_len];
    let packet = RtpPacketBuilder::new()
        .ssrc(ssrc)
        .payload_type(pt)
        .sequence_number(seqno)
        .timestamp(rtpts)
        .payload(payload.as_slice());
    let size = packet.calculate_size().unwrap();
    let mut data = vec![0; size];
    packet.write_into(&mut data).unwrap();
    gst::Buffer::from_mut_slice(data)
}

#[derive(Debug, Copy, Clone)]
struct PacketInfo {
    seq_no: u16,
    rtp_ts: u32,
    payload_len: usize,
    ssrc: u32,
}

impl PacketInfo {
    fn generate_buffer(&self, dts: Option<gst::ClockTime>) -> gst::Buffer {
        let mut buf = generate_rtp_buffer(self.ssrc, self.seq_no, self.rtp_ts, self.payload_len);
        let buf_mut = buf.make_mut();
        buf_mut.set_dts(dts);
        buf
    }
}

fn send_init() -> gst_check::Harness {
    init();

    let id = next_element_counter();

    let elem = gst::ElementFactory::make("rtpsend")
        .property("rtp-id", id.to_string())
        .build()
        .unwrap();
    let mut h = Harness::with_element(&elem, Some("rtp_sink_0"), Some("rtp_src_0"));
    h.play();

    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();
    h.set_src_caps(caps);

    h
}

fn send_push<I>(h: &mut gst_check::Harness, packets: I, buffer_list: bool)
where
    I: IntoIterator<Item = PacketInfo>,
{
    if buffer_list {
        let mut list = gst::BufferList::new();
        let list_mut = list.make_mut();
        for packet in packets {
            list_mut.add(packet.generate_buffer(None));
        }
        let push_pad = h
            .element()
            .unwrap()
            .static_pad("rtp_sink_0")
            .unwrap()
            .peer()
            .unwrap();
        push_pad.push_list(list).unwrap();
    } else {
        for packet in packets {
            h.push(packet.generate_buffer(None)).unwrap();
        }
    }
}

fn send_pull<I>(h: &mut gst_check::Harness, packets: I)
where
    I: IntoIterator<Item = PacketInfo>,
{
    for packet in packets {
        let buffer = h.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
        assert_eq!(rtp.sequence_number(), packet.seq_no);
    }
}

fn send_check_stats<I>(h: &mut gst_check::Harness, packets: I)
where
    I: IntoIterator<Item = PacketInfo>,
{
    let mut n_packets = 0;
    let mut n_bytes = 0;
    for packet in packets {
        n_packets += 1;
        n_bytes += packet.payload_len;
    }
    let stats = h.element().unwrap().property::<gst::Structure>("stats");

    let session_stats = stats.get::<gst::Structure>("0").unwrap();
    let source_stats = session_stats
        .get::<gst::Structure>(TEST_DEFAULT_SSRC.to_string())
        .unwrap();
    assert_eq!(source_stats.get::<u32>("ssrc").unwrap(), TEST_DEFAULT_SSRC);
    assert_eq!(
        source_stats.get::<u32>("clock-rate").unwrap(),
        TEST_CLOCK_RATE
    );
    assert!(source_stats.get::<bool>("sender").unwrap());
    assert!(source_stats.get::<bool>("local").unwrap());
    assert_eq!(source_stats.get::<u64>("packets-sent").unwrap(), n_packets);
    assert_eq!(
        source_stats.get::<u64>("octets-sent").unwrap(),
        n_bytes as u64
    );
}

#[test]
fn test_send() {
    init();

    let mut h = send_init();

    send_push(&mut h, PACKETS_TEST_1, false);
    send_pull(&mut h, PACKETS_TEST_1);
    send_check_stats(&mut h, PACKETS_TEST_1);
}

#[test]
fn test_send_list() {
    let mut h = send_init();

    send_push(&mut h, PACKETS_TEST_1, true);
    send_pull(&mut h, PACKETS_TEST_1);
    send_check_stats(&mut h, PACKETS_TEST_1);
}

#[test]
fn test_send_benchmark() {
    init();
    let clock = gst::SystemClock::obtain();
    const N_PACKETS: usize = 2 * 1024 * 1024;
    let mut packets = Vec::with_capacity(N_PACKETS);
    for i in 0..N_PACKETS {
        packets.push(
            PacketInfo {
                seq_no: (i & u16::MAX as usize) as u16,
                rtp_ts: i as u32,
                payload_len: 8,
                ssrc: TEST_DEFAULT_SSRC,
            }
            .generate_buffer(None),
        )
    }

    let mut h = send_init();

    let start = clock.time();

    for packet in packets {
        h.push(packet).unwrap();
    }

    let pushed = clock.time();

    for i in 0..N_PACKETS {
        let buffer = h.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
        assert_eq!(rtp.sequence_number(), (i & u16::MAX as usize) as u16);
    }

    let end = clock.time();

    let test_time = end.opt_sub(start);
    let pull_time = end.opt_sub(pushed);
    let push_time = pushed.opt_sub(start);
    println!(
        "test took {} (push {}, pull {})",
        test_time.display(),
        push_time.display(),
        pull_time.display()
    );
}

#[test]
fn test_send_list_benchmark() {
    init();
    let clock = gst::SystemClock::obtain();
    const N_PACKETS: usize = 2 * 1024 * 1024;
    let mut list = gst::BufferList::new();
    let list_mut = list.make_mut();
    for i in 0..N_PACKETS {
        list_mut.add(
            PacketInfo {
                seq_no: (i & u16::MAX as usize) as u16,
                rtp_ts: i as u32,
                payload_len: 8,
                ssrc: TEST_DEFAULT_SSRC,
            }
            .generate_buffer(None),
        );
    }
    let mut h = send_init();

    let push_pad = h
        .element()
        .unwrap()
        .static_pad("rtp_sink_0")
        .unwrap()
        .peer()
        .unwrap();

    let start = clock.time();

    push_pad.push_list(list).unwrap();

    let pushed = clock.time();

    for i in 0..N_PACKETS {
        let buffer = h.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
        assert_eq!(rtp.sequence_number(), (i & u16::MAX as usize) as u16);
    }

    let end = clock.time();

    let test_time = end.opt_sub(start);
    let pull_time = end.opt_sub(pushed);
    let push_time = pushed.opt_sub(start);
    println!(
        "test took {} (push {}, pull {})",
        test_time.display(),
        push_time.display(),
        pull_time.display()
    );
}

fn receive_init() -> Arc<Mutex<gst_check::Harness>> {
    receive_init_with_new_srcpad(|h, srcpad| h.add_element_src_pad(srcpad))
}

fn receive_init_with_new_srcpad<F>(new_srcpad: F) -> Arc<Mutex<gst_check::Harness>>
where
    F: Fn(&mut gst_check::Harness, &gst::Pad) + Send + Sync + 'static,
{
    let id = next_element_counter();

    let elem = gst::ElementFactory::make("rtprecv")
        .property("rtp-id", id.to_string())
        .build()
        .unwrap();
    let h = Arc::new(Mutex::new(Harness::with_element(
        &elem,
        Some("rtp_sink_0"),
        None,
    )));
    let weak_h = Arc::downgrade(&h);
    let mut inner = h.lock().unwrap();
    inner
        .element()
        .unwrap()
        .connect_pad_added(move |_elem, pad| {
            // Requesting a sink pad, for instance the RTCP one, emits the
            // signal too
            if pad.direction() != gst::PadDirection::Src {
                return;
            }

            let h = weak_h.upgrade().unwrap();
            let mut h = h.lock().unwrap();
            new_srcpad(&mut h, pad);
        });
    inner.play();
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();
    inner.set_src_caps(caps);

    drop(inner);

    h
}

fn receive_push<I>(h: Arc<Mutex<gst_check::Harness>>, packets: I, buffer_list: bool)
where
    I: IntoIterator<Item = PacketInfo>,
{
    let inner = h.lock().unwrap();
    // Cannot push with harness lock as the 'pad-added' handler needs to add the newly created pad to
    // the harness and needs to also take the harness lock.  Workaround by pushing from the
    // internal harness pad directly.
    let push_pad = inner
        .element()
        .unwrap()
        .static_pad("rtp_sink_0")
        .unwrap()
        .peer()
        .unwrap();
    drop(inner);

    if buffer_list {
        let mut list = gst::BufferList::new();
        let list_mut = list.make_mut();
        for packet in packets {
            list_mut.add(packet.generate_buffer(None));
        }
        push_pad.push_list(list).unwrap();
    } else {
        for packet in packets {
            push_pad.push(packet.generate_buffer(None)).unwrap();
        }
    }
}

fn receive_pull<I>(h: Arc<Mutex<gst_check::Harness>>, packets: I)
where
    I: IntoIterator<Item = PacketInfo>,
{
    let mut inner = h.lock().unwrap();
    for packet in packets {
        let buffer = inner.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
        assert_eq!(rtp.sequence_number(), packet.seq_no);
    }
}

// Pulls `n` buffers and fails if they do not all arrive within `duration`.
fn receive_pull_within(h: &Arc<Mutex<gst_check::Harness>>, n: usize, duration: Duration) {
    let deadline = Instant::now() + duration;
    let mut buffers = Vec::with_capacity(n);

    while buffers.len() < n {
        if let Some(buffer) = h.lock().unwrap().try_pull() {
            buffers.push(buffer);
            continue;
        }

        assert!(
            Instant::now() < deadline,
            "got {} of {n} buffers",
            buffers.len()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// An RTCP BYE for a single sender
fn rtcp_bye(ssrc: u32) -> gst::Buffer {
    let mut data = [0u8; 8];
    // Version 2, no padding, one SSRC
    data[0] = 0x81;
    data[1] = 203;
    // Length in 32-bit words minus one
    data[2..4].copy_from_slice(&1u16.to_be_bytes());
    data[4..8].copy_from_slice(&ssrc.to_be_bytes());

    gst::Buffer::from_slice(data)
}

fn receive_push_rtcp(h: &Arc<Mutex<gst_check::Harness>>, buffer: gst::Buffer) {
    let elem = h.lock().unwrap().element().unwrap();
    let pad = elem.request_pad_simple("rtcp_sink_0").unwrap();

    // In the element this pad is fed by an appsrc, which sends the sticky
    // events; a sink pad warns when data flows without them
    let _ = pad.send_event(gst::event::StreamStart::new("rtcp"));
    let _ = pad.send_event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()));

    pad.chain(buffer).unwrap();
}

// A seek back into a stream that ended with a BYE: the flush has to
// bring the source back, otherwise its media is dropped until the
// next sender report or the source timeout.
#[test]
fn test_receive_media_after_a_flush_of_an_ended_stream() {
    init();
    let h = receive_init();

    let packets = [
        PacketInfo {
            seq_no: 900,
            rtp_ts: 0,
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 901,
            rtp_ts: TEST_CLOCK_RATE / 10,
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];
    receive_push(h.clone(), packets, false);
    receive_pull(h.clone(), packets);

    // The sender goes away and the stream ends
    receive_push_rtcp(&h, rtcp_bye(TEST_DEFAULT_SSRC));

    // The user seeks back into the stream
    receive_flush(&h);

    let packets = [
        PacketInfo {
            seq_no: 910,
            rtp_ts: TEST_CLOCK_RATE / 10,
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 911,
            rtp_ts: TEST_CLOCK_RATE / 10 * 2,
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];
    receive_push(h.clone(), packets, false);
    receive_pull_within(&h, 2, Duration::from_secs(5));
}

fn receive_check_stats<I>(h: Arc<Mutex<gst_check::Harness>>, packets: I)
where
    I: IntoIterator<Item = PacketInfo>,
{
    let mut n_packets = 0;
    let mut n_bytes = 0;
    for packet in packets {
        n_packets += 1;
        n_bytes += packet.payload_len;
    }

    let inner = h.lock().unwrap();
    let stats = inner.element().unwrap().property::<gst::Structure>("stats");
    drop(inner);

    let session_stats = stats.get::<gst::Structure>("0").unwrap();
    let source_stats = session_stats
        .get::<gst::Structure>(TEST_DEFAULT_SSRC.to_string())
        .unwrap();
    let jitterbuffers_stats = session_stats
        .get::<gst::List>("jitterbuffer-stats")
        .unwrap();
    assert_eq!(jitterbuffers_stats.len(), 1);
    let jitterbuffer_stats = jitterbuffers_stats
        .first()
        .unwrap()
        .get::<gst::Structure>()
        .unwrap();
    assert_eq!(source_stats.get::<u32>("ssrc").unwrap(), TEST_DEFAULT_SSRC);
    assert_eq!(
        source_stats.get::<u32>("clock-rate").unwrap(),
        TEST_CLOCK_RATE
    );
    assert!(source_stats.get::<bool>("sender").unwrap());
    assert!(!source_stats.get::<bool>("local").unwrap());
    assert_eq!(
        source_stats.get::<u64>("packets-received").unwrap(),
        n_packets
    );
    assert_eq!(
        source_stats.get::<u64>("octets-received").unwrap(),
        n_bytes as u64
    );
    assert_eq!(jitterbuffer_stats.get::<u64>("num-late").unwrap(), 0);
    assert_eq!(jitterbuffer_stats.get::<u64>("num-lost").unwrap(), 0);
    assert_eq!(jitterbuffer_stats.get::<u64>("num-duplicates").unwrap(), 0);
    assert_eq!(
        jitterbuffer_stats.get::<u64>("num-pushed").unwrap(),
        n_packets
    );
    assert_eq!(jitterbuffer_stats.get::<i32>("pt").unwrap(), TEST_PT as i32);
    assert_eq!(
        jitterbuffer_stats.get::<i32>("ssrc").unwrap(),
        TEST_DEFAULT_SSRC as i32
    );
}

static PACKETS_TEST_1: [PacketInfo; 2] = [
    PacketInfo {
        seq_no: 500,
        rtp_ts: 20,
        payload_len: 13,
        ssrc: TEST_DEFAULT_SSRC,
    },
    PacketInfo {
        seq_no: 501,
        rtp_ts: 30,
        payload_len: 7,
        ssrc: TEST_DEFAULT_SSRC,
    },
];

#[test]
fn test_receive() {
    init();

    let h = receive_init();
    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_pull(h.clone(), PACKETS_TEST_1);
    receive_check_stats(h, PACKETS_TEST_1);
}

#[test]
fn test_receive_list() {
    init();

    let h = receive_init();
    receive_push(h.clone(), PACKETS_TEST_1, true);
    receive_pull(h.clone(), PACKETS_TEST_1);
    receive_check_stats(h, PACKETS_TEST_1);
}

fn receive_push_caps(h: &Arc<Mutex<gst_check::Harness>>, caps: &gst::Caps) {
    h.lock().unwrap().push_event(gst::event::Caps::new(caps));
}

#[test]
fn test_receive_flush() {
    init();
    let h = receive_init();

    receive_push(h.clone(), PACKETS_TEST_1, false);

    let mut inner = h.lock().unwrap();
    let seqnum = gst::Seqnum::next();
    inner.push_event(gst::event::FlushStart::builder().seqnum(seqnum).build());
    inner.push_event(gst::event::FlushStop::builder(false).seqnum(seqnum).build());

    let event = inner.pull_event().unwrap();
    let gst::EventView::FlushStart(fs) = event.view() else {
        unreachable!();
    };
    assert_eq!(fs.seqnum(), seqnum);
    let event = inner.pull_event().unwrap();
    let gst::EventView::FlushStop(fs) = event.view() else {
        unreachable!();
    };
    assert_eq!(fs.seqnum(), seqnum);

    let mut pushed_caps = 0;
    while let Some(event) = inner.try_pull_event() {
        if let gst::EventView::Caps(caps) = event.view() {
            assert_eq!(event.seqnum(), seqnum);
            assert_eq!(
                caps.caps(),
                &Caps::builder("application/x-rtp")
                    .field("media", "audio")
                    .field("payload", TEST_PT as i32)
                    .field("clock-rate", TEST_CLOCK_RATE as i32)
                    .field("encoding-name", "custom-test")
                    .build()
            );
            pushed_caps += 1;
        }
    }

    assert_eq!(pushed_caps, 1, "unexpected number of caps after the flush");

    // No buffers should get pulled
    assert!(inner.try_pull_event().is_none());
}

#[test]
fn test_receive_benchmark() {
    init();
    let clock = gst::SystemClock::obtain();
    //const N_PACKETS: usize = 1024 * 1024;
    const N_PACKETS: usize = 1024;
    let mut packets = Vec::with_capacity(N_PACKETS);
    for i in 0..N_PACKETS {
        packets.push(
            PacketInfo {
                seq_no: (i & u16::MAX as usize) as u16,
                rtp_ts: i as u32,
                payload_len: 8,
                ssrc: TEST_DEFAULT_SSRC,
            }
            .generate_buffer(None),
        )
    }

    let h = receive_init();
    let inner = h.lock().unwrap();
    let push_pad = inner
        .element()
        .unwrap()
        .static_pad("rtp_sink_0")
        .unwrap()
        .peer()
        .unwrap();
    drop(inner);

    let start = clock.time();

    for packet in packets {
        push_pad.push(packet).unwrap();
    }

    let pushed = clock.time();

    let mut inner = h.lock().unwrap();
    for i in 0..N_PACKETS {
        let buffer = inner.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
        assert_eq!(rtp.sequence_number(), (i & u16::MAX as usize) as u16);
    }

    let end = clock.time();
    drop(inner);

    let test_time = end.opt_sub(start);
    let pull_time = end.opt_sub(pushed);
    let push_time = pushed.opt_sub(start);
    println!(
        "test took {} (push {}, pull {})",
        test_time.display(),
        push_time.display(),
        pull_time.display()
    );
}

#[derive(Debug)]
enum BufferOrList {
    Buffer(gst::Buffer),
    List(gst::BufferList),
}

#[test]
fn test_receive_list_benchmark() {
    init();
    let clock = gst::SystemClock::obtain();
    const N_PACKETS: usize = 32 * 1024;
    const N_PUSHES: usize = 1024 / 32;

    let (send, recv) = std::sync::mpsc::channel();

    let sinkpad = gst::Pad::builder(gst::PadDirection::Sink)
        .name("sink")
        .chain_list_function({
            let send = send.clone();
            move |_pad, _parent, list| {
                send.send(BufferOrList::List(list)).unwrap();
                Ok(gst::FlowSuccess::Ok)
            }
        })
        .chain_function(move |_pad, _parent, buffer| {
            send.send(BufferOrList::Buffer(buffer)).unwrap();

            Ok(gst::FlowSuccess::Ok)
        })
        .event_function(move |_pad, _parent, _event| true)
        .build();
    sinkpad.set_active(true).unwrap();

    let h = receive_init_with_new_srcpad(move |_h, srcpad| {
        srcpad.link(&sinkpad).unwrap();
    });
    let inner = h.lock().unwrap();

    let push_pad = inner
        .element()
        .unwrap()
        .static_pad("rtp_sink_0")
        .unwrap()
        .peer()
        .unwrap();
    drop(inner);

    let mut lists = Vec::with_capacity(N_PUSHES);
    for p in 0..N_PUSHES {
        let mut list = gst::BufferList::new();
        let list_mut = list.make_mut();
        for i in 0..N_PACKETS {
            list_mut.add(
                PacketInfo {
                    seq_no: ((p * N_PACKETS + i) & u16::MAX as usize) as u16,
                    rtp_ts: (p * N_PACKETS + i) as u32,
                    payload_len: 8,
                    ssrc: TEST_DEFAULT_SSRC,
                }
                .generate_buffer(None),
            );
        }
        lists.push(list);
    }

    let start = clock.time();

    for list in lists {
        push_pad.push_list(list).unwrap();
    }

    let pushed = clock.time();

    let mut idx = 0;
    loop {
        let list = recv.recv().unwrap();
        println!("{idx} received {list:?}");
        match list {
            BufferOrList::List(list) => {
                list.foreach(|buffer, _buf_idx| {
                    let mapped = buffer.map_readable().unwrap();
                    let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
                    assert_eq!(rtp.sequence_number(), (idx & u16::MAX as usize) as u16);
                    idx += 1;
                    std::ops::ControlFlow::Continue(())
                });
            }
            BufferOrList::Buffer(buffer) => {
                let mapped = buffer.map_readable().unwrap();
                let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
                assert_eq!(rtp.sequence_number(), (idx & u16::MAX as usize) as u16);
                idx += 1;
            }
        }
        if idx >= N_PUSHES * N_PACKETS {
            break;
        }
    }

    let end = clock.time();

    let test_time = end.opt_sub(start);
    let pull_time = end.opt_sub(pushed);
    let push_time = pushed.opt_sub(start);
    println!(
        "test took {} (push {}, pull {})",
        test_time.display(),
        push_time.display(),
        pull_time.display()
    );
}

#[test]
fn recv_release_sink_pad() {
    init();

    let id = next_element_counter();

    let clock = gst::SystemClock::obtain();
    let elem = gst::ElementFactory::make("rtprecv")
        .property("rtp-id", id.to_string())
        .build()
        .unwrap();
    elem.set_clock(Some(&clock)).unwrap();
    elem.set_state(gst::State::Playing).unwrap();
    let sinkpad = elem.request_pad_simple("rtp_sink_0").unwrap();
    let stream_start = gst::event::StreamStart::new("random");
    sinkpad.send_event(stream_start);
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();
    sinkpad.send_event(gst::event::Caps::new(&caps));
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    sinkpad.send_event(gst::event::Segment::new(&segment));

    let (sender, recv) = std::sync::mpsc::sync_channel(1);
    elem.connect_pad_added({
        let sender = sender.clone();
        move |_elem, pad| {
            let other_pad = gst::Pad::builder(gst::PadDirection::Sink)
                .chain_function(|_pad, _parent, _buffer| Ok(gst::FlowSuccess::Ok))
                .event_function(move |_pad, _parent, _event| true)
                .build();
            other_pad.set_active(true).unwrap();
            pad.link(&other_pad).unwrap();
            sender.send(other_pad).unwrap();
        }
    });
    // push two buffers to get past the rtpsource validation
    sinkpad
        .chain(
            PacketInfo {
                seq_no: 30,
                rtp_ts: 10,
                payload_len: 4,
                ssrc: TEST_DEFAULT_SSRC,
            }
            .generate_buffer(Some(gst::ClockTime::from_mseconds(50))),
        )
        .unwrap();
    sinkpad
        .chain(
            PacketInfo {
                seq_no: 31,
                rtp_ts: 10,
                payload_len: 4,
                ssrc: TEST_DEFAULT_SSRC,
            }
            .generate_buffer(Some(gst::ClockTime::from_mseconds(100))),
        )
        .unwrap();
    let _other_pad = recv.recv().unwrap();

    elem.release_request_pad(&sinkpad);
    elem.set_state(gst::State::Null).unwrap();
}

#[test]
fn recv_multiple_ssrc_buffer_list() {
    const SSRC_1: u32 = 1;
    const BASE_SEQ_1: u16 = 10;
    const BASE_RTP_TS_1: u32 = 100;
    const SSRC_2: u32 = 2;
    const BASE_SEQ_2: u16 = 20;
    const BASE_RTP_TS_2: u32 = 200;

    const NB_BUFFERS_PER_STREAM: usize = 2;

    fn new_sink_pad(ssrc: u32, base_seq: u16, sender: mpsc::Sender<u16>) -> gst::Pad {
        fn check_packet(ssrc: u32, seq: &AtomicU16, buffer: &gst::BufferRef) -> u16 {
            let mapped = buffer.map_readable().unwrap();
            let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
            assert_eq!(
                ssrc,
                rtp.ssrc(),
                "pad for ssrc {ssrc} received packet with ssrc {}",
                rtp.ssrc()
            );
            assert_eq!(seq.fetch_add(1, Ordering::SeqCst), rtp.sequence_number());
            println!(
                "ssrc {ssrc} checked packet with seq num {}",
                rtp.sequence_number()
            );

            rtp.sequence_number()
        }

        let seq_num = Arc::new(AtomicU16::new(base_seq));
        let sinkpad = gst::Pad::builder(gst::PadDirection::Sink)
            .name(format!("sink_{ssrc}"))
            .chain_list_function({
                let seq_num = seq_num.clone();
                let sender = sender.clone();
                move |_pad, _parent, list| {
                    for buffer in list.iter() {
                        sender.send(check_packet(ssrc, &seq_num, buffer)).unwrap();
                    }
                    Ok(gst::FlowSuccess::Ok)
                }
            })
            .chain_function({
                let seq_num = seq_num.clone();
                move |_pad, _parent, buffer| {
                    sender.send(check_packet(ssrc, &seq_num, &buffer)).unwrap();
                    Ok(gst::FlowSuccess::Ok)
                }
            })
            .event_function(|_pad, _parent, _event| true)
            .build();
        sinkpad.set_active(true).unwrap();

        sinkpad
    }

    init();

    let mut seq_1 = BASE_SEQ_1;
    let mut rtp_ts_1 = BASE_RTP_TS_1;
    let mut seq_2 = BASE_SEQ_2;
    let mut rtp_ts_2 = BASE_RTP_TS_2;

    let (tx, rx) = mpsc::channel();
    let h = receive_init_with_new_srcpad({
        let sinkpad_1 = new_sink_pad(SSRC_1, seq_1, tx.clone());
        let sinkpad_2 = new_sink_pad(SSRC_2, seq_2, tx);

        move |_h, srcpad| {
            let srcpad_name = srcpad.name();
            println!("h sink srcpad {srcpad_name}");
            let _ = match srcpad_name.as_str() {
                "rtp_src_0_96_1" => srcpad.link(&sinkpad_1).unwrap(),
                "rtp_src_0_96_2" => srcpad.link(&sinkpad_2).unwrap(),
                other => unreachable!("{other}"),
            };
        }
    });

    receive_push(
        h.clone(),
        [
            PacketInfo {
                seq_no: seq_1,
                rtp_ts: rtp_ts_1,
                payload_len: 8,
                ssrc: SSRC_1,
            },
            PacketInfo {
                seq_no: seq_2,
                rtp_ts: rtp_ts_2,
                payload_len: 8,
                ssrc: SSRC_2,
            },
        ],
        true,
    );

    seq_1 += 1;
    rtp_ts_1 += 1;
    seq_2 += 1;
    rtp_ts_2 += 1;
    receive_push(
        h.clone(),
        [
            PacketInfo {
                seq_no: seq_1,
                rtp_ts: rtp_ts_1,
                payload_len: 8,
                ssrc: SSRC_1,
            },
            PacketInfo {
                seq_no: seq_2,
                rtp_ts: rtp_ts_2,
                payload_len: 8,
                ssrc: SSRC_2,
            },
        ],
        true,
    );

    let mut buffer_count = 0;
    while let Ok(seq) = rx.recv() {
        println!("main loop got seq {seq}");
        // note: out packet / stream consistency checked by `check_packet()` above
        buffer_count += 1;
        if buffer_count == 2 * NB_BUFFERS_PER_STREAM {
            // done
            return;
        }
    }

    panic!("recv failed");
}

#[test]
// make sure we don't deadlock pushing a buffer list with muxed RTP & RTCP packets
fn push_buffer_list_muxed_rtp_and_rtcp_packets() {
    init();

    let id = next_element_counter();

    let clock = gst::SystemClock::obtain();
    let elem = gst::ElementFactory::make("rtprecv")
        .property("rtp-id", id.to_string())
        .build()
        .unwrap();
    elem.set_clock(Some(&clock)).unwrap();
    elem.set_state(gst::State::Playing).unwrap();
    let sinkpad = elem.request_pad_simple("rtp_sink_0").unwrap();
    let stream_start = gst::event::StreamStart::new("random");
    sinkpad.send_event(stream_start);
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();
    sinkpad.send_event(gst::event::Caps::new(&caps));
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    sinkpad.send_event(gst::event::Segment::new(&segment));

    let rtcp_app = rtcp_types::App::builder(0x1234, "test");
    let mut rtcp_app_buf = gst::Buffer::with_size(rtcp_app.calculate_size().unwrap()).unwrap();
    {
        let rtc_app_buf = rtcp_app_buf.get_mut().unwrap();
        rtcp_app
            .write_into(rtc_app_buf.map_writable().unwrap().as_mut_slice())
            .unwrap();
    }

    let buf_list = gst::BufferList::from([
        PacketInfo {
            seq_no: 30,
            rtp_ts: 10,
            payload_len: 4,
            ssrc: TEST_DEFAULT_SSRC,
        }
        .generate_buffer(Some(gst::ClockTime::from_mseconds(50))),
        rtcp_app_buf,
    ]);

    sinkpad.chain_list(buf_list).unwrap();

    elem.set_state(gst::State::Null).unwrap();
}

fn rtprecv_with_pt(pt: u8) -> (gst::Element, gst::Pad) {
    let id = next_element_counter();

    let clock = gst::SystemClock::obtain();
    let elem = gst::ElementFactory::make("rtprecv")
        .property("rtp-id", id.to_string())
        .build()
        .unwrap();
    elem.set_clock(Some(&clock)).unwrap();
    elem.set_state(gst::State::Playing).unwrap();
    let sinkpad = elem.request_pad_simple("rtp_sink_0").unwrap();
    let stream_start = gst::event::StreamStart::new("random");
    sinkpad.send_event(stream_start);
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", pt as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();
    sinkpad.send_event(gst::event::Caps::new(&caps));
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    sinkpad.send_event(gst::event::Segment::new(&segment));

    (elem, sinkpad)
}

// an SR for an unknown sender ssrc whose bytes 8-11, the NTP timestamp MSW,
// are what the RTP header parser reads as the ssrc: they collide with a
// source that is already known
fn muxed_rtcp_sr_with_colliding_ssrc() -> gst::Buffer {
    let sr = rtcp_types::SenderReport::builder(0xdeadbeef)
        .ntp_timestamp((TEST_DEFAULT_SSRC as u64) << 32)
        .rtp_timestamp(4)
        .packet_count(1)
        .octet_count(8);
    let mut sr_buf = gst::Buffer::with_size(sr.calculate_size().unwrap()).unwrap();
    {
        let sr_buf_mut = sr_buf.get_mut().unwrap();
        sr.write_into(sr_buf_mut.map_writable().unwrap().as_mut_slice())
            .unwrap();
    }
    sr_buf
}

// muxed RTCP whose ssrc, as parsed from the RTP header position, collides with
// a known source must be demuxed as RTCP instead of being handled as RTP
#[test]
fn push_muxed_rtcp_with_colliding_ssrc() {
    init();

    let (elem, sinkpad) = rtprecv_with_pt(TEST_PT);

    // make the colliding ssrc a known source, the first packet is held in
    // probation
    sinkpad
        .chain(
            PacketInfo {
                seq_no: 0,
                rtp_ts: 0,
                payload_len: 4,
                ssrc: TEST_DEFAULT_SSRC,
            }
            .generate_buffer(Some(gst::ClockTime::from_mseconds(50))),
        )
        .unwrap();

    sinkpad.chain(muxed_rtcp_sr_with_colliding_ssrc()).unwrap();

    // the SR must have been handled as RTCP
    let stats = elem.property::<gst::Structure>("stats");
    let session_stats = stats.get::<gst::Structure>("0").unwrap();
    let source_stats = session_stats
        .get::<gst::Structure>(&0xdeadbeefu32.to_string())
        .expect("SR sender registered as source");
    assert_eq!(source_stats.get::<u32>("ssrc").unwrap(), 0xdeadbeef);
    assert_eq!(
        source_stats.get::<u64>("sr-ntptime").unwrap(),
        (TEST_DEFAULT_SSRC as u64) << 32
    );

    elem.set_state(gst::State::Null).unwrap();
}

// On EOS the BYE has to be sent (at its scheduled RTCP time) before the EOS
// event is forwarded downstream
#[test]
fn send_eos_forwarded_after_bye() {
    init();

    #[derive(Debug)]
    enum RtcpItem {
        Data,
        Bye,
        Eos,
    }

    let id = next_element_counter();

    let clock = gst::SystemClock::obtain();
    let elem = gst::ElementFactory::make("rtpsend")
        .property("rtp-id", id.to_string())
        // keep the wait for the next scheduled RTCP packet short
        .property("min-rtcp-interval", 1u32)
        .build()
        .unwrap();
    elem.set_property_from_str("rtp-profile", "avpf");
    elem.set_clock(Some(&clock)).unwrap();
    elem.set_state(gst::State::Playing).unwrap();

    let sinkpad = elem.request_pad_simple("rtp_sink_0").unwrap();
    let rtcp_srcpad = elem.request_pad_simple("rtcp_src_0").unwrap();

    // link the RTP src pad to a dummy sink so that chaining works
    let rtp_srcpad = elem.static_pad("rtp_src_0").unwrap();
    let rtp_peer = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(|_pad, _parent, _buffer| Ok(gst::FlowSuccess::Ok))
        .event_function(|_pad, _parent, _event| true)
        .build();
    rtp_peer.set_active(true).unwrap();
    rtp_srcpad.link(&rtp_peer).unwrap();

    sinkpad.send_event(gst::event::StreamStart::new("test"));
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();
    sinkpad.send_event(gst::event::Caps::new(&caps));
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    sinkpad.send_event(gst::event::Segment::new(&segment));

    let (sender, recv) = mpsc::sync_channel(100);
    let event_sender = sender.clone();
    let rtcp_peer = gst::Pad::builder(gst::PadDirection::Sink)
        .chain_function(move |_pad, _parent, buffer| {
            let mapped = buffer.map_readable().unwrap();
            let has_bye = Compound::parse(mapped.as_slice())
                .unwrap()
                .into_iter()
                .any(|packet| matches!(packet, Ok(Packet::Bye(_))));
            let _ = sender.send(if has_bye {
                RtcpItem::Bye
            } else {
                RtcpItem::Data
            });
            Ok(gst::FlowSuccess::Ok)
        })
        .event_function(move |_pad, _parent, event| {
            if event.type_() == gst::EventType::Eos {
                let _ = event_sender.send(RtcpItem::Eos);
            }
            true
        })
        .build();
    rtcp_peer.set_active(true).unwrap();
    rtcp_srcpad.link(&rtcp_peer).unwrap();

    for packet in PACKETS_TEST_1 {
        sinkpad.chain(packet.generate_buffer(None)).unwrap();
    }

    sinkpad.send_event(gst::event::Eos::new());

    // the EOS on the RTCP pad must be preceded by a BYE packet
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_bye = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let item = recv
            .recv_timeout(remaining)
            .expect("timed out waiting for BYE/EOS on the RTCP pad");
        match item {
            RtcpItem::Bye => saw_bye = true,
            RtcpItem::Data => (),
            RtcpItem::Eos => break,
        }
    }
    assert!(saw_bye);

    elem.set_state(gst::State::Null).unwrap();
}

// muxed RTCP with a payload type that is known from the caps must not be
// demuxed as RTCP
#[test]
fn push_muxed_rtcp_with_known_payload_type() {
    init();

    // payload type 72 is inside the RTCP mux range (RFC 5761) but configured
    // for RTP
    let (elem, sinkpad) = rtprecv_with_pt(72);

    sinkpad.chain(muxed_rtcp_sr_with_colliding_ssrc()).unwrap();

    let stats = elem.property::<gst::Structure>("stats");
    let session_stats = stats.get::<gst::Structure>("0").unwrap();
    assert!(
        session_stats
            .get::<gst::Structure>(&0xdeadbeefu32.to_string())
            .is_err()
    );

    elem.set_state(gst::State::Null).unwrap();
}

fn receive_flush(h: &Arc<Mutex<gst_check::Harness>>) {
    let seqnum = gst::Seqnum::next();
    let mut inner = h.lock().unwrap();

    inner.push_event(gst::event::FlushStart::builder().seqnum(seqnum).build());
    inner.push_event(gst::event::FlushStop::builder(false).seqnum(seqnum).build());

    // A flush removes the segment, so upstream sends a new one before the
    // next buffer, otherwise the buffer is data flow without a segment
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    inner.push_event(gst::event::Segment::new(&segment));
}

fn receive_pull_check_discont<I>(h: Arc<Mutex<gst_check::Harness>>, packets: I)
where
    I: IntoIterator<Item = PacketInfo>,
{
    let mut inner = h.lock().unwrap();

    for (i, packet) in packets.into_iter().enumerate() {
        let buffer = inner.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();

        assert_eq!(rtp.sequence_number(), packet.seq_no, "packet {i}");
        assert_eq!(
            buffer.flags().contains(gst::BufferFlags::DISCONT),
            i == 0,
            "packet {i} discont flag"
        );
    }
}

#[test]
fn test_receive_after_flush() {
    init();
    let h = receive_init();

    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_pull(h.clone(), PACKETS_TEST_1);

    receive_flush(&h);

    // A stream that was seeked starts from a new sequence number and RTP
    // timestamp base
    let packets = [
        PacketInfo {
            seq_no: 0x9101,
            rtp_ts: 0xffff_f000,
            payload_len: 11,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 0x9102,
            rtp_ts: 0xffff_f010,
            payload_len: 5,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];
    receive_push(h.clone(), packets, false);

    let mut inner = h.lock().unwrap();
    for (i, packet) in packets.iter().enumerate() {
        let buffer = inner.pull().unwrap();
        let mapped = buffer.map_readable().unwrap();
        let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();

        assert_eq!(rtp.sequence_number(), packet.seq_no, "packet {i}");
        assert_eq!(
            buffer.flags().contains(gst::BufferFlags::DISCONT),
            i == 0,
            "packet {i} discont flag"
        );

        if i == 0 {
            // The new stream starts from its own base, the timestamps of the
            // old one must not carry over
            let pts = buffer.pts().unwrap();
            assert!(
                pts < gst::ClockTime::from_seconds(1),
                "first PTS after the flush is {pts}"
            );
        }
    }

    assert!(inner.try_pull().is_none());
}

#[test]
fn test_receive_after_flush_with_a_reused_sequence_number() {
    init();
    let h = receive_init();

    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_pull(h.clone(), PACKETS_TEST_1);

    receive_flush(&h);

    // A seek can land in a part of the stream that was sent with the same
    // sequence numbers before: that is new media and must not be dropped
    // as a duplicate
    let packets = [
        PacketInfo {
            seq_no: 500,
            rtp_ts: 5000,
            payload_len: 11,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 501,
            rtp_ts: 5010,
            payload_len: 5,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];
    receive_push(h.clone(), packets, false);
    receive_pull_check_discont(h.clone(), packets);

    assert!(h.lock().unwrap().try_pull().is_none());
}

#[test]
fn test_receive_flush_drops_buffered_packets() {
    init();
    let h = receive_init();

    // Buffered for the configured latency and never forwarded
    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_flush(&h);

    let packets = [
        PacketInfo {
            seq_no: 300,
            rtp_ts: 5000,
            payload_len: 11,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 301,
            rtp_ts: 5010,
            payload_len: 5,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];
    receive_push(h.clone(), packets, false);
    receive_pull_check_discont(h.clone(), packets);

    assert!(h.lock().unwrap().try_pull().is_none());
}

#[test]
fn recv_forwards_a_caps_change_to_the_src_pad() {
    init();

    // Caps as they are pushed on the source pad
    let pushed_caps: Arc<Mutex<Vec<(gst::Seqnum, Caps)>>> = Arc::new(Mutex::new(Vec::new()));
    let pushed_caps_for_pad = pushed_caps.clone();

    let h = receive_init_with_new_srcpad(move |h, srcpad| {
        let pushed_caps = pushed_caps_for_pad.clone();
        srcpad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(event) = info.event()
                && let gst::EventView::Caps(caps) = event.view()
            {
                pushed_caps
                    .lock()
                    .unwrap()
                    .push((event.seqnum(), caps.caps_owned()));
            }
            gst::PadProbeReturn::Ok
        });
        h.add_element_src_pad(srcpad);
    });

    // The first packets create the source pad, which gets the caps of the
    // sink pad when it is activated
    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_pull(h.clone(), PACKETS_TEST_1);

    let pushed_before = pushed_caps.lock().unwrap().len();
    assert_eq!(pushed_before, 1, "unexpected number of initial caps");

    // A caps change must reach the source pad as well, downstream elements
    // such as depayloaders need it
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .field("clock-base", 1000u32)
        .field("npt-start", 0u64)
        .field("npt-stop", 1000u64)
        .build();
    let seqnum = gst::Seqnum::next();
    let sinkpad = {
        let inner = h.lock().unwrap();
        inner.element().unwrap().static_pad("rtp_sink_0").unwrap()
    };
    assert!(
        sinkpad.send_event(gst::event::Caps::builder(&caps).seqnum(seqnum).build()),
        "caps event was rejected"
    );

    let pushed = pushed_caps.lock().unwrap();
    assert_eq!(
        pushed.len(),
        pushed_before + 1,
        "the caps change was not pushed on the source pad: {pushed:?}"
    );
    let (pushed_seqnum, pushed_caps) = pushed.last().unwrap();
    assert_eq!(*pushed_seqnum, seqnum);
    assert_eq!(pushed_caps, &caps);
}

fn record_pushed_rtp_buffer(pushed: &Mutex<Vec<String>>, buffer: &gst::BufferRef) {
    let mapped = buffer.map_readable().unwrap();
    let rtp = rtp_types::RtpPacket::parse(&mapped).unwrap();
    pushed
        .lock()
        .unwrap()
        .push(format!("buffer {}", rtp.sequence_number()));
}

#[test]
fn recv_pushes_a_caps_change_after_the_buffered_packets() {
    init();

    // Everything that reaches the peer of the source pad, in order
    let pushed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pushed_for_pad = pushed.clone();

    let h = receive_init_with_new_srcpad(move |h, srcpad| {
        let pushed = pushed_for_pad.clone();
        srcpad.add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST
                | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                match &info.data {
                    Some(gst::PadProbeData::Buffer(buffer)) => {
                        record_pushed_rtp_buffer(&pushed, buffer);
                    }
                    Some(gst::PadProbeData::BufferList(list)) => {
                        for buffer in list.iter() {
                            record_pushed_rtp_buffer(&pushed, buffer);
                        }
                    }
                    Some(gst::PadProbeData::Event(event)) => {
                        if let gst::EventView::Caps(_) = event.view() {
                            pushed.lock().unwrap().push(String::from("caps"));
                        }
                    }
                    _ => (),
                }

                gst::PadProbeReturn::Ok
            },
        );
        h.add_element_src_pad(srcpad);
    });

    let packets = [
        PacketInfo {
            seq_no: 900,
            rtp_ts: 4000,
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 901,
            rtp_ts: 4000 + (TEST_CLOCK_RATE / 10 - 1),
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];

    receive_push(h.clone(), packets, false);

    // While the packet is still in the jitter buffer, the caps of the
    // same payload type change. The new caps have to be pushed after
    // the packet, otherwise it is read with the wrong caps.
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test-changed")
        .build();
    let sinkpad = {
        let inner = h.lock().unwrap();
        inner.element().unwrap().static_pad("rtp_sink_0").unwrap()
    };
    assert!(
        sinkpad.send_event(gst::event::Caps::new(&caps)),
        "caps event was rejected"
    );

    receive_pull(h.clone(), packets);

    // The caps are pushed by the jitter buffer task once the packets are
    // out, so give it a moment to reach them
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pushed = pushed.lock().unwrap();
        let caps_pos = pushed.iter().rposition(|p| p == "caps");
        let buffer_pos = pushed.iter().rposition(|p| p.starts_with("buffer "));

        if let (Some(caps_pos), Some(buffer_pos)) = (caps_pos, buffer_pos)
            && caps_pos > buffer_pos
        {
            break;
        }

        assert!(
            Instant::now() < deadline,
            "the caps change did not reach the source pad: {pushed:?}"
        );
        drop(pushed);

        std::thread::sleep(Duration::from_millis(10));
    }

    let pushed = pushed.lock().unwrap();
    let caps_pos = pushed
        .iter()
        .rposition(|p| p == "caps")
        .expect("the caps change did not reach the source pad");
    for seq_no in ["buffer 900", "buffer 901"] {
        let buffer_pos = pushed
            .iter()
            .position(|p| p == seq_no)
            .unwrap_or_else(|| panic!("{seq_no} did not reach the source pad: {pushed:?}"));
        assert!(
            caps_pos > buffer_pos,
            "the caps change overtook {seq_no}: {pushed:?}"
        );
    }
}

#[test]
fn recv_forwards_caps_that_do_not_change() {
    init();

    let pushed_caps: Arc<Mutex<Vec<Caps>>> = Arc::new(Mutex::new(Vec::new()));
    let pushed_caps_for_pad = pushed_caps.clone();

    let h = receive_init_with_new_srcpad(move |h, srcpad| {
        let pushed_caps = pushed_caps_for_pad.clone();
        srcpad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(event) = info.event()
                && let gst::EventView::Caps(caps) = event.view()
            {
                pushed_caps.lock().unwrap().push(caps.caps_owned());
            }
            gst::PadProbeReturn::Ok
        });
        h.add_element_src_pad(srcpad);
    });

    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_pull(h.clone(), PACKETS_TEST_1);

    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test")
        .build();

    let pushed_before = pushed_caps.lock().unwrap().len();
    assert_eq!(pushed_before, 1, "unexpected number of initial caps");

    receive_push_caps(&h, &caps);

    let pushed = pushed_caps.lock().unwrap();
    assert_eq!(
        pushed.len(),
        pushed_before + 1,
        "the unchanged caps was not pushed: {pushed:?}"
    );
    assert_eq!(pushed.last().unwrap(), &caps);
}

#[test]
fn recv_pushes_caps_again_after_a_flush() {
    init();

    let n_caps = Arc::new(AtomicUsize::new(0));
    let n_caps_for_pad = n_caps.clone();

    let h = receive_init_with_new_srcpad(move |h, srcpad| {
        let n_caps = n_caps_for_pad.clone();
        srcpad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(event) = info.event()
                && let gst::EventView::Caps(_) = event.view()
            {
                n_caps.fetch_add(1, Ordering::SeqCst);
            }
            gst::PadProbeReturn::Ok
        });
        h.add_element_src_pad(srcpad);
    });

    receive_push(h.clone(), PACKETS_TEST_1, false);
    receive_pull(h.clone(), PACKETS_TEST_1);

    let n_before = n_caps.load(Ordering::SeqCst);
    assert_eq!(n_before, 1, "unexpected number of initial caps");

    receive_flush(&h);

    let deadline = Instant::now() + Duration::from_secs(5);
    while n_caps.load(Ordering::SeqCst) == n_before {
        assert!(
            Instant::now() < deadline,
            "the caps were not pushed again after the flush"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(n_caps.load(Ordering::SeqCst), n_before + 1);
}

#[test]
fn recv_pushes_the_caps_to_every_source_pad_of_the_session() {
    init();

    const SECOND_PT: u8 = 97;

    let pipeline = gst::Pipeline::new();
    let elem = gst::ElementFactory::make("rtprecv")
        .property("rtp-id", next_element_counter().to_string())
        .build()
        .unwrap();
    pipeline.add(&elem).unwrap();

    // Every receive source pad of the session ends up in its own fakesink,
    // and the caps that it gets are recorded with its payload type
    let pushed_caps: Arc<Mutex<Vec<(u8, gst::Seqnum, Caps)>>> = Arc::new(Mutex::new(Vec::new()));
    let n_src_pads = Arc::new(AtomicUsize::new(0));

    let pushed_caps_for_pads = pushed_caps.clone();
    let n_src_pads_for_pads = n_src_pads.clone();
    let pipeline_weak = pipeline.downgrade();
    elem.connect_pad_added(move |_elem, pad| {
        // The sink pads of the sessions are added as well
        if pad.direction() != gst::PadDirection::Src {
            return;
        }

        let pt = pad
            .name()
            .split('_')
            .nth(3)
            .and_then(|pt| pt.parse::<u8>().ok())
            .expect("the receive source pad name has a payload type");

        let pipeline = pipeline_weak.upgrade().unwrap();
        let fakesink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&fakesink).unwrap();
        pad.link(&fakesink.static_pad("sink").unwrap()).unwrap();
        fakesink.sync_state_with_parent().unwrap();

        let pushed_caps = pushed_caps_for_pads.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
            if let Some(event) = info.event()
                && let gst::EventView::Caps(caps) = event.view()
            {
                pushed_caps
                    .lock()
                    .unwrap()
                    .push((pt, event.seqnum(), caps.caps_owned()));
            }
            gst::PadProbeReturn::Ok
        });

        n_src_pads_for_pads.fetch_add(1, Ordering::SeqCst);
    });

    let appsrc = gst::ElementFactory::make("appsrc")
        .property_from_str("format", "time")
        .build()
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    pipeline.add(&appsrc).unwrap();

    let sinkpad = elem.request_pad_simple("rtp_sink_0").unwrap();
    appsrc.static_pad("src").unwrap().link(&sinkpad).unwrap();
    appsrc.set_caps(Some(
        &Caps::builder("application/x-rtp")
            .field("media", "audio")
            .field("payload", TEST_PT as i32)
            .field("clock-rate", TEST_CLOCK_RATE as i32)
            .field("encoding-name", "custom-test")
            .build(),
    ));

    pipeline.set_state(gst::State::Playing).unwrap();

    let push_packet = |pt: u8, seq_no: u16| {
        appsrc
            .push_buffer(generate_rtp_buffer_with_pt(
                pt,
                TEST_DEFAULT_SSRC,
                seq_no,
                4000,
                8,
            ))
            .unwrap();
    };

    // One packet per payload type so that the session gets a source pad for
    // each of them
    push_packet(TEST_PT, 900);
    push_packet(SECOND_PT, 600);

    let deadline = Instant::now() + Duration::from_secs(5);
    while n_src_pads.load(Ordering::SeqCst) < 2 {
        assert!(
            Instant::now() < deadline,
            "the session has no source pad for each payload type, {} of 2",
            n_src_pads.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let last_caps = |pushed: &[(u8, gst::Seqnum, Caps)], pt: u8| {
        pushed
            .iter()
            .rfind(|(pad_pt, _, _)| *pad_pt == pt)
            .map(|(_, seqnum, caps)| (*seqnum, caps.clone()))
    };

    let encoding_name = |caps: &Caps| {
        caps.structure(0)
            .unwrap()
            .get::<&str>("encoding-name")
            .ok()
            .map(|name| name.to_string())
    };

    // Wait until both pads got the caps of the same event, with the caps of
    // the given payload type
    let wait_for_caps = |pt: u8, expected_encoding_name: &str| {
        let other_pt = if pt == TEST_PT { SECOND_PT } else { TEST_PT };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let pushed = pushed_caps.lock().unwrap();

                if let (Some(last), Some(other_last)) =
                    (last_caps(&pushed, pt), last_caps(&pushed, other_pt))
                    && encoding_name(&last.1).as_deref() == Some(expected_encoding_name)
                    && last.0 == other_last.0
                {
                    return (last, other_last);
                }
            }

            assert!(
                Instant::now() < deadline,
                "the caps of both source pads did not come from one event: {:?}",
                *pushed_caps.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // The session signals the second payload type. Both pads have to get the
    // caps of their own payload type, and the pad of the first one must not
    // get the caps of the second one.
    appsrc.set_caps(Some(
        &Caps::builder("application/x-rtp")
            .field("media", "audio")
            .field("payload", SECOND_PT as i32)
            .field("clock-rate", TEST_CLOCK_RATE as i32)
            .field("encoding-name", "custom-test")
            .build(),
    ));
    // A buffer pushes the caps out of the appsrc queue
    push_packet(SECOND_PT, 601);

    let ((_, caps_second_pt), (_, caps_test_pt)) = wait_for_caps(SECOND_PT, "custom-test");
    assert_eq!(
        caps_second_pt.structure(0).unwrap().get::<i32>("payload"),
        Ok(SECOND_PT as i32)
    );
    assert_eq!(
        encoding_name(&caps_test_pt).as_deref(),
        Some("custom-test"),
        "the first source pad got the caps of the second payload type: {caps_test_pt:?}"
    );
    assert_eq!(
        caps_test_pt.structure(0).unwrap().get::<i32>("payload"),
        Ok(TEST_PT as i32)
    );

    // The caps of the first payload type change, and the pad of the second
    // payload type has to keep its own
    appsrc.set_caps(Some(
        &Caps::builder("application/x-rtp")
            .field("media", "audio")
            .field("payload", TEST_PT as i32)
            .field("clock-rate", TEST_CLOCK_RATE as i32)
            .field("encoding-name", "custom-test-changed")
            .build(),
    ));
    push_packet(TEST_PT, 901);

    let ((_, caps_test_pt), (_, caps_second_pt)) = wait_for_caps(TEST_PT, "custom-test-changed");
    assert_eq!(
        caps_test_pt.structure(0).unwrap().get::<i32>("payload"),
        Ok(TEST_PT as i32)
    );
    assert_eq!(
        encoding_name(&caps_second_pt).as_deref(),
        Some("custom-test"),
        "the second source pad got the caps of the first payload type: {caps_second_pt:?}"
    );
    assert_eq!(
        caps_second_pt.structure(0).unwrap().get::<i32>("payload"),
        Ok(SECOND_PT as i32)
    );

    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn recv_pushes_serialized_events_queued_behind_the_same_packet() {
    init();

    // Everything that reaches the peer of the source pad, in order
    let pushed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pushed_for_pad = pushed.clone();

    let h = receive_init_with_new_srcpad(move |h, srcpad| {
        let pushed = pushed_for_pad.clone();
        srcpad.add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST
                | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                match &info.data {
                    Some(gst::PadProbeData::Buffer(buffer)) => {
                        record_pushed_rtp_buffer(&pushed, buffer);
                    }
                    Some(gst::PadProbeData::BufferList(list)) => {
                        for buffer in list.iter() {
                            record_pushed_rtp_buffer(&pushed, buffer);
                        }
                    }
                    Some(gst::PadProbeData::Event(event)) => match event.view() {
                        gst::EventView::Caps(_) => {
                            pushed.lock().unwrap().push(String::from("caps"))
                        }
                        gst::EventView::Segment(_) => {
                            pushed.lock().unwrap().push(String::from("segment"))
                        }
                        _ => (),
                    },
                    _ => (),
                }

                gst::PadProbeReturn::Ok
            },
        );
        h.add_element_src_pad(srcpad);
    });

    let packets = [
        PacketInfo {
            seq_no: 900,
            rtp_ts: 4000,
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
        PacketInfo {
            seq_no: 901,
            rtp_ts: 4000 + (TEST_CLOCK_RATE / 10 - 1),
            payload_len: 8,
            ssrc: TEST_DEFAULT_SSRC,
        },
    ];

    receive_push(h.clone(), packets, false);

    let sinkpad = {
        let inner = h.lock().unwrap();
        inner.element().unwrap().static_pad("rtp_sink_0").unwrap()
    };

    // Both events are queued behind the packets that are still in the
    // jitter buffer, and neither may be lost
    let caps = Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("payload", TEST_PT as i32)
        .field("clock-rate", TEST_CLOCK_RATE as i32)
        .field("encoding-name", "custom-test-changed")
        .build();
    assert!(
        sinkpad.send_event(gst::event::Caps::new(&caps)),
        "caps event was rejected"
    );
    let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
    segment.set_start(gst::ClockTime::from_mseconds(500));
    assert!(
        sinkpad.send_event(gst::event::Segment::new(&segment)),
        "segment event was rejected"
    );

    receive_pull(h.clone(), packets);

    // The events are pushed by the jitter buffer task once the packets are
    // out, so give it a moment to reach them
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pushed = pushed.lock().unwrap();
        let segment_pos = pushed.iter().rposition(|p| p == "segment");
        let buffer_pos = pushed.iter().rposition(|p| p.starts_with("buffer "));

        if let (Some(segment_pos), Some(buffer_pos)) = (segment_pos, buffer_pos)
            && segment_pos > buffer_pos
        {
            break;
        }

        assert!(
            Instant::now() < deadline,
            "the segment event did not reach the source pad: {pushed:?}"
        );
        drop(pushed);

        std::thread::sleep(Duration::from_millis(10));
    }

    let pushed = pushed.lock().unwrap().clone();
    let last_buffer_pos = pushed
        .iter()
        .rposition(|p| p.starts_with("buffer "))
        .unwrap_or_else(|| panic!("the buffers did not reach the source pad: {pushed:?}"));
    let caps_pos = pushed
        .iter()
        .rposition(|p| p == "caps")
        .expect("the caps event did not reach the source pad");
    let segment_pos = pushed
        .iter()
        .rposition(|p| p == "segment")
        .expect("the segment event did not reach the source pad");

    assert!(
        caps_pos > last_buffer_pos,
        "the caps event did not follow the buffers: {pushed:?}"
    );
    assert!(
        segment_pos > last_buffer_pos,
        "the segment event did not follow the buffers: {pushed:?}"
    );
    assert!(
        segment_pos > caps_pos,
        "the segment event did not follow the caps event: {pushed:?}"
    );
}
