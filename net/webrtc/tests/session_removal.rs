// SPDX-License-Identifier: LGPL-2.1-or-later

use gst::glib;
use gst::prelude::*;

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

mod direct_signaller;
use direct_signaller::{DirectSignaller, SESSION_ID};

const TIMEOUT: Duration = Duration::from_secs(10);

const OFFER: &str = "v=0\r
o=- 0 0 IN IP4 127.0.0.1\r
s=-\r
t=0 0\r
a=group:BUNDLE 0\r
m=audio 9 UDP/TLS/RTP/SAVPF 96\r
c=IN IP4 0.0.0.0\r
a=mid:0\r
a=recvonly\r
a=rtcp-mux\r
a=setup:actpass\r
a=ice-ufrag:abcd\r
a=ice-pwd:0123456789abcdef01234567\r
a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r
a=rtpmap:96 OPUS/48000/2\r
";

/// The session setup task must be stopped by the time unprepare() returns.
#[test]
fn setup_task_stopped_by_unprepare() {
    gst::init().unwrap();
    gstrswebrtc::plugin_register_static().unwrap();

    let pipeline = gst::parse::launch("audiotestsrc ! webrtcsink congestion-control=0 name=sink")
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let wsink = pipeline.by_name("sink").unwrap();
    let signaller = DirectSignaller::new("sink");
    DirectSignaller::associate(&signaller, &DirectSignaller::new("src"));
    wsink.set_property("signaller", &signaller);
    wsink.set_property("stun-server", None::<String>);

    let session_pipeline = Arc::new(Mutex::new(None::<glib::WeakRef<gst::Pipeline>>));
    wsink.connect("consumer-pipeline-created", false, {
        let session_pipeline = session_pipeline.clone();
        move |args| {
            *session_pipeline.lock().unwrap() =
                Some(args[2].get::<gst::Pipeline>().unwrap().downgrade());
            None
        }
    });

    // Keep the setup task busy in codec selection until unprepare() runs
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let gate = Mutex::new(Some((entered_tx, release_rx)));
    wsink.connect("encoder-setup", false, move |args| {
        if args[1].get::<String>().unwrap() == "discovery"
            && let Some((entered, release)) = gate.lock().unwrap().take()
        {
            entered.send(()).unwrap();
            let _ = release.recv();
        }
        Some(false.to_value())
    });
    let release_tx = Mutex::new(Some(release_tx));
    signaller.connect("shutdown", false, move |_| {
        release_tx.lock().unwrap().take();
        None
    });

    let (started_tx, started_rx) = mpsc::channel();
    let started_tx = Mutex::new(started_tx);
    signaller.connect("started", false, move |_| {
        let _ = started_tx.lock().unwrap().send(());
        None
    });

    pipeline.set_state(gst::State::Playing).unwrap();
    started_rx.recv_timeout(TIMEOUT).unwrap();

    let offer = gst_webrtc::WebRTCSessionDescription::new(
        gst_webrtc::WebRTCSDPType::Offer,
        gst_sdp::SDPMessage::parse_buffer(OFFER.as_bytes()).unwrap(),
    );
    signaller.emit_by_name::<()>(
        "session-requested",
        &[&SESSION_ID, &"consumer", &Some(offer)],
    );
    entered_rx.recv_timeout(TIMEOUT).unwrap();

    let (stopped_tx, stopped_rx) = mpsc::channel();
    std::thread::spawn(move || {
        pipeline.set_state(gst::State::Null).unwrap();
        stopped_tx.send(()).unwrap();
    });
    stopped_rx
        .recv_timeout(TIMEOUT)
        .expect("unprepare() did not return");

    let session_pipeline = session_pipeline.lock().unwrap().take().unwrap();
    assert!(session_pipeline.upgrade().is_none());
}
