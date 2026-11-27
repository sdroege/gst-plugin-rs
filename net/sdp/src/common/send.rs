// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! RTP sending pipeline for an SDP session: a single `rtpsend` (plus `rtprecv`
//! when receiving RTCP) and per sink pad a queue -> clocksync -> rtpsend chain
//! with the UDP elements for RTP and RTCP, plus the session description built
//! from the pad caps. Shared between all elements that send such a session.

use gio::prelude::*;
use gst::prelude::*;

use anyhow::{Context, anyhow, bail};

use sdp_types::{Connection, Rtcp};

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    ops::ControlFlow,
};

use super::sendpad::{CapsStatus, SinkPad};
use crate::common::{
    RtcpMode, RtpProfile, SinkSocket, SrcSocket, StreamChain, make_udpsink2, make_udpsrc2,
    next_rtp_id, set_pt_map, teardown_chain, used_socket,
};
use crate::listener::SAP_PORT;

// Some IPv4 domain-scoped multicast address from 239.0.0.0/8 (RFC 2365)
const DEFAULT_DEST_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(239, 1, 2, 1));

/// Everything the pipeline needs to know about the element, snapshotted in
/// start() so the pipeline never reads element property storage.
#[derive(Clone)]
pub(crate) struct SendConfig {
    pub cat: &'static gst::DebugCategory,
    // Prefix of the requested sink pads and their template
    pub pad_prefix: &'static str,
    // Prefix of the rtp-id, unique per element type
    pub rtp_id_prefix: &'static str,
    pub multicast_iface: Option<String>,
    pub multicast_loopback: bool,
    pub rtcp_mode: RtcpMode,
    pub rtcp_mux: bool,
    // Origin address of the session, derived from the routing when unset
    pub source_address: Option<String>,
    // Session description fields, the ID 0 generates a random one
    pub session_id: u64,
    pub session_name: String,
    pub session_description: Option<String>,
    pub session_version: u64,
    pub rtp_profile: RtpProfile,
}

/// Elements of one media stream, the first element is always the pad's queue
#[derive(Default)]
struct Stream {
    elements: Vec<gst::Element>,
    // rtpsend / rtprecv and their pads requested for this stream
    request_pads: Vec<(gst::Element, gst::Pad)>,
}

/// The per-pad parameters of a stream to build
struct StreamSetup<'a> {
    id: u32,
    pad_name: &'a str,
    dest: (IpAddr, u16),
    caps: &'a gst::Caps,
}

/// The session description built from the streams of all pads
pub(crate) struct SendSession {
    pub sdp: sdp_types_gst::Session,
    pub sess_id: String,
    pub name: String,
    pub source_addr: IpAddr,
    pub dests: Vec<IpAddr>,
}

/// Sending side of an SDP session, owned in the element's state. All methods
/// have to be called with the element's state mutex held. Chains and elements
/// returned from the `take_*` methods and from `maybe_announce` have to be
/// torn down by the element after releasing the lock.
///
/// Like on the receiving side, `start()` and the `take_*` teardowns cover a
/// run of the element, while the streams are built and announced as their
/// pads negotiate caps, see `maybe_announce()`.
#[derive(Default)]
pub(crate) struct Sender {
    // Configuration snapshot of the current run, refreshed on every start
    config: Option<SendConfig>,
    started: bool,
    // Whether the session was announced, reset on stop
    announced: bool,
    next_pad_id: u32,
    rtp_id: Option<String>,
    rtpsend: Option<gst::Element>,
    rtprecv: Option<gst::Element>,
    // One stream per requested sink pad
    streams: BTreeMap<u32, Stream>,
}

/// Result of `Sender::maybe_announce()`
pub(crate) enum MaybeAnnounce<R> {
    // Not announced: not started, already announced, or pads still missing caps
    Skipped,
    Announced(R),
    // Partially built streams to tear down, the announcement can be retried
    Failed(anyhow::Error, Vec<StreamChain>),
}

impl Sender {
    pub(crate) fn started(&self) -> bool {
        self.started
    }

    pub(crate) fn alloc_pad_id(&mut self) -> u32 {
        let id = self.next_pad_id;
        self.next_pad_id = self.next_pad_id.wrapping_add(1);
        id
    }

    /// Registers the queue of a newly requested pad, the chain is built when
    /// all pads have caps, see `maybe_announce()`.
    pub(crate) fn register_pad(&mut self, id: u32, queue: gst::Element) {
        self.streams.insert(
            id,
            Stream {
                elements: vec![queue],
                ..Default::default()
            },
        );
    }

    /// Removes a pad's stream, splitting off its queue from the chain.
    pub(crate) fn take_pad_stream(
        &mut self,
        id: u32,
    ) -> Option<(StreamChain, Option<gst::Element>)> {
        let mut stream = self.streams.remove(&id)?;
        let mut elements = std::mem::take(&mut stream.elements);
        let queue = (!elements.is_empty()).then(|| elements.remove(0));
        Some(((std::mem::take(&mut stream.request_pads), elements), queue))
    }

    /// Per-run setup from the element's state change handler: creates and
    /// syncs the RTP session elements, and validates that every pad has a
    /// usable destination.
    pub(crate) fn start(&mut self, obj: &gst::Bin, cfg: &SendConfig) -> Result<(), anyhow::Error> {
        gst::debug!(cfg.cat, obj = obj, "Preparing session");

        if let Some(source_address) = &cfg.source_address {
            source_address
                .parse::<IpAddr>()
                .with_context(|| format!("Invalid source-address '{source_address}'"))?;
        }

        let pads = sink_pads(obj);
        if pads.is_empty() {
            bail!("At least one sink pad has to be requested");
        }

        // Validate the destination of every stream before the session can be
        // announced
        for pad in &pads {
            pad_dest_checked(pad, cfg.rtcp_mux)?;
        }

        let rtp_id = next_rtp_id(cfg.rtp_id_prefix);
        let rtpsend = gst::ElementFactory::make("rtpsend")
            .name("rtpsend")
            .property("rtp-id", &rtp_id)
            .property_from_str("rtp-profile", cfg.rtp_profile.nick())
            .build()
            .unwrap();
        obj.add(&rtpsend).unwrap();
        rtpsend.sync_state_with_parent().unwrap();
        self.rtpsend = Some(rtpsend);

        let rtprecv = if cfg.rtcp_mode.receive() {
            let recv = gst::ElementFactory::make("rtprecv")
                .name("rtprecv")
                .property("rtp-id", &rtp_id)
                .build()
                .unwrap();
            obj.add(&recv).unwrap();
            recv.sync_state_with_parent().unwrap();
            Some(recv)
        } else {
            None
        };

        self.started = true;
        self.config = Some(cfg.clone());
        self.rtp_id = Some(rtp_id);
        self.rtprecv = rtprecv;

        gst::debug!(
            cfg.cat,
            obj = obj,
            "Session prepared with {} sink pad(s), waiting for caps to announce",
            pads.len()
        );

        Ok(())
    }

    /// Takes the running chains and RTP session elements out, resetting the
    /// running state. Keeps the per-pad queues, which are reused when the
    /// element is started again.
    pub(crate) fn take_running(&mut self) -> (Vec<StreamChain>, Vec<gst::Element>) {
        self.started = false;
        self.announced = false;
        self.config = None;
        self.rtp_id = None;

        let chains = self.take_chains();
        let elements = [self.rtpsend.take(), self.rtprecv.take()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();

        (chains, elements)
    }

    /// Takes the sending chains of all streams out, keeping their per-pad
    /// queues.
    pub(crate) fn take_chains(&mut self) -> Vec<StreamChain> {
        self.streams
            .values_mut()
            .map(|stream| {
                (
                    std::mem::take(&mut stream.request_pads),
                    stream.elements.drain(1..).collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    /// Builds the session and announces it once every pad has caps. The
    /// `announce` closure runs with the element's state mutex held and must
    /// not lock it again. What it returns is passed back to the caller, which
    /// stores it in its state.
    pub(crate) fn maybe_announce<R>(
        &mut self,
        obj: &gst::Bin,
        announce: impl FnOnce(&SendSession) -> Result<R, anyhow::Error>,
    ) -> MaybeAnnounce<R> {
        let Some(cfg) = self.config.clone() else {
            return MaybeAnnounce::Skipped;
        };
        if self.announced {
            gst::debug!(cfg.cat, obj = obj, "Session already announced");
            return MaybeAnnounce::Skipped;
        }
        if !self.started {
            gst::debug!(
                cfg.cat,
                obj = obj,
                "Pad received caps before the element is started"
            );
            return MaybeAnnounce::Skipped;
        }

        let missing = sink_pads(obj)
            .into_iter()
            .filter(|pad| pad.caps().is_none())
            .map(|pad| pad.name())
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            gst::debug!(
                cfg.cat,
                obj = obj,
                "Still waiting for caps on pad(s): {}",
                missing.join(", ")
            );
            return MaybeAnnounce::Skipped;
        }

        self.announced = true;
        gst::debug!(cfg.cat, obj = obj, "All pads have caps, announcing session");

        let session = match self.build_session(obj) {
            Ok(session) => session,
            Err(err) => {
                self.announced = false;
                return MaybeAnnounce::Failed(err, self.take_chains());
            }
        };

        match announce(&session) {
            Ok(result) => MaybeAnnounce::Announced(result),
            Err(err) => {
                self.announced = false;
                MaybeAnnounce::Failed(err, self.take_chains())
            }
        }
    }

    /// Builds the sending chain of every pad and the session description
    /// describing them all.
    fn build_session(&mut self, obj: &gst::Bin) -> Result<SendSession, anyhow::Error> {
        let cfg = self.config.clone().context("pipeline not started")?;
        // The destinations are needed before the streams are built, to derive
        // the source address
        let dests = session_destinations(obj, &cfg)?;

        let mut medias = Vec::with_capacity(dests.pads.len());
        let mut sdp_dests = Vec::with_capacity(dests.pads.len());
        for (pad, dest) in dests.pads.iter().zip(&dests.dests) {
            let id = stream_id(pad, cfg.pad_prefix);
            let caps = pad.caps().context("Pad lost its caps")?;
            let media = self.build_stream(
                obj,
                dests.source_addr,
                StreamSetup {
                    id,
                    pad_name: &pad.name(),
                    dest: *dest,
                    caps: &caps,
                },
            )?;
            medias.push(media);
            sdp_dests.push(dest.0);
        }

        let sdp = build_sdp(&cfg, dests.source_addr, medias)?;
        gst::debug!(
            cfg.cat,
            obj = obj,
            "Built SDP for session:\n{}",
            sdp.to_sdp_string()
        );

        Ok(SendSession {
            sess_id: sdp.origin().sess_id.clone(),
            name: sdp.name().to_string(),
            source_addr: dests.source_addr,
            dests: sdp_dests,
            sdp,
        })
    }

    /// Sets up a single pad and returns the SDP media line describing it.
    fn build_stream(
        &mut self,
        obj: &gst::Bin,
        source_addr: IpAddr,
        setup: StreamSetup,
    ) -> Result<sdp_types_gst::Media, anyhow::Error> {
        let cfg = self.config.clone().context("pipeline not started")?;
        let StreamSetup {
            id,
            pad_name,
            dest: (dest, dest_port),
            caps,
        } = setup;

        gst::debug!(
            cfg.cat,
            obj = obj,
            "Setting up stream {id} ({pad_name}) to {dest}:{dest_port}"
        );

        let rtpsend = self.rtpsend.clone().context("Element not started")?;
        let rtprecv = self.rtprecv.clone();
        let queue = self
            .streams
            .get_mut(&id)
            .with_context(|| format!("No stream state for pad {pad_name}"))?
            .elements
            .first()
            .cloned()
            .context("Queue missing from stream")?;

        let mux = cfg.rtcp_mux;
        let send_rtcp = cfg.rtcp_mode.send();
        let receive_rtcp = cfg.rtcp_mode.receive();

        // RFC 5761 §4: RTP payload types 64-95 MUST NOT be used when
        // multiplexing RTP and RTCP on the same port, such packets are
        // indistinguishable from RTCP
        if mux {
            for structure in caps.iter() {
                if let Ok(pt) = structure.get::<i32>("payload")
                    && (64..=95).contains(&pt)
                {
                    bail!(
                        "Payload type {pt} on pad {pad_name} cannot be used with rtcp-mux, \
                         such RTP packets are indistinguishable from RTCP (RFC 5761 §4)"
                    );
                }
            }
        }

        // Build the stream locally and register it at the end, tearing it
        // down on failure.
        let mut stream = Stream::default();
        let mut build = || -> Result<sdp_types_gst::Media, anyhow::Error> {
            // Sending chain: queue -> clocksync -> rtpsend.rtp_sink_N
            let clocksync = gst::ElementFactory::make("clocksync")
                .name(format!("clocksync-{id}"))
                .build()
                .unwrap();
            obj.add(&clocksync).unwrap();
            stream.elements.push(clocksync.clone());

            let rtp_sink = rtpsend
                .request_pad_simple(&format!("rtp_sink_{id}"))
                .expect("rtp_sink pad requested");
            stream.request_pads.push((rtpsend.clone(), rtp_sink));

            set_pt_map(&rtpsend, id, caps);

            queue.link(&clocksync).expect("queue linked to clocksync");
            clocksync
                .link_pads(Some("src"), &rtpsend, Some(&format!("rtp_sink_{id}")))
                .expect("clocksync linked to rtpsend");

            // RTP output: rtpsend.rtp_src_N -> (funnel) -> udpsink2
            let rtp_sink_el = make_udpsink2(
                &format!("udpsink2-rtp-{id}"),
                dest,
                dest_port,
                // With a=rtcp-mux the RTP socket also receives RTCP and so has
                // to be bound to the destination port and join the group
                SinkSocket::Bind {
                    bind_port: if mux && receive_rtcp { dest_port } else { 0 },
                    auto_multicast: mux && receive_rtcp && dest.is_multicast(),
                },
                cfg.multicast_iface.as_deref(),
                cfg.multicast_loopback,
            )?;
            obj.add(&rtp_sink_el).unwrap();
            stream.elements.push(rtp_sink_el.clone());

            let mut funnel_rtcp_sink = None;
            if mux {
                let fun = gst::ElementFactory::make("funnel")
                    .name(format!("funnel-{id}"))
                    .build()
                    .unwrap();
                obj.add(&fun).unwrap();
                stream.elements.push(fun.clone());

                let funnel_rtp_sink = fun
                    .request_pad_simple("sink_%u")
                    .expect("funnel sink pad requested");
                stream
                    .request_pads
                    .push((fun.clone(), funnel_rtp_sink.clone()));
                rtpsend
                    .link_pads(
                        Some(&format!("rtp_src_{id}")),
                        &fun,
                        Some(funnel_rtp_sink.name().as_str()),
                    )
                    .expect("rtp_src linked to funnel");

                if send_rtcp {
                    let rtcp_sink = fun
                        .request_pad_simple("sink_%u")
                        .expect("funnel sink pad requested");
                    stream.request_pads.push((fun.clone(), rtcp_sink.clone()));
                    funnel_rtcp_sink = Some((fun.clone(), rtcp_sink.name()));

                    // The funnel only forwards EOS when all its pads have seen one
                    inject_eos_into_rtcp_path(obj, &funnel_rtp_sink, &rtcp_sink);
                }

                fun.link(&rtp_sink_el).expect("funnel linked to udpsink2");
            } else {
                rtpsend
                    .link_pads(Some(&format!("rtp_src_{id}")), &rtp_sink_el, Some("sink"))
                    .expect("rtp_src linked to udpsink2");
            }

            // RTCP reception. With a=rtcp-mux RTCP is received on the RTP socket
            // and demuxed from RTP by payload type (RFC 5761), otherwise on a
            // separate socket.
            let mut rtcp_rx_port = None;
            let mut rtcp_src_el = None;
            if receive_rtcp {
                let rtprecv = rtprecv.as_ref().context("rtprecv not set up")?;
                let rtcp_sink = rtprecv
                    .request_pad_simple(&format!("rtcp_sink_{id}"))
                    .expect("rtcp_sink pad requested");
                stream.request_pads.push((rtprecv.clone(), rtcp_sink));

                set_pt_map(rtprecv, id, caps);

                let rtcp_src = if mux {
                    let socket = used_socket(&rtp_sink_el)?;
                    let udpsrc = make_udpsrc2(
                        &format!("udpsrc2-rtcp-mux-{id}"),
                        SrcSocket::Shared(&socket),
                        // no caps, the probe below filters instead
                        None,
                        cfg.multicast_iface.as_deref(),
                        None,
                    )?;

                    // Pass on only RTCP packets, any RTP on the multiplexed
                    // socket is not expected and dropped.
                    udpsrc.static_pad("src").unwrap().add_probe(
                        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                        |_pad, info| {
                            if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref()
                                && !is_rtcp_packet(buffer)
                            {
                                return gst::PadProbeReturn::Drop;
                            }
                            let Some(mut list) = info.take_buffer_list() else {
                                return gst::PadProbeReturn::Ok;
                            };
                            list.make_mut().foreach_mut(|buffer, _| {
                                if is_rtcp_packet(&buffer) {
                                    ControlFlow::Continue(Some(buffer))
                                } else {
                                    ControlFlow::Continue(None)
                                }
                            });
                            if list.is_empty() {
                                return gst::PadProbeReturn::Drop;
                            }
                            info.data = Some(gst::PadProbeData::BufferList(list));
                            gst::PadProbeReturn::Ok
                        },
                    );

                    udpsrc
                } else if dest.is_multicast() {
                    // All participants of a multicast session receive RTCP on the
                    // same port, the RTP port + 1 (RFC 3550 §6)
                    make_udpsrc2(
                        &format!("udpsrc2-rtcp-{id}"),
                        SrcSocket::Bind {
                            address: dest,
                            port: u32::from(dest_port.saturating_add(1)),
                            timeout: 0,
                        },
                        Some(&gst::Caps::new_empty_simple("application/x-rtcp")),
                        cfg.multicast_iface.as_deref(),
                        None,
                    )?
                } else {
                    // Unicast has no session-wide RTCP port and the peer can
                    // only learn this one via a=rtcp (RFC 3605): bind any port
                    make_udpsrc2(
                        &format!("udpsrc2-rtcp-{id}"),
                        SrcSocket::Bind {
                            address: source_addr,
                            port: 0,
                            timeout: 0,
                        },
                        Some(&gst::Caps::new_empty_simple("application/x-rtcp")),
                        cfg.multicast_iface.as_deref(),
                        None,
                    )?
                };
                obj.add(&rtcp_src).unwrap();
                stream.elements.push(rtcp_src.clone());

                rtcp_src
                    .link_pads(Some("src"), rtprecv, Some(&format!("rtcp_sink_{id}")))
                    .expect("rtcp src linked to rtprecv");

                // Announce the port explicitly, which also lifts the even/odd
                // port pair convention of RFC 3550 §11
                if !mux {
                    rtcp_rx_port = Some(bound_port(&rtcp_src)?);
                }
                rtcp_src_el = Some(rtcp_src);
            }

            // RTCP transmission
            if send_rtcp {
                let rtcp_src_pad = rtpsend
                    .request_pad_simple(&format!("rtcp_src_{id}"))
                    .expect("rtcp_src pad requested");
                stream.request_pads.push((rtpsend.clone(), rtcp_src_pad));

                if let Some((funnel, sink_name)) = funnel_rtcp_sink.as_ref() {
                    rtpsend
                        .link_pads(
                            Some(&format!("rtcp_src_{id}")),
                            funnel,
                            Some(sink_name.as_str()),
                        )
                        .expect("rtcp_src linked to funnel");
                } else {
                    let rtcp_socket = rtcp_src_el.as_ref().map(used_socket).transpose()?;
                    // RTCP destination is RTP destination port + 1 (RFC 3550)
                    let rtcp_sink_el = make_udpsink2(
                        &format!("udpsink2-rtcp-{id}"),
                        dest,
                        dest_port.saturating_add(1),
                        match &rtcp_socket {
                            Some(socket) => SinkSocket::Shared(socket),
                            None => SinkSocket::Bind {
                                bind_port: 0,
                                // element default, joins a multicast destination
                                auto_multicast: true,
                            },
                        },
                        cfg.multicast_iface.as_deref(),
                        cfg.multicast_loopback,
                    )?;
                    obj.add(&rtcp_sink_el).unwrap();
                    stream.elements.push(rtcp_sink_el.clone());

                    rtpsend
                        .link_pads(Some(&format!("rtcp_src_{id}")), &rtcp_sink_el, Some("sink"))
                        .expect("rtcp_src linked to udpsink2");

                    inject_eos_into_rtcp_path(
                        obj,
                        &rtp_sink_el.static_pad("sink").unwrap(),
                        &rtcp_sink_el.static_pad("sink").unwrap(),
                    );
                }
            }

            let mut media = sdp_types_gst::caps_to_media(caps)
                .with_context(|| format!("Failed to convert caps of pad {pad_name} to SDP"))?;
            media.set_port(dest_port);
            media.set_connection(Some(Connection::from_ip_addr(dest)));
            media.set_proto(cfg.rtp_profile.proto());
            // a=rtcp-mux is only meaningful if RTCP is actually used
            if mux && (send_rtcp || receive_rtcp) {
                media.set_rtcp_mux(true);
            }
            if let Some(rtcp_rx_port) = rtcp_rx_port {
                // For multicast the connection address is also the RTCP
                // destination, so only the port has to be announced
                media.set_rtcp(Some(if dest.is_multicast() {
                    Rtcp::with_port(rtcp_rx_port)
                } else {
                    Rtcp::with_ip_addr(rtcp_rx_port, source_addr)
                }));
            }

            Ok(media)
        };

        let media = match build() {
            Ok(media) => media,
            Err(err) => {
                teardown_stream(obj, &mut stream);
                return Err(err);
            }
        };

        // Only registered chains are torn down when stopping or retrying the
        // announcement. Keep the elements, registration moves them into the
        // stream state.
        let elements = stream.elements.clone();
        let registered = if !self.started {
            false
        } else if let Some(stream_state) = self.streams.get_mut(&id) {
            stream_state.elements.append(&mut stream.elements);
            stream_state.request_pads.append(&mut stream.request_pads);
            true
        } else {
            false
        };
        if !registered {
            teardown_stream(obj, &mut stream);
            bail!("Element was stopped or pad of stream {id} was released during setup");
        }

        // Sync in reverse order so that sources with running tasks start last.
        // The pad can be released concurrently, in which case the chain is gone.
        for element in elements.iter().rev() {
            if let Err(err) = element.sync_state_with_parent() {
                gst::debug!(
                    cfg.cat,
                    obj = obj,
                    "Failed to sync {} to the parent state: {err}",
                    element.name()
                );
            }
        }

        Ok(media)
    }
}

/// Tears down the request pads and elements of a stream that was built but
/// never registered.
fn teardown_stream(obj: &gst::Bin, stream: &mut Stream) {
    teardown_chain(
        obj,
        (
            std::mem::take(&mut stream.request_pads),
            std::mem::take(&mut stream.elements),
        ),
    );
}

/// Propagates EOS from the RTP path to the RTCP path, which never receives
/// one because the BYE is sent as a packet instead.
fn inject_eos_into_rtcp_path(obj: &gst::Bin, rtp_pad: &gst::Pad, rtcp_pad: &gst::Pad) {
    let obj = obj.downgrade();
    let rtcp_pad = rtcp_pad.downgrade();
    rtp_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
        if let Some(gst::PadProbeData::Event(event)) = info.data.as_ref()
            && let gst::EventView::Eos(_) = event.view()
        {
            let (Some(obj), Some(rtcp_pad)) = (obj.upgrade(), rtcp_pad.upgrade()) else {
                return gst::PadProbeReturn::Ok;
            };
            let event = event.clone();
            obj.call_async(move |_obj| {
                rtcp_pad.send_event(event);
            });
        }
        gst::PadProbeReturn::Ok
    });
}

fn bound_port(element: &gst::Element) -> Result<u16, anyhow::Error> {
    let socket = used_socket(element)?;
    let address = socket
        .local_address()
        .ok()
        .with_context(|| format!("Socket of {} is not bound", element.name()))?;
    let address = address
        .downcast::<gio::InetSocketAddress>()
        .map_err(|_| anyhow!("Socket of {} is not an IPv4/IPv6 socket", element.name()))?;

    Ok(address.port())
}

/// Whether a buffer on a multiplexed RTP/RTCP socket looks like an RTCP
/// packet: version 2 and an RTCP payload type (RFC 5761).
fn is_rtcp_packet(buffer: &gst::Buffer) -> bool {
    let Ok(map) = buffer.map_readable() else {
        return false;
    };
    let bytes = map.as_slice();
    bytes.len() >= 4 && (bytes[0] >> 6) == 2 && (192..=223).contains(&bytes[1])
}

pub(crate) fn sink_pads(obj: &gst::Bin) -> Vec<SinkPad> {
    obj.pads()
        .into_iter()
        .filter_map(|pad| pad.downcast::<SinkPad>().ok())
        .collect()
}

/// Destination address and port of a pad, with the default multicast
/// destination as fallback, rejecting a destination port of 65535 without
/// rtcp-mux: RTCP would be sent to the RTP destination port itself instead
/// of port + 1 (RFC 3550).
fn pad_dest_checked(pad: &SinkPad, rtcp_mux: bool) -> Result<(IpAddr, u16), anyhow::Error> {
    let (ip, port) = pad.dest();
    let dest = ip
        .as_deref()
        .map(|ip| {
            ip.parse::<IpAddr>()
                .with_context(|| format!("Invalid dest-ip on pad {}", pad.name()))
        })
        .transpose()?
        .unwrap_or(DEFAULT_DEST_IP);
    if port == 0 {
        bail!("dest-port has to be set on pad {}", pad.name());
    }
    if port == u16::MAX && !rtcp_mux {
        bail!(
            "dest-port 65535 on pad {} cannot be used without rtcp-mux",
            pad.name()
        );
    }

    Ok((dest, port))
}

/// Stream id of a pad, i.e. the number of its sink_N pad name.
/// request_new_pad() always names the pads it creates.
fn stream_id(pad: &SinkPad, pad_prefix: &str) -> u32 {
    pad.name()
        .strip_prefix(&format!("{pad_prefix}_"))
        .and_then(|id| id.parse().ok())
        .expect("Pad names follow the sink_%u template")
}

/// The sinks pads with their destinations and the session source address.
struct SendDestinations {
    pads: Vec<SinkPad>,
    dests: Vec<(IpAddr, u16)>,
    source_addr: IpAddr,
}

fn session_destinations(
    obj: &gst::Bin,
    cfg: &SendConfig,
) -> Result<SendDestinations, anyhow::Error> {
    let pads = sink_pads(obj);
    let mut dests = Vec::with_capacity(pads.len());
    for pad in &pads {
        dests.push(pad_dest_checked(pad, cfg.rtcp_mux)?);
    }
    let first_dest = dests.first().copied().context("No sink pads to announce")?;

    // A session has a single origin address, so all streams have to use
    // the same address family
    if let Some(dest) = dests
        .iter()
        .map(|(dest, _)| *dest)
        .find(|dest| dest.is_ipv6() != first_dest.0.is_ipv6())
    {
        bail!(
            "Stream destinations {} and {} use different address families, which \
             cannot be announced in a single session",
            first_dest.0,
            dest
        );
    }

    let source_addr = match cfg.source_address.as_deref() {
        Some(source_address) => source_address
            .parse()
            .with_context(|| format!("Invalid source-address '{source_address}'"))?,
        None => derive_source_address(first_dest.0, cfg.multicast_iface.as_deref())?,
    };

    Ok(SendDestinations {
        pads,
        dests,
        source_addr,
    })
}

/// Builds the session description from the media lines of all streams.
fn build_sdp(
    cfg: &SendConfig,
    source_addr: IpAddr,
    medias: Vec<sdp_types_gst::Media>,
) -> Result<sdp_types_gst::Session, anyhow::Error> {
    let sess_id = if cfg.session_id == 0 {
        rand::random::<u64>() & 0x7fff_ffff_ffff_ffff
    } else {
        cfg.session_id
    };

    Ok(sdp_types_gst::Session::builder()
        .origin(sdp_types::Origin::with_ip_addr(
            sess_id,
            cfg.session_version,
            source_addr,
        ))
        .name(cfg.session_name.clone())
        .information(cfg.session_description.clone())
        // A session without explicit timing, i.e. a permanent session, is
        // announced: its lifetime is managed by the announcements
        // themselves (RFC 2974 §4)
        .media(medias)
        .build())
}

/// Whether the caps event should be forwarded to the pad's target. Stores the
/// first caps on the pad and runs `maybe_announce` afterwards, later different
/// caps are rejected with EOS on the pad.
pub(crate) fn handle_caps(
    obj: &gst::Bin,
    cfg: &SendConfig,
    pad: &SinkPad,
    caps: gst::Caps,
    maybe_announce: impl FnOnce(),
) -> bool {
    let status = pad.check_caps(&caps);
    gst::debug!(cfg.cat, obj = obj, "Caps on pad {}: {status:?}", pad.name());

    match status {
        CapsStatus::Stored => {
            maybe_announce();
        }
        CapsStatus::Same => (),
        CapsStatus::Conflict => {
            gst::warning!(
                cfg.cat,
                obj = obj,
                "Caps of pad {} changed after being set, the announced session \
                 is not updated, sending EOS",
                pad.name()
            );
            if let Some(target) = pad.target() {
                let _ = target.push_event(gst::event::Eos::new());
            }
            return false;
        }
    }

    true
}

/// Whether the interface has the given name or, on Windows, the given
/// friendly name
fn interface_matches(iface: &getifaddrs::Interface<getifaddrs::Addresses>, name: &str) -> bool {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut matches = iface.name == name;

    #[cfg(windows)]
    {
        matches |= iface.description == name;
    }

    matches
}

/// The name of the interface with the given name or, on Windows, the given
/// friendly name
pub(crate) fn interface_name(ifaddrs: &getifaddrs::Interfaces, name: &str) -> Option<String> {
    ifaddrs
        .values()
        .find(|iface| interface_matches(iface, name))
        .map(|iface| iface.name.clone())
}

/// Whether the address is only usable on the local link or host and should
/// not be preferred as the session source address
fn is_local_only(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_loopback() || address.is_link_local(),
        IpAddr::V6(address) => address.is_loopback() || address.is_unicast_link_local(),
    }
}

/// The preferred address of the given family of the named network interface.
/// Link-local and loopback addresses are only used if the interface has no
/// other address of the family.
fn interface_address(ifaddrs: &getifaddrs::Interfaces, name: &str, v6: bool) -> Option<IpAddr> {
    let family = if v6 {
        getifaddrs::AddressFamily::V6
    } else {
        getifaddrs::AddressFamily::V4
    };

    let mut fallback = None;
    for iface in ifaddrs
        .values()
        .filter(|iface| interface_matches(iface, name))
    {
        let Some(addresses) = iface.address.get_all(family) else {
            continue;
        };
        for address in addresses.iter().filter_map(getifaddrs::Address::ip_addr) {
            if !is_local_only(address) {
                return Some(address);
            }
            fallback.get_or_insert(address);
        }
    }

    fallback
}

/// The name of the interface owning the given local address
pub(crate) fn interface_name_for_address(
    ifaddrs: &getifaddrs::Interfaces,
    addr: IpAddr,
) -> Option<String> {
    ifaddrs.values().find_map(|iface| {
        iface
            .address
            .iter()
            .flatten()
            .filter_map(getifaddrs::Address::ip_addr)
            .any(|address| address == addr)
            .then(|| iface.name.clone())
    })
}

/// Source address of the session when `source-address` is unset: an address
/// of one of the `multicast-iface` interfaces with the address family of the
/// destination or, without configured interfaces, the source address the
/// routing selects for the destination. Connecting a UDP socket only performs
/// a local route lookup and sends no packets.
fn derive_source_address(
    dest: IpAddr,
    multicast_ifaces: Option<&str>,
) -> Result<IpAddr, anyhow::Error> {
    if let Some(ifaces) = multicast_ifaces {
        let ifaddrs = getifaddrs::getifaddrs()
            .context("Failed to enumerate network interfaces")?
            .collect::<getifaddrs::Interfaces>();

        let mut names = Vec::new();
        for iface in ifaces
            .split(',')
            .map(str::trim)
            .filter(|iface| !iface.is_empty())
        {
            if let Some(address) = interface_address(&ifaddrs, iface, dest.is_ipv6()) {
                return Ok(address);
            }
            names.push(iface);
        }

        bail!(
            "None of the interfaces '{}' in multicast-iface has an IPv{} address for \
             destination {dest}, set source-address explicitly",
            names.join(","),
            if dest.is_ipv6() { 6 } else { 4 }
        );
    }

    let socket = socket2::Socket::new(
        if dest.is_ipv6() {
            socket2::Domain::IPV6
        } else {
            socket2::Domain::IPV4
        },
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .context("Failed to create socket for source address lookup")?;
    socket
        .connect(&SocketAddr::new(dest, SAP_PORT).into())
        .with_context(|| {
            format!(
                "No route to destination {dest}, set source-address or multicast-iface explicitly"
            )
        })?;
    let source_addr = socket
        .local_addr()
        .with_context(|| format!("Failed to look up the local address for destination {dest}"))?;

    source_addr
        .as_socket()
        .filter(|addr| !addr.ip().is_unspecified())
        .map(|addr| addr.ip())
        .with_context(|| {
            format!(
                "No local address found for destination {dest}, set source-address or \
                 multicast-iface explicitly"
            )
        })
}
