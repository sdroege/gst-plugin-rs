// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/> .
//
// SPDX-License-Identifier: MPL-2.0

use atomic_refcell::AtomicRefCell;

use gst::glib;
use gst::subclass::prelude::*;
use gst_base::prelude::*;
use gst_base::subclass::prelude::*;

use bitstream_io::{BigEndian, ByteRead, ByteReader};
use std::fmt;
use std::io::{Cursor, Seek};
use std::sync::LazyLock;

pub static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "pngparse",
        gst::DebugColorFlags::empty(),
        Some("PNG image parser"),
    )
});

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

const CHUNK_ID_IHDR: [u8; 4] = *b"IHDR";
const CHUNK_ID_IEND: [u8; 4] = *b"IEND";

// PNG marker + IHDR chunk + IEND chunk
const MIN_PNG_FRAME_SIZE: usize = 8 + 12 + 12;

// Todo: add properties for these?
const MAX_ALLOWED_FRAME_SIZE: u64 = 256 * 1024 * 1024; // 256 MB
const MAX_ALLOWED_PULL_SIZE: u64 = 16 * 1024 * 1024; // 16 MB
const MAX_ALLOWED_WIDTH: u32 = 16384;
const MAX_ALLOWED_HEIGHT: u32 = 16384;

#[derive(Default)]
pub struct PngParse {
    state: AtomicRefCell<State>,
}

#[derive(Default)]
struct State {
    resolution: Option<(i32, i32)>,

    input_caps: Option<gst::Caps>,
    input_is_framed: bool,

    bytes_skipped_waiting_for_sync: usize,
}

// Helper to pretty-print FourCCs
#[derive(Clone, Copy, PartialEq, PartialOrd, Eq, Ord, Hash)]
struct Fourcc([u8; 4]);

impl fmt::Display for Fourcc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        use std::fmt::Write;

        for &b in &self.0 {
            let c = if b.is_ascii_alphanumeric() || b == b' ' {
                b as char
            } else {
                '*'
            };
            f.write_char(c)?;
        }
        Ok(())
    }
}

#[glib::object_subclass]
impl ObjectSubclass for PngParse {
    const NAME: &'static str = "GstPngParse2";
    type Type = super::PngParse;
    type ParentType = gst_base::BaseParse;
}

impl ObjectImpl for PngParse {
    fn constructed(&self) {
        self.parent_constructed();

        self.obj()
            .sink_pad()
            .set_pad_flags(gst::PadFlags::ACCEPT_INTERSECT);
        self.obj()
            .sink_pad()
            .set_pad_flags(gst::PadFlags::ACCEPT_TEMPLATE);

        #[cfg(feature = "v1_30")]
        self.obj().set_allow_duplicated_pts(true);
    }
}

impl GstObjectImpl for PngParse {}

impl ElementImpl for PngParse {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "PNG image parser",
                "Codec/Parser/Image/Video",
                "Parses PNG image streams and files",
                "Tim-Philipp Müller <tim centricular com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::builder("image/png").build(),
            )
            .unwrap();

            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::builder("image/png")
                    .field("width", gst::IntRange::new(1, i32::MAX))
                    .field("height", gst::IntRange::new(1, i32::MAX))
                    .field("parsed", true)
                    .build(),
            )
            .unwrap();

            vec![sink_pad_template, src_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl BaseParseImpl for PngParse {
    fn start(&self) -> Result<(), gst::ErrorMessage> {
        gst::info!(CAT, imp = self, "Starting");

        self.obj().set_min_frame_size(MIN_PNG_FRAME_SIZE as u32);

        // If it looks like the input is a single file and we're pull-based, instruct the base
        // class to pull the entire file from the start so we avoid memory copies when merging
        let obj = self.obj();
        let sink_pad = obj.sink_pad();

        if sink_pad.mode() == gst::PadMode::Pull
            && let Some(size) = sink_pad.peer_query_duration::<gst::format::Bytes>()
        {
            gst::info!(CAT, imp = self, "Upstream is pull based, size: {size}");

            if *size <= MAX_ALLOWED_PULL_SIZE {
                gst::info!(CAT, imp = self, "Pulling entire file");

                self.obj().set_min_frame_size(*size as u32);
            } else {
                gst::info!(
                    CAT,
                    imp = self,
                    "File too large, will read it piece by piece"
                );
            }
        }

        let mut state = self.state.borrow_mut();
        *state = State::default();

        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        gst::info!(CAT, imp = self, "Stopping");

        let mut state = self.state.borrow_mut();
        *state = State::default();

        Ok(())
    }

    fn handle_frame(
        &self,
        frame: gst_base::BaseParseFrame,
    ) -> Result<(gst::FlowSuccess, u32), gst::FlowError> {
        let buffer = frame.buffer().expect("buffer");

        let map = buffer.map_readable().map_err(|_| {
            gst::element_imp_error!(
                self,
                gst::CoreError::Failed,
                ["Failed to map input buffer readable"]
            );
            gst::FlowError::Error
        })?;

        let data = map.as_slice();

        if data.len() < MIN_PNG_FRAME_SIZE {
            gst::trace!(
                CAT,
                imp = self,
                "Not enough data: {} bytes, but need at least {MIN_PNG_FRAME_SIZE} bytes",
                data.len()
            );
            return Ok((gst::FlowSuccess::Ok, 0));
        }

        let mut state = self.state.borrow_mut();

        if !data.starts_with(PNG_SIGNATURE.as_slice()) {
            gst::debug!(
                CAT,
                imp = self,
                "Data does not start with PNG signature, re-syncing ..."
            );

            let signature_len = PNG_SIGNATURE.len();

            let offset = data
                .windows(signature_len)
                .enumerate()
                .find(|(_, w)| *w == PNG_SIGNATURE)
                .map(|(pos, _)| pos);

            let bytes_to_skip = match offset {
                // No match means that either we didn't have enough data or the marker wasn't found
                None => data.len().saturating_sub(signature_len),
                Some(offset) => offset,
            } as u32;

            state.bytes_skipped_waiting_for_sync += bytes_to_skip as usize;

            gst::trace!(
                CAT,
                imp = self,
                "bytes skipped so far waiting for sync: {}",
                state.bytes_skipped_waiting_for_sync
            );

            // Make sure we don't skip bytes forever
            if state.bytes_skipped_waiting_for_sync > MAX_ALLOWED_FRAME_SIZE as usize {
                gst::element_imp_error!(
                    self,
                    gst::StreamError::Decode,
                    ["No PNG image marker found"]
                );
                return Err(gst::FlowError::Error);
            }

            return Ok((gst::FlowSuccess::Ok, bytes_to_skip));
        }

        state.bytes_skipped_waiting_for_sync = 0;

        // Start from 0 so the chunk offsets printed are zero-based too
        let mut r = ByteReader::endian(Cursor::new(&data), BigEndian);

        // Skip PNG signature
        r.skip(8).unwrap();

        let mut resolution = None;

        let frame_size = 'parse_loop: loop {
            let pos = r.stream_position().expect("position");

            let mut chunk_id = [0u8; 4];

            let Ok(chunk_len) = r.read::<u32>() else {
                gst::trace!(
                    CAT,
                    imp = self,
                    "Need more data @ {pos}, have {}",
                    data.len()
                );
                return Ok((gst::FlowSuccess::Ok, 0));
            };

            if r.read_bytes(&mut chunk_id).is_err() {
                gst::trace!(
                    CAT,
                    imp = self,
                    "Need more data @ {pos}, have {}",
                    data.len()
                );
                return Ok((gst::FlowSuccess::Ok, 0));
            };

            gst::log!(
                CAT,
                imp = self,
                "{} chunk @ {pos}, {chunk_len} bytes",
                Fourcc(chunk_id)
            );

            const LEN_LEN: u64 = 4;
            const CID_LEN: u64 = 4;
            const CRC_LEN: u64 = 4;

            let min_extra_size_needed = if chunk_id == CHUNK_ID_IEND { 0 } else { 12 };

            let size_needed = pos
                .checked_add(chunk_len as u64)
                .and_then(|n| n.checked_add(LEN_LEN))
                .and_then(|n| n.checked_add(CID_LEN))
                .and_then(|n| n.checked_add(CRC_LEN))
                .and_then(|n| n.checked_add(min_extra_size_needed))
                .filter(|&n| n <= u32::MAX as u64);

            let size_needed = size_needed.ok_or_else(|| {
                gst::element_imp_error!(
                    self,
                    gst::StreamError::Decode,
                    ["Chunk length overflow, corrupted file"]
                );

                gst::FlowError::Error
            })?;

            gst::trace!(CAT, imp = self, "Need {size_needed}, have {}", data.len());

            // Check for a reasonable maximum size smaller than 4GB
            if size_needed > MAX_ALLOWED_FRAME_SIZE {
                gst::element_imp_error!(
                    self,
                    gst::StreamError::Decode,
                    ["Image size exceeds allowed maximum size of {MAX_ALLOWED_FRAME_SIZE} bytes"]
                );
                return Err(gst::FlowError::Error);
            }

            if size_needed > data.len() as u64 {
                gst::log!(
                    CAT,
                    imp = self,
                    "Need more data: need {size_needed} bytes, have only {} bytes",
                    data.len(),
                );

                self.obj().set_min_frame_size(size_needed as u32);

                return Ok((gst::FlowSuccess::Ok, 0));
            }

            if chunk_id == CHUNK_ID_IHDR {
                if chunk_len < 13 {
                    gst::error!(
                        CAT,
                        imp = self,
                        "Short image header, have {chunk_len} bytes, but need at least 13 bytes"
                    );

                    gst::element_imp_error!(
                        self,
                        gst::StreamError::Decode,
                        ["Invalid image header"]
                    );
                    return Err(gst::FlowError::Error);
                }

                let hdr_off = (pos + LEN_LEN + CID_LEN) as usize;
                let mut hdr = ByteReader::endian(Cursor::new(&data[hdr_off..]), BigEndian);

                // This can't really fail, we checked the header size already above
                let (width, height) = (
                    hdr.read::<u32>().expect("width"),
                    hdr.read::<u32>().expect("height"),
                );

                if width == 0 || width > i32::MAX as u32 || height == 0 || height > i32::MAX as u32
                {
                    gst::element_imp_error!(
                        self,
                        gst::StreamError::Decode,
                        ["Invalid image resolution"]
                    );
                    return Err(gst::FlowError::Error);
                }

                gst::log!(CAT, imp = self, "Resolution: {width}x{height}px");

                // Check for a reasonable maximum resolution
                if width > MAX_ALLOWED_WIDTH || height > MAX_ALLOWED_HEIGHT {
                    gst::element_imp_error!(
                        self,
                        gst::StreamError::Decode,
                        [
                            "Image resolution exceeds allowed maximum of {MAX_ALLOWED_WIDTH}x{MAX_ALLOWED_HEIGHT}px"
                        ]
                    );
                    return Err(gst::FlowError::Error);
                }

                resolution = Some((width as i32, height as i32));

                // We now have everything we need. If the input is parsed already, we can just push
                // the frame out as-is, no need to traverse all the chunks until IEND is found.
                if state.input_is_framed {
                    gst::log!(
                        CAT,
                        imp = self,
                        "Input is framed already, no need to scan for the IEND chunk"
                    );

                    break 'parse_loop data.len() as u64;
                }
            }

            // Skip chunk + CRC
            r.skip(chunk_len + 4).expect("checked size needed above");

            if chunk_id == CHUNK_ID_IEND {
                break 'parse_loop r.stream_position().expect("position");
            }
        };

        drop(map);

        let Some(resolution) = resolution else {
            gst::element_imp_error!(
                self,
                gst::StreamError::Decode,
                ["PNG image without header chunk"]
            );

            return Err(gst::FlowError::Error);
        };

        gst::log!(
            CAT,
            imp = self,
            "Have frame of {frame_size} bytes, {}x{}",
            resolution.0,
            resolution.1,
        );

        // First frame?
        if state.resolution.is_none() {
            use gst_pbutils::functions::pb_utils_add_codec_description_to_tag_list_for_tag;

            // This seems a bit silly, could just hard-code the video codec tag to PNG
            let mut tags = gst::TagList::new();
            let tags_ref = tags.make_mut();

            let _ = pb_utils_add_codec_description_to_tag_list_for_tag::<gst::tags::VideoCodec>(
                tags_ref,
                &gst::Caps::new_empty_simple("image/png"),
            );

            gst::log!(CAT, imp = self, "Codec tag: {tags}");

            self.obj()
                .merge_tags(Some(&tags), gst::TagMergeMode::Replace)
        }

        // Do we need to update the output caps?
        if state.resolution != Some(resolution) {
            let input_caps_s = state.input_caps.as_ref().and_then(|c| c.structure(0));

            let framerate = if let Some(s) = input_caps_s
                && let Ok(framerate) = s.get::<gst::Fraction>("framerate")
            {
                gst::info!(CAT, imp = self, "Framerate: {framerate}, sink_caps: {s:?}");

                self.obj().set_frame_rate(framerate, 0, 0);

                Some(framerate)
            } else {
                gst::warning!(
                    CAT,
                    imp = self,
                    "No frame rate set, not found in input caps"
                );
                None
            };

            // Todo: are there more fields we should proxy from upstream caps?
            let caps = gst::Caps::builder("image/png")
                .field("width", resolution.0)
                .field("height", resolution.1)
                .field_if_some("framerate", framerate)
                .field_if_some(
                    "multiview-mode",
                    input_caps_s.and_then(|s| s.get::<&str>("multiview-mode").ok()),
                )
                .field_if_some(
                    "multiview-flags",
                    input_caps_s.and_then(|s| s.value("multiview-flags").cloned().ok()),
                )
                .field_if_some(
                    "pixel-aspect-ratio",
                    input_caps_s.and_then(|s| s.get::<gst::Fraction>("pixel-aspect-ratio").ok()),
                )
                .field("parsed", true)
                .build();

            // Ignore return value here. If the caps are not accepted we'll get a not-negotiated
            // flow error later when pushing the data, but if we get a failure here we don't know
            // the cause or whether it's a problem or not.
            let _ = self
                .obj()
                .src_pad()
                .push_event(gst::event::Caps::new(&caps));

            gst::info!(CAT, imp = self, "Output caps: {caps}");

            state.resolution = Some(resolution);
        }

        self.obj().set_min_frame_size(MIN_PNG_FRAME_SIZE as u32);

        self.obj().finish_frame(frame, frame_size as u32)?;

        Ok((gst::FlowSuccess::Ok, 0))
    }

    fn set_sink_caps(&self, caps: &gst::Caps) -> Result<(), gst::LoggableError> {
        gst::info!(CAT, imp = self, "Input caps: {caps}");

        let mut state = self.state.borrow_mut();
        state.input_caps = Some(caps.clone());

        let s = caps.structure(0).unwrap();

        state.input_is_framed = s.get::<bool>("parsed").unwrap_or(false);

        Ok(())
    }

    fn sink_event(&self, event: gst::Event) -> bool {
        use gst::EventView;

        #[allow(clippy::single_match)]
        match event.view() {
            EventView::StreamStart(_) | EventView::FlushStop(_) => {
                self.obj().set_min_frame_size(MIN_PNG_FRAME_SIZE as u32);

                let mut state = self.state.borrow_mut();
                state.bytes_skipped_waiting_for_sync = 0;
            }
            _ => (),
        }

        self.parent_sink_event(event)
    }
}
