// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
#![allow(unused_doc_comments)]

/**
 * SECTION:element-sapsrc
 * @see_also: sapsink, sapdeviceprovider
 *
 * `sapsrc` is a network source that receives RTP sessions announced with the
 * Session Announcement Protocol (SAP). It can be combined with RTP
 * depayloaders to receive multicast RTP sessions without any out-of-band
 * configuration.
 *
 * SAP announcers periodically multicast an SDP session description to port
 * 9875 of the SAP multicast groups. `sapsrc` listens on the global and
 * administratively scoped SAP groups, and on the groups listed in the
 * comma-separated `GST_SAP_ADDRESSES` environment variable. For the first
 * matching session it sets up an RTP receiver for every receivable media
 * line and exposes them as dynamic source pads.
 *
 * Sessions are selected with the #GstSapSrc:session-id and
 * #GstSapSrc:originating-source properties, at least one of which has to be
 * set. #GstSapSrc:originating-source matches the originating source field of
 * the SAP packet: for a session announced by `sapsink` that is its
 * #GstSapSink:source-address or the address derived from it, so usually the
 * LAN address of the sender and not 127.0.0.1. The `sapdeviceprovider`
 * device provider can be used to discover all announced sessions and to
 * create a `sapsrc` for a selected one.
 *
 * The source pads are named `src_%u`, where `%u` is the index of the media
 * line in the SDP, and have `application/x-rtp` caps. They are sometimes
 * pads, so applications have to connect to the `pad-added` signal. The
 * stream ID of each pad is derived from the SDP origin and the media line.
 *
 * The internal `rtprecv` and `rtpsend` elements and the per-stream UDP
 * elements (`udpsrc2-rtp-<id>`, `udpsrc2-rtcp-<id>`, `udpsink2-rtcp-<id>`)
 * are added to the bin with stable names, depending on the RTCP mode, and can
 * be retrieved with gst_bin_get_by_name() or the #GstChildProxy interface.
 *
 * By default RTCP is not received. With #GstSapSrc:rtcp-mode set to
 * `recvonly` or `sendrecv`, RTCP is received on the port from the SDP, or on
 * RTP port + 1 if the SDP has no `a=rtcp` attribute. An RTCP BYE or a
 * source timeout sends EOS on the corresponding pad, but the pad is kept
 * and re-targeted if the stream restarts with a new source. If the
 * announced session is deleted or expires, EOS is sent on all pads, but
 * they are kept until the element is stopped or a session is announced,
 * which then removes them. If the announced session changes
 * incompatibly, EOS is sent on all pads and then all pads are removed
 * and rebuilt.
 *
 * The #GstSapSrc:latency property sets the jitter buffer latency, and
 * #GstSapSrc:timeout makes the element post a warning once when a session
 * does not start to deliver RTP data within the given time. The timeout is
 * cleared as soon as data arrives, and RTCP reception never times out.
 * Multicast reception can be restricted to specific interfaces with
 * #GstSapSrc:multicast-iface.
 *
 * By default multicast loopback is disabled, so local senders on the same
 * host do not receive the RTCP sent by this element. Set
 * #GstSapSrc:multicast-loopback to true for local testing. SAP announcements
 * are always looped back locally so that multiple SAP listeners on the same
 * host can see each other.
 *
 * ## Examples
 * |[
 * gst-launch-1.0 -v sapsrc multicast-loopback=true session-id=1234 ! rtpopusdepay2 ! opusdec ! autoaudiosink
 * ]| A pipeline to receive an Opus session announced with
 * `sapsink session-id=1234`, e.g. by the `sap-send` example.
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use anyhow::{Context, bail};

use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::{Arc, LazyLock, Mutex, mpsc},
};

use crate::common::recv::{self, Receiver, RecvConfig};
use crate::common::{REQUIRED_RECV_ELEMENTS, RtcpMode, ensure_required_elements};
use crate::listener::{ListenerHandle, Session as SapSession, SessionEvent, SessionKey};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new("sapsrc", gst::DebugColorFlags::empty(), Some("SAP Source"))
});

// RTP jitterbuffer latency in ms
const DEFAULT_LATENCY: u32 = 200;

#[derive(Clone, Debug)]
struct Settings {
    session_id: Option<String>,
    originating_source: Option<String>,
    multicast_iface: Option<String>,
    multicast_loopback: bool,
    latency: u32,
    rtcp_mode: RtcpMode,
    timeout: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            session_id: None,
            originating_source: None,
            multicast_iface: None,
            multicast_loopback: false,
            latency: DEFAULT_LATENCY,
            rtcp_mode: RtcpMode::default(),
            timeout: 0,
        }
    }
}

impl Settings {
    fn recv_config(&self) -> RecvConfig {
        RecvConfig {
            cat: &CAT,
            pad_prefix: "src",
            rtp_id_prefix: "sapsrc-",
            latency: self.latency,
            multicast_iface: self.multicast_iface.clone(),
            multicast_loopback: self.multicast_loopback,
            rtcp_mode: self.rtcp_mode,
            timeout: self.timeout,
            teardown_new_rtpsend: true,
        }
    }
}

// Session events have to be processed asynchronously and in order but
// without a thread or main context owned by the element: events are queued
// and drained in order by a single task on the element call pool. quit()
// waits for the queue to be processed like joining a thread would.
enum Event {
    Session(Box<SapSession>, SessionEvent),
    Quit(mpsc::Sender<()>),
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<Event>,
    draining: bool,
    dead: bool,
}

struct EventQueue {
    state: Mutex<QueueState>,
}

impl EventQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
        }
    }

    fn push(self: &Arc<Self>, obj: &super::SapSrc, event: Event) {
        let mut state = self.state.lock().unwrap();
        if state.dead {
            return;
        }
        // Only a single drain task runs at a time, it picks up events that
        // are queued while it runs
        let drain = !state.draining;
        state.draining = true;
        state.events.push_back(event);
        drop(state);

        if drain {
            // Weak reference so that the task does nothing if the queue was
            // freed by stop() in the meantime, e.g. after a restart
            let queue = Arc::downgrade(self);
            obj.call_async(move |obj| {
                let Some(queue) = queue.upgrade() else {
                    return;
                };
                queue.drain(obj);
            });
        }
    }

    // Wait until queued and running event handlers are done, drop later events
    fn quit(&self) {
        let (ack, ack_rx) = mpsc::channel();

        let mut state = self.state.lock().unwrap();
        if state.dead {
            return;
        }
        // Without a drain task nothing is in flight and the queue is empty
        if !state.draining {
            state.dead = true;
            return;
        }
        state.events.push_back(Event::Quit(ack));
        drop(state);

        let _ = ack_rx.recv();
    }

    fn drain(&self, obj: &super::SapSrc) {
        loop {
            let event = {
                let mut state = self.state.lock().unwrap();
                let Some(event) = state.events.pop_front() else {
                    state.draining = false;
                    return;
                };
                event
            };

            match event {
                Event::Session(session, session_event) => {
                    obj.imp().handle_session_event(&session, session_event);
                }
                Event::Quit(ack) => {
                    let mut state = self.state.lock().unwrap();
                    state.dead = true;
                    state.events.clear();
                    drop(state);
                    let _ = ack.send(());
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
struct State {
    listener: Option<ListenerHandle>,
    // Session events are processed in order by an async task
    events: Option<Arc<EventQueue>>,
    // Key of the session the pipeline currently handles, if any
    session_key: Option<SessionKey>,
    pipeline: Receiver<SapSrc>,
    // Whether a timeout warning was posted, not reset on stop
    warned_timeout: bool,
}

#[derive(Default)]
pub struct SapSrc {
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for SapSrc {
    const NAME: &'static str = "GstSapSrc";
    type Type = super::SapSrc;
    type ParentType = gst::Bin;
    type Interfaces = (gst::ChildProxy,);
}

impl ObjectImpl for SapSrc {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("session-id")
                    .nick("Session ID")
                    .blurb("Session ID to filter for, i.e. the session ID of the SDP o= line")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("originating-source")
                    .nick("Originating Source")
                    .blurb("Originating source address to filter for, i.e. the IP address of the SAP announcer")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("multicast-iface")
                    .nick("Multicast Interface")
                    .blurb("Comma-separated list of network interfaces to use for multicast")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("multicast-loopback")
                    .nick("Multicast Loopback")
                    .blurb("Enable multicast loopback so that local senders on the same host receive RTCP; needed for local testing")
                    .default_value(false)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("latency")
                    .nick("Latency")
                    .blurb("RTP jitterbuffer latency in ms")
                    .default_value(DEFAULT_LATENCY)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("rtcp-mode", Settings::default().rtcp_mode)
                    .nick("RTCP Mode")
                    .blurb("Whether to send and/or receive RTCP")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt64::builder("timeout")
                    .nick("Timeout")
                    .blurb("Post a warning if RTP data does not start to flow within this many nanoseconds (0 = disabled)")
                    .default_value(0)
                    .mutable_ready()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn constructed(&self) {
        self.parent_constructed();

        self.obj()
            .set_suppressed_flags(gst::ElementFlags::SINK | gst::ElementFlags::SOURCE);
        self.obj().set_element_flags(gst::ElementFlags::SOURCE);
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "session-id" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().session_id =
                    v.filter(|s| !s.is_empty()).map(str::to_string);
            }
            "originating-source" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().originating_source =
                    v.filter(|s| !s.is_empty()).map(str::to_string);
            }
            "multicast-iface" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().multicast_iface =
                    v.filter(|s| !s.is_empty()).map(str::to_string);
            }
            "multicast-loopback" => {
                self.settings.lock().unwrap().multicast_loopback =
                    value.get().expect("type checked upstream");
            }
            "latency" => {
                self.settings.lock().unwrap().latency = value.get().expect("type checked upstream");
            }
            "rtcp-mode" => {
                self.settings.lock().unwrap().rtcp_mode =
                    value.get().expect("type checked upstream");
            }
            "timeout" => {
                self.settings.lock().unwrap().timeout = value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        };
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "session-id" => settings.session_id.as_ref().to_value(),
            "originating-source" => settings.originating_source.as_ref().to_value(),
            "multicast-iface" => settings.multicast_iface.as_ref().to_value(),
            "multicast-loopback" => settings.multicast_loopback.to_value(),
            "latency" => settings.latency.to_value(),
            "rtcp-mode" => settings.rtcp_mode.to_value(),
            "timeout" => settings.timeout.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for SapSrc {}

impl ElementImpl for SapSrc {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "SAP Source",
                "Source/Network",
                "Session Announcement Protocol source",
                "Sebastian Dröge <sebastian@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::new_empty_simple("application/x-rtp");
            let src_pad_template = gst::PadTemplate::new(
                "src_%u",
                gst::PadDirection::Src,
                gst::PadPresence::Sometimes,
                &caps,
            )
            .unwrap();

            vec![src_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        let mut ret = self.parent_change_state(transition)?;

        match transition {
            gst::StateChange::NullToReady => {
                ensure_required_elements(
                    self.obj().upcast_ref::<gst::Bin>(),
                    REQUIRED_RECV_ELEMENTS,
                )?;
            }
            gst::StateChange::ReadyToPaused => {
                if let Err(err) = self.start() {
                    gst::error!(
                        CAT,
                        obj = &self.obj(),
                        "Failed listening for SAP sessions: {err}"
                    );
                    gst::element_error!(
                        self.obj(),
                        gst::CoreError::Failed,
                        ("Failed listening for SAP sessions: {err}")
                    );
                    return Err(gst::StateChangeError);
                }
                ret = gst::StateChangeSuccess::NoPreroll;
            }
            gst::StateChange::PlayingToPaused => {
                ret = gst::StateChangeSuccess::NoPreroll;
            }
            gst::StateChange::PausedToReady => {
                self.stop();
            }
            _ => (),
        }

        Ok(ret)
    }
}

impl SapSrc {
    fn start(&self) -> Result<(), anyhow::Error> {
        let res = self.start_inner();
        if res.is_err() {
            self.stop();
        }
        res
    }

    fn start_inner(&self) -> Result<(), anyhow::Error> {
        let obj = self.obj();
        gst::debug!(CAT, obj = &obj, "Preparing SAP session listener");
        let settings = self.settings.lock().unwrap().clone();

        if settings.session_id.is_none() && settings.originating_source.is_none() {
            bail!("Either session-id or originating-source has to be configured for filtering");
        }

        let originating_source = settings
            .originating_source
            .as_deref()
            .map(str::parse::<IpAddr>)
            .transpose()
            .context("Invalid originating-source address")?;

        if settings.rtcp_mode.send() && !settings.rtcp_mode.receive() {
            bail!("rtcp-mode=sendonly is not supported, receiving RTCP is required");
        }

        let cfg = settings.recv_config();

        let mut state = self.state.lock().unwrap();
        state.pipeline.start(obj.upcast_ref::<gst::Bin>(), &cfg);

        // Pads are only added once data flows, i.e. after the elements of a
        // session were started.
        let rtprecv = state.pipeline.rtprecv().expect("rtprecv set up");
        rtprecv.connect_pad_added(glib::clone!(
            #[weak(rename_to = obj)]
            self.obj(),
            move |_rtprecv, pad| {
                if recv::parse_rtp_src_pad_name(pad.name().as_str()).is_none() {
                    return;
                }
                let imp = obj.imp();
                let cfg = imp.settings.lock().unwrap().recv_config();
                let Some(session) = imp.state.lock().unwrap().pipeline.session() else {
                    return;
                };
                recv::handle_rtp_src_pad_added::<SapSrc>(
                    obj.upcast_ref::<gst::Bin>(),
                    &session,
                    pad,
                    &cfg,
                );
            }
        ));
        drop(state);

        let listener = ListenerHandle::acquire()?;
        let session_id = settings.session_id;

        // The listener callback has to return immediately and calling into the
        // element could deadlock, so events are queued to a drain task.
        let events = Arc::new(EventQueue::new());
        let events_cb = Arc::clone(&events);

        // Stored before the callback is registered: listen() replays known
        // sessions, and the drain task checks state.events for a stop.
        self.state.lock().unwrap().events = Some(events);

        let obj_weak = self.obj().downgrade();
        listener.listen(move |session, event| {
            if let Some(session_id) = &session_id
                && session.sdp.origin().sess_id != *session_id
            {
                return;
            }
            if let Some(originating_source) = &originating_source
                && session.originating_source != *originating_source
            {
                return;
            }

            gst::info!(
                CAT,
                "SAP session {} ({}) {event:?}",
                session.sdp.origin().sess_id,
                session.sdp.name()
            );

            let Some(obj) = obj_weak.upgrade() else {
                return;
            };
            events_cb.push(&obj, Event::Session(Box::new(session.clone()), event));
        });

        // Stored only now that the callback is registered, see above
        self.state.lock().unwrap().listener = Some(listener);

        gst::debug!(CAT, obj = &obj, "Listening for SAP sessions");

        Ok(())
    }

    fn stop(&self) {
        let obj = self.obj();
        gst::debug!(CAT, obj = &obj, "Stopping SAP session listener");

        let (listener, events, mut pipeline) = {
            let mut state = self.state.lock().unwrap();
            state.session_key = None;
            (
                state.listener.take(),
                state.events.take(),
                std::mem::take(&mut state.pipeline),
            )
        };

        // The listener callbacks only queue events. Quitting waits until all
        // queued events are processed and no event handler is running.
        if listener.is_some() {
            gst::info!(CAT, obj = &obj, "Stopped listening for SAP sessions");
        }
        drop(listener);
        if let Some(events) = events {
            events.quit();
        }

        // Not under the state mutex: removing elements waits for the
        // streaming threads, which lock the state when a pad is added.
        pipeline.stop(obj.upcast_ref::<gst::Bin>());
    }

    fn handle_session_event(&self, session: &SapSession, event: SessionEvent) {
        let mut end = false;
        let mut teardown = false;
        let mut build = false;
        {
            let state = self.state.lock().unwrap();

            // Do nothing if stopped in the meantime. state.events instead
            // of the listener: it is stored before the callback is
            // registered in start(), and both are taken by stop() at the
            // same time.
            if state.events.is_none() {
                return;
            }

            let key = session.key();
            let sess_id = &session.sdp.origin().sess_id;

            // Only one session at a time is handled: an ended (dead) one is
            // replaced by the next announcement, a live one is never given
            // up.
            let current = state
                .session_key
                .as_ref()
                .map(|key| (key.clone(), state.pipeline.session_ended()));
            match event {
                SessionEvent::Added => match &current {
                    None => {
                        // Building locks the state mutex itself, see
                        // build_session().
                        build = true;
                    }
                    // Always rebuild after an ended session, also when it is
                    // announced again: the old pads would clash with the new
                    // ones, and apps see the restart via new pads.
                    Some((_, true)) => {
                        gst::info!(
                            CAT,
                            obj = &self.obj(),
                            "SAP session {sess_id} was announced after the current session \
                             ended, removing its streams"
                        );
                        teardown = true;
                        build = true;
                    }
                    Some((_, false)) => {
                        gst::warning!(
                            CAT,
                            obj = &self.obj(),
                            "Already handling a session, ignoring new SAP session {sess_id}"
                        );
                    }
                },
                SessionEvent::Updated => {
                    if current.as_ref().map(|(k, _)| k) != Some(&key) {
                        return;
                    }
                    let equivalent = state
                        .pipeline
                        .session_sdp()
                        .is_some_and(|current| sdp_equivalent(&current, &session.sdp));
                    if equivalent {
                        gst::debug!(
                            CAT,
                            obj = &self.obj(),
                            "Ignoring SAP session update for {sess_id}, no relevant changes"
                        );
                        return;
                    }

                    // TODO: Support updating sessions in-place
                    gst::warning!(
                        CAT,
                        obj = &self.obj(),
                        "SAP session {sess_id} was updated incompatibly, \
                         sending EOS and rebuilding all its streams"
                    );
                    teardown = true;
                    build = true;
                }
                SessionEvent::Removed | SessionEvent::Expired => {
                    if current.as_ref().map(|(k, _)| k) != Some(&key) {
                        return;
                    }
                    gst::debug!(
                        CAT,
                        obj = &self.obj(),
                        "SAP session {sess_id} {event:?}, sending EOS on all its pads"
                    );
                    end = true;
                }
            }
        }

        if end {
            let session = self.state.lock().unwrap().pipeline.session();
            if let Some(session) = session {
                recv::end_session(&session);
            }
        }
        if teardown {
            let session = {
                let mut state = self.state.lock().unwrap();
                state.session_key = None;
                state.pipeline.take_session()
            };
            if let Some(session) = session {
                // Not under the state mutex: teardown removes elements, which
                // waits for the streaming threads that lock the session.
                recv::teardown_session(self.obj().upcast_ref::<gst::Bin>(), &session, true);
            }
        }
        // The updated session stays in the listener cache, so no new Added
        // event arrives: its streams have to be rebuilt here.
        if build && let Err(err) = self.build_session(session) {
            gst::error!(
                CAT,
                obj = &self.obj(),
                "Failed to handle SAP session {}: {err:#}",
                session.sdp.origin().sess_id
            );
        }
    }

    /// Builds the streams of a new session. Only the event queue drain task
    /// calls this, so no other session event can be handled concurrently.
    fn build_session(&self, session: &SapSession) -> Result<(), anyhow::Error> {
        let obj = self.obj();
        let cfg = self.settings.lock().unwrap().recv_config();

        let mut state = self.state.lock().unwrap();
        let inserted = {
            let State {
                events, pipeline, ..
            } = &mut *state;
            // Do not insert a session into an element that stopped while
            // its streams were built: stop() would never tear it down.
            let running = || events.is_some();
            matches!(
                pipeline.build_session(
                    obj.upcast_ref::<gst::Bin>(),
                    &cfg,
                    &session.sdp,
                    &running
                )?,
                recv::Built::Session
            )
        };

        if inserted {
            state.session_key = Some(session.key());
        }

        Ok(())
    }
}

impl BinImpl for SapSrc {
    fn handle_message(&self, message: gst::Message) {
        if message
            .structure()
            .is_some_and(|structure| structure.has_name("GstUDPSrcTimeout"))
        {
            let warn = {
                let mut state = self.state.lock().unwrap();
                if state.warned_timeout {
                    false
                } else {
                    state.warned_timeout = true;
                    true
                }
            };
            if warn {
                gst::warning!(
                    CAT,
                    obj = &self.obj(),
                    "No data received after the configured timeout, \
                     maybe a firewall is blocking reception"
                );
            }
            return;
        }

        self.parent_handle_message(message)
    }
}

impl ChildProxyImpl for SapSrc {
    fn child_by_index(&self, index: u32) -> Option<glib::Object> {
        let parent_children_count = self.parent_children_count();

        if index < parent_children_count {
            self.parent_child_by_index(index)
        } else {
            self.obj()
                .pads()
                .into_iter()
                .nth((index - parent_children_count) as usize)
                .map(|p| p.upcast())
        }
    }

    fn children_count(&self) -> u32 {
        self.parent_children_count() + self.obj().num_pads() as u32
    }

    fn child_by_name(&self, name: &str) -> Option<glib::Object> {
        match self.parent_child_by_name(name) {
            Some(child) => Some(child),
            _ => self.obj().static_pad(name).map(|pad| pad.upcast()),
        }
    }
}

/// Whether both SDPs describe the same set of media streams. Differences in
/// e.g. fmtp / ptime / extmap attributes are not considered relevant, but the
/// connection addresses and directions are.
fn sdp_equivalent(a: &sdp_types_gst::Session, b: &sdp_types_gst::Session) -> bool {
    fn media_equivalent(a: &sdp_types_gst::Media, b: &sdp_types_gst::Media) -> bool {
        a.media() == b.media()
            && a.proto() == b.proto()
            && a.port() == b.port()
            && a.connection() == b.connection()
            && a.direction() == b.direction()
            && a.formats() == b.formats()
            && a.rtpmaps() == b.rtpmaps()
    }

    a.connection() == b.connection()
        && a.media().len() == b.media().len()
        && a.media()
            .iter()
            .zip(b.media())
            .all(|(a, b)| media_equivalent(a, b))
}
