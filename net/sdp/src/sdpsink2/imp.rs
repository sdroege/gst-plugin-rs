// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
#![allow(unused_doc_comments)]

/**
 * SECTION:element-sdpsink2
 * @see_also: sapsink, sdpdemux2, sdpsrc2
 *
 * `sdpsink2` is a network sink that sends RTP streams and writes the SDP
 * session description describing them to the file named by
 * #GstSdpSink2:location, an `sdp://` URI such as `sdp:///path/to/session.sdp`.
 * It can be combined with RTP payloaders to send RTP sessions, and a
 * receiver such as `sdpsrc2` or `sdpdemux2` can start the session from the
 * written SDP without any out-of-band configuration.
 *
 * `sdpsink2` is a bin with request sink pads named `sink_%u`, one per RTP
 * stream. The destination of a stream is configured with the `dest-ip` and
 * `dest-port` pad properties, which are mutable in READY. `dest-port` is
 * required, and without `rtcp-mux` a destination port of 65535 is rejected:
 * RTCP would be sent to the RTP destination port itself. If `dest-ip` is
 * unset, the stream is sent to the default multicast group `239.1.2.1`. The
 * number of the pad is also the index of its media line in the session
 * description. The first caps on a pad define its media line, later caps
 * have to describe the same payload types: different ones send EOS on the
 * pad and are rejected so that upstream sees the negotiation failure.
 *
 * The session description is built once the element is running and every pad
 * has negotiated caps. It is written to #GstSdpSink2:location if set, and is
 * also available in the read-only #GstSdpSink2:sdp property, whose `notify`
 * signal tells when it becomes available. The SDP is built from the
 * #GstSdpSink2:session-name, #GstSdpSink2:session-description,
 * #GstSdpSink2:session-id and #GstSdpSink2:session-version properties. The
 * #GstSdpSink2:source-address property is used as the SDP origin address. If
 * unset it is derived automatically: an address of one of the
 * #GstSdpSink2:multicast-iface interfaces, or the source address the routing
 * gives for the stream destinations. All streams of a session have to use the
 * same address family, as the session has a single origin address.
 *
 * The internal `rtpsend` and `rtprecv` elements and the per-stream UDP
 * elements (`udpsink2-rtp-<id>`, `udpsrc2-rtcp-<id>`, `udpsrc2-rtcp-mux-<id>`,
 * `udpsink2-rtcp-<id>`) are added to the bin with stable names, depending on
 * the RTCP mode and rtcp-mux, and can be retrieved with gst_bin_get_by_name()
 * or the #GstChildProxy interface.
 *
 * By default RTCP is sent and received. With #GstSdpSink2:rtcp-mode set to
 * `sendonly` or `sendrecv`, RTCP is sent to the RTP destination port + 1, or
 * to the same port if #GstSdpSink2:rtcp-mux is set. With `recvonly` or
 * `sendrecv`, RTCP is also received: on the session RTCP port, the RTP
 * destination port + 1 for multicast or the port announced in the session's
 * `a=rtcp` attribute, or on the RTP port if #GstSdpSink2:rtcp-mux is set.
 * `sendrecv` sends its RTCP from that same socket. The
 * #GstSdpSink2:rtp-profile property selects RTP/AVP or RTP/AVPF. By default
 * multicast loopback is disabled, so local receivers on
 * the same host do not receive the streams and the sender does not receive its
 * own RTCP: set #GstSdpSink2:multicast-loopback to true for local testing.
 *
 * ## Examples
 * |[
 * gst-launch-1.0 -v audiotestsrc is-live=true ! audio/x-raw,format=S16BE,rate=8000,channels=1 ! rtpL16pay2 ! sdpsink2 location=sdp:///tmp/session.sdp sink_0::dest-ip=127.0.0.1 sink_0::dest-port=5004
 * ]| A pipeline sending L16 audio to localhost and writing the session
 * description, e.g. to be received by
 * `sdpsrc2 location=sdp:///tmp/session.sdp`.
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use crate::common::sdp;
use crate::common::send::{self, MaybeAnnounce, SendConfig, Sender};
use crate::common::sendpad::SinkPad;
use crate::common::{
    self, REQUIRED_SEND_ELEMENTS, RtpProfile, ensure_required_elements, make_queue, remove_element,
    teardown_chain,
};

use std::sync::{LazyLock, Mutex};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new("sdpsink2", gst::DebugColorFlags::empty(), Some("SDP Sink"))
});

const DEFAULT_SESSION_NAME: &str = "GStreamer SDP session";

#[derive(Clone, Debug)]
struct Settings {
    // 0 generates a random session ID
    session_id: u64,
    session_name: String,
    session_description: Option<String>,
    session_version: u64,
    location: Option<String>,
    source_address: Option<String>,
    multicast_iface: Option<String>,
    multicast_loopback: bool,
    rtcp_mode: common::RtcpMode,
    rtcp_mux: bool,
    rtp_profile: RtpProfile,
}

impl Settings {
    fn send_config(&self) -> SendConfig {
        SendConfig {
            cat: &CAT,
            pad_prefix: "sink",
            rtp_id_prefix: "sdpsink2-",
            multicast_iface: self.multicast_iface.clone(),
            multicast_loopback: self.multicast_loopback,
            rtcp_mode: self.rtcp_mode,
            rtcp_mux: self.rtcp_mux,
            source_address: self.source_address.clone(),
            session_id: self.session_id,
            session_name: self.session_name.clone(),
            session_description: self.session_description.clone(),
            session_version: self.session_version,
            rtp_profile: self.rtp_profile,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            session_id: 0,
            session_name: DEFAULT_SESSION_NAME.into(),
            session_description: None,
            session_version: 0,
            location: None,
            source_address: None,
            multicast_iface: None,
            multicast_loopback: false,
            rtcp_mode: common::RtcpMode::SendReceive,
            rtcp_mux: false,
            rtp_profile: RtpProfile::default(),
        }
    }
}

#[derive(Default)]
struct State {
    pipeline: Sender,
    // SDP of the last built session, exposed by the `sdp` property
    sdp: Option<String>,
}

#[derive(Default)]
pub struct SdpSink2 {
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for SdpSink2 {
    const NAME: &'static str = "GstSdpSink2";
    type Type = super::SdpSink2;
    type ParentType = gst::Bin;
    type Interfaces = (gst::ChildProxy,);
}

impl ObjectImpl for SdpSink2 {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecUInt64::builder("session-id")
                    .nick("Session ID")
                    .blurb("Session ID of the session, i.e. the session ID of the SDP o= line. 0 generates a random one")
                    .default_value(0)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("session-name")
                    .nick("Session Name")
                    .blurb("Name of the session")
                    .default_value(DEFAULT_SESSION_NAME)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("session-description")
                    .nick("Session Description")
                    .blurb("Description of the session")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt64::builder("session-version")
                    .nick("Session Version")
                    .blurb("Session version of the session, i.e. the session version of the SDP o= line")
                    .default_value(0)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("location")
                    .nick("Location")
                    .blurb("Location to write the SDP of the session to, as an sdp:// URI such as sdp:///path/to/file.sdp. If unset, the SDP is only available in the sdp property")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("source-address")
                    .nick("Source Address")
                    .blurb("Source address of the session, used as the SDP origin address. If unset, it is derived from the multicast interfaces or the routing to the stream destinations")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("multicast-iface")
                    .nick("Multicast Interface")
                    .blurb("Comma-separated list of network interfaces to use for multicast")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("multicast-loopback")
                    .nick("Multicast Loopback")
                    .blurb("Enable multicast loopback so that local receivers on the same host receive the streams; needed for local testing")
                    .default_value(false)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("rtcp-mode", Settings::default().rtcp_mode)
                    .nick("RTCP Mode")
                    .blurb("Whether to send and/or receive RTCP")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("rtcp-mux")
                    .nick("RTCP Mux")
                    .blurb("Send and receive RTCP on the same port as RTP (a=rtcp-mux)")
                    .default_value(false)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("rtp-profile", Settings::default().rtp_profile)
                    .nick("RTP Profile")
                    .blurb("Profile of the RTP session")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("sdp")
                    .nick("SDP")
                    .blurb("SDP of the session, available once all pads have negotiated caps. Read-only, the notify signal tells when it is available")
                    .read_only()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn constructed(&self) {
        self.parent_constructed();

        self.obj()
            .set_suppressed_flags(gst::ElementFlags::SINK | gst::ElementFlags::SOURCE);
        self.obj().set_element_flags(gst::ElementFlags::SINK);
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "session-id" => {
                self.settings.lock().unwrap().session_id =
                    value.get().expect("type checked upstream");
            }
            "session-name" => {
                self.settings.lock().unwrap().session_name =
                    value.get().expect("type checked upstream");
            }
            "session-description" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().session_description =
                    v.filter(|s| !s.is_empty()).map(str::to_string);
            }
            "session-version" => {
                self.settings.lock().unwrap().session_version =
                    value.get().expect("type checked upstream");
            }
            "location" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().location =
                    v.filter(|s| !s.is_empty()).map(str::to_string);
            }
            "source-address" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().source_address =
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
            "rtcp-mode" => {
                self.settings.lock().unwrap().rtcp_mode =
                    value.get().expect("type checked upstream");
            }
            "rtcp-mux" => {
                self.settings.lock().unwrap().rtcp_mux =
                    value.get().expect("type checked upstream");
            }
            "rtp-profile" => {
                self.settings.lock().unwrap().rtp_profile =
                    value.get().expect("type checked upstream");
            }
            _ => unimplemented!(),
        };
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        // Not in the settings: the SDP of the last built session
        if pspec.name() == "sdp" {
            return self.state.lock().unwrap().sdp.as_ref().to_value();
        }

        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "session-id" => settings.session_id.to_value(),
            "session-name" => settings.session_name.as_str().to_value(),
            "session-description" => settings.session_description.as_ref().to_value(),
            "session-version" => settings.session_version.to_value(),
            "location" => settings.location.as_ref().to_value(),
            "source-address" => settings.source_address.as_ref().to_value(),
            "multicast-iface" => settings.multicast_iface.as_ref().to_value(),
            "multicast-loopback" => settings.multicast_loopback.to_value(),
            "rtcp-mode" => settings.rtcp_mode.to_value(),
            "rtcp-mux" => settings.rtcp_mux.to_value(),
            "rtp-profile" => settings.rtp_profile.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for SdpSink2 {}

impl ElementImpl for SdpSink2 {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "SDP Sink",
                "Sink/Network",
                "Sends RTP streams and writes the SDP session description describing them",
                "Sebastian Dröge <sebastian@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::new_empty_simple("application/x-rtp");
            let sink_pad_template = gst::PadTemplate::with_gtype(
                "sink_%u",
                gst::PadDirection::Sink,
                gst::PadPresence::Request,
                &caps,
                SinkPad::static_type(),
            )
            .unwrap();

            vec![sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }

    // A pad only gets its queue here, the sending chain and the session
    // description are built once all pads have caps, see maybe_announce().
    fn request_new_pad(
        &self,
        templ: &gst::PadTemplate,
        _name: Option<&str>,
        _caps: Option<&gst::Caps>,
    ) -> Option<gst::Pad> {
        let obj = self.obj();

        let id = {
            let mut state = self.state.lock().unwrap();
            if state.pipeline.started() {
                gst::warning!(
                    CAT,
                    obj = &obj,
                    "Pads can only be requested before the element is running"
                );
                return None;
            }
            state.pipeline.alloc_pad_id()
        };
        let name = format!("sink_{id}");

        let queue = make_queue(&format!("queue-{id}"));
        obj.add(&queue).unwrap();
        queue.sync_state_with_parent().unwrap();

        let ghost = gst::PadBuilder::<SinkPad>::from_template(templ)
            .name(name.as_str())
            .event_function(move |pad, parent, event| {
                SdpSink2::catch_panic_pad_function(
                    parent,
                    || false,
                    |imp| imp.handle_event(pad, event),
                )
            })
            .build();
        let queue_sink = queue.static_pad("sink").expect("queue has a sink pad");
        if let Err(err) = ghost.set_target(Some(&queue_sink)) {
            gst::error!(CAT, obj = &obj, "Failed to set target of pad {name}: {err}");
            remove_element(obj.upcast_ref::<gst::Bin>(), &queue);
            return None;
        }

        if let Err(err) = ghost.set_active(true) {
            gst::error!(CAT, obj = &obj, "Failed to activate pad {name}: {err}");
            remove_element(obj.upcast_ref::<gst::Bin>(), &queue);
            return None;
        }

        obj.add_pad(&ghost).expect("Pad names are unique");

        self.state
            .lock()
            .unwrap()
            .pipeline
            .register_pad(id, queue.clone());

        obj.child_added(&ghost, &ghost.name());

        gst::debug!(CAT, obj = &obj, "Created sink pad {name}");

        Some(ghost.upcast())
    }

    fn release_pad(&self, pad: &gst::Pad) {
        let started = self.state.lock().unwrap().pipeline.started();
        if started {
            gst::warning!(
                CAT,
                obj = &self.obj(),
                "Pad {} was released while the session is running, its stream is \
                 torn down but the session description is not updated",
                pad.name()
            );
        }

        self.parent_release_pad(pad);
        self.obj().child_removed(pad, &pad.name());

        let id = pad.downcast_ref::<SinkPad>().and_then(|pad| {
            pad.name()
                .strip_prefix("sink_")
                .and_then(|id| id.parse().ok())
        });

        let (chain, queue) = {
            let mut state = self.state.lock().unwrap();
            match id.and_then(|id| state.pipeline.take_pad_stream(id)) {
                Some((chain, queue)) => (chain, queue),
                None => Default::default(),
            }
        };

        teardown_chain(self.obj().upcast_ref::<gst::Bin>(), chain);

        // Pads are also released during dispose, when the bin already removed
        // all children
        if let Some(queue) = queue
            && queue.parent().is_some()
        {
            remove_element(self.obj().upcast_ref::<gst::Bin>(), &queue);
        }
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        let ret = self.parent_change_state(transition)?;

        match transition {
            gst::StateChange::NullToReady => {
                ensure_required_elements(
                    self.obj().upcast_ref::<gst::Bin>(),
                    REQUIRED_SEND_ELEMENTS,
                )?;
            }
            gst::StateChange::ReadyToPaused => {
                if let Err(err) = self.start() {
                    gst::error!(CAT, obj = &self.obj(), "Failed starting SDP sink: {err}");
                    gst::element_error!(
                        self.obj(),
                        gst::CoreError::Failed,
                        ("Failed starting SDP sink: {err}")
                    );
                    return Err(gst::StateChangeError);
                }
            }
            gst::StateChange::PausedToReady => {
                self.stop();
            }
            _ => (),
        }

        Ok(ret)
    }
}

impl SdpSink2 {
    fn start(&self) -> Result<(), anyhow::Error> {
        let settings = self.settings.lock().unwrap().clone();
        // Fail fast on a bad location instead of only once the session is
        // built, which would only be visible as an error message on the bus
        if let Some(location) = settings.location.as_deref() {
            sdp::location_path(location)?;
        }

        let cfg = settings.send_config();
        let obj = self.obj();
        let res = self
            .state
            .lock()
            .unwrap()
            .pipeline
            .start(obj.upcast_ref(), &cfg);
        if res.is_err() {
            self.stop();
        }
        res
    }

    fn stop(&self) {
        let obj = self.obj();
        gst::debug!(CAT, obj = &obj, "Stopping SDP session");

        // Take the blocking operations out of the state mutex
        let (chains, elements) = {
            let mut state = self.state.lock().unwrap();
            state.pipeline.take_running()
        };

        // Reset per-stream pad state so the element can be restarted later
        for pad in send::sink_pads(obj.upcast_ref()) {
            pad.reset();
        }

        for chain in chains {
            teardown_chain(obj.upcast_ref::<gst::Bin>(), chain);
        }

        for element in elements {
            remove_element(obj.upcast_ref::<gst::Bin>(), &element);
        }
    }

    fn handle_event(&self, pad: &SinkPad, event: gst::Event) -> bool {
        let obj = self.obj();
        gst::trace!(
            CAT,
            obj = &obj,
            "Event {} on pad {}",
            event.type_(),
            pad.name()
        );
        if let gst::EventView::Caps(caps) = event.view() {
            let cfg = self.settings.lock().unwrap().send_config();
            let announce = || self.maybe_announce();
            if !send::handle_caps(obj.upcast_ref(), &cfg, pad, caps.caps_owned(), announce) {
                // Conflicting caps, EOS was sent to the pad: reject the event so
                // that upstream sees the negotiation failure
                return false;
            }
        }

        gst::Pad::event_default(pad, Some(&*obj), event)
    }

    /// Builds the session description once started and every pad has caps.
    /// The first caller that sees all pads with caps does it.
    fn maybe_announce(&self) {
        let obj = self.obj();
        let settings = self.settings.lock().unwrap().clone();
        let cfg = settings.send_config();

        let outcome = {
            let mut state = self.state.lock().unwrap();
            state
                .pipeline
                .maybe_announce(obj.upcast_ref(), &cfg, |session| {
                    self.announce(session, &settings)
                })
        };

        match outcome {
            MaybeAnnounce::Skipped => (),
            MaybeAnnounce::Announced(sdp) => {
                {
                    let mut state = self.state.lock().unwrap();
                    state.sdp = Some(sdp);
                }
                // Outside the state mutex: a notify handler reading the
                // property would otherwise deadlock on it
                obj.notify("sdp");
            }
            MaybeAnnounce::Failed(err, chains) => {
                gst::element_error!(
                    &obj,
                    gst::CoreError::Failed,
                    ("Failed to build SDP session: {err}")
                );

                // Tear down partially built streams and allow a retry later,
                // e.g. after a restart of the element
                for chain in chains {
                    teardown_chain(obj.upcast_ref::<gst::Bin>(), chain);
                }
            }
        }
    }

    // Runs with the state mutex held, must not lock it again
    fn announce(
        &self,
        session: &send::SendSession,
        settings: &Settings,
    ) -> Result<String, anyhow::Error> {
        let obj = self.obj();

        let sdp = session.sdp.to_sdp_string();
        if let Some(location) = settings.location.as_deref() {
            sdp::save_location(location, &sdp)?;
            gst::info!(
                CAT,
                obj = &obj,
                "Wrote SDP of session {} ({}) to {location}",
                session.sess_id,
                session.name
            );
        }

        Ok(sdp)
    }
}

impl BinImpl for SdpSink2 {}

impl ChildProxyImpl for SdpSink2 {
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
