// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// Shared machinery of the end-to-end test suites: buffer counters per
// stream pad and the hold-back of the RTCP BYE until a stream has
// drained, without which exact end-to-end counts are not assertable.

use gst::prelude::*;
use std::{
    collections::BTreeMap,
    ops::ControlFlow,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "sdp-test-common",
        gst::DebugColorFlags::empty(),
        Some("SAP/SDP pair test support"),
    )
});

// Payload types and port layout of the test streams
pub const AUDIO_PT: u32 = 111;
pub const VIDEO_PT: u32 = 96;
pub const VIDEO_PORT_OFFSET: u16 = 2;

pub type CountMap = Mutex<BTreeMap<String, Arc<AtomicU64>>>;

pub fn count_pad(pad: &gst::Pad, counts: &CountMap, name: &str) {
    let count = Arc::<AtomicU64>::default();
    counts
        .lock()
        .unwrap()
        .insert(name.to_string(), count.clone());
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_pad, info| {
            let n = match info.data.as_ref() {
                Some(gst::PadProbeData::Buffer(_)) => 1,
                Some(gst::PadProbeData::BufferList(list)) => list.len() as u64,
                _ => 0,
            };
            count.fetch_add(n, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        },
    );
}

pub fn total(counts: &CountMap, name: &str) -> u64 {
    counts
        .lock()
        .unwrap()
        .get(name)
        .map(|count| count.load(Ordering::Relaxed))
        .unwrap_or_default()
}

// Checks for a BYE in an RTCP compound. With a=rtcp-mux the RTP of the
// test streams arrives on the same socket and is skipped by its payload
// type
fn contains_bye(buffer: &gst::BufferRef) -> bool {
    let Ok(data) = buffer.map_readable() else {
        return false;
    };

    if data.len() >= 2 && (data[1] & 0x7f == AUDIO_PT as u8 || data[1] & 0x7f == VIDEO_PT as u8) {
        return false;
    }

    rtcp_types::Compound::parse(&data).is_ok_and(|mut compound| {
        compound.any(|packet| matches!(packet, Ok(rtcp_types::Packet::Bye(_))))
    })
}

// Takes the RTCP BYE of a stream out of the flow at its udpsrc2 and
// re-injects it once everything was output: the teardown on BYE
// otherwise discards the end of the stream still held by the
// jitterbuffer, and on a loaded machine the BYE can overtake the last
// not yet processed RTP packets.
// This is only necessary to have all RTP packets be processed and to
// allow asserting an exact count in the end.
//
// The sender side is counted under "stream<id>", the receiver side
// under `received_prefix` plus the id, e.g. "src_" for `sapsrc`.
pub fn hold_bye(
    element: &gst::Element,
    stream: u32,
    sent: Arc<CountMap>,
    received: Arc<CountMap>,
    received_prefix: &str,
) {
    let Some(pad) = element.static_pad("src") else {
        return;
    };
    let probe_pad = pad.downgrade();
    let element = element.downgrade();
    let received_prefix = received_prefix.to_string();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_pad, info| {
            let (Some(element), Some(pad)) = (element.upgrade(), probe_pad.upgrade()) else {
                return gst::PadProbeReturn::Ok;
            };
            if matches!(info.data.as_ref(), Some(gst::PadProbeData::Buffer(buffer)) if contains_bye(buffer))
            {
                let bye = info.take_buffer().unwrap();
                reinject_bye(
                    &element,
                    pad,
                    bye,
                    Arc::clone(&sent),
                    Arc::clone(&received),
                    stream,
                    &received_prefix,
                );
                return gst::PadProbeReturn::Drop;
            }
            let Some(mut list) = info.take_buffer_list() else {
                return gst::PadProbeReturn::Ok;
            };
            let mut byes = Vec::new();
            list.make_mut().foreach_mut(|buffer, _| {
                if contains_bye(&buffer) {
                    byes.push(buffer);
                    ControlFlow::Continue(None)
                } else {
                    ControlFlow::Continue(Some(buffer))
                }
            });
            for bye in byes {
                reinject_bye(
                    &element,
                    pad.clone(),
                    bye,
                    Arc::clone(&sent),
                    Arc::clone(&received),
                    stream,
                    &received_prefix,
                );
            }
            if list.is_empty() {
                return gst::PadProbeReturn::Drop;
            }
            info.data = Some(gst::PadProbeData::BufferList(list));
            gst::PadProbeReturn::Ok
        },
    );
}

fn reinject_bye(
    element: &gst::Element,
    pad: gst::Pad,
    bye: gst::Buffer,
    sent: Arc<CountMap>,
    received: Arc<CountMap>,
    stream: u32,
    received_prefix: &str,
) {
    let received_prefix = received_prefix.to_string();
    element.call_async(move |_obj| {
        wait_drained(&sent, &received, stream, &received_prefix);
        // Chained on the peer pad, our probe on the udpsrc2 pad would
        // capture the BYE again. Nothing else can be in flight, the
        // sender is done after sending its BYE
        if let Some(peer) = pad.peer() {
            let _ = peer.chain(bye);
        }
    });
}

// Re-injecting the BYE on timeout only fails the count assertions later
fn wait_drained(
    sent: &Arc<CountMap>,
    received: &Arc<CountMap>,
    stream: u32,
    received_prefix: &str,
) {
    let sent_name = format!("stream{stream}");
    let received_name = format!("{received_prefix}{stream}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while total(received, &received_name) < total(sent, &sent_name) {
        if Instant::now() >= deadline {
            gst::warning!(CAT, "Stream {stream} did not fully drain");
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
