// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// End-to-end tests running `sdpsink2` against `sdpsrc2` and `sdpdemux2` on
// localhost: the sink builds a unicast session of an audio and a video
// stream with RTCP sendrecv on both sides, the receiver consumes the
// session the sink generated.
//
// The RTCP mode and muxing combinations are already covered by
// sapsink_sapsrc.rs, which shares the buffer counting and the BYE
// hold-back with these tests via `common`. Here only the SDP element pair
// and the way the session description reaches the receiver vary.
//
// The sink pads of the sender block on buffers (only on data, the caps
// events that generate the SDP pass) until the receiver has bound its
// sockets, so nothing is lost at the start. common::hold_bye() then
// re-injects the BYE that ends a session only once the stream drained,
// which makes the EOS of the receiver the proof that the exact counts
// below hold.

mod common;

use common::*;
use gst::{glib, prelude::*};
use gst_app::AppSrc;
use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        gst::init().unwrap();
        gstrsudp::plugin_register_static().unwrap();
        gstrsrtp::plugin_register_static().unwrap();
        gstsdp::plugin_register_static().unwrap();
    });
}

// Fixed ports instead of probing a free port: between probe and bind
// another parallel test process can take or the system can reserve the
// port, which on Windows fails the session bind with WSAEACCES. A test
// occupies four ports: the two RTP ports of the streams and their RTCP
// ports above them. The ports are disjoint from the ones in
// sapsink_sapsrc.rs.
const PORT_SDP_PROPERTY: u16 = 15104;
const PORT_REMOTE_CONNECTION: u16 = 15114;
const PORT_LOCATION_FILE: u16 = 15124;
const PORT_TIMEOUT: u16 = 15144;
const PORT_DEMUXED: u16 = 15204;

// One second per stream: one 20 ms L16 buffer is one RTP packet, so the
// audio count is exact, the video count is the number of VP8 fragments
const AUDIO_NUM_BUFFERS: u32 = 50;
const VIDEO_NUM_BUFFERS: u32 = 25;

fn temp_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(name)
}

struct Sender {
    pipeline: gst::Pipeline,
    sink: gst::Element,
    sdp_ready: Arc<AtomicBool>,
    sent: Arc<CountMap>,
    location: Option<std::path::PathBuf>,
    unblock: Vec<(gst::Pad, gst::PadProbeId)>,
}

impl Sender {
    // Live audio and video senders into an sdpsink2 with sink_0 and sink_1
    // pads to 127.0.0.1:port and port + VIDEO_PORT_OFFSET, writing the
    // session description to `location` if given. Their data is blocked
    // until unblock().
    fn new(port: u16, location: Option<&Path>) -> Self {
        let pipeline = gst::Pipeline::default();
        let sink = gst::ElementFactory::make("sdpsink2")
            .property("source-address", "127.0.0.1")
            .build()
            .unwrap();
        if let Some(location) = location {
            sink.set_property("location", format!("sdp://{}", location.display()));
        }
        pipeline.add(&sink).unwrap();

        let sdp_ready = Arc::<AtomicBool>::default();
        sink.connect_notify(Some("sdp"), {
            let sdp_ready = Arc::clone(&sdp_ready);
            move |_sink, _pspec| {
                sdp_ready.store(true, Ordering::Relaxed);
            }
        });

        let sent = Arc::<CountMap>::default();
        let mut unblock = Vec::new();

        let mut add_stream = |pad_id: u32, port: u16, chain: Vec<gst::Element>| {
            pipeline.add_many(chain.iter()).unwrap();
            gst::Element::link_many(chain.iter()).unwrap();

            let pad = sink.request_pad_simple(&format!("sink_{pad_id}")).unwrap();
            pad.set_property("dest-ip", "127.0.0.1");
            pad.set_property("dest-port", u32::from(port));
            let pay_src = chain.last().unwrap().static_pad("src").unwrap();
            count_pad(&pay_src, &sent, &format!("stream{pad_id}"));

            // Blocks only data: the caps events generating the SDP pass
            let id = pad
                .add_probe(
                    gst::PadProbeType::BUFFER
                        | gst::PadProbeType::BUFFER_LIST
                        | gst::PadProbeType::BLOCK,
                    |_pad, _info| gst::PadProbeReturn::Ok,
                )
                .unwrap();
            unblock.push((pad.clone(), id));
            pay_src
                .link(&pad)
                .expect("the payloaded stream fits the pad");
        };

        add_stream(
            0,
            port,
            vec![
                gst::ElementFactory::make("audiotestsrc")
                    .property("is-live", true)
                    .property("num-buffers", AUDIO_NUM_BUFFERS as i32)
                    .property("samplesperbuffer", 160i32)
                    .build()
                    .unwrap(),
                gst::ElementFactory::make("capsfilter")
                    .property(
                        "caps",
                        gst::Caps::builder("audio/x-raw")
                            .field("format", "S16BE")
                            .field("rate", 8000i32)
                            .field("channels", 1i32)
                            .build(),
                    )
                    .build()
                    .unwrap(),
                gst::ElementFactory::make("rtpL16pay2")
                    .property("pt", AUDIO_PT)
                    .build()
                    .unwrap(),
            ],
        );
        add_stream(
            1,
            port.checked_add(VIDEO_PORT_OFFSET)
                .expect("video port out of range"),
            vec![
                gst::ElementFactory::make("videotestsrc")
                    .property("is-live", true)
                    .property("num-buffers", VIDEO_NUM_BUFFERS as i32)
                    .build()
                    .unwrap(),
                gst::ElementFactory::make("vp8enc")
                    .property("deadline", 1i64)
                    .build()
                    .unwrap(),
                gst::ElementFactory::make("rtpvp8pay2")
                    .property("pt", VIDEO_PT)
                    .property_from_str("picture-id-mode", "7-bit")
                    .build()
                    .unwrap(),
            ],
        );

        Self {
            pipeline,
            sink,
            sdp_ready,
            sent,
            location: location.map(|path| path.to_path_buf()),
            unblock,
        }
    }

    // The SDP the session was started with, available shortly after the
    // state change to PLAYING: the sink notifies about its sdp property
    // and writes its location file once every pad has caps. The file is
    // written in one piece, so it is either complete or not there yet
    fn sdp(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.sdp_ready.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "the SDP was not written");
            std::thread::sleep(Duration::from_millis(20));
        }

        let sdp = self
            .sink
            .property::<Option<String>>("sdp")
            .unwrap_or_default();
        if let Some(path) = &self.location {
            let contents = std::fs::read_to_string(path).expect("the sink wrote its location");
            assert_eq!(
                sdp, contents,
                "the sdp property must match the written file"
            );
        }
        sdp
    }

    fn unblock(&mut self) {
        for (pad, id) in self.unblock.drain(..) {
            pad.remove_probe(id);
        }
    }
}

// Like unwrap() on the state change, but reports the errors the
// pipeline posted
fn start(pipeline: &gst::Pipeline) {
    if pipeline.set_state(gst::State::Playing).is_ok() {
        return;
    }
    let errors: Vec<String> = pipeline
        .bus()
        .unwrap()
        .iter()
        .filter_map(|message| match message.view() {
            gst::MessageView::Error(error) => Some(error.error().to_string()),
            _ => None,
        })
        .collect();
    panic!("failed to start the pipeline: {errors:?}");
}

// Waits until every udpsrc2 of the receiver reached PLAYING, i.e. every
// socket of the session is bound and nothing can be lost anymore, and
// installs common::hold_bye() on them
fn wait_receiver(receiver: &gst::Pipeline, sent: &Arc<CountMap>, received: &Arc<CountMap>) {
    // One udpsrc2 for RTP and one for RTCP per stream, sendrecv without muxing
    const EXPECTED: usize = 4;

    let bus = receiver.bus().unwrap();
    let mut ready = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "the receiver did not bring up its session"
        );
        let Some(message) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::StateChanged, gst::MessageType::Error],
        ) else {
            continue;
        };
        match message.view() {
            gst::MessageView::Error(error) => {
                panic!("error on the receiver: {}", error.error());
            }
            gst::MessageView::StateChanged(state) if state.current() == gst::State::Playing => {
                let Some(src) = message
                    .src()
                    .and_then(|src| src.downcast_ref::<gst::Object>())
                else {
                    continue;
                };
                let name = src.name();
                if !name.starts_with("udpsrc2-") || !ready.insert(name.to_string()) {
                    continue;
                }

                // Element name, e.g. "udpsrc2-rtcp-1": the stream is the
                // trailing mline index
                let stream = name
                    .rsplit('-')
                    .next()
                    .and_then(|id| id.parse::<u32>().ok());
                if let (Some(element), Some(stream)) = (src.downcast_ref::<gst::Element>(), stream)
                {
                    hold_bye(
                        element,
                        stream,
                        Arc::clone(sent),
                        Arc::clone(received),
                        "stream_",
                    );
                }
                if ready.len() >= EXPECTED {
                    return;
                }
            }
            _ => (),
        }
    }
}

// Blocks until the sender posted EOS, i.e. every buffer reached the
// sink, or fails on an error on its bus
fn wait_sender_eos(sender: &Sender) {
    let message = sender
        .pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            Some(gst::ClockTime::from_seconds(15)),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the sender did not finish in time");
    if let gst::MessageView::Error(error) = message.view() {
        panic!("error on the sender: {}", error.error());
    }
}

// Blocks until the receiver ended the session. common::hold_bye()
// re-injects the ending BYE only after a stream fully drained, so the
// EOS of the receiver proves that everything arrived
fn wait_receiver_eos(receiver: &gst::Pipeline) {
    let message = receiver
        .bus()
        .unwrap()
        .timed_pop_filtered(
            Some(gst::ClockTime::from_seconds(15)),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the receiver did not end the session in time");
    if let gst::MessageView::Error(error) = message.view() {
        panic!("error on the receiver: {}", error.error());
    }
}

// An sdpsrc2 receiving the session described by `property`, counting the
// buffers of every stream pad. The pipeline is returned started,
// wait_receiver() waits for the session sockets.
fn src_receiver(property: &str, value: &str) -> (gst::Pipeline, Arc<CountMap>) {
    let pipeline = gst::Pipeline::default();
    let src = gst::ElementFactory::make("sdpsrc2")
        .property(property, value)
        .build()
        .unwrap();
    pipeline.add(&src).unwrap();

    let received = Arc::<CountMap>::default();
    src.connect_pad_added(glib::clone!(
        #[weak]
        pipeline,
        #[strong]
        received,
        move |_src, pad| {
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .build()
                .unwrap();
            count_pad(pad, &received, pad.name().as_str());
            pipeline.add(&sink).unwrap();
            sink.sync_state_with_parent().unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        }
    ));
    start(&pipeline);

    (pipeline, received)
}

// An sdpdemux2 fed with the session description over an appsrc, counting
// the buffers of every stream pad
fn demux_receiver(sdp: &str) -> (gst::Pipeline, Arc<CountMap>) {
    let pipeline = gst::Pipeline::default();
    let appsrc = gst::ElementFactory::make("appsrc")
        .name("sdpsrc")
        .property("caps", gst::Caps::builder("application/sdp").build())
        .build()
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    let demux = gst::ElementFactory::make("sdpdemux2").build().unwrap();
    pipeline.add(&appsrc).unwrap();
    pipeline.add(&demux).unwrap();
    appsrc.link(&demux).unwrap();

    let received = Arc::<CountMap>::default();
    demux.connect_pad_added(glib::clone!(
        #[weak]
        pipeline,
        #[strong]
        received,
        move |_demux, pad| {
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .build()
                .unwrap();
            count_pad(pad, &received, pad.name().as_str());
            pipeline.add(&sink).unwrap();
            sink.sync_state_with_parent().unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        }
    ));

    start(&pipeline);
    appsrc
        .push_buffer(gst::Buffer::from_slice(sdp.as_bytes().to_vec()))
        .unwrap();
    appsrc.end_of_stream().unwrap();

    (pipeline, received)
}

fn assert_stream(sent: &Arc<CountMap>, received: &Arc<CountMap>, stream: u32, name: &str) {
    let sent = total(sent, &format!("stream{stream}"));
    let received = total(received, &format!("stream_{stream}"));
    assert!(sent > 0, "{name}: no buffers were sent");
    assert_eq!(
        received, sent,
        "{name}: received {received} of {sent} buffers"
    );
}

// Runs a blocked sender against a receiver started from the session the
// sink generated, and asserts that every sent buffer of both streams
// arrived. The session description, either the SDP itself or its `sdp://`
// location, is handed to `build_receiver`, which has to return the
// receiver started.
fn run_receive(
    port: u16,
    location: Option<&Path>,
    build_receiver: impl FnOnce(&str) -> (gst::Pipeline, Arc<CountMap>),
) {
    init();

    let location_uri = location.map(|path| format!("sdp://{}", path.display()));
    let mut sender = Sender::new(port, location);
    start(&sender.pipeline);
    let sdp = sender.sdp();

    let (receiver, received) = build_receiver(location_uri.as_deref().unwrap_or(&sdp));

    // The receiver has bound its sockets, everything the sender sends now
    // is captured
    wait_receiver(&receiver, &sender.sent, &received);
    sender.unblock();
    wait_sender_eos(&sender);
    wait_receiver_eos(&receiver);

    assert_eq!(
        total(&sender.sent, "stream0"),
        u64::from(AUDIO_NUM_BUFFERS),
        "the audio sender did not produce one RTP packet per buffer"
    );
    assert_stream(&sender.sent, &received, 0, "audio");
    assert_stream(&sender.sent, &received, 1, "video");

    receiver.set_state(gst::State::Null).unwrap();
    sender.pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn receive_via_sdp_property() {
    run_receive(PORT_SDP_PROPERTY, None, |sdp| src_receiver("sdp", sdp));
}

#[test]
fn receive_unicast_remote_connection_address() {
    // 192.0.2.1 (TEST-NET-1) is never a local address, receiving still
    // works because unicast binds the wildcard address
    run_receive(PORT_REMOTE_CONNECTION, None, |sdp| {
        let sdp = sdp.replace("c=IN IP4 127.0.0.1", "c=IN IP4 192.0.2.1");
        src_receiver("sdp", &sdp)
    });
}

#[test]
fn receive_via_location_file() {
    // The session the sink writes to its location is received through
    // the same file, as announced by the `location` property of the sink
    let path = temp_path(&format!("sdpsink2-sdpsrc2-{PORT_LOCATION_FILE}.sdp"));
    run_receive(PORT_LOCATION_FILE, Some(&path), |location| {
        src_receiver("location", location)
    });
    let _ = std::fs::remove_file(&path);
}

#[test]
fn receive_demuxed_session() {
    run_receive(PORT_DEMUXED, None, demux_receiver);
}

// A session whose port never sends anything still times out.
#[test]
fn timeout_error_when_no_data_arrives() {
    init();

    let port = PORT_TIMEOUT;
    let sdp = format!(
        concat!(
            "v=0\r\n",
            "o=- 1 1 IN IP4 127.0.0.1\r\n",
            "s=test\r\n",
            "c=IN IP4 127.0.0.1\r\n",
            "t=0 0\r\n",
            "m=audio {port} RTP/AVP 96\r\n",
            "a=rtpmap:96 L16/8000\r\n",
            "a=ptime:20\r\n",
        ),
        port = port
    );
    let sdp = glib::Value::from(sdp.as_str());
    let timeout = glib::Value::from(1_000_000_000u64);

    let pipeline = gst::Pipeline::default();
    let src = gst::ElementFactory::make("sdpsrc2")
        .property("sdp", &sdp)
        .property("timeout", &timeout)
        .build()
        .unwrap();
    pipeline.add(&src).unwrap();
    start(&pipeline);

    let message = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            Some(gst::ClockTime::from_seconds(5)),
            &[gst::MessageType::Error],
        )
        .expect("silence must time out");
    let gst::MessageView::Error(message) = message.view() else {
        unreachable!("filtered for errors");
    };
    assert!(message.error().message().contains("firewall"));

    let _ = pipeline.set_state(gst::State::Null);
}
