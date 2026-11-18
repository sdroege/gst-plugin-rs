// Copyright (C) 2026 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! SDP handling shared by the elements that use their session
//! description as SDP: loading, parsing and writing, the `media` filter, RTSP
//! redirect detection, the internal RTSP source for RTSP descriptions that are
//! not redirected, and starting the RTP session from a parsed SDP.

use anyhow::Context;
use gst::glib;
use sdp_types_gst::Session;
use url::Url;

use gst::prelude::*;
use gst::subclass::prelude::ElementImpl;

use super::recv::{Receiver, RecvConfig};

use std::path::PathBuf;

// Prefix of the `location` property: the path to the SDP
// file follows it directly, e.g. sdp:///path/to/file.sdp.
pub(crate) const SDP_URI_PREFIX: &str = "sdp://";

// The file path of a `location`, which must be an sdp:// URI. A path
// starting at the root is interpreted like any file URI and its
// percent-encoding resolved. Everything else, including relative paths
// and Windows drive paths, is taken literally.
pub(crate) fn location_path(location: &str) -> Result<PathBuf, anyhow::Error> {
    let path = location
        .strip_prefix(SDP_URI_PREFIX)
        .with_context(|| format!("Location \"{location}\" is not an {SDP_URI_PREFIX} URI"))?;
    if !path.starts_with('/') {
        return Ok(PathBuf::from(path));
    }

    let url = Url::parse(&format!("file://{path}"))
        .with_context(|| format!("Could not parse location \"{location}\" as a file URI"))?;
    url.to_file_path()
        .map_err(|_| anyhow::anyhow!("Location \"{location}\" is not a local file URI"))
}

// The SDP of a `location`, read synchronously.
pub(crate) fn load_location(location: &str) -> Result<String, anyhow::Error> {
    let path = location_path(location)?;
    std::fs::read_to_string(&path)
        .with_context(|| format!("Could not read SDP file \"{}\"", path.display()))
}

// Writes an SDP to a `location`, e.g. for another process to
// receive the session described by it.
pub(crate) fn save_location(location: &str, text: &str) -> Result<(), anyhow::Error> {
    let path = location_path(location)?;
    glib::file_set_contents(&path, text.as_bytes())
        .with_context(|| format!("Could not write SDP file \"{}\"", path.display()))
}

// Parses an SDP and warns about media lines that were skipped
// instead of failing the whole session.
pub(crate) fn parse_sdp(
    cat: &'static gst::DebugCategory,
    obj: &gst::Object,
    text: &str,
) -> Result<Session, anyhow::Error> {
    let (session, skipped) =
        Session::parse_skip_invalid(text).context("Could not parse SDP message")?;
    for (line, err) in skipped {
        gst::warning!(cat, obj = obj, "Ignoring invalid SDP at line {line}: {err}");
    }
    Ok(session)
}

// Drops every media whose m= media name does not match the filter.
// Returns the number of remaining medias.
pub(crate) fn apply_media_filter(
    cat: &'static gst::DebugCategory,
    obj: &gst::Object,
    session: &mut Session,
    filter: Option<&str>,
) -> usize {
    let Some(filter) = filter else {
        return session.media().len();
    };

    for media in session.media() {
        let name = media.media().as_str();
        if name != filter {
            gst::info!(cat, obj = obj, "Skipping media {name} (filter: {filter})");
        }
    }
    session.media_mut().retain(|media| {
        let name = media.media().as_str();
        name == filter
    });

    session.media().len()
}

fn is_rtsp_control(value: &str) -> bool {
    value.starts_with("rtsp://") || value.starts_with("rtsps://")
}

fn has_rtsp_control(attrs: &[(String, Option<String>)]) -> bool {
    attrs
        .iter()
        .any(|(name, value)| name == "control" && value.as_deref().is_some_and(is_rtsp_control))
}

// Whether the session is an RTSP description when the session or every single media
// carries a fully qualified rtsp:// `a=control` attribute.
// The redirect URI contains the whole SDP, the
// attribute value itself is not used.
pub(crate) fn redirect_uri(session: &Session) -> Option<String> {
    // The session-level attribute is kept in the generic attributes, the
    // media-level one is stored as a typed field and never appears in
    // `other_attributes`.
    let redirected = has_rtsp_control(session.other_attributes())
        || (!session.media().is_empty()
            && session
                .media()
                .iter()
                .all(|media| media.control().is_some_and(is_rtsp_control)));

    redirected.then(|| session.to_uri("rtsp-sdp"))
}

// The internal RTSP source of an RTSP description with `redirect` false,
// together with the ghost pads exposing its streams.
pub(crate) struct RtspSource {
    pub(crate) element: gst::Element,
    pub(crate) pads: std::sync::Arc<std::sync::Mutex<Vec<gst::Pad>>>,
}

// Creates an RTSP source for an RTSP description that is not redirected: the
// whole (filtered) SDP becomes the `location` of `rtspsrc2`, or of
// `rtspsrc` if that is unavailable. Its source pads are exposed as `stream_%u`
// pads of `obj`. A source that was added to the bin but could not be started
// is left in `rtsp_source` for the caller to tear down once it no longer holds
// its state mutex.
fn start_rtsp_source(
    cat: &'static gst::DebugCategory,
    obj: &gst::Bin,
    uri: &str,
    rtsp_source: &mut Option<RtspSource>,
) -> Result<(), anyhow::Error> {
    let factory = gst::ElementFactory::find("rtspsrc2")
        .or_else(|| gst::ElementFactory::find("rtspsrc"))
        .ok_or_else(|| anyhow::anyhow!("No RTSP source element available"))?;

    let source = factory
        .create_with_name(Some("rtsp-source"))
        .context("Could not create the RTSP source element")?;
    source.set_property("location", uri);

    // Stream pads appear while the source starts, and are collected for the
    // teardown in stop().
    let pads = std::sync::Arc::new(std::sync::Mutex::new(Vec::<gst::Pad>::new()));
    source.connect_pad_added(glib::clone!(
        #[weak(rename_to = obj)]
        obj,
        #[strong]
        pads,
        move |_source, pad| {
            let is_stream =
                pad.direction() == gst::PadDirection::Src && pad.name().starts_with("stream_");
            if !is_stream {
                return;
            }
            let Some(templ) = obj.element_class().pad_template("stream_%u") else {
                gst::warning!(cat, obj = obj, "No stream_%u pad template");
                return;
            };

            let mut pads = pads.lock().unwrap();
            let pad_name = format!("stream_{}", pads.len());
            let ghost = gst::GhostPad::builder_from_template_with_target(&templ, pad)
                .unwrap()
                .name(&pad_name)
                .build();
            if let Err(err) = ghost.set_active(true) {
                gst::warning!(
                    cat,
                    obj = obj,
                    "Could not activate ghost pad {pad_name}: {err}"
                );
                return;
            }
            pad.sticky_events_foreach(|event| {
                let _ = ghost.store_sticky_event(event);
                std::ops::ControlFlow::Continue(gst::EventForeachAction::Keep)
            });
            if let Err(err) = obj.add_pad(&ghost) {
                gst::warning!(cat, obj = obj, "Could not add ghost pad {pad_name}: {err}");
                return;
            }
            obj.child_added(&ghost, &pad_name);
            pads.push(ghost.upcast());
        }
    ));

    source.connect_no_more_pads(glib::clone!(
        #[weak(rename_to = obj)]
        obj,
        move |_source| {
            obj.no_more_pads();
        }
    ));

    obj.add(&source).context("Could not add the RTSP source")?;
    if let Err(err) = source.sync_state_with_parent() {
        *rtsp_source = Some(RtspSource {
            element: source,
            pads,
        });
        return Err(anyhow::Error::new(err).context("Could not start the RTSP source"));
    }

    gst::info!(
        cat,
        obj = obj,
        "Started internal RTSP source {}",
        source.name()
    );
    *rtsp_source = Some(RtspSource {
        element: source,
        pads,
    });
    Ok(())
}

// Tears down an internal RTSP source.
pub(crate) fn stop_rtsp_source(obj: &gst::Bin, source: RtspSource) {
    let _ = source.element.set_state(gst::State::Null);
    for pad in source.pads.lock().unwrap().drain(..) {
        let _ = obj.remove_pad(&pad);
        obj.child_removed(&pad, &pad.name());
    }
    let _ = obj.remove(&source.element);
}

// Starts an RTP session from a parsed SDP, shared by sdpdemux2 and sdpsrc2:
// optionally logs the SDP, applies the `media` filter, then either redirects
// RTSP descriptions or builds the session. On failure an element error has
// been posted. `running` must report whether the element is still running
// while its streams are built.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_session<E: ElementImpl>(
    cat: &'static gst::DebugCategory,
    obj: &gst::Bin,
    pipeline: &mut Receiver<E>,
    cfg: &RecvConfig,
    session: &mut Session,
    text: &str,
    debug: bool,
    redirect: bool,
    media: Option<&str>,
    running: &dyn Fn() -> bool,
    rtsp_source: &mut Option<RtspSource>,
) -> bool {
    if debug {
        gst::info!(cat, obj = obj, "Received SDP:\n{text}");
    }

    // Filter before anything else looks at the SDP: an embedded RTSP
    // source and a redirect URI must only describe the remaining medias.
    if apply_media_filter(cat, obj.upcast_ref(), session, media) == 0 {
        gst::element_error!(
            obj,
            gst::StreamError::TypeNotFound,
            ("No streams in SDP message.")
        );
        return false;
    }

    if let Some(uri) = redirect_uri(session) {
        // An RTSP description is either redirected to the application or
        // received with an internal RTSP source.
        if redirect {
            gst::info!(cat, obj = obj, "Redirecting to {uri}");
            let structure = gst::Structure::builder("redirect")
                .field("new-location", &uri)
                .build();
            let _ = obj.post_message(gst::message::Element::builder(structure).src(obj).build());
            gst::element_error!(obj, gst::StreamError::TypeNotFound, ("Sent RTSP redirect."));
        } else {
            gst::info!(
                cat,
                obj = obj,
                "SDP describes an RTSP session but redirecting is disabled, \
                 receiving it with an internal RTSP source"
            );
            match start_rtsp_source(cat, obj, &uri, rtsp_source) {
                Ok(()) => return true,
                Err(err) => {
                    gst::element_error!(
                        obj,
                        gst::StreamError::Failed,
                        ("Failed to start internal RTSP source: {err:#}")
                    );
                }
            }
        }
        return false;
    }

    // Do not insert a session into an element that stopped while its streams
    // were built: stop() would never tear it down.
    match pipeline.build_session(obj.upcast_ref(), cfg, session, running) {
        Ok(true) => {
            let streams = pipeline
                .session()
                .map(|session| session.lock().unwrap().stream_count())
                .unwrap_or(0);
            if streams == 0 {
                gst::element_error!(
                    obj,
                    gst::StreamError::TypeNotFound,
                    ("No streams in SDP message.")
                );
                return false;
            }
            gst::info!(
                cat,
                obj = obj,
                "Started session {} with {streams} stream(s)",
                session.origin().sess_id
            );
            true
        }
        Ok(false) => {
            gst::debug!(
                cat,
                obj = obj,
                "Element was stopped while the session was built"
            );
            false
        }
        Err(err) => {
            gst::element_error!(
                obj,
                gst::StreamError::Failed,
                ("Failed to handle SDP session: {err:#}")
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Absolute paths are URIs: a sender whose name contains a space is
    // written as %20 and has to resolve to that file.
    #[test]
    fn location_path_decodes_absolute_uris() {
        for (uri, path) in [
            ("sdp:///path/to/session.sdp", "/path/to/session.sdp"),
            ("sdp:///path/to%20a/file.sdp", "/path/to a/file.sdp"),
            ("sdp:///%C3%B1.sdp", "/ñ.sdp"),
        ] {
            assert_eq!(location_path(uri).unwrap(), PathBuf::from(path), "{uri}");
        }
    }

    // Locations that cannot name the path of a file URI stay literal, the
    // form used for relative paths and Windows drives.
    #[test]
    fn location_path_keeps_other_locations_literal() {
        for (uri, path) in [
            ("sdp://session.sdp", "session.sdp"),
            ("sdp://./session.sdp", "./session.sdp"),
            ("sdp://C:\\tmp\\session.sdp", "C:\\tmp\\session.sdp"),
        ] {
            assert_eq!(location_path(uri).unwrap(), PathBuf::from(path), "{uri}");
        }
    }

    #[test]
    fn location_path_rejects_other_uris() {
        assert!(location_path("http://example.com/session.sdp").is_err());
    }
}
