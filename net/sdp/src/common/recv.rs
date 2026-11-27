// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! RTP reception pipeline built from an SDP session: udpsrc2 / queue ->
//! rtprecv per media line, with a single ghost pad per session exposing the
//! RTP sources. Shared between all elements that receive such a session.

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use anyhow::Context;

use sdp_types::Direction;

use std::{
    collections::HashMap,
    marker::PhantomData,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
};

use crate::common::{
    RtcpMode, SinkSocket, SrcSocket, make_queue, make_udpsink2, make_udpsrc2, next_rtp_id,
    remove_element, set_pt_map, teardown_chain, used_socket,
};

/// Everything the pipeline needs to know about the element, snapshotted in
/// start() so the pipeline never reads element property storage.
#[derive(Clone)]
pub(crate) struct RecvConfig {
    pub cat: &'static gst::DebugCategory,
    // Prefix of the exposed source pads and their template
    pub pad_prefix: &'static str,
    // Prefix of the rtp-id, unique per element type
    pub rtp_id_prefix: &'static str,
    pub latency: u32,
    pub multicast_iface: Option<String>,
    pub multicast_loopback: bool,
    pub rtcp_mode: RtcpMode,
    // udpsrc2 receive timeout in ns, 0 disables it
    pub timeout: u64,
}

/// Outcome of `Receiver::build_session()`.
pub(crate) enum Built {
    Session,
    // The session has no receivable media and was not stored
    NoReceivableMedia,
    // The element was stopped while the session was built, nothing was
    // inserted
    Stopped,
}

/// State of a single media stream of a session
#[derive(Default)]
struct Stream {
    // udpsrc2 / queue / udpsink2 elements, in link order
    elements: Vec<gst::Element>,
    // RTP udpsrc2, its receive timeout is cleared when the stream is up
    rtp_src: Option<gst::Element>,
    // rtprecv / rtpsend and their pads requested for this stream
    request_pads: Vec<(gst::Element, gst::Pad)>,
    // Caps of the media line from the SDP, stored on the ghost pad
    caps: Option<gst::Caps>,
    // Single src pad of the media line, re-targeted when the RTP source changes
    ghost: Option<gst::GhostPad>,
    // Payload type and SSRC of the current rtp_src target pad
    target: Option<(u32, u32)>,
}

/// State of a single active session, shared with the ghost pads of its
/// streams. The mutex is taken from the streaming threads and must stay the
/// leaf of the locking order: never take the element state mutex while
/// holding it.
pub(crate) struct ActiveSession {
    sdp: sdp_types_gst::Session,
    // Common prefix of the stream IDs of all pads, derived from the SDP
    stream_id_base: String,
    // Group ID shared by all pads of the session, created on first use
    group_id: Option<gst::GroupId>,
    // Whether no-more-pads was emitted for this session
    no_more_pads: bool,
    // Streams by rtp_sink_N / rtcp_sink_N / rtcp_src_N stream id
    streams: HashMap<u32, Stream>,
    // Session ended: EOS was sent on all pads, which are kept until teardown
    ended: bool,
    // Aggregates the flow returns of all ghost pads
    flow_combiner: gst_base::UniqueFlowCombiner,
}

impl ActiveSession {
    pub(crate) fn stream_count(&self) -> usize {
        self.streams.len()
    }

    // Updates the flow of a ghost pad, ignoring not-linked errors until all
    // pads were added: downstream might only link the pads it is interested in.
    fn update_pad_flow(
        &mut self,
        pad: &gst::ProxyPad,
        ret: Result<gst::FlowSuccess, gst::FlowError>,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let ret = self.flow_combiner.update_pad_flow(pad, ret);

        if let Err(gst::FlowError::NotLinked) = ret
            && !self.no_more_pads
        {
            return Ok(gst::FlowSuccess::Ok);
        }

        ret
    }
}

/// A session shared between the element and the streaming context, behind
/// a mutex of its own, see the session slot of `Receiver`.
pub(crate) type SessionHandle = Arc<Mutex<ActiveSession>>;

/// The RTP receiving part of an element: the rtprecv element with one stream
/// per media line of the current session and the ghost pads exposing them.
///
/// Owned by the element state, `E` is the element implementation for panic
/// handling in the ghost pad functions. All methods take the element instead
/// of reading element state themselves. The caller decides which of its locks
/// to hold around a call, see the method docs for the constraints.
///
/// `start()` and `stop()` cover a run of the element from its state change
/// handler, `build_session()` and the teardowns cover the current session
/// and run on the thread that handles the SDP during the run.
pub(crate) struct Receiver<E: ElementImpl> {
    // Configuration snapshot of the current run, refreshed on every start
    config: Option<RecvConfig>,
    rtp_id: Option<String>,
    rtprecv: Option<gst::Element>,
    rtpsend: Option<gst::Element>,
    // Slot of the current session, its mutex only held for the pointer
    // copy and always taken before the session mutex. The streaming
    // context (pad-added handler, ghost pad functions, SSRC signal
    // handlers) locks the session under the pad stream locks and must
    // never lock the element state mutex, so it looks the session up
    // here. Teardown takes the session out and drains it through its own
    // handle while lookups get None, until build_session() stores the
    // session of the next SDP.
    session: Arc<Mutex<Option<SessionHandle>>>,
    _imp: PhantomData<fn() -> E>,
}

impl<E: ElementImpl> Default for Receiver<E> {
    fn default() -> Self {
        Self {
            config: None,
            rtp_id: None,
            rtprecv: None,
            rtpsend: None,
            session: Default::default(),
            _imp: PhantomData,
        }
    }
}

impl<E: ElementImpl> Receiver<E> {
    /// Per-run setup from the element's state change handler, before any
    /// session exists: adds and syncs rtprecv, stores the configuration
    /// for the run and connects the handler exposing the stream pads.
    ///
    /// The state sync is done here, not in build_session(). The bin's state
    /// propagation already ran when rtprecv was added, and build_session()
    /// runs on other threads and would race the next state change.
    pub fn start(&mut self, obj: &gst::Bin, cfg: &RecvConfig) {
        let rtp_id = next_rtp_id(cfg.rtp_id_prefix);
        let rtprecv = gst::ElementFactory::make("rtprecv")
            .name("rtprecv")
            .property("rtp-id", &rtp_id)
            .property("latency", cfg.latency)
            .build()
            .unwrap();
        obj.add(&rtprecv).unwrap();
        rtprecv.sync_state_with_parent().unwrap();

        // Pads are only added once data flows, i.e. after the elements of a
        // session were started. The handler must not lock the element state
        // mutex, so the session has a mutex of its own.
        let cfg = cfg.clone();
        self.config = Some(cfg.clone());
        let obj = obj.downgrade();
        let session = Arc::clone(&self.session);
        rtprecv.connect_pad_added(move |_rtprecv, pad| {
            if parse_rtp_src_pad_name(pad.name().as_str()).is_none() {
                return;
            }
            let Some(obj) = obj.upgrade() else {
                return;
            };
            let Some(session) = session.lock().unwrap().clone() else {
                return;
            };
            handle_rtp_src_pad_added::<E>(&obj, &session, pad, &cfg);
        });

        self.rtp_id = Some(rtp_id);
        self.rtprecv = Some(rtprecv);
    }

    /// Detaches the current session from the pipeline without tearing it
    /// down, for teardown_session() with the returned handle.
    pub fn take_session(&mut self) -> Option<SessionHandle> {
        self.session.lock().unwrap().take()
    }

    pub(crate) fn current_session(&self) -> Option<SessionHandle> {
        self.session.lock().unwrap().clone()
    }

    pub fn session_ended(&self) -> bool {
        self.current_session()
            .is_some_and(|session| session.lock().unwrap().ended)
    }

    pub fn session_sdp(&self) -> Option<sdp_types_gst::Session> {
        self.current_session()
            .map(|session| session.lock().unwrap().sdp.clone())
    }

    pub fn stream_count(&self) -> usize {
        self.current_session()
            .map(|session| session.lock().unwrap().stream_count())
            .unwrap_or(0)
    }

    /// Builds the streams of a new session and inserts it, returning what
    /// happened: nothing is inserted when the element is not `running()`,
    /// which is checked before the session becomes visible.
    ///
    /// The session is inserted before any element is synced to the parent
    /// state, so the pad-added handler finds it when data starts flowing.
    /// Must be called with locks that exclude stop() until the caller stored
    /// the result, or the inserted session would leak past the stop.
    pub fn build_session(
        &mut self,
        obj: &gst::Bin,
        sdp: &sdp_types_gst::Session,
        running: &dyn Fn() -> bool,
    ) -> Result<Built, anyhow::Error> {
        // Owned copy so that the self borrow ends before the teardowns
        let cfg = self.config.clone().context("pipeline not started")?;
        // Owned copy so the SSRC handlers can hold a weak reference
        let obj = obj.upcast_ref::<gst::Bin>().clone();
        let rtprecv = self.rtprecv.clone().context("rtprecv not set up")?;
        let rtp_id = self.rtp_id.clone().expect("rtp-id set with rtprecv");
        let rtpsend_existed = self.rtpsend.is_some();

        let sess_id = &sdp.origin().sess_id;
        let mut session = ActiveSession {
            sdp: sdp.clone(),
            stream_id_base: sdp_stream_id_base(sdp.origin()),
            group_id: None,
            no_more_pads: false,
            streams: Default::default(),
            ended: false,
            flow_combiner: Default::default(),
        };

        // Elements of every stream, synced after the session is inserted into
        // the pipeline
        let mut activate = Vec::new();

        // TODO: support BUNDLE groups (RFC 8843), the tagged medias share one
        // transport instead of every media getting its own sockets
        for (mline, media) in sdp.media().iter().enumerate() {
            match build_stream(
                &obj,
                &rtprecv,
                &rtp_id,
                &cfg,
                sdp,
                media,
                mline,
                &mut self.rtpsend,
            ) {
                Ok(Some((stream_id, stream))) => {
                    activate.push((stream_id, stream.elements.clone()));
                    session.streams.insert(stream_id, stream);
                }
                Ok(None) => (),
                Err(err) => {
                    gst::error!(
                        cfg.cat,
                        obj = &obj,
                        "Failed to handle media {mline} of session {sess_id}: {err:#}"
                    );
                }
            }
        }

        // An rtpsend created for one of the medias is kept for the next
        // session, unless the element was stopped in the meantime: then
        // nothing would ever tear it down again.
        let discard_rtpsend = |pipeline: &mut Self| {
            if !rtpsend_existed && let Some(rtpsend) = pipeline.rtpsend.take() {
                remove_element(&obj, &rtpsend);
            }
        };

        if session.streams.is_empty() {
            // Storing a session without streams would block the element
            // forever, so leave it free for another session instead.
            gst::warning!(
                cfg.cat,
                obj = &obj,
                "Session {sess_id} has no receivable media"
            );

            if !running() {
                discard_rtpsend(self);
            }

            obj.no_more_pads();
            return Ok(Built::NoReceivableMedia);
        }

        // A stopped element must not get a session: nothing would ever tear
        // it down.
        if !running() {
            for (_stream_id, mut stream) in session.streams {
                teardown_stream(&obj, &mut stream);
            }
            discard_rtpsend(self);
            return Ok(Built::Stopped);
        }

        let session = Arc::new(Mutex::new(session));
        *self.session.lock().unwrap() = Some(Arc::clone(&session));

        // Sync only now that everything is linked, in reverse order so that
        // sources with running tasks start last and do not error out.
        for (stream_id, elements) in activate {
            // Watch the rtprecv session for ended SSRCs. The handlers are
            // removed when the stream is torn down.
            let rtp_session = rtprecv.emit_by_name::<glib::Object>("get-session", &[&stream_id]);
            let session = Arc::clone(&session);
            let cfg = cfg.clone();
            for signal in ["bye-ssrc", "timeout-ssrc"] {
                let session = Arc::clone(&session);
                let cfg = cfg.clone();
                rtp_session.connect_closure(
                    signal,
                    false,
                    glib::closure!(
                        #[weak]
                        obj,
                        move |_session: &glib::Object, ssrc: u32| {
                            handle_ssrc_ended(&obj, &session, stream_id, ssrc, &cfg);
                        }
                    ),
                );
            }

            for element in elements.iter().rev() {
                element.sync_state_with_parent().unwrap();
            }
        }

        // Bring rtpsend to the parent state once its downstream elements are
        // synced.
        if let Some(rtpsend) = self.rtpsend.as_ref() {
            rtpsend.sync_state_with_parent().unwrap();
        }

        Ok(Built::Session)
    }

    /// Tears down the current session and removes the rtpsend and rtprecv
    /// elements. Must be called without locks that the streaming threads
    /// need: removing elements waits for them.
    pub fn stop(&mut self, obj: &gst::Bin) {
        let session = self.session.lock().unwrap().take();
        if let Some(session) = session {
            teardown_session(obj, &session, false);
        }
        self.config = None;

        for element in [self.rtpsend.take(), self.rtprecv.take()]
            .into_iter()
            .flatten()
        {
            remove_element(obj, &element);
        }

        self.rtp_id = None;
    }
}

/// Sets up a single media line of a session and returns its stream and
/// stream id.
#[allow(clippy::too_many_arguments)]
fn build_stream(
    obj: &gst::Bin,
    rtprecv: &gst::Element,
    rtp_id: &str,
    cfg: &RecvConfig,
    sdp: &sdp_types_gst::Session,
    media: &sdp_types_gst::Media,
    mline: usize,
    rtpsend: &mut Option<gst::Element>,
) -> Result<Option<(u32, Stream)>, anyhow::Error> {
    let sess_id = &sdp.origin().sess_id;

    let direction = sdp.rtp_direction_for_mline(mline);
    if matches!(direction, Direction::RecvOnly | Direction::Inactive) {
        gst::warning!(
            cfg.cat,
            obj = obj,
            "Media {mline} of session {sess_id} is {direction:?}, not receivable, skipping"
        );
        return Ok(None);
    }

    // A port of 0 means that the media stream is not available
    // (RFC 3261 §9.2)
    if media.port() == 0 {
        gst::warning!(
            cfg.cat,
            obj = obj,
            "Media {mline} of session {sess_id} has port 0, i.e. no media stream, skipping"
        );
        return Ok(None);
    }

    let dest = media
        .connection()
        .or(sdp.connection())
        .and_then(|connection| connection.try_address().ok())
        .map(|address| address.ip);
    let Some(dest) = dest else {
        gst::warning!(
            cfg.cat,
            obj = obj,
            "Media {mline} of session {sess_id} has no connection address, skipping"
        );
        return Ok(None);
    };

    let caps = sdp_types_gst::media_to_caps(media)
        .with_context(|| format!("Failed to convert caps of media {mline} of session {sess_id}"))?;

    // The unicast connection address names the expected data source,
    // relay or sink (RFC 8866 §5.7) and so need not be a local address,
    // receive on the wildcard address.
    // Multicast keeps the group address: udpsrc2 only uses it to join.
    let bind = if dest.is_multicast() {
        dest
    } else {
        match dest {
            IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        }
    };

    let mut stream = Stream {
        caps: Some(caps.clone()),
        ..Default::default()
    };

    // RFC 4570 source filter, applied to the UDP sources
    let source_filter = source_filter(cfg.cat, sdp, mline, dest);

    // Stream ids are the media line indexes of the session
    let stream_id = mline as u32;

    // On failure the partially built stream is torn down again, otherwise
    // its request pads are never released and requesting them again for a
    // later session would fail.
    let mut build = || -> Result<(), anyhow::Error> {
        // RTP reception: udpsrc2 -> queue -> rtprecv
        let rtp_sink_pad = rtprecv
            .request_pad_simple(&format!("rtp_sink_{stream_id}"))
            .expect("rtp_sink pad requested");
        stream.request_pads.push((rtprecv.clone(), rtp_sink_pad));

        set_pt_map(rtprecv, stream_id, &caps);

        let rtp_src = make_udpsrc2(
            &format!("udpsrc2-rtp-{stream_id}"),
            SrcSocket::Bind {
                address: bind,
                port: u32::from(media.port()),
                timeout: cfg.timeout,
            },
            Some(&caps),
            cfg.multicast_iface.as_deref(),
            source_filter.as_ref().map(|(f, e)| (f.as_str(), *e)),
        )?;
        obj.add(&rtp_src).unwrap();
        stream.elements.push(rtp_src.clone());
        stream.rtp_src = Some(rtp_src.clone());

        let queue_rtp = make_queue(&format!("queue-rtp-{stream_id}"));
        obj.add(&queue_rtp).unwrap();
        stream.elements.push(queue_rtp.clone());
        rtp_src.link(&queue_rtp).expect("rtp src linked to queue");
        queue_rtp
            .link_pads(Some("src"), rtprecv, Some(&format!("rtp_sink_{stream_id}")))
            .expect("queue linked to rtprecv");

        // RTCP is received on the port announced via a=rtcp for multicast
        // sessions, where it is the RTCP port of the whole session
        // (RFC 3550 §6), and on RTP port + 1 otherwise (RFC 3550 §11)
        let rtcp_rx_port = match media.rtcp() {
            Some(rtcp) if dest.is_multicast() => Some(rtcp.port),
            _ => media.port().checked_add(1),
        };
        // Send RTCP to the a=rtcp port if present, otherwise to the port
        // RTCP is received on (RFC 3605)
        let rtcp_tx_port = media.rtcp().map(|rtcp| rtcp.port).or(rtcp_rx_port);

        let rtcp_udpsrc = if cfg.rtcp_mode.receive() && !media.rtcp_mux() {
            let rtcp_rx_port = rtcp_rx_port.context("RTP port 65535 has no RTCP port")?;

            // RTCP reception: udpsrc2 -> rtprecv. With a=rtcp-mux RTCP is
            // demuxed from the RTP port by rtprecv itself (RFC 5761).
            let rtcp_sink_pad = rtprecv
                .request_pad_simple(&format!("rtcp_sink_{stream_id}"))
                .expect("rtcp_sink pad requested");
            stream.request_pads.push((rtprecv.clone(), rtcp_sink_pad));

            let rtcp_src = make_udpsrc2(
                &format!("udpsrc2-rtcp-{stream_id}"),
                SrcSocket::Bind {
                    address: bind,
                    port: u32::from(rtcp_rx_port),
                    // RTCP can legitimately stay silent, never time out
                    timeout: 0,
                },
                Some(&gst::Caps::new_empty_simple("application/x-rtcp")),
                cfg.multicast_iface.as_deref(),
                source_filter.as_ref().map(|(f, e)| (f.as_str(), *e)),
            )?;
            obj.add(&rtcp_src).unwrap();
            stream.elements.push(rtcp_src.clone());

            rtcp_src
                .link_pads(
                    Some("src"),
                    rtprecv,
                    Some(&format!("rtcp_sink_{stream_id}")),
                )
                .expect("rtcp src linked to rtprecv");

            Some(rtcp_src)
        } else {
            None
        };

        if cfg.rtcp_mode.send() {
            // RFC 4585 feedback is signalled per media via the transport
            // profile, rtpsend has a single profile for the whole element
            let avpf = sdp.media().iter().any(|media| media.proto().is_avpf());
            let rtpsend = get_or_create_rtpsend(obj, rtpsend, rtp_id, avpf);

            let rtcp_src_pad = rtpsend
                .request_pad_simple(&format!("rtcp_src_{stream_id}"))
                .expect("rtcp_src pad requested");
            stream.request_pads.push((rtpsend.clone(), rtcp_src_pad));

            set_pt_map(&rtpsend, stream_id, &caps);

            // RTCP destination as per RFC 3550 §3/§11, RFC 3605 and
            // RFC 5761
            let (rtcp_dest, rtcp_dest_port) = if media.rtcp_mux() {
                (dest, media.port())
            } else {
                // The a=rtcp address if given, otherwise the same
                // destination address as RTP: for multicast sessions RTCP
                // is sent to the same group so that all participants
                // receive it (RFC 3550 §6)
                let rtcp_dest = media
                    .rtcp()
                    .and_then(|rtcp| match rtcp.try_address() {
                        Some(Ok(address)) => Some(address.ip),
                        Some(Err(err)) => {
                            gst::warning!(
                                cfg.cat,
                                obj = obj,
                                "Ignoring invalid a=rtcp address of media {mline}: {err}"
                            );
                            None
                        }
                        None => None,
                    })
                    .unwrap_or(dest);
                let rtcp_dest_port = rtcp_tx_port.context("RTP port 65535 has no RTCP port")?;
                (rtcp_dest, rtcp_dest_port)
            };

            let shared_socket = if media.rtcp_mux() {
                Some(used_socket(&rtp_src)?)
            } else {
                rtcp_udpsrc.as_ref().map(used_socket).transpose()?
            };
            let rtcp_sock = match &shared_socket {
                Some(socket) => SinkSocket::Shared(socket),
                // Sending without receiving RTCP: bind to the session's RTCP
                // port so that RTCP leaves from where peers expect it
                None => SinkSocket::Bind {
                    bind_port: rtcp_dest_port,
                    auto_multicast: false,
                },
            };

            let rtcp_sink = make_udpsink2(
                &format!("udpsink2-rtcp-{stream_id}"),
                rtcp_dest,
                rtcp_dest_port,
                rtcp_sock,
                cfg.multicast_iface.as_deref(),
                cfg.multicast_loopback,
            )?;
            obj.add(&rtcp_sink).unwrap();
            stream.elements.push(rtcp_sink.clone());

            rtpsend
                .link_pads(
                    Some(&format!("rtcp_src_{stream_id}")),
                    &rtcp_sink,
                    Some("sink"),
                )
                .expect("rtcp_src linked to udpsink2");
        }

        Ok(())
    };
    if let Err(err) = build() {
        teardown_stream(obj, &mut stream);
        return Err(err);
    }

    Ok(Some((stream_id, stream)))
}

fn get_or_create_rtpsend(
    obj: &gst::Bin,
    rtpsend: &mut Option<gst::Element>,
    rtp_id: &str,
    avpf: bool,
) -> gst::Element {
    if let Some(rtpsend) = rtpsend.as_ref() {
        return rtpsend.clone();
    }

    let element = gst::ElementFactory::make("rtpsend")
        .name("rtpsend")
        .property("rtp-id", rtp_id)
        .property_from_str("rtp-profile", if avpf { "avpf" } else { "avp" })
        .build()
        .unwrap();
    obj.add(&element).unwrap();
    // READY initializes the runtime and shared state needed by the
    // rtcp_src pad requested by the caller. The parent state is synced
    // later with the stream elements.
    element.set_state(gst::State::Ready).unwrap();
    *rtpsend = Some(element.clone());

    element
}

/// Tears down the request pads and elements of a stream. Must be called
/// without the pipeline or element locks held.
fn teardown_stream(obj: &gst::Bin, stream: &mut Stream) {
    teardown_chain(
        obj,
        (
            std::mem::take(&mut stream.request_pads),
            std::mem::take(&mut stream.elements),
        ),
    );
}

/// Removes all state of the session: ghost pads (optionally after EOS),
/// requested pads and internal elements. The session must already have been
/// detached from the pipeline. Must be called without locks the streaming
/// threads need: they lock the session from the pad stream lock.
pub(crate) fn teardown_session(obj: &gst::Bin, session: &SessionHandle, eos: bool) {
    let streams = {
        let mut session = session.lock().unwrap();
        std::mem::take(&mut session.streams)
    };

    let mut ghosts = Vec::new();
    for (_stream_id, mut stream) in streams {
        if let Some(ghost) = stream.ghost.take() {
            if eos {
                let _ = ghost.push_event(gst::event::Eos::new());
            }
            let _ = obj.remove_pad(&ghost);
            obj.child_removed(&ghost, &ghost.name());
            ghosts.push(ghost);
        }

        teardown_stream(obj, &mut stream);
    }

    if !ghosts.is_empty() {
        let mut session = session.lock().unwrap();
        for ghost in ghosts {
            session.flow_combiner.remove_pad(&ghost);
        }
    }
}

/// The session was ended: send EOS on all its pads and mark it ended, but
/// keep them until the teardown. Must be called without the element state
/// mutex held: pushing events takes the pad stream lock.
pub(crate) fn end_session(session: &SessionHandle) {
    let ghosts = {
        let mut session = session.lock().unwrap();
        session.ended = true;
        session
            .streams
            .values()
            .filter_map(|stream| stream.ghost.clone())
            .collect::<Vec<_>>()
    };

    for ghost in ghosts {
        let _ = ghost.push_event(gst::event::Eos::new());
    }
}

/// SSRC ended via BYE or timeout: send EOS on the pad, but keep it so
/// that it can be re-targeted when the stream restarts. Pads are only
/// removed with the session on teardown.
fn handle_ssrc_ended(
    obj: &gst::Bin,
    session: &SessionHandle,
    stream_id: u32,
    ssrc: u32,
    cfg: &RecvConfig,
) {
    let ghost = {
        let session = session.lock().unwrap();

        let Some(stream) = session.streams.get(&stream_id) else {
            return;
        };

        // Only the current source is relevant, older ones were re-targeted away.
        if stream.target.map(|(_, target_ssrc)| target_ssrc) != Some(ssrc) {
            return;
        }
        stream.ghost.clone()
    };

    let Some(ghost) = ghost else {
        return;
    };

    gst::debug!(
        cfg.cat,
        obj = obj,
        "SSRC {ssrc:x} of stream {stream_id} ended, sending EOS on pad {}",
        ghost.name()
    );

    let _ = ghost.push_event(gst::event::Eos::new());
}

/// Adds a ghost pad for a new rtp_src_<stream>_<pt>_<ssrc> pad of
/// rtprecv, or re-targets the existing one to the new RTP source.
///
/// Called by the pad-added handler of start() only, without the element
/// state mutex held: the pad functions of the ghost pads lock the session,
/// and so does this.
fn handle_rtp_src_pad_added<E: ElementImpl>(
    obj: &gst::Bin,
    session: &SessionHandle,
    pad: &gst::Pad,
    cfg: &RecvConfig,
) {
    let Some((stream_id, pt, ssrc)) = parse_rtp_src_pad_name(pad.name().as_str()) else {
        return;
    };

    let (ghost, all_pads_added) = {
        let session_guard = &mut *session.lock().unwrap();

        let Some(stream) = session_guard.streams.get_mut(&stream_id) else {
            gst::debug!(
                cfg.cat,
                obj = obj,
                "Ignoring pad {} of unknown stream {stream_id}",
                pad.name()
            );
            return;
        };

        // rtprecv creates a source pad for whatever it receives, spurious
        // payload types that are not in the SDP are not exposed
        if !session_guard
            .sdp
            .media()
            .get(stream_id as usize)
            .is_some_and(|media| media.formats().iter().any(|&fmt| fmt as u32 == pt))
        {
            gst::debug!(
                cfg.cat,
                obj = obj,
                "Ignoring pad {} of stream {stream_id} with payload type {pt} not in the SDP",
                pad.name()
            );
            return;
        }

        // The stream is up: a receive timeout from now on would only fire
        // when the sender stops and then error out a working session
        if let Some(rtp_src) = &stream.rtp_src {
            rtp_src.set_property("timeout", 0u64);
        }

        if let Some(ghost) = &stream.ghost {
            // The RTP source changed: re-target the pad, keeping its sticky events.
            gst::debug!(
                cfg.cat,
                obj = obj,
                "Re-targeting ghost pad {} to {}",
                ghost.name(),
                pad.name()
            );
            match ghost.set_target(Some(pad)) {
                Ok(()) => stream.target = Some((pt, ssrc)),
                Err(err) => gst::error!(
                    cfg.cat,
                    obj = obj,
                    "Failed to re-target ghost pad {}: {err}",
                    ghost.name()
                ),
            }
            return;
        }

        let Some(caps) = stream.caps.clone() else {
            return;
        };

        let ghost_name = format!("{}_{stream_id}", cfg.pad_prefix);
        let stream_id_str = format!("{}/{}", session_guard.stream_id_base, stream_id);
        let group_id = *session_guard
            .group_id
            .get_or_insert_with(gst::GroupId::next);
        let event_stream_id = stream_id_str.clone();
        let event_caps = caps.clone();

        let templ = obj
            .pad_template(&format!("{}_%u", cfg.pad_prefix))
            .expect("Pad template is registered on the element");

        let chain_session = Arc::clone(session);
        let list_session = Arc::clone(session);

        let ghost = gst::GhostPad::builder_from_template_with_target(&templ, pad)
            .unwrap()
            .name(&ghost_name)
            .proxy_pad_chain_function(move |pad, parent, buffer| {
                let parent = parent.and_then(|p| p.parent());
                E::catch_panic_pad_function(
                    parent.as_ref(),
                    || Err(gst::FlowError::Error),
                    |_imp| {
                        let ret = gst::ProxyPad::chain_default(pad, parent.as_ref(), buffer);
                        chain_session.lock().unwrap().update_pad_flow(pad, ret)
                    },
                )
            })
            .proxy_pad_chain_list_function(move |pad, parent, bufferlist| {
                let parent = parent.and_then(|p| p.parent());
                E::catch_panic_pad_function(
                    parent.as_ref(),
                    || Err(gst::FlowError::Error),
                    |_imp| {
                        let ret =
                            gst::ProxyPad::chain_list_default(pad, parent.as_ref(), bufferlist);
                        list_session.lock().unwrap().update_pad_flow(pad, ret)
                    },
                )
            })
            .proxy_pad_event_function(move |pad, parent, mut event| {
                let parent = parent.and_then(|p| p.parent());
                if parent.is_none() {
                    return gst::Pad::event_default(pad, parent.as_ref(), event);
                }
                E::catch_panic_pad_function(
                    parent.as_ref(),
                    || false,
                    |_imp| {
                        // Replaces the stream-start and caps events of the RTP
                        // source, which are derived from the RTP headers, with
                        // the ones stored on the ghost pad.
                        match event.view() {
                            gst::EventView::StreamStart(stream_start) => {
                                event = gst::event::StreamStart::builder(&event_stream_id)
                                    .group_id(group_id)
                                    .seqnum(stream_start.seqnum())
                                    .build();
                            }
                            gst::EventView::Caps(caps_event) => {
                                event = gst::event::Caps::builder(&event_caps)
                                    .seqnum(caps_event.seqnum())
                                    .build();
                            }
                            _ => (),
                        }

                        gst::Pad::event_default(pad, parent.as_ref(), event)
                    },
                )
            })
            .build();
        if let Err(err) = ghost.set_active(true) {
            gst::error!(
                cfg.cat,
                obj = obj,
                "Failed to activate ghost pad {ghost_name}: {err}"
            );
            return;
        }

        // Store the stream-start and caps events, they replace the RTP source's.
        let seqnum = gst::Seqnum::next();
        let _ = ghost.store_sticky_event(
            &gst::event::StreamStart::builder(&stream_id_str)
                .group_id(group_id)
                .seqnum(seqnum)
                .build(),
        );
        let _ = ghost.store_sticky_event(&gst::event::Caps::builder(&caps).seqnum(seqnum).build());

        stream.ghost = Some(ghost.clone());
        stream.target = Some((pt, ssrc));
        let all_pads_added = !session_guard.no_more_pads
            && session_guard
                .streams
                .values()
                .all(|stream| stream.ghost.is_some());
        if all_pads_added {
            session_guard.no_more_pads = true;
        }
        session_guard.flow_combiner.add_pad(&ghost);
        (ghost, all_pads_added)
    };

    obj.add_pad(&ghost).expect("Pad names are unique");

    obj.child_added(&ghost, &ghost.name());

    // The session might have been torn down while the pad was added.
    let stale = {
        let mut session_guard = session.lock().unwrap();
        let stale = session_guard
            .streams
            .get(&stream_id)
            .is_none_or(|stream| stream.ghost.as_ref() != Some(&ghost));
        if stale {
            session_guard.flow_combiner.remove_pad(&ghost);
        }
        stale
    };
    if stale {
        let _ = obj.remove_pad(&ghost);
        obj.child_removed(&ghost, &ghost.name());
        return;
    }

    if all_pads_added {
        gst::info!(cfg.cat, obj = obj, "All pads of the session were added");
        obj.no_more_pads();
    }
}

/// Stream ID prefix derived from the SDP origin, sanitized to the
/// characters allowed in stream IDs.
fn sdp_stream_id_base(origin: &sdp_types::Origin) -> String {
    format!("{}-{}", origin.unicast_address, origin.sess_id)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The RFC 4570 `a=source-filter` attributes that apply to the media line
/// `mline` with the connection address `dest`, as the udpsrc2
/// `source-filter` property value and its exclusivity. Media-level filters
/// replace the session-level ones (RFC 4570 §3.1), malformed attributes
/// already failed the SDP parse.
fn source_filter(
    cat: &'static gst::DebugCategory,
    session: &sdp_types_gst::Session,
    mline: usize,
    dest: IpAddr,
) -> Option<(String, bool)> {
    let mut exclusive = None;
    let mut sources = vec![];

    for filter in session.effective_source_filters(mline)? {
        // Only Internet protocol filters are supported
        if filter.nettype != sdp_types::NetType::In {
            gst::warning!(
                cat,
                "Ignoring a=source-filter with unsupported network type {:?}",
                filter.nettype
            );
            continue;
        }

        // Only filters for the media's connection address, or for all
        // destinations via the "*" wildcard, apply to the media. An FQDN
        // destination can never be the connection address, it is skipped
        // silently like a different address.
        match &filter.destination {
            sdp_types::SourceFilterDestination::Wildcard => (),
            sdp_types::SourceFilterDestination::Address(
                sdp_types::SourceFilterAddress::IpAddr(address),
            ) if *address == dest => (),
            _ => continue,
        }

        let mode = filter.mode == sdp_types::SourceFilterMode::Excl;
        if exclusive.is_some_and(|prev| prev != mode) {
            gst::warning!(
                cat,
                "Ignoring source-filter with conflicting mode in '{filter}'"
            );
            continue;
        }
        exclusive = Some(mode);

        for source in &filter.sources {
            let sdp_types::SourceFilterAddress::IpAddr(address) = source else {
                gst::warning!(
                    cat,
                    "Ignoring source address '{source}' that is not an IP address"
                );
                continue;
            };
            let matches_family = match filter.addrtype {
                // The parser rejects the "*" address type with an IP
                // destination, so it never appears here
                sdp_types::SourceFilterAddrType::Any => true,
                sdp_types::SourceFilterAddrType::Ip4 => address.is_ipv4(),
                sdp_types::SourceFilterAddrType::Ip6 => address.is_ipv6(),
            };
            if !matches_family {
                gst::warning!(
                    cat,
                    "Ignoring source address '{address}' that does not match the address type \
                     of '{filter}'"
                );
                continue;
            }
            sources.push(*address);
        }
    }

    if sources.is_empty() {
        return None;
    }
    sources.sort();
    sources.dedup();
    Some((
        sources
            .iter()
            .map(|addr| addr.to_string())
            .collect::<Vec<_>>()
            .join(","),
        exclusive.expect("a filter mode was set with the first source"),
    ))
}

/// Parses an rtp_src_<stream>_<pt>_<ssrc> pad name of rtprecv.
pub(crate) fn parse_rtp_src_pad_name(name: &str) -> Option<(u32, u32, u32)> {
    let mut parts = name.split('_');
    if parts.next()? != "rtp" || parts.next()? != "src" {
        return None;
    }
    let stream = parts.next()?.parse().ok()?;
    let pt = parts.next()?.parse().ok()?;
    let ssrc = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((stream, pt, ssrc))
}
