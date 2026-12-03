// GStreamer RTP SVQ3 Payloader/Depayloader tests
//
// Copyright (C) 2026 Edward Hervey <edward@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::prelude::*;

use crate::svq3::bitstream::{
    self, CONFIG_FLAG, END_FLAG, PAYLOAD_HEADER_LEN, PictureType, START_FLAG, picture_type,
};
use crate::svq3::depay::imp::MAX_FRAME_SIZE;

/// Minimum size of an RTP packet: the fixed header.
const RTP_HEADER_LEN: usize = rtp_types::RtpPacket::MIN_RTP_PACKET_LEN;

type Depayed = (gst::Caps, Vec<u8>, gst::BufferFlags, Option<gst::ClockTime>);

/// RTP fields of a payload packet emitted by the payloader: marker,
/// sequence number, RTP timestamp, payload.
type Packet = (bool, u16, u32, Vec<u8>);

/// Depayloaded picture without caps: bytes and pts.
type DepayedPicture = (Vec<u8>, Option<gst::ClockTime>);

/// RTP packets are built and expected with this payload type and SSRC.
const PT: u8 = 96;
const SSRC: u32 = 0x1234;

/// size_code 2 (176x144) with the payload truncated to the dimension
/// fields: valid for both the Rust and the C depayloader.
const SEQH_PREDEFINED: &[u8] = &[0x40];
/// size_code 7, explicit 640x335 (the corpus `rev_theatre` size).
const SEQH_EXPLICIT: &[u8] = &[0xE5, 0x00, 0x29, 0xE0];

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        crate::plugin_register_static().expect("register rtp plugin");
    });
}

fn depay_rtp_caps() -> gst::Caps {
    init();
    gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("clock-rate", 90_000i32)
        .field("encoding-name", "X-SV3V-ES")
        .build()
}

/// `video/x-svq` input caps for the payloader, carrying the SEQH record in
/// the demuxer's `seqh` field.
fn svq_caps(record: &[u8]) -> gst::Caps {
    // Caps carry a buffer, which requires GStreamer to be initialized even
    // before a harness runs.
    init();
    let seqh_buf = gst::Buffer::from_slice(record.to_vec());
    gst::Caps::builder("video/x-svq")
        .field("svqversion", 3i32)
        .field("width", 640i32)
        .field("height", 335i32)
        .field("seqh", &seqh_buf)
        .build()
}

/// A payload carrying `record` as in-band codec configuration.
fn config_payload(record: &[u8]) -> Vec<u8> {
    let mut payload = vec![CONFIG_FLAG, 0];
    payload.extend_from_slice(record);
    payload
}

/// A picture payload carrying `data` under the given picture flags.
fn picture_payload(flags: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = vec![flags, 0];
    payload.extend_from_slice(data);
    payload
}

/// Deterministic pseudo-picture body: any bytes except the leading flags
/// are payload content.
fn picture_body(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(i as u8).wrapping_mul(31) ^ 0x5A)
        .collect()
}

/// The same byte stream as `picture_body(0, start + len)` restricted to
/// `[start, start + len)`: fragments of one picture keep distinct content.
fn body_range(start: usize, len: usize) -> Vec<u8> {
    (start..start + len)
        .map(|i| (i as u8).wrapping_mul(31) ^ 0x5A)
        .collect()
}

/// A picture body beginning with a valid single-slice header (SPEC.md §4:
/// type bit
/// set, two-byte length field) whose `slice_id` declares `id`, so the
/// depayloader can read the picture type. The remaining bytes are filler.
fn sliced_body(id: PictureType, len: usize) -> Vec<u8> {
    let payload_len = (len - 3) as u16;
    let code = match id {
        // Interleaved Exp-Golomb codes of the slice_id values (SPEC.md §4),
        // read from the most significant bit of the payload's first byte.
        PictureType::Predicted => 0x80,     // "1"
        PictureType::Bidirectional => 0x20, // "001"
        PictureType::Intra => 0x60,         // "011"
    };
    // With a two-byte length field the un-permute moves the stored
    // slice's last byte to the front, so the first payload byte — the one
    // carrying `slice_id` — is the final byte of the picture.
    let mut body = vec![0x41, (payload_len >> 8) as u8, payload_len as u8];
    body.extend(picture_body(1, len - 4));
    body.push(code);
    body
}

/// One input RTP packet for the depayloader harness.
struct DepayPacket {
    payload: Vec<u8>,
    seq: u16,
    ts: u32,
    marker: bool,
}

impl DepayPacket {
    fn new(payload: Vec<u8>, seq: u16, ts: u32, marker: bool) -> Self {
        Self {
            payload,
            seq,
            ts,
            marker,
        }
    }
}

/// The depayloaded video caps expected for `record`.
fn expected_src_caps(record: &[u8], width: u16, height: u16) -> gst::Caps {
    let codec_data = bitstream::codec_data(record);
    gst::Caps::builder("video/x-svq")
        .field("svqversion", 3i32)
        .field("width", width as i32)
        .field("height", height as i32)
        .field("codec_data", &codec_data)
        .build()
}

/// Feed RTP packets through the depayloader alone. Returns the negotiated
/// src caps at the time each output buffer was pushed, with its bytes,
/// flags and pts.
fn run_depay_only(packets: &[DepayPacket]) -> Result<Vec<Depayed>, anyhow::Error> {
    run_depay_only_with_caps(&depay_rtp_caps(), packets)
}

fn run_depay_only_with_caps(
    caps: &gst::Caps,
    packets: &[DepayPacket],
) -> Result<Vec<Depayed>, anyhow::Error> {
    init();

    let rtp_caps = caps;
    let buffers: Vec<gst::Buffer> = packets
        .iter()
        .map(|p| {
            let bytes = rtp_types::RtpPacketBuilder::new()
                .payload_type(PT)
                .sequence_number(p.seq)
                .timestamp(p.ts)
                .ssrc(SSRC)
                .marker_bit(p.marker)
                .payload(&p.payload[..])
                .write_vec()
                .unwrap();
            let mut buffer = gst::Buffer::from_slice(bytes);
            {
                let buffer = buffer.get_mut().unwrap();
                // Mirror what rtpjitterclock does downstream of a real
                // network source: the RTP buffer carries a PTS derived from
                // its RTP timestamp and the negotiated clock rate.
                buffer.set_pts(Some(gst::ClockTime::from_nseconds(
                    p.ts as u64 * 1_000_000_000 / 90_000,
                )));
            }
            buffer
        })
        .collect();
    let mut buffers = buffers.into_iter();

    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .caps(rtp_caps)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data(move |appsrc, _offset| {
                    let Some(buffer) = buffers.next() else {
                        let _ = appsrc.end_of_stream();
                        return;
                    };
                    let _ = appsrc.push_buffer(buffer);
                })
                .build(),
        )
        .build();

    let pipeline = gst::Pipeline::new();
    let depay = gst::ElementFactory::make("rtpsv3vdepay2")
        .build()
        .map_err(|_| anyhow::anyhow!("rtpsv3vdepay2 missing"))?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    let appsrc = appsrc.upcast::<gst::Element>();
    pipeline.add_many([&appsrc, &depay, &sink]).unwrap();
    appsrc.link(&depay).unwrap();
    depay.link(&sink).unwrap();

    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Depayed>::new()));
    depay
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, {
            let out = out.clone();
            move |pad, info| {
                let Some(buf) = info.buffer() else {
                    return gst::PadProbeReturn::Ok;
                };
                let caps = pad.current_caps().unwrap_or_else(gst::Caps::new_any);
                let mut out = out.lock().unwrap();
                out.push((
                    caps,
                    buf.map_readable().unwrap().as_slice().to_vec(),
                    buf.flags(),
                    buf.pts(),
                ));
                gst::PadProbeReturn::Ok
            }
        });

    pipeline.set_state(gst::State::Playing).unwrap();
    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(10),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .ok_or_else(|| anyhow::anyhow!("no EOS/error from depay pipeline"))?;
    let _ = pipeline.set_state(gst::State::Null);

    if msg.type_() == gst::MessageType::Error {
        return Err(anyhow::anyhow!("depay pipeline failed: {msg:?}"));
    }

    Ok(std::mem::take(&mut *out.lock().unwrap()))
}

/// Push buffers through the payloader alone. Returns the RTP payload of
/// every output packet, with RTP header fields.
///
/// `event_after` injects an event from the src pad when the nth
/// `need-data` callback fires, before its buffer.
fn run_pay_only(
    inputs: &[(Vec<u8>, gst::ClockTime)],
    caps: &gst::Caps,
    mtu: u32,
    source_info: bool,
    event_after: Option<(usize, gst::Event)>,
) -> Result<Vec<Packet>, anyhow::Error> {
    init();

    let mut buffers: Vec<gst::Buffer> = inputs
        .iter()
        .map(|(data, pts)| {
            let mut buf = gst::Buffer::from_slice(data.clone());
            buf.get_mut().unwrap().set_pts(*pts);
            buf
        })
        .collect();
    buffers.reverse();

    let calls = std::sync::atomic::AtomicUsize::new(0);
    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .caps(caps)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data(move |appsrc, _offset| {
                    let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if let Some((after, event)) = &event_after
                        && n == *after
                    {
                        // The queue is empty when `need-data` fires, so the
                        // event cannot overtake buffers already queued.
                        let _ = appsrc.static_pad("src").unwrap().push_event(event.clone());
                    }
                    let Some(buffer) = buffers.pop() else {
                        let _ = appsrc.end_of_stream();
                        return;
                    };
                    let _ = appsrc.push_buffer(buffer);
                })
                .build(),
        )
        .build();

    let pipeline = gst::Pipeline::new();
    let pay = gst::ElementFactory::make("rtpsv3vpay2")
        .property("mtu", mtu)
        .property("source-info", source_info)
        // basepay randomizes the payload type for dynamic caps, and the
        // seqnum and RTP timestamp offsets (RFC 3550 requires the initial
        // timestamp to be unpredictable). Pin all three so emitted headers
        // are comparable against the test constants.
        .property("pt", PT as u32)
        .property("seqnum-offset", 0i32)
        .property("timestamp-offset", 0i64)
        .build()
        .map_err(|_| anyhow::anyhow!("rtpsv3vpay2 missing"))?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    let appsrc = appsrc.upcast::<gst::Element>();
    pipeline.add_many([&appsrc, &pay, &sink]).unwrap();
    appsrc.link(&pay).unwrap();
    pay.link(&sink).unwrap();

    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Packet>::new()));
    pay.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        {
            let out = out.clone();
            move |_pad, info| {
                let packets: Vec<gst::Buffer> = match info.buffer_list() {
                    Some(list) => (0..list.len())
                        .filter_map(|i| list.get(i).map(|b| b.to_owned()))
                        .collect(),
                    None => info.buffer().map(|b| vec![b.clone()]).unwrap_or_default(),
                };
                let mut out = out.lock().unwrap();
                for buf in packets {
                    let map = buf.map_readable().unwrap();
                    let packet = rtp_types::RtpPacket::parse(map.as_slice())
                        .expect("payloader emits parsable RTP");
                    out.push((
                        packet.marker_bit(),
                        packet.sequence_number(),
                        packet.timestamp(),
                        packet.payload().to_vec(),
                    ));
                }
                gst::PadProbeReturn::Ok
            }
        },
    );

    pipeline.set_state(gst::State::Playing).unwrap();
    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(10),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .ok_or_else(|| anyhow::anyhow!("no EOS/error from pay pipeline"))?;
    let _ = pipeline.set_state(gst::State::Null);

    if msg.type_() == gst::MessageType::Error {
        return Err(anyhow::anyhow!("pay pipeline failed: {msg:?}"));
    }

    Ok(std::mem::take(&mut *out.lock().unwrap()))
}

/// A small picture produces the configuration packet followed by one
/// picture packet carrying `S|E` and the marker.
#[test]
fn pay_config_then_single_packet_picture() {
    let picture = picture_body(7, 40);
    let packets = run_pay_only(
        &[(picture.clone(), gst::ClockTime::ZERO)],
        &svq_caps(SEQH_PREDEFINED),
        1400,
        false,
        None,
    )
    .unwrap();

    assert_eq!(packets.len(), 2);
    let (marker, seq, ts, payload) = &packets[0];
    assert!(!marker);
    assert_eq!(*seq, 0);
    assert_eq!(*ts, 0);
    assert_eq!(payload, &config_payload(SEQH_PREDEFINED));

    let (marker, seq, ts, payload) = &packets[1];
    assert!(*marker);
    assert_eq!(*seq, 1);
    assert_eq!(*ts, 0);
    assert_eq!(payload, &picture_payload(START_FLAG | END_FLAG, &picture));
}

/// The configuration is transmitted once per (re)negotiation, not once per
/// picture buffer.
#[test]
fn pay_config_sent_once() {
    let inputs: Vec<(Vec<u8>, gst::ClockTime)> = (0..3u32)
        .map(|i| {
            (
                picture_body(i as u8, 20),
                gst::ClockTime::from_mseconds(i as u64 * 40),
            )
        })
        .collect();
    let packets = run_pay_only(&inputs, &svq_caps(SEQH_PREDEFINED), 1400, false, None).unwrap();

    let configs: Vec<_> = packets
        .iter()
        .filter(|(_, _, _, payload)| payload[0] & CONFIG_FLAG != 0)
        .collect();
    assert_eq!(configs.len(), 1);
    assert_eq!(packets.len(), 4);
}

/// A renegotiation re-arms the configuration: the new record is transmitted
/// before the first picture negotiated under it.
#[test]
fn pay_config_re_sent_after_renegotiation() {
    let pictures: Vec<(Vec<u8>, gst::ClockTime)> = (0..3u32)
        .map(|i| {
            (
                picture_body(i as u8, 16),
                gst::ClockTime::from_mseconds(i as u64 * 40),
            )
        })
        .collect();
    // The injected event carries the explicit-dimensions record, after the
    // second picture.
    let packets = run_pay_only(
        &pictures,
        &svq_caps(SEQH_PREDEFINED),
        1400,
        false,
        Some((2, gst::event::Caps::new(&svq_caps(SEQH_EXPLICIT)))),
    )
    .unwrap();

    let payloads: Vec<_> = packets.iter().map(|(_, _, _, payload)| payload).collect();
    assert_eq!(
        payloads,
        vec![
            &config_payload(SEQH_PREDEFINED),
            &picture_payload(START_FLAG | END_FLAG, &pictures[0].0),
            &picture_payload(START_FLAG | END_FLAG, &pictures[1].0),
            &config_payload(SEQH_EXPLICIT),
            &picture_payload(START_FLAG | END_FLAG, &pictures[2].0),
        ]
    );
}

/// The codec configuration comes from negotiation, not from the packet
/// stream in flight: a flush keeps it armed, so it still precedes the
/// first picture after the flush.
#[test]
fn pay_config_survives_flush() {
    let picture = picture_body(8, 40);
    let packets = run_pay_only(
        &[(picture.clone(), gst::ClockTime::ZERO)],
        &svq_caps(SEQH_PREDEFINED),
        1400,
        false,
        Some((0, gst::event::FlushStop::new(false))),
    )
    .unwrap();

    let payloads: Vec<_> = packets.iter().map(|(_, _, _, payload)| payload).collect();
    assert_eq!(
        payloads,
        vec![
            &config_payload(SEQH_PREDEFINED),
            &picture_payload(START_FLAG | END_FLAG, &picture),
        ]
    );
}

/// A picture larger than the MTU is split at exact byte boundaries:
/// the first fragment carries `S`, the last `E` and the marker, the
/// middle ones neither, and all fragments share the picture timestamp.
#[test]
fn pay_fragments_picture_at_byte_boundaries() {
    // MTU 40 leaves 40 - 12 (RTP header) - 2 (payload header) = 26 bytes
    // per fragment; the picture is two full fragments plus a short tail.
    let mtu = 40;
    let fragment_len = mtu as usize - RTP_HEADER_LEN - PAYLOAD_HEADER_LEN;
    let picture = picture_body(11, 2 * fragment_len + fragment_len / 2);
    let packets = run_pay_only(
        &[(picture.clone(), gst::ClockTime::ZERO)],
        &svq_caps(SEQH_PREDEFINED),
        mtu,
        false,
        None,
    )
    .unwrap();

    assert_eq!(packets.len(), 1 + 3);
    let fragments = &packets[1..];

    let mut reassembled = Vec::new();
    for (index, (marker, seq, ts, payload)) in fragments.iter().enumerate() {
        assert_eq!(*seq, index as u16 + 1);
        assert_eq!(*ts, 0, "all fragments share the picture timestamp");
        let flags = payload[0];
        assert_eq!(flags & START_FLAG != 0, index == 0);
        assert_eq!(flags & END_FLAG != 0, index + 1 == fragments.len());
        assert_eq!(*marker, index + 1 == fragments.len());
        reassembled.extend_from_slice(&payload[PAYLOAD_HEADER_LEN..]);
    }
    assert_eq!(reassembled, picture);
}

/// Caps without any codec configuration are rejected: the payloader has no
/// way to produce a configuration payload of its own.
#[test]
fn pay_rejects_caps_without_config() {
    init();
    let caps = gst::Caps::builder("video/x-svq")
        .field("svqversion", 3i32)
        .field("width", 320i32)
        .field("height", 240i32)
        .build();
    let err = run_pay_only(
        &[(picture_body(1, 10), gst::ClockTime::ZERO)],
        &caps,
        1400,
        false,
        None,
    )
    .expect_err("caps without codec configuration must be rejected");
    assert!(
        err.to_string().contains("not-negotiated"),
        "unexpected error: {err}"
    );
}

/// The payload header must fit inside the MTU next to the RTP header.
#[test]
fn pay_rejects_mtu_without_header_room() {
    // basepay reserves the minimum MTU of 28 bytes; enabling `source-info`
    // reserves the CSRC block too, leaving no room for the 2-byte payload
    // header and any picture data.
    let err = run_pay_only(
        &[(picture_body(1, 10), gst::ClockTime::ZERO)],
        &svq_caps(SEQH_PREDEFINED),
        28,
        true,
        None,
    )
    .expect_err("MTU without payload space must be rejected");
    assert!(
        err.to_string()
            .contains("max payload size too small for the payload header"),
        "unexpected error: {err}"
    );
}

/// A configuration arriving as a `SEQH` atom in `codec_data` (the decoder's
/// layout) is accepted and re-sent on the wire as the bare record.
#[test]
fn pay_accepts_codec_data_atom() {
    init();
    let atom = bitstream::codec_data(SEQH_EXPLICIT);
    let caps = gst::Caps::builder("video/x-svq")
        .field("svqversion", 3i32)
        .field("width", 640i32)
        .field("height", 335i32)
        .field("codec_data", &atom)
        .build();

    let packets = run_pay_only(
        &[(picture_body(3, 16), gst::ClockTime::ZERO)],
        &caps,
        1400,
        false,
        None,
    )
    .unwrap();

    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].3, config_payload(SEQH_EXPLICIT));
}

#[test]
fn depay_drops_payload_without_data_byte() {
    let picture = picture_body(1, 50);
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &picture),
            1,
            9000,
            true,
        ),
        // `S|E` with no data after the payload header.
        DepayPacket::new(picture_payload(START_FLAG | END_FLAG, &[]), 2, 18000, true),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &picture),
            3,
            27000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 2);
    assert_eq!(out[0].1, picture);
    assert!(out[0].2.contains(gst::BufferFlags::DISCONT));
    assert_eq!(out[1].1, picture);
    assert!(out[1].2.contains(gst::BufferFlags::DISCONT));
}

/// A picture completes on the `E` flag or on the RTP marker bit — either
/// alone or both together, on a single-packet or split picture. Every
/// output also carries the caps derived from the configuration and the pts
/// of the picture's RTP timestamp.
#[test]
fn depay_completes_picture_on_e_flag_or_marker() {
    let picture = picture_body(2, 100);
    let split = 60;

    for (name, single, last_flags, last_marker) in [
        ("S|E + marker", true, START_FLAG | END_FLAG, true),
        ("S|E, no marker", true, START_FLAG | END_FLAG, false),
        ("E without marker", false, END_FLAG, false),
        ("marker without E", false, 0, true),
    ] {
        let mut packets = vec![DepayPacket::new(
            config_payload(SEQH_PREDEFINED),
            0,
            0,
            false,
        )];
        if single {
            packets.push(DepayPacket::new(
                picture_payload(last_flags, &picture),
                1,
                9000,
                last_marker,
            ));
        } else {
            packets.push(DepayPacket::new(
                picture_payload(START_FLAG, &picture[..split]),
                1,
                9000,
                false,
            ));
            packets.push(DepayPacket::new(
                picture_payload(last_flags, &picture[split..]),
                2,
                9000,
                last_marker,
            ));
        }
        let out = run_depay_only(&packets).unwrap();

        assert_eq!(out.len(), 1, "{name}");
        assert_eq!(out[0].1, picture, "{name}");
        assert_eq!(&out[0].0, &expected_src_caps(SEQH_PREDEFINED, 176, 144));
        assert_eq!(out[0].3, Some(gst::ClockTime::from_mseconds(100)));
    }
}

/// Picture data before any codec configuration is dropped: without
/// dimensions and codec data the buffer could not be described.
#[test]
fn depay_waits_for_configuration() {
    let picture = picture_body(4, 40);
    let packets = [
        DepayPacket::new(picture_payload(START_FLAG | END_FLAG, &picture), 0, 0, true),
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 1, 0, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &picture),
            2,
            9000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].1, picture);
}

/// A configuration payload interleaved inside a picture's contiguous
/// packet run consumes one sequence number and does not break the
/// picture.
#[test]
fn depay_keeps_picture_across_interleaved_config() {
    let first = picture_body(28, 40);
    let second = picture_body(29, 80);
    let split = 40;
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &first),
            1,
            9000,
            true,
        ),
        DepayPacket::new(
            picture_payload(START_FLAG, &second[..split]),
            2,
            18000,
            false,
        ),
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 3, 18000, false),
        DepayPacket::new(picture_payload(END_FLAG, &second[split..]), 4, 18000, true),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 2);
    assert_eq!(out[1].1, second);
    // A benign configuration interleave is not a discontinuity.
    assert!(!out[1].2.contains(gst::BufferFlags::DISCONT));
}

/// A configuration change mid-session renegotiates the src caps for the
/// pictures that follow.
#[test]
fn depay_config_update_mid_stream() {
    let first = picture_body(5, 20);
    let second = picture_body(6, 20);
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &first),
            1,
            9000,
            true,
        ),
        DepayPacket::new(config_payload(SEQH_EXPLICIT), 2, 9000, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &second),
            3,
            18000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 2);
    assert_eq!(&out[0].0, &expected_src_caps(SEQH_PREDEFINED, 176, 144));
    assert_eq!(&out[1].0, &expected_src_caps(SEQH_EXPLICIT, 640, 335));
    assert_eq!(out[1].1, second);
}

/// An invalid configuration payload is dropped and the previously active
/// configuration stays in force.
#[test]
fn depay_invalid_config_keeps_previous() {
    let picture = picture_body(7, 30);
    // size_code 7 without the explicit dimension bits.
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(config_payload(&[0xE0]), 1, 0, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &picture),
            2,
            9000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 1);
    assert_eq!(&out[0].0, &expected_src_caps(SEQH_PREDEFINED, 176, 144));
}

/// The out-of-band `sprop-seqh` parameter activates the configuration
/// before any packet arrives.
#[test]
fn depay_activates_sprop_seqh_at_negotiation() {
    init();
    let picture = picture_body(24, 40);
    let caps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("clock-rate", 90_000i32)
        .field("encoding-name", "X-SV3V-ES")
        .field(
            "sprop-seqh",
            data_encoding::BASE64.encode(SEQH_EXPLICIT).as_str(),
        )
        .build();
    let packets = [DepayPacket::new(
        picture_payload(START_FLAG | END_FLAG, &picture),
        0,
        0,
        true,
    )];
    let out = run_depay_only_with_caps(&caps, &packets).unwrap();

    assert_eq!(out.len(), 1);
    assert_eq!(&out[0].0, &expected_src_caps(SEQH_EXPLICIT, 640, 335));
    assert_eq!(out[0].1, picture);
}

/// A `sprop-seqh` value that is not valid base64 fails sink caps
/// negotiation outright.
#[test]
fn depay_rejects_malformed_sprop_seqh() {
    init();
    let caps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("clock-rate", 90_000i32)
        .field("encoding-name", "X-SV3V-ES")
        .field("sprop-seqh", "not base64 !!")
        .build();
    let packets = [DepayPacket::new(
        picture_payload(START_FLAG | END_FLAG, &picture_body(25, 20)),
        0,
        0,
        true,
    )];
    let err =
        run_depay_only_with_caps(&caps, &packets).expect_err("malformed sprop-seqh must fail");
    assert!(
        err.to_string().contains("not-negotiated"),
        "unexpected error: {err}"
    );
}

/// A `sprop-seqh` field of the wrong type fails sink caps negotiation
/// rather than panicking.
#[test]
fn depay_rejects_non_string_sprop_seqh() {
    init();
    let caps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("clock-rate", 90_000i32)
        .field("encoding-name", "X-SV3V-ES")
        .field("sprop-seqh", 42i32)
        .build();
    let packets = [DepayPacket::new(
        picture_payload(START_FLAG | END_FLAG, &picture_body(27, 20)),
        0,
        0,
        true,
    )];
    let err =
        run_depay_only_with_caps(&caps, &packets).expect_err("non-string sprop-seqh must fail");
    assert!(
        err.to_string().contains("not-negotiated"),
        "unexpected error: {err}"
    );
}

/// A well-formed base64 `sprop-seqh` whose record cannot be parsed fails
/// sink caps negotiation too.
#[test]
fn depay_rejects_invalid_sprop_seqh_record() {
    init();
    // size_code 7 without the explicit dimension bits.
    let caps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("clock-rate", 90_000i32)
        .field("encoding-name", "X-SV3V-ES")
        .field("sprop-seqh", data_encoding::BASE64.encode(&[0xE0]).as_str())
        .build();
    let packets = [DepayPacket::new(
        picture_payload(START_FLAG | END_FLAG, &picture_body(26, 20)),
        0,
        0,
        true,
    )];
    let err = run_depay_only_with_caps(&caps, &packets).expect_err("invalid record must fail");
    assert!(
        err.to_string().contains("not-negotiated"),
        "unexpected error: {err}"
    );
}

/// `C` excludes `S` and `E`; payloads with both are discarded.
#[test]
fn depay_drops_invalid_flag_combinations() {
    let picture = picture_body(8, 30);
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        // `C|S` and `C|E` violate the flag rules.
        DepayPacket::new(
            picture_payload(CONFIG_FLAG | START_FLAG, &picture),
            1,
            0,
            false,
        ),
        DepayPacket::new(
            picture_payload(CONFIG_FLAG | END_FLAG, &picture),
            2,
            0,
            false,
        ),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &picture),
            3,
            9000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    // The rejected payloads carry a parseable SEQH record as data: if
    // they were accepted as configuration, the active caps would change.
    assert_eq!(out.len(), 1);
    assert_eq!(&out[0].0, &expected_src_caps(SEQH_PREDEFINED, 176, 144));
    assert_eq!(out[0].1, picture);
}

/// The reserved bits carry no meaning and must not affect acceptance.
#[test]
fn depay_ignores_reserved_bits() {
    let picture = picture_body(9, 30);
    let config = {
        let mut p = config_payload(SEQH_PREDEFINED);
        p[0] |= 0x0F;
        p[1] = 0xFF;
        p
    };
    let first = {
        let mut p = picture_payload(START_FLAG, &picture[..15]);
        p[0] |= 0x0F | 0x80;
        p
    };
    let last = {
        let mut p = picture_payload(END_FLAG, &picture[15..]);
        p[0] |= 0x0F;
        p[1] = 0x80; // `B` and reserved bits set
        p
    };
    let packets = [
        DepayPacket::new(config, 0, 0, false),
        DepayPacket::new(first, 1, 9000, false),
        DepayPacket::new(last, 2, 9000, false),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].1, picture);
}

/// A timestamp change while a picture is open means its tail was lost:
/// the incomplete picture is dropped.
#[test]
fn depay_drops_pending_on_timestamp_change() {
    let picture = picture_body(10, 40);
    let lost_tail = picture_body(11, 40);
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(picture_payload(START_FLAG, &picture[..20]), 1, 9000, false),
        // New picture at a new timestamp: the first one never completed.
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &lost_tail),
            2,
            18000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].1, lost_tail);
}

/// The packets of a picture form a contiguous sequence-number run; a gap
/// drops the whole picture and the following picture is reassembled,
/// flagged discontinuous.
#[test]
fn depay_drops_picture_on_seqnum_gap_and_resyncs() {
    let complete = picture_body(12, 60);
    let picture = picture_body(13, 60);
    let good = picture_body(14, 60);
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &complete),
            1,
            9000,
            true,
        ),
        DepayPacket::new(picture_payload(START_FLAG, &picture[..30]), 2, 18000, false),
        // seq 3 lost: the fragment below creates the gap.
        DepayPacket::new(picture_payload(END_FLAG, &picture[45..]), 4, 18000, true),
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &good),
            5,
            27000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 2);
    assert_eq!(out[0].1, complete);
    assert_eq!(out[1].1, good);
    // The dropped picture surfaces as a discontinuity on the next buffer.
    assert!(out[1].2.contains(gst::BufferFlags::DISCONT));
}

/// A new `S` while a picture is open drops the pending picture; the new
/// picture is reassembled normally.
#[test]
fn depay_resyncs_on_new_picture_start() {
    let done = picture_body(13, 20);
    let partial = picture_body(14, 40);
    let complete = picture_body(15, 20);
    let packets = [
        DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
        DepayPacket::new(picture_payload(START_FLAG | END_FLAG, &done), 1, 9000, true),
        DepayPacket::new(picture_payload(START_FLAG, &partial[..20]), 2, 18000, false),
        // Same timestamp: the new `S` replaces the pending picture.
        DepayPacket::new(
            picture_payload(START_FLAG | END_FLAG, &complete),
            3,
            18000,
            true,
        ),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 2);
    assert_eq!(out[0].1, done);
    assert_eq!(out[1].1, complete);
    // The abandoned picture surfaces as a discontinuity on the picture
    // that replaced it.
    assert!(out[1].2.contains(gst::BufferFlags::DISCONT));
}

/// A reassembly growing past the frame limit is dropped, and the stream
/// recovers with the next picture.
/// Feed a picture of `total` bytes (distinct content, `E` + marker on the
/// last fragment) followed by a well-formed one; return the outputs.
fn capped_picture_outcome(total: usize) -> Vec<(Vec<u8>, gst::BufferFlags)> {
    let mut packets = vec![DepayPacket::new(
        config_payload(SEQH_PREDEFINED),
        0,
        0,
        false,
    )];
    let mut seq = 1u16;
    let mut sent = 0;
    while sent < total {
        let len = 1000.min(total - sent);
        let mut flags = if seq == 1 { START_FLAG } else { 0 };
        let last = sent + len == total;
        if last {
            flags |= END_FLAG;
        }
        packets.push(DepayPacket::new(
            picture_payload(flags, &body_range(sent, len)),
            seq,
            9000,
            last,
        ));
        sent += len;
        seq += 1;
    }
    // A well-formed picture after the capped one, for the resync check.
    let good = picture_body(16, 64);
    packets.push(DepayPacket::new(
        picture_payload(START_FLAG | END_FLAG, &good),
        seq,
        18000,
        true,
    ));

    run_depay_only(&packets)
        .unwrap()
        .into_iter()
        .map(|(_caps, data, flags, _pts)| (data, flags))
        .collect()
}

/// A picture reassembling to exactly the limit is delivered; the cap
/// applies past it.
#[test]
fn depay_accepts_picture_at_reassembly_limit() {
    let out = capped_picture_outcome(MAX_FRAME_SIZE);

    assert_eq!(out.len(), 2);
    assert_eq!(out[0].0, body_range(0, MAX_FRAME_SIZE));
    assert_eq!(out[1].0, picture_body(16, 64));
}

/// One byte past the limit drops the whole picture, and the stream
/// recovers with the next one.
#[test]
fn depay_drops_picture_past_reassembly_limit() {
    let out = capped_picture_outcome(MAX_FRAME_SIZE + 1);

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, picture_body(16, 64));
    // The dropped picture surfaces as a discontinuity on the next buffer.
    assert!(out[0].1.contains(gst::BufferFlags::DISCONT));
}

/// SVQ3 senders with B-pictures emit non-monotonic RTP timestamps; the
/// depayloader neither reorders nor rejects on timestamp order.
#[test]
fn depay_handles_non_monotonic_timestamps() {
    let i = picture_body(17, 30);
    let p = picture_body(18, 30);
    let b = picture_body(19, 30);
    let config = config_payload(SEQH_PREDEFINED);

    // Decode order I0 (ts 0), P2 (ts 45000), then B1 (ts 22500).
    let packets = [
        DepayPacket::new(config, 0, 0, false),
        DepayPacket::new(picture_payload(START_FLAG | END_FLAG, &i), 1, 0, true),
        DepayPacket::new(picture_payload(START_FLAG | END_FLAG, &p), 2, 45000, true),
        DepayPacket::new(picture_payload(START_FLAG | END_FLAG, &b), 3, 22500, true),
    ];
    let out = run_depay_only(&packets).unwrap();

    assert_eq!(out.len(), 3);
    assert_eq!(out[0].1, i);
    assert_eq!(out[0].3, Some(gst::ClockTime::ZERO));
    assert_eq!(out[1].1, p);
    assert_eq!(out[1].3, Some(gst::ClockTime::from_mseconds(500)));
    assert_eq!(out[2].1, b);
    assert_eq!(out[2].3, Some(gst::ClockTime::from_mseconds(250)));
}

/// The `slice_id` of the first slice marks inter pictures: P and B carry
/// DELTA_UNIT, I never.
#[test]
fn depay_marks_inter_pictures_with_delta_unit() {
    for (id, delta) in [
        (PictureType::Predicted, true),
        (PictureType::Bidirectional, true),
        (PictureType::Intra, false),
    ] {
        init();
        let packets = [
            DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
            DepayPacket::new(
                picture_payload(START_FLAG | END_FLAG, &sliced_body(id, 64)),
                1,
                9000,
                false,
            ),
        ];
        let out = run_depay_only(&packets).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].2.contains(gst::BufferFlags::DELTA_UNIT),
            delta,
            "slice_id {id:?}"
        );
    }
}

/// A picture from which no picture type can be read — leading bytes that
/// are no slice header, a slice declaring an empty payload, a slice
/// longer than its picture — is delivered unflagged.
#[test]
fn depay_unparsable_picture_type_stays_unflagged() {
    let bodies: [&[u8]; 3] = [
        &picture_body(0, 64),
        &[0x41, 0x00, 0x00],
        &[0x41, 0x00, 0x7F, 0x80],
    ];
    for body in bodies {
        init();
        let packets = [
            DepayPacket::new(config_payload(SEQH_PREDEFINED), 0, 0, false),
            DepayPacket::new(picture_payload(START_FLAG | END_FLAG, body), 1, 9000, false),
        ];
        let out = run_depay_only(&packets).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, body);
        assert!(!out[0].2.contains(gst::BufferFlags::DELTA_UNIT));
    }
}

/// Classification against real media: the smallest pictures of the corpus
/// files cover P, B and I from both a plain file (`shrek2_tsr_qt_240`,
/// `rotk_trailer_480x280`) and a watermarked one (`helldeskmaskcable`),
/// and both length-field widths. Each vector is verbatim file content;
/// its `slice_id` was decoded with the full interleaved Exp-Golomb code.
#[test]
fn picture_type_matches_corpus_pictures() {
    // shrek2_tsr_qt_240.mov picture 36.
    let plain_p: &[u8] =
        b"\x21\x12\xb4\x07\x07\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xf8\xff\x00";
    // rotk_trailer_480x280.mov picture 3.
    let plain_b: &[u8] = b"\x21\x83\x20\x13\x41\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xe0\xff\x00\x00";
    // shrek2_tsr_qt_240.mov picture 35.
    let plain_i: &[u8] = b"\x21\xda\x6c\xf0\x41\xff\x54\xa0\x22\x03\xff\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x7f\xe1\xff\x87\xfe\x1f\xf8\x40\xff\x00";
    // watermark/helldeskmaskcable.mov picture 1.
    let watermarked_p: &[u8] = b"\x21\x29\x80\xac\xdd\x7a\x61\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xc0\xff";
    // watermark/helldeskmaskcable.mov picture 3.
    let watermarked_b: &[u8] = b"\x21\x4e\x20\x9e\x4e\x7a\x61\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x00";
    // watermark/helldeskmaskcable.mov picture 0.
    let watermarked_i: &[u8] = b"\x41\x02\x14\x8d\x4e\x7a\x34\x44\x40\x7f\xff\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x0f\xfc\x3f\xf0\xff\xc3\xff\x08\x60\xff";

    let cases = [
        ("shrek2 P", PictureType::Predicted, plain_p),
        ("rotk B", PictureType::Bidirectional, plain_b),
        ("shrek2 I", PictureType::Intra, plain_i),
        ("helldesk P", PictureType::Predicted, watermarked_p),
        ("helldesk B", PictureType::Bidirectional, watermarked_b),
        ("helldesk I", PictureType::Intra, watermarked_i),
    ];
    for (what, expected, picture) in cases {
        assert_eq!(picture_type(picture), Some(expected), "{what}");
    }
}

/// Payloader to Rust depayloader: payloads survive byte-exactly, with the
/// picture timeline preserved.
#[test]
fn roundtrip_byte_exact() {
    let (inputs, mtu) = roundtrip_inputs();
    let out = run_roundtrip("rtpsv3vdepay2", &inputs, &svq_caps(SEQH_EXPLICIT), mtu).unwrap();

    assert_eq!(out.len(), inputs.len());
    for (input, output) in inputs.iter().zip(out.iter()) {
        assert_eq!(output.0, input.0);
        assert_eq!(output.1, Some(input.1));
    }
}

/// Interop against the deployed C depayloader (`rtpsv3vdepay`): its
/// reassembly agrees with ours on the byte level. Its codec_data is
/// little-endian (a known bug), so only payload bytes and pts are compared.
#[test]
fn interop_pay2_to_c_depay() {
    let (inputs, mtu) = roundtrip_inputs();
    let out = match run_roundtrip("rtpsv3vdepay", &inputs, &svq_caps(SEQH_EXPLICIT), mtu) {
        Ok(out) => out,
        // Older GStreamer installs may lack the element.
        Err(err) if err.to_string().contains("unavailable") => {
            eprintln!("skipping: rtpsv3vdepay not available");
            return;
        }
        Err(err) => panic!("C interop failed: {err}"),
    };

    assert_eq!(out.len(), inputs.len());
    for (input, output) in inputs.iter().zip(out.iter()) {
        assert_eq!(output.0, input.0);
    }
}

/// Push buffers through the payloader and a depayloader (Rust or C).
/// Returns the depayloaded buffers with their pts.
fn run_roundtrip(
    depay_element: &str,
    inputs: &[(Vec<u8>, gst::ClockTime)],
    caps: &gst::Caps,
    mtu: u32,
) -> Result<Vec<DepayedPicture>, anyhow::Error> {
    init();

    let mut buffers: Vec<gst::Buffer> = inputs
        .iter()
        .map(|(data, pts)| {
            let mut buf = gst::Buffer::from_slice(data.clone());
            buf.get_mut().unwrap().set_pts(*pts);
            buf
        })
        .collect();
    buffers.reverse();

    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .caps(caps)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data(move |appsrc, _offset| {
                    let Some(buffer) = buffers.pop() else {
                        let _ = appsrc.end_of_stream();
                        return;
                    };
                    let _ = appsrc.push_buffer(buffer);
                })
                .build(),
        )
        .build();

    let pipeline = gst::Pipeline::new();
    let pay = gst::ElementFactory::make("rtpsv3vpay2")
        .property("mtu", mtu)
        .property("pt", PT as u32)
        .property("seqnum-offset", 0i32)
        .property("timestamp-offset", 0i64)
        .build()
        .unwrap();
    let depay = match gst::ElementFactory::make(depay_element).build() {
        Ok(e) => e,
        Err(_) => return Err(anyhow::anyhow!("{depay_element} unavailable")),
    };
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    let appsrc = appsrc.upcast::<gst::Element>();
    pipeline.add_many([&appsrc, &pay, &depay, &sink]).unwrap();
    appsrc.link(&pay).unwrap();
    pay.link(&depay)
        .map_err(|e| anyhow::anyhow!("link failed: {e:?}"))?;
    depay.link(&sink).unwrap();

    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::<DepayedPicture>::new()));
    depay
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, {
            let out = out.clone();
            move |_pad, info| {
                if let Some(buf) = info.buffer() {
                    let mut out = out.lock().unwrap();
                    out.push((buf.map_readable().unwrap().as_slice().to_vec(), buf.pts()));
                }
                gst::PadProbeReturn::Ok
            }
        });

    pipeline.set_state(gst::State::Playing).unwrap();
    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(15),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .ok_or_else(|| anyhow::anyhow!("no EOS/error from roundtrip pipeline"))?;
    let _ = pipeline.set_state(gst::State::Null);

    if msg.type_() == gst::MessageType::Error {
        return Err(anyhow::anyhow!("roundtrip failed: {msg:?}"));
    }

    Ok(std::mem::take(&mut *out.lock().unwrap()))
}

fn roundtrip_inputs() -> (Vec<(Vec<u8>, gst::ClockTime)>, u32) {
    let mtu = 200;
    let inputs = vec![
        (picture_body(21, 20), gst::ClockTime::ZERO),
        (
            picture_body(22, 3 * (mtu as usize - RTP_HEADER_LEN - PAYLOAD_HEADER_LEN)),
            gst::ClockTime::ZERO,
        ),
        (picture_body(23, 1), gst::ClockTime::from_mseconds(240)),
    ];
    (inputs, mtu)
}
