// GStreamer RTP SVQ3 Payloader/Depayloader
//
// Copyright (C) 2026 Edward Hervey <edward@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! SVQ3 wire format: the payload header (§1), the SEQH codec configuration
//! record (§3), and the first-slice picture classifier (§4); section
//! numbers refer to SPEC.md alongside this file.

use bitstream_io::{BigEndian, BitRead, BitReader};

/// Size of the SVQ3 payload header. Layout (§1):
///
/// ```text
///  0                   1
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |0|C|S|E|0|0|0|0|B|R|R|R|R|R|R|R|
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
pub(crate) const PAYLOAD_HEADER_LEN: usize = 2;
/// The payload carries the SEQH configuration record, no picture data.
pub(crate) const CONFIG_FLAG: u8 = 0x40;
/// The payload contains the first byte of a picture.
pub(crate) const START_FLAG: u8 = 0x20;
/// The payload contains the last byte of a picture.
pub(crate) const END_FLAG: u8 = 0x10;

/// `C` excludes `S` and `E`: a configuration payload carries no picture
/// data, and a picture payload carries no configuration. Receivers must
/// discard payloads that violate either rule.
pub(crate) fn flags_are_valid(byte0: u8) -> bool {
    byte0 & CONFIG_FLAG == 0 || byte0 & (START_FLAG | END_FLAG) == 0
}

/// Picture type, read from the `slice_id` of the first slice (§4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PictureType {
    /// `slice_id` 0.
    Predicted,
    /// `slice_id` 1.
    Bidirectional,
    /// `slice_id` 2.
    Intra,
}

/// Classify a reassembled picture by the `slice_id` of its first slice.
///
/// A picture begins with the first slice's header: bits 6-5 give the
/// width `L` of the length field, the `L` bytes behind it the payload
/// size `S` (§4). Un-permuting moves the stored slice's last `L-1`
/// bytes to the front, so the first payload byte sits at `2` for `L = 1`
/// and at `2 + S` otherwise. The interleaved Exp-Golomb code of
/// `slice_id` (§4) starts at that byte's most significant bit and
/// needs at most three bits for the legal values; the watermark
/// obfuscation XORs into payload bytes 1-4 (§4) and leaves the first
/// byte untouched.
///
/// Returns `None` for a picture that begins with no parsable slice,
/// whose `slice_id` exceeds the legal range, or whose leading slice
/// would be empty.
pub(crate) fn picture_type(picture: &[u8]) -> Option<PictureType> {
    let (&header, rest) = picture.split_first()?;
    // The slice-header predicate of §4: a type bit in place and a
    // non-zero length-field width.
    if !matches!(header & 0x9F, 1 | 2) || header & 0x60 == 0 {
        return None;
    }
    let length_bytes = ((header >> 5) & 3) as usize;
    let payload_len = rest
        .get(..length_bytes)?
        .iter()
        .fold(0usize, |s, &b| (s << 8) | b as usize);
    if payload_len == 0 {
        return None;
    }
    // The stored slice begins behind the entire length field: its first
    // byte is `payload[L-1]`, and its trailing `L-1` bytes are
    // `payload[0 .. L-2]`.
    let stored = &rest[1..];
    if stored.len() < payload_len + length_bytes - 1 {
        return None;
    }
    let payload0 = if length_bytes > 1 {
        stored[payload_len]
    } else {
        stored[0]
    };
    match payload0 >> 5 {
        0b100..=0b111 => Some(PictureType::Predicted),
        0b011 => Some(PictureType::Intra),
        0b001 => Some(PictureType::Bidirectional),
        _ => None,
    }
}

/// Predefined picture sizes by `size_code` (§3). `size_code` 0 is
/// 160x120; the GStreamer C depayloader's 160x128 contradicts both FFmpeg
/// and the MultimediaWiki description and is treated as a bug.
const PREDEFINED_SIZES: [(u16, u16); 7] = [
    (160, 120),
    (128, 96),
    (176, 144),
    (352, 288),
    (704, 576),
    (240, 180),
    (320, 240),
];

#[derive(Debug, thiserror::Error)]
pub(crate) enum SeqhError {
    /// The record ends before the dimension fields it declares.
    #[error("SEQH record too short for its dimension fields")]
    Truncated,
    /// A `size_code` of 7 declares explicit dimensions; all others are
    /// predefined, so the record is inconsistent with every known encoder.
    #[error("SEQH record has unknown size_code {0}")]
    UnknownSizeCode(u8),
}

/// Extract the picture dimensions from a SEQH record.
pub(crate) fn dimensions(record: &[u8]) -> Result<(u16, u16), SeqhError> {
    let mut reader = BitReader::endian(record, BigEndian);

    let size_code = reader
        .read_unsigned_var::<u8>(3)
        .map_err(|_| SeqhError::Truncated)?;
    if size_code == 7 {
        let width = reader
            .read_unsigned_var::<u16>(12)
            .map_err(|_| SeqhError::Truncated)?;
        let height = reader
            .read_unsigned_var::<u16>(12)
            .map_err(|_| SeqhError::Truncated)?;
        Ok((width, height))
    } else {
        PREDEFINED_SIZES
            .get(size_code as usize)
            .copied()
            .ok_or(SeqhError::UnknownSizeCode(size_code))
    }
}

/// Wrap a bare SEQH record in the QuickTime atom layout the decoder
/// expects: `"SEQH"`, big-endian 32-bit record length, record (§3).
pub(crate) fn codec_data(record: &[u8]) -> gst::Buffer {
    let mut data = Vec::with_capacity(record.len() + 8);
    data.extend_from_slice(b"SEQH");
    data.extend_from_slice(&(record.len() as u32).to_be_bytes());
    data.extend_from_slice(record);
    gst::Buffer::from_mut_slice(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predefined_sizes() {
        for (code, (width, height)) in PREDEFINED_SIZES.into_iter().enumerate() {
            // size_code in the top 3 bits of the first record byte.
            let record = [((code as u8) << 5), 0, 0, 0];
            assert_eq!(dimensions(&record).unwrap(), (width, height));
        }
    }

    /// Explicit dimensions: 12-bit width and height follow the 3-bit code,
    /// straddling byte boundaries.
    #[test]
    fn explicit_dimensions() {
        // code 7, width 640 (0b001010000000), height 335 (0b000101001111):
        // 111_001010000000_000101001111 grouped into bytes (zero-padded).
        let record = [0xE5, 0x00, 0x29, 0xE0];
        assert_eq!(dimensions(&record).unwrap(), (640, 335));

        // Corpus size 480x260: 111_000111100000_000100000100.
        let record = [0xE3, 0xC0, 0x20, 0x80];
        assert_eq!(dimensions(&record).unwrap(), (480, 260));
    }

    #[test]
    fn truncated_record() {
        // size_code 7 without the 24 dimension bits.
        assert!(matches!(dimensions(&[0xE0]), Err(SeqhError::Truncated)));
        assert!(matches!(
            dimensions(&[0xE0, 0x01, 0x02]),
            Err(SeqhError::Truncated)
        ));
        // Not even the size_code fits.
        assert!(matches!(dimensions(&[]), Err(SeqhError::Truncated)));
    }

    #[test]
    fn codec_data_atom_layout() {
        gst::init().unwrap();
        let record = [0x81, 0x23, 0x45];
        let buf = codec_data(&record);
        let map = buf.map_readable().unwrap();
        assert_eq!(
            map.as_slice(),
            &[b'S', b'E', b'Q', b'H', 0, 0, 0, 3, 0x81, 0x23, 0x45]
        );
    }
}
