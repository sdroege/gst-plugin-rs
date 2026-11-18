// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
#![allow(unused_doc_comments)]

/**
 * SECTION:element-sapsink
 * @see_also: sapsrc, sapdeviceprovider
 *
 * `sapsink` is a network sink that sends RTP streams and announces them as a
 * session with the Session Announcement Protocol (SAP). It can be combined
 * with RTP payloaders to send multicast RTP sessions.
 *
 * `sapsink` is a bin with request sink pads named `sink_%u`, one per RTP
 * stream. The destination of a stream is configured with the `dest-ip` and
 * `dest-port` pad properties. `dest-port` is required. If `dest-ip` is unset,
 * the stream is sent to the default multicast group `239.1.2.1`. The first caps
 * on a pad define the media line of the session. The session is announced once
 * all pads have caps.
 *
 * The internal `rtpsend` and `rtprecv` elements and the per-stream UDP
 * elements (`udpsink2-rtp-<id>`, `udpsrc2-rtcp-<id>`, `udpsrc2-rtcp-mux-<id>`,
 * `udpsink2-rtcp-<id>`) are added to the bin with stable names, depending on
 * the RTCP mode and rtcp-mux, and can be retrieved with gst_bin_get_by_name()
 * or the #GstChildProxy interface.
 *
 * The session description is built from the #GstSapSink:session-name,
 * #GstSapSink:session-description, #GstSapSink:session-id and
 * #GstSapSink:session-version properties. The #GstSapSink:source-address
 * property is used as the SDP origin address and the SAP originating source.
 * If unset it is derived automatically: an address of one of the
 * #GstSapSink:multicast-iface interfaces, or the source address the routing
 * gives for the stream destinations.
 *
 * Announcements are sent every few minutes, with the first one as soon as
 * all pads have caps after the element reaches PAUSED, to the SAP groups
 * selected by #GstSapSink:sap-addresses. If unset, the SAP multicast group
 * matching the scope of the stream destination addresses is used (RFC 2365
 * for IPv4, RFC 3513 for IPv6). Announcements are sent on the multicast
 * interfaces or the interface owning the source address, not once per
 * interface. On shutdown the session is deleted with a few SAP deletion
 * announcements.
 *
 * All streams of a session have to use the same address family, as the
 * session has a single origin address.
 *
 * By default RTCP is not used. With #GstSapSink:rtcp-mode set to `sendonly`
 * or `sendrecv`, RTCP is sent to the RTP destination port + 1, or to the
 * same port if #GstSapSink:rtcp-mux is set. The #GstSapSink:rtp-profile
 * property selects RTP/AVP or RTP/AVPF.
 *
 * By default multicast loopback is disabled, so local receivers on the same
 * host do not receive the streams and the sender does not receive its own
 * RTCP. Set #GstSapSink:multicast-loopback to true for local testing. SAP
 * announcements are always looped back locally so that multiple SAP
 * listeners on the same host can see each other.
 *
 * ## Examples
 * |[
 * gst-launch-1.0 -v audiotestsrc is-live=true ! opusenc ! rtpopuspay2 pt=96 ! sapsink multicast-loopback=true sink_0::dest-port=5004
 * ]| A pipeline to send an Opus stream to the default multicast group and announce it.
 *
 * Since: plugins-rs-0.16.0
 */
use gio::prelude::*;
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use anyhow::bail;

use crate::common::send::{self, MaybeAnnounce, SendConfig, Sender};
use crate::common::sendpad::SinkPad;
use crate::common::{
    self, RtpProfile, ensure_required_elements, make_queue, remove_element, teardown_chain,
};
use crate::listener::{
    GLOBAL_V4_MCAST_GROUP, GLOBAL_V6_MCAST_GROUP, LINK_LOCAL_V4_MCAST_GROUP, ListenerHandle,
    ORG_LOCAL_V4_MCAST_GROUP, SITE_LOCAL_V4_MCAST_GROUP, SessionId, parse_multicast_groups,
    scoped_v6_mcast_group,
};

use std::{
    net::IpAddr,
    sync::{LazyLock, Mutex},
};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new("sapsink", gst::DebugColorFlags::empty(), Some("SAP Sink"))
});

const DEFAULT_SESSION_NAME: &str = "GStreamer SAP session";

// Factories needed while running, checked up front in change_state() so
// that instantiating elements later can not fail
const REQUIRED_ELEMENTS: &[&str] = &[
    "queue",
    "clocksync",
    "funnel",
    "udpsrc2",
    "udpsink2",
    "rtprecv",
    "rtpsend",
];

#[derive(Clone, Debug)]
struct Settings {
    // 0 generates a random session ID
    session_id: u64,
    session_name: String,
    session_description: Option<String>,
    session_version: u64,
    compress: bool,
    sap_addresses: Option<String>,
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
            rtp_id_prefix: "sapsink-",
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
            compress: false,
            sap_addresses: None,
            source_address: None,
            multicast_iface: None,
            multicast_loopback: false,
            rtcp_mode: common::RtcpMode::default(),
            rtcp_mux: false,
            rtp_profile: RtpProfile::default(),
        }
    }
}

#[derive(Default)]
struct State {
    listener: Option<ListenerHandle>,
    session_id: Option<SessionId>,
    pipeline: Sender,
}

// What a successful SAP announcement returns to be stored in the state
struct Registered {
    session_id: SessionId,
    listener: ListenerHandle,
}

#[derive(Default)]
pub struct SapSink {
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for SapSink {
    const NAME: &'static str = "GstSapSink";
    type Type = super::SapSink;
    type ParentType = gst::Bin;
    type Interfaces = (gst::ChildProxy,);
}

impl ObjectImpl for SapSink {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecUInt64::builder("session-id")
                    .nick("Session ID")
                    .blurb("Session ID of the announced session, i.e. the session ID of the SDP o= line. 0 generates a random one")
                    .default_value(0)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("session-name")
                    .nick("Session Name")
                    .blurb("Name of the announced session")
                    .default_value(DEFAULT_SESSION_NAME)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("session-description")
                    .nick("Session Description")
                    .blurb("Description of the announced session")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt64::builder("session-version")
                    .nick("Session Version")
                    .blurb("Session version of the announced session, i.e. the session version of the SDP o= line")
                    .default_value(0)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("compress")
                    .nick("Compress")
                    .blurb("Whether to compress the SAP announcements with zlib")
                    .default_value(false)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("sap-addresses")
                    .nick("SAP Addresses")
                    .blurb(
                        "Comma-separated list of multicast group addresses to announce the session on. If unset, the SAP multicast group matching the scope of the stream destination addresses is used",
                    )
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("source-address")
                    .nick("Source Address")
                    .blurb("Source address of the session, used as the SDP origin address and the SAP originating source. If unset, it is derived from the multicast interfaces or the routing to the stream destinations")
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
                    .blurb("Profile of the announced RTP session")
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
            "compress" => {
                self.settings.lock().unwrap().compress =
                    value.get().expect("type checked upstream");
            }
            "sap-addresses" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().sap_addresses =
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
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "session-id" => settings.session_id.to_value(),
            "session-name" => settings.session_name.as_str().to_value(),
            "session-description" => settings.session_description.as_ref().to_value(),
            "session-version" => settings.session_version.to_value(),
            "compress" => settings.compress.to_value(),
            "sap-addresses" => settings.sap_addresses.as_ref().to_value(),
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

impl GstObjectImpl for SapSink {}

impl ElementImpl for SapSink {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "SAP Sink",
                "Sink/Network",
                "Session Announcement Protocol sink",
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

    // A pad only gets its queue here, the sending chain is built once all
    // pads have caps, see maybe_announce().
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
                SapSink::catch_panic_pad_function(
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
                 torn down but the announced session is not updated",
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
                ensure_required_elements(self.obj().upcast_ref::<gst::Bin>(), REQUIRED_ELEMENTS)?;
            }
            gst::StateChange::ReadyToPaused => {
                if let Err(err) = self.start() {
                    gst::error!(
                        CAT,
                        obj = &self.obj(),
                        "Failed starting to announce SAP session: {err}"
                    );
                    gst::element_error!(
                        self.obj(),
                        gst::CoreError::Failed,
                        ("Failed starting to announce SAP session: {err}")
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

impl SapSink {
    fn start(&self) -> Result<(), anyhow::Error> {
        let cfg = self.settings.lock().unwrap().send_config();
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
        gst::debug!(CAT, obj = &obj, "Stopping SAP session announcement");

        // Take blocking operations out of the state: no element or pad
        // operations and no listener drop under the state mutex.
        let (listener, chains, elements) = {
            let mut state = self.state.lock().unwrap();
            state.session_id = None;
            let (chains, elements) = state.pipeline.take_running();
            (state.listener.take(), chains, elements)
        };

        // Reset per-stream pad state so the element can be restarted later
        for pad in send::sink_pads(obj.upcast_ref()) {
            pad.reset();
        }

        // Dropping the handle unregisters the session if needed, which can
        // join the listener thread.
        if listener.is_some() {
            gst::info!(CAT, obj = &obj, "Stopped announcing SAP session");
        }
        drop(listener);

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

    /// Announces the session once started and every pad has caps. The first
    /// caller that sees all pads with caps does the announcement.
    fn maybe_announce(&self) {
        let obj = self.obj();
        let settings = self.settings.lock().unwrap().clone();
        let cfg = settings.send_config();

        let res = {
            let mut state = self.state.lock().unwrap();
            state
                .pipeline
                .maybe_announce(obj.upcast_ref(), &cfg, |session| {
                    self.announce(session, &settings)
                })
        };

        match res {
            MaybeAnnounce::Skipped => (),
            MaybeAnnounce::Announced(registered) => {
                let mut state = self.state.lock().unwrap();
                state.session_id = Some(registered.session_id);
                state.listener = Some(registered.listener);
            }
            MaybeAnnounce::Failed(err, chains) => {
                gst::element_error!(
                    &obj,
                    gst::CoreError::Failed,
                    ("Failed to announce SAP session: {err}")
                );

                // Tear down partially built streams and allow a retry later,
                // e.g. after a restart of the element
                for chain in chains {
                    teardown_chain(obj.upcast_ref::<gst::Bin>(), chain);
                }
            }
        }
    }

    fn announce(
        &self,
        session: &send::SendSession,
        settings: &Settings,
    ) -> Result<Registered, anyhow::Error> {
        let obj = self.obj();

        let groups = match settings.sap_addresses.as_deref() {
            Some(addresses) => {
                let groups = parse_multicast_groups(addresses);
                if groups.is_empty() {
                    bail!("No valid multicast group address in sap-addresses '{addresses}'");
                }
                groups
            }
            None => sap_groups_for_dests(&session.dests),
        };

        // Announce on the interfaces the media is sent on instead of once per
        // interface: the configured ones, or the one owning the source address
        let ifaddrs = getifaddrs::getifaddrs()
            .ok()
            .map(|ifaddrs| ifaddrs.collect::<getifaddrs::Interfaces>());
        let interfaces = settings
            .multicast_iface
            .as_deref()
            .map(|ifaces| {
                ifaces
                    .split(',')
                    .map(str::trim)
                    .filter(|iface| !iface.is_empty())
                    .map(|iface| {
                        // Resolve friendly names on Windows to the names used
                        // by the listener
                        ifaddrs
                            .as_ref()
                            .and_then(|ifaddrs| send::interface_name(ifaddrs, iface))
                            .unwrap_or_else(|| iface.to_string())
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|interfaces| !interfaces.is_empty())
            .or_else(|| {
                let ifaddrs = ifaddrs.as_ref()?;
                send::interface_name_for_address(ifaddrs, session.source_addr)
                    .map(|name| vec![name])
            });

        let mut listener = ListenerHandle::acquire()?;
        let session_id = listener.register_session(
            &session.sdp,
            session.source_addr,
            &groups,
            interfaces.as_deref(),
            settings.compress,
        )?;

        let interfaces = interfaces
            .as_ref()
            .map(|interfaces| interfaces.join(","))
            .unwrap_or_else(|| "all interfaces".to_string());
        gst::info!(
            CAT,
            obj = &obj,
            "Announcing SAP session {} ({}) from {} to {} via {interfaces}",
            session.sess_id,
            session.name,
            session.source_addr,
            groups
                .iter()
                .map(|group| group.to_string())
                .collect::<Vec<_>>()
                .join(","),
        );

        Ok(Registered {
            session_id,
            listener,
        })
    }
}

impl BinImpl for SapSink {}

impl ChildProxyImpl for SapSink {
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

/// The SAP multicast group matching the scope of a media destination:
/// link-local IPv4 groups use the link-local SAP group, 239.192.0.0/14 the
/// organization-scoped one, the rest of 239.0.0.0/8 the site-local one
/// (RFC 2365 §3). IPv6 destinations use the group of their scope
/// (RFC 3513 §2.4). Everything else, including unicast, announces globally.
fn sap_group_for_dest(dest: IpAddr) -> IpAddr {
    match dest {
        IpAddr::V4(dest) => {
            let o = dest.octets();
            if o[0] == 224 && o[1] == 0 && o[2] == 0 {
                LINK_LOCAL_V4_MCAST_GROUP
            } else if o[0] == 239 {
                if (192..=195).contains(&o[1]) {
                    ORG_LOCAL_V4_MCAST_GROUP
                } else {
                    SITE_LOCAL_V4_MCAST_GROUP
                }
            } else {
                GLOBAL_V4_MCAST_GROUP
            }
        }
        IpAddr::V6(dest) => {
            let octets = dest.octets();
            // Multicast addresses carry the scope in the low nibble of the
            // second octet
            if octets[0] == 0xff {
                scoped_v6_mcast_group(octets[1] & 0x0f).unwrap_or(GLOBAL_V6_MCAST_GROUP)
            } else {
                GLOBAL_V6_MCAST_GROUP
            }
        }
    }
}

/// The SAP multicast groups for all stream destinations, deduplicated
fn sap_groups_for_dests(dests: &[IpAddr]) -> Vec<IpAddr> {
    let mut groups = dests
        .iter()
        .copied()
        .map(sap_group_for_dest)
        .collect::<Vec<_>>();
    groups.sort();
    groups.dedup();
    groups
}
