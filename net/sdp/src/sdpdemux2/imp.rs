// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
#![allow(unused_doc_comments)]

/**
 * SECTION:element-sdpdemux2
 * @see_also: sdpsrc2, sapsrc, sapsink
 *
 * `sdpdemux2` is a demuxer that receives an SDP session description on its
 * always sink pad `sink` (`application/sdp`) and sets up an RTP receiver
 * pipeline for every receivable media line. It can be combined with RTP
 * depayloaders to receive RTP sessions whose description arrives as stream
 * data, without any out-of-band configuration.
 *
 * The SDP is buffered on the sink pad and the session is started when
 * EOS is received on that pad, so the usual way to feed the element is
 * `filesrc location=session.sdp ! sdpdemux2` or an `appsrc` that pushes one
 * buffer and then EOS.
 *
 * The receivable medias are exposed as sometimes source pads named
 * `stream_%u`, where `%u` is the index of the media line in the SDP, with
 * `application/x-rtp` caps derived from the media line. They appear once RTP
 * data flows, so applications have to connect to the `pad-added` signal. The
 * stream ID of each pad is derived from the SDP origin and the media line.
 *
 * The internal `rtprecv` and `rtpsend` elements and the per-stream UDP
 * elements (`udpsrc2-rtp-<id>`, `udpsrc2-rtcp-<id>`, `udpsink2-rtcp-<id>`)
 * are added to the bin with stable names, depending on the RTCP mode, and can
 * be retrieved with gst_bin_get_by_name() or the #GstChildProxy interface.
 *
 * If the SDP describes an RTSP session, i.e. the session or every media has
 * an `a=control` attribute with a full `rtsp://` URL, and
 * #GstSdpDemux2:redirect is true (the default) then a `redirect` element
 * message with the session as `rtsp-sdp://` URI in its `new-location` field
 * is posted and an error is posted. With #GstSdpDemux2:redirect false the
 * session is instead received by an internal `rtspsrc2` (or `rtspsrc`)
 * element holding the SDP as its `location`, whose media streams appear
 * as `stream_%u` pads like the ones of UDP medias.
 *
 * By default RTCP is sent and received. With #GstSdpDemux2:rtcp-mode set to
 * `recvonly` or `sendrecv`, RTCP is received on the port from the SDP, or on
 * RTP port + 1 if the SDP has no `a=rtcp` attribute. An RTCP BYE or a
 * source timeout sends EOS on the corresponding pad, but the pad is kept and
 * re-targeted if the stream restarts with a new source. With `sendonly` or
 * `sendrecv` RTCP is also sent, to the `a=rtcp` destination or the RTP
 * destination on the session RTCP port, without requiring any RTCP
 * reception.
 *
 * #GstSdpDemux2:latency sets the jitter buffer latency. #GstSdpDemux2:timeout
 * makes the element post an error once when a session does not start to
 * deliver RTP data within the given time. The timeout is cleared as soon as
 * data arrives.
 * #GstSdpDemux2:media only keeps medias whose m= line media name matches, e.g.
 * `audio`. Multicast reception can be restricted to the interfaces listed in
 * #GstSdpDemux2:multicast-iface, and by default multicast loopback is
 * disabled, so local senders on the same host do not receive the RTCP sent
 * by this element: set #GstSdpDemux2:multicast-loopback to true for local
 * testing. With #GstSdpDemux2:debug the SDP is logged at the info
 * level.
 *
 * ## Examples
 * |[
 * gst-launch-1.0 -v filesrc location=session.sdp ! sdpdemux2 ! rtpopusdepay2 ! opusdec ! autoaudiosink
 * ]| A pipeline to receive the Opus media of a session described by
 * `session.sdp`, e.g. written by `sdpsink2`.
 *
 * Since: plugins-rs-0.16.0
 */
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use std::sync::{LazyLock, Mutex};

use crate::common::recv::{self, Receiver, RecvConfig};
use crate::common::sdp::{self, RtspSource};
use crate::common::{REQUIRED_RECV_ELEMENTS, RtcpMode, ensure_required_elements};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "sdpdemux2",
        gst::DebugColorFlags::empty(),
        Some("SDP Demux"),
    )
});

// RTP jitterbuffer latency in ms
const DEFAULT_LATENCY: u32 = 200;

// Nanoseconds without any received UDP data before posting an error
const DEFAULT_TIMEOUT: u64 = 10_000_000_000;

#[derive(Clone, Debug)]
struct Settings {
    debug: bool,
    timeout: u64,
    latency: u32,
    redirect: bool,
    rtcp_mode: RtcpMode,
    media: Option<String>,
    multicast_iface: Option<String>,
    multicast_loopback: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            debug: false,
            timeout: DEFAULT_TIMEOUT,
            latency: DEFAULT_LATENCY,
            redirect: true,
            rtcp_mode: RtcpMode::SendReceive,
            media: None,
            multicast_iface: None,
            multicast_loopback: false,
        }
    }
}

impl Settings {
    fn recv_config(&self) -> RecvConfig {
        RecvConfig {
            cat: &CAT,
            pad_prefix: "stream",
            rtp_id_prefix: "sdpdemux2-",
            latency: self.latency,
            multicast_iface: self.multicast_iface.clone(),
            multicast_loopback: self.multicast_loopback,
            rtcp_mode: self.rtcp_mode,
            timeout: self.timeout,
            teardown_new_rtpsend: true,
        }
    }
}

#[derive(Default)]
struct State {
    pipeline: Receiver<SdpDemux2>,
    // Internal RTSP source of an RTSP SDP with redirect disabled
    rtsp_source: Option<RtspSource>,
    // Buffered application/sdp data until EOS
    sdp_buffers: Vec<gst::Buffer>,
    // Set from READY->PAUSED until PAUSED->READY
    running: bool,
    // Set once the SDP was consumed and a session was built
    started: bool,
    // Only the first GstUDPSrcTimeout message posts an error
    ignore_timeout: bool,
}

#[derive(Default)]
pub struct SdpDemux2 {
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for SdpDemux2 {
    const NAME: &'static str = "GstSdpDemux2";
    type Type = super::SdpDemux2;
    type ParentType = gst::Bin;
    type Interfaces = (gst::ChildProxy,);
}

impl ObjectImpl for SdpDemux2 {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecBoolean::builder("debug")
                    .nick("Debug")
                    .blurb("Log the received SDP")
                    .default_value(false)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt64::builder("timeout")
                    .nick("Timeout")
                    .blurb("Fail transport after this many nanoseconds without receiving UDP packets")
                    .default_value(DEFAULT_TIMEOUT)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("latency")
                    .nick("Latency")
                    .blurb("RTP jitterbuffer latency in ms")
                    .default_value(DEFAULT_LATENCY)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("redirect")
                    .nick("Redirect")
                    .blurb("Redirect to RTSP if the SDP has fully qualified rtsp:// control URLs, otherwise receive the session with an internal RTSP source")
                    .default_value(true)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("rtcp-mode", Settings::default().rtcp_mode)
                    .nick("RTCP Mode")
                    .blurb("Whether to send and/or receive RTCP")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("media")
                    .nick("Media")
                    .blurb("Only handle medias with this m= media name, e.g. audio")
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
            ]
        });

        PROPERTIES.as_ref()
    }

    fn constructed(&self) {
        self.parent_constructed();

        let obj = self.obj();
        obj.set_suppressed_flags(gst::ElementFlags::SINK | gst::ElementFlags::SOURCE);

        let templ = obj
            .pad_template("sink")
            .expect("Subclass did not provide a \"sink\" pad template");
        let sink_pad = gst::Pad::builder_from_template(&templ)
            .chain_function(|pad, parent, buffer| {
                SdpDemux2::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |imp| imp.sink_chain(pad, buffer),
                )
            })
            .event_function(|pad, parent, event| {
                SdpDemux2::catch_panic_pad_function(
                    parent,
                    || false,
                    |imp| imp.sink_event(pad, event),
                )
            })
            .build();
        obj.add_pad(&sink_pad).unwrap();
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "debug" => {
                self.settings.lock().unwrap().debug = value.get().expect("type checked upstream");
            }
            "timeout" => {
                self.settings.lock().unwrap().timeout = value.get().expect("type checked upstream");
            }
            "latency" => {
                self.settings.lock().unwrap().latency = value.get().expect("type checked upstream");
            }
            "redirect" => {
                self.settings.lock().unwrap().redirect =
                    value.get().expect("type checked upstream");
            }
            "rtcp-mode" => {
                self.settings.lock().unwrap().rtcp_mode =
                    value.get().expect("type checked upstream");
            }
            "media" => {
                let v = value.get::<Option<&str>>().expect("type checked upstream");
                self.settings.lock().unwrap().media =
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
            _ => unimplemented!(),
        };
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();
        match pspec.name() {
            "debug" => settings.debug.to_value(),
            "timeout" => settings.timeout.to_value(),
            "latency" => settings.latency.to_value(),
            "redirect" => settings.redirect.to_value(),
            "rtcp-mode" => settings.rtcp_mode.to_value(),
            "media" => settings.media.as_ref().to_value(),
            "multicast-iface" => settings.multicast_iface.as_ref().to_value(),
            "multicast-loopback" => settings.multicast_loopback.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for SdpDemux2 {}

impl ElementImpl for SdpDemux2 {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "SDP Demux",
                "Source/Network",
                "Turns an SDP session description into RTP source pads",
                "Sebastian Dröge <sebastian@centricular.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sdp_caps = gst::Caps::builder("application/sdp").build();
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &sdp_caps,
            )
            .unwrap();

            let caps = gst::Caps::new_empty_simple("application/x-rtp");
            let src_pad_template = gst::PadTemplate::new(
                "stream_%u",
                gst::PadDirection::Src,
                gst::PadPresence::Sometimes,
                &caps,
            )
            .unwrap();

            vec![sink_pad_template, src_pad_template]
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
                    gst::error!(CAT, obj = &self.obj(), "Failed to start SDP demuxer: {err}");
                    gst::element_error!(
                        self.obj(),
                        gst::CoreError::Failed,
                        ("Failed to start SDP demuxer: {err}")
                    );
                    return Err(gst::StateChangeError);
                }
                // The session is started by the sink pad data flow, not here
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

impl BinImpl for SdpDemux2 {
    fn handle_message(&self, message: gst::Message) {
        if message
            .structure()
            .is_some_and(|structure| structure.has_name("GstUDPSrcTimeout"))
        {
            let timeout = self.settings.lock().unwrap().timeout;
            let report = {
                let mut state = self.state.lock().unwrap();
                // Only act on the first timeout, the others are irrelevant
                let report = !state.ignore_timeout;
                state.ignore_timeout = true;
                report
            };
            if report {
                gst::element_error!(
                    self.obj(),
                    gst::ResourceError::Read,
                    (
                        "Could not receive any UDP packets for {:.4} seconds, maybe your \
                         firewall is blocking it.",
                        timeout as f64 / 1e9
                    )
                );
            }
            return;
        }

        self.parent_handle_message(message)
    }
}

impl ChildProxyImpl for SdpDemux2 {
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

impl SdpDemux2 {
    fn start(&self) -> Result<(), anyhow::Error> {
        let res = self.start_inner();
        if res.is_err() {
            self.stop();
        }
        res
    }

    fn start_inner(&self) -> Result<(), anyhow::Error> {
        let obj = self.obj();
        let cfg = self.settings.lock().unwrap().recv_config();

        let mut state = self.state.lock().unwrap();
        state.sdp_buffers.clear();
        state.running = true;
        state.started = false;
        state.ignore_timeout = false;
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
                recv::handle_rtp_src_pad_added::<SdpDemux2>(
                    obj.upcast_ref::<gst::Bin>(),
                    &session,
                    pad,
                    &cfg,
                );
            }
        ));
        drop(state);

        gst::debug!(CAT, obj = &obj, "Waiting for SDP on the sink pad");

        Ok(())
    }

    fn stop(&self) {
        let obj = self.obj();

        let (mut pipeline, rtsp_source) = {
            let mut state = self.state.lock().unwrap();
            state.running = false;
            state.started = false;
            state.sdp_buffers.clear();
            (
                std::mem::take(&mut state.pipeline),
                state.rtsp_source.take(),
            )
        };

        // Not under the state mutex: removing elements waits for the
        // streaming threads, which lock the state when a pad is added.
        pipeline.stop(obj.upcast_ref::<gst::Bin>());
        if let Some(source) = rtsp_source {
            sdp::stop_rtsp_source(obj.upcast_ref::<gst::Bin>(), source);
        }
    }

    fn sink_chain(
        &self,
        _pad: &gst::Pad,
        buffer: gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.lock().unwrap();
        gst::log!(
            CAT,
            obj = &self.obj(),
            "Buffering {} bytes of SDP",
            buffer.size()
        );
        state.sdp_buffers.push(buffer);
        Ok(gst::FlowSuccess::Ok)
    }

    fn sink_event(&self, _pad: &gst::Pad, event: gst::Event) -> bool {
        match event.view() {
            // All other events are swallowed: they carry no information for
            // an element that only reads one SDP
            gst::EventView::Eos(_) => self.handle_eos(),
            _ => true,
        }
    }

    // Starts the session from the buffered SDP.
    fn handle_eos(&self) -> bool {
        let obj = self.obj();
        let settings = self.settings.lock().unwrap().clone();
        let cfg = settings.recv_config();

        let bytes = {
            let mut state = self.state.lock().unwrap();
            if !state.running {
                gst::debug!(CAT, obj = &obj, "Ignoring EOS, the element is not running");
                return true;
            }
            if state.started {
                gst::warning!(
                    CAT,
                    obj = &obj,
                    "Ignoring further SDP after the session was started"
                );
                return true;
            }

            let size = state
                .sdp_buffers
                .iter()
                .map(|buffer| buffer.size())
                .sum::<usize>();
            if size == 0 {
                gst::element_error!(obj, gst::StreamError::TypeNotFound, ("Empty SDP message."));
                return false;
            }
            let mut bytes = Vec::with_capacity(size);
            for buffer in state.sdp_buffers.drain(..) {
                if let Ok(buffer) = buffer.map_readable() {
                    bytes.extend_from_slice(&buffer);
                }
            }
            bytes
        };

        let Ok(text) = std::str::from_utf8(&bytes) else {
            gst::element_error!(
                obj,
                gst::StreamError::TypeNotFound,
                ("Could not parse SDP message.")
            );
            return false;
        };

        let mut session = match sdp::parse_sdp(&CAT, obj.upcast_ref(), text) {
            Ok(session) => session,
            Err(err) => {
                gst::element_error!(obj, gst::StreamError::TypeNotFound, ("{err:#}"));
                return false;
            }
        };

        let (started, unstarted) = {
            let state = &mut *self.state.lock().unwrap();
            let running = state.running;
            let started = sdp::start_session(
                &CAT,
                obj.upcast_ref(),
                &mut state.pipeline,
                &cfg,
                &mut session,
                text,
                settings.debug,
                settings.redirect,
                settings.media.as_deref(),
                &|| running,
                &mut state.rtsp_source,
            );
            state.started = started;
            // A partially started RTSP source waits for its streaming
            // threads when torn down, take it out of the state to do that
            // after unlocking
            let unstarted = if started {
                None
            } else {
                state.rtsp_source.take()
            };
            (started, unstarted)
        };

        if let Some(source) = unstarted {
            sdp::stop_rtsp_source(obj.upcast_ref::<gst::Bin>(), source);
        }
        started
    }
}
