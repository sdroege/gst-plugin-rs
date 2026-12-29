// Copyright (C) 2022 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use crate::av1::util::{av1_seq_level_idx, av1_tier};
use crate::isobmff::flac::parse_flac_stream_header;
use crate::isobmff::fmp4mux::boxes::write_mvex;
use crate::isobmff::uncompressed::write_uncompressed_sample_entries;
use crate::isobmff::{CAT, ChnlLayoutInfo, Chunk, Variant, ac3, eac3};
use crate::isobmff::{
    PresentationConfiguration, TrackConfiguration, is_aac_caps, is_opus_caps,
    resolve_original_caps, transform_matrix::IDENTITY_MATRIX,
};
use anyhow::{Context, Error, bail};
use gst::prelude::MulDiv;

pub(crate) const FULL_BOX_VERSION_0: u8 = 0;
pub(crate) const FULL_BOX_VERSION_1: u8 = 1;

pub(crate) const FULL_BOX_FLAGS_NONE: u32 = 0;

pub(crate) fn write_box<T, F: FnOnce(&mut Vec<u8>) -> Result<T, Error>>(
    vec: &mut Vec<u8>,
    fourcc: impl std::borrow::Borrow<[u8; 4]>,
    content_func: F,
) -> Result<T, Error> {
    // Write zero size ...
    let size_pos = vec.len();
    vec.extend([0u8; 4]);
    vec.extend(fourcc.borrow());

    let res = content_func(vec)?;

    // ... and update it here later.
    let size: u32 = vec
        .len()
        .checked_sub(size_pos)
        .expect("vector shrunk")
        .try_into()
        .context("too big box content")?;
    vec[size_pos..][..4].copy_from_slice(&size.to_be_bytes());

    Ok(res)
}

pub(crate) fn write_full_box<T, F: FnOnce(&mut Vec<u8>) -> Result<T, Error>>(
    vec: &mut Vec<u8>,
    fourcc: impl std::borrow::Borrow<[u8; 4]>,
    version: u8,
    flags: u32,
    content_func: F,
) -> Result<T, Error> {
    write_box(vec, fourcc, move |vec| {
        assert_eq!(flags >> 24, 0);
        vec.extend(((u32::from(version) << 24) | flags).to_be_bytes());
        content_func(vec)
    })
}

/// Creates `ftyp` box
pub(crate) fn create_ftyp(
    major_brand: [u8; 4],
    minor_version: u32,
    compatible_brands: Vec<[u8; 4]>,
) -> Result<gst::Buffer, Error> {
    let mut v = vec![];
    write_ftyp(&mut v, major_brand, minor_version, compatible_brands)?;

    Ok(gst::Buffer::from_mut_slice(v))
}

pub(crate) fn write_ftyp(
    v: &mut Vec<u8>,
    major_brand: [u8; 4],
    minor_version: u32,
    compatible_brands: Vec<[u8; 4]>,
) -> Result<(), Error> {
    write_box(v, b"ftyp", |v| {
        // major brand
        v.extend(major_brand);
        v.extend(minor_version.to_be_bytes());
        // compatible brands
        v.extend(compatible_brands.into_iter().flatten());

        Ok(())
    })?;
    Ok(())
}

/// Creates `mdat` box *header*.
pub(crate) fn create_mdat_header_non_frag(size: Option<u64>) -> Result<gst::Buffer, Error> {
    let mut v = vec![];

    if let Some(size) = size {
        if let Ok(size) = u32::try_from(size + 8) {
            v.extend(8u32.to_be_bytes());
            v.extend(b"free");
            v.extend(size.to_be_bytes());
            v.extend(b"mdat");
        } else {
            v.extend(1u32.to_be_bytes());
            v.extend(b"mdat");
            v.extend((size + 16).to_be_bytes());
        }
    } else {
        v.extend(8u32.to_be_bytes());
        v.extend(b"free");
        v.extend(0u32.to_be_bytes());
        v.extend(b"mdat");
    }

    Ok(gst::Buffer::from_mut_slice(v))
}

#[derive(Default, Clone)]
pub(crate) struct MoovWriteOptions {
    /// Number of zero bytes to add inside the padding box. The box header is not included.
    pub(crate) free_padding: Option<usize>,
    pub(crate) edit_entry_limits: Option<Vec<usize>>,
}

/// Creates `ftype` (if fragmented) and `moov` box
pub(crate) fn create_moov(
    cfg: PresentationConfiguration,
    minor_version: u32,
    major_brand: Option<[u8; 4]>,
    compatible_brands: Option<Vec<[u8; 4]>>,
) -> Result<gst::Buffer, Error> {
    create_moov_with_options(
        &cfg,
        minor_version,
        major_brand,
        compatible_brands,
        MoovWriteOptions::default(),
    )
}

pub(crate) fn create_moov_with_options(
    cfg: &PresentationConfiguration,
    minor_version: u32,
    major_brand: Option<[u8; 4]>,
    compatible_brands: Option<Vec<[u8; 4]>>,
    options: MoovWriteOptions,
) -> Result<gst::Buffer, Error> {
    let mut v = vec![];

    if cfg.variant.is_fragmented()
        && let (Some(brand), Some(compatible_brands)) = (major_brand, compatible_brands)
    {
        write_ftyp(&mut v, brand, minor_version, compatible_brands)?;
    }

    write_box(&mut v, b"moov", |v| write_moov(v, cfg, &options))?;

    if cfg.variant == Variant::ONVIF {
        write_onvif_metabox(cfg, &mut v)?;
    }

    Ok(gst::Buffer::from_mut_slice(v))
}

fn write_moov(
    v: &mut Vec<u8>,
    cfg: &PresentationConfiguration,
    options: &MoovWriteOptions,
) -> Result<(), Error> {
    use gst::glib;

    let base = glib::DateTime::from_utc(1904, 1, 1, 0, 0, 0.0)?;
    let now = glib::DateTime::now_utc()?;
    let creation_time =
        u64::try_from(now.difference(&base).as_seconds()).expect("time before 1904");

    let tracks = cfg
        .tracks
        .iter()
        .enumerate()
        .map(|(idx, stream)| TrackBoxData::new(cfg, stream, idx, options))
        .collect::<Result<Vec<_>, _>>()?;

    write_full_box(v, b"mvhd", FULL_BOX_VERSION_1, FULL_BOX_FLAGS_NONE, |v| {
        write_mvhd(v, cfg, &tracks, creation_time)
    })?;

    // The first video-like track, used below to link it to ONVIF metadata tracks
    // via a `cdsc` track reference.
    let first_video_track_idx = cfg.tracks.iter().position(|s| s.is_video_track());

    for (idx, (stream, track)) in cfg.tracks.iter().zip(&tracks).enumerate() {
        write_box(v, b"trak", |v| {
            let mut references = Vec::new();

            // Reference the video track for ONVIF metadata tracks
            if let Some(first_video_track_idx) = first_video_track_idx
                && (cfg.variant == Variant::FragmentedONVIF || cfg.variant == Variant::ONVIF)
                && stream.is_onvif_metadata()
            {
                references.push(TrackReference {
                    reference_type: *b"cdsc",
                    track_ids: vec![first_video_track_idx as u32 + 1],
                });
            }

            write_trak(v, cfg, idx, stream, track, creation_time, &references)
        })?;
    }

    if cfg.variant.is_fragmented() {
        write_box(v, b"mvex", |v| write_mvex(v, cfg, options))?;
    }

    if let Some(padding) = options.free_padding {
        write_box(v, b"free", |v| {
            let new_len = v.len().checked_add(padding).context("too big free box")?;
            v.resize(new_len, 0);
            Ok(())
        })?;
    }

    Ok(())
}

const TKHD_FLAGS_TRACK_ENABLED: u32 = 0x1;
const TKHD_FLAGS_TRACK_IN_MOVIE: u32 = 0x2;
const TKHD_FLAGS_TRACK_IN_PREVIEW: u32 = 0x4;

fn write_trak(
    v: &mut Vec<u8>,
    cfg: &PresentationConfiguration,
    idx: usize,
    stream: &TrackConfiguration,
    track: &TrackBoxData,
    creation_time: u64,
    references: &[TrackReference],
) -> Result<(), Error> {
    write_full_box(
        v,
        b"tkhd",
        FULL_BOX_VERSION_1,
        TKHD_FLAGS_TRACK_ENABLED | TKHD_FLAGS_TRACK_IN_MOVIE | TKHD_FLAGS_TRACK_IN_PREVIEW,
        |v| write_tkhd(v, idx, stream, track.duration_ticks, creation_time),
    )?;

    // TODO: write edts optionally for negative DTS instead of offsetting the DTS
    write_box(v, b"mdia", |v| write_mdia(v, cfg, stream, creation_time))?;

    if let Some(entries) = &track.elst_entries {
        write_box(v, b"edts", |v| write_elst(v, entries))?;
    }

    if !references.is_empty() {
        write_box(v, b"tref", |v| write_tref(v, references))?;
    }

    Ok(())
}

fn write_mdia(
    v: &mut Vec<u8>,
    cfg: &PresentationConfiguration,
    stream: &TrackConfiguration,
    creation_time: u64,
) -> Result<(), Error> {
    write_full_box(v, b"mdhd", FULL_BOX_VERSION_1, FULL_BOX_FLAGS_NONE, |v| {
        write_mdhd(v, cfg, stream, creation_time)
    })?;

    write_full_box(v, b"hdlr", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_hdlr_for_stream(v, stream)
    })?;

    // TODO: write elng if needed

    write_box(v, b"minf", |v| write_minf(v, cfg, stream))?;

    Ok(())
}

fn write_minf(
    v: &mut Vec<u8>,
    cfg: &PresentationConfiguration,
    stream: &TrackConfiguration,
) -> Result<(), Error> {
    if stream.is_video_track() {
        // Flags are always 1 for unspecified reasons
        write_full_box(v, b"vmhd", FULL_BOX_VERSION_0, 1, write_vmhd)?;
    } else if stream.is_audio_track() {
        write_full_box(
            v,
            b"smhd",
            FULL_BOX_VERSION_0,
            FULL_BOX_FLAGS_NONE,
            write_smhd,
        )?;
    } else if stream.is_metadata_track() {
        write_full_box(v, b"nmhd", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |_v| {
            Ok(())
        })?;
    } else {
        unreachable!()
    }

    write_box(v, b"dinf", write_dinf)?;

    write_box(v, b"stbl", |v| {
        write_stbl(v, stream, cfg.variant.is_fragmented())
    })?;

    Ok(())
}

/// Sample group numbers within a fragment start at 0x10001 (ISO 14496-12, section 8.9.4).
const FRAGMENT_GROUP_INDEX_BASE: u32 = 0x10000;

pub(crate) fn roll_runs(distances: &[i16]) -> (Vec<(u32, u32)>, Vec<i16>) {
    roll_runs_with_index_base(distances, 0)
}

pub(crate) fn fragment_roll_runs(distances: &[i16]) -> (Vec<(u32, u32)>, Vec<i16>) {
    roll_runs_with_index_base(distances, FRAGMENT_GROUP_INDEX_BASE)
}

fn roll_runs_with_index_base(
    distances: &[i16],
    group_index_base: u32,
) -> (Vec<(u32, u32)>, Vec<i16>) {
    let mut runs: Vec<(u32, u32, i16)> = Vec::new();
    let mut descriptions = Vec::new();

    for &distance in distances {
        if let Some(last) = runs.last_mut()
            && last.2 == distance
        {
            last.0 += 1;
            continue;
        }

        let group_index = if distance == 0 {
            0
        } else {
            descriptions.push(distance);
            group_index_base + descriptions.len() as u32
        };
        runs.push((1, group_index, distance));
    }

    (
        runs.into_iter()
            .map(|(count, group, _)| (count, group))
            .collect(),
        descriptions,
    )
}

pub(crate) fn write_roll_boxes(
    v: &mut Vec<u8>,
    runs: &[(u32, u32)],
    distances: &[i16],
) -> Result<(), Error> {
    if runs.is_empty() || distances.is_empty() {
        return Ok(());
    }

    write_full_box(v, b"sgpd", FULL_BOX_VERSION_1, FULL_BOX_FLAGS_NONE, |v| {
        v.extend(*b"roll");
        v.extend(2u32.to_be_bytes());
        v.extend((distances.len() as u32).to_be_bytes());
        for distance in distances {
            v.extend(distance.to_be_bytes());
        }
        Ok(())
    })?;

    write_full_box(v, b"sbgp", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        v.extend(*b"roll");
        v.extend((runs.len() as u32).to_be_bytes());
        for &(sample_count, group_index) in runs {
            v.extend(sample_count.to_be_bytes());
            v.extend(group_index.to_be_bytes());
        }
        Ok(())
    })
}

fn opus_roll_distances(durations: &[u32], timescale: u32) -> Vec<i16> {
    let mut history = std::collections::VecDeque::new();
    let mut distances = Vec::with_capacity(durations.len());
    for &duration in durations {
        distances.push(crate::isobmff::opus_roll_distance(&history, timescale));
        history.push_back(duration);
        // The roll distance calculation looks back at most 32 packets.
        if history.len() > 32 {
            history.pop_front();
        }
    }
    distances
}

pub(crate) fn write_stbl(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    is_fragmented: bool,
) -> Result<(), Error> {
    write_full_box(v, b"stsd", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_stsd(v, stream)
    })?;

    write_full_box(v, b"stts", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_stts(v, stream, is_fragmented)
    })?;

    // If there are any composition time offsets we need to write the ctts box. If any are negative
    // we need to write version 1 of the box, otherwise version 0 is sufficient.
    let mut need_ctts = None;
    if stream.delta_frames.requires_dts() {
        for composition_time_offset in stream.chunks.iter().flat_map(|c| {
            c.samples.iter().map(|b| {
                b.composition_time_offset
                    .expect("not all samples have a composition time offset")
            })
        }) {
            if composition_time_offset < 0 {
                need_ctts = Some(1);
                break;
            } else if composition_time_offset != 0 {
                need_ctts = Some(0);
            }
        }
    }

    if let Some(need_ctts) = need_ctts {
        let version = if need_ctts == 0 {
            FULL_BOX_VERSION_0
        } else {
            FULL_BOX_VERSION_1
        };

        write_full_box(v, b"ctts", version, FULL_BOX_FLAGS_NONE, |v| {
            write_ctts(v, stream, version)
        })?;

        write_full_box(v, b"cslg", FULL_BOX_VERSION_1, FULL_BOX_FLAGS_NONE, |v| {
            write_cslg(v, stream)
        })?;
    }

    // If any sample is not a sync point, write the stss box
    if !stream.delta_frames.intra_only() {
        let should_write_stss = is_fragmented
            || stream
                .chunks
                .iter()
                .flat_map(|c| c.samples.iter())
                .any(|b| !b.sync_point);

        if should_write_stss {
            write_full_box(v, b"stss", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
                write_stss(v, stream, is_fragmented)
            })?;
        }
    }

    write_full_box(v, b"stsz", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_stsz(v, stream, is_fragmented)
    })?;

    write_full_box(v, b"stsc", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_stsc(v, stream, is_fragmented)
    })?;

    if !is_fragmented && stream.chunks.last().unwrap().offset > u32::MAX as u64 {
        write_full_box(v, b"co64", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
            write_stco(v, stream, true, is_fragmented)
        })?;
    } else {
        write_full_box(v, b"stco", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
            write_stco(v, stream, false, is_fragmented)
        })?;
    }

    if !is_fragmented {
        let sample_count = stream.chunks.iter().map(|c| c.samples.len()).sum::<usize>();
        let sample_count = u32::try_from(sample_count).context("too many samples")?;
        if is_aac_caps(stream.caps()) && sample_count > 0 {
            write_roll_boxes(v, &[(sample_count, 1)], &[-1])?;
        } else if is_opus_caps(stream.caps()) && sample_count > 0 {
            let timescale = stream.to_timescale();
            let mut durations = Vec::with_capacity(sample_count as usize);
            for sample in stream.chunks.iter().flat_map(|c| c.samples.iter()) {
                let duration = match sample.duration_ticks {
                    Some(duration) => duration,
                    None => u32::try_from(
                        sample
                            .duration
                            .nseconds()
                            .mul_div_round(timescale as u64, gst::ClockTime::SECOND.nseconds())
                            .context("too big sample duration")?,
                    )
                    .context("too big sample duration")?,
                };
                durations.push(duration);
            }
            let distances = opus_roll_distances(&durations, timescale);
            let (runs, descriptions) = roll_runs(&distances);
            if !descriptions.is_empty() {
                write_roll_boxes(v, &runs, &descriptions)?;
            }
        }
    }

    for (auxiliary_information, data) in stream.auxiliary_info.iter() {
        if !data.entry_lengths.is_empty() {
            auxiliary_information.write_full_saiz(v, data)?;
            auxiliary_information.write_full_saio(v, data)?;
        }
    }

    Ok(())
}

fn write_stts(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    is_fragmented: bool,
) -> Result<(), Error> {
    if is_fragmented {
        // Entry count
        v.extend(0u32.to_be_bytes());
    } else {
        let timescale = stream.trak_timescale;

        let entry_count_position = v.len();
        // Entry count, rewritten in the end
        v.extend(0u32.to_be_bytes());

        let mut last_duration: Option<u32> = None;
        let mut sample_count = 0u32;
        let mut num_entries = 0u32;
        for sample in stream.chunks.iter().flat_map(|c| c.samples.iter()) {
            let duration = match sample.duration_ticks {
                Some(duration) => duration,
                None => u32::try_from(
                    sample
                        .duration
                        .nseconds()
                        .mul_div_round(timescale as u64, gst::ClockTime::SECOND.nseconds())
                        .context("too big sample duration")?,
                )
                .context("too big sample duration")?,
            };

            if last_duration != Some(duration) {
                if let Some(last_duration) = last_duration {
                    v.extend(sample_count.to_be_bytes());
                    v.extend(last_duration.to_be_bytes());
                    num_entries += 1;
                }

                last_duration = Some(duration);
                sample_count = 1;
            } else {
                sample_count += 1;
            }
        }

        if let Some(last_duration) = last_duration {
            v.extend(sample_count.to_be_bytes());
            v.extend(last_duration.to_be_bytes());
            num_entries += 1;
        }

        // Rewrite entry count
        v[entry_count_position..][..4].copy_from_slice(&num_entries.to_be_bytes());
    }

    Ok(())
}

fn write_ctts(v: &mut Vec<u8>, stream: &TrackConfiguration, version: u8) -> Result<(), Error> {
    let timescale = stream.trak_timescale;

    let entry_count_position = v.len();
    // Entry count, rewritten in the end
    v.extend(0u32.to_be_bytes());

    let mut last_composition_time_offset = None;
    let mut sample_count = 0u32;
    let mut num_entries = 0u32;
    for composition_time_offset in stream
        .chunks
        .iter()
        .flat_map(|c| c.samples.iter().map(|b| b.composition_time_offset))
    {
        let composition_time_offset = composition_time_offset
            .expect("not all samples have a composition time offset")
            .mul_div_round(timescale as i64, gst::ClockTime::SECOND.nseconds() as i64)
            .context("too big sample composition time offset")?;

        if last_composition_time_offset != Some(composition_time_offset) {
            if let Some(last_composition_time_offset) = last_composition_time_offset {
                v.extend(sample_count.to_be_bytes());
                if version == FULL_BOX_VERSION_0 {
                    let last_composition_time_offset = u32::try_from(last_composition_time_offset)
                        .context("too big sample composition time offset")?;

                    v.extend(last_composition_time_offset.to_be_bytes());
                } else {
                    let last_composition_time_offset = i32::try_from(last_composition_time_offset)
                        .context("too big sample composition time offset")?;
                    v.extend(last_composition_time_offset.to_be_bytes());
                }
                num_entries += 1;
            }

            last_composition_time_offset = Some(composition_time_offset);
            sample_count = 1;
        } else {
            sample_count += 1;
        }
    }

    if let Some(last_composition_time_offset) = last_composition_time_offset {
        v.extend(sample_count.to_be_bytes());
        if version == FULL_BOX_VERSION_0 {
            let last_composition_time_offset = u32::try_from(last_composition_time_offset)
                .context("too big sample composition time offset")?;

            v.extend(last_composition_time_offset.to_be_bytes());
        } else {
            let last_composition_time_offset = i32::try_from(last_composition_time_offset)
                .context("too big sample composition time offset")?;
            v.extend(last_composition_time_offset.to_be_bytes());
        }
        num_entries += 1;
    }

    // Rewrite entry count
    v[entry_count_position..][..4].copy_from_slice(&num_entries.to_be_bytes());

    Ok(())
}

fn write_cslg(v: &mut Vec<u8>, stream: &TrackConfiguration) -> Result<(), Error> {
    let timescale = stream.trak_timescale;

    let (min_ctts, max_ctts) = stream
        .chunks
        .iter()
        .flat_map(|c| {
            c.samples.iter().map(|b| {
                b.composition_time_offset
                    .expect("not all samples have a composition time offset")
            })
        })
        .fold((None, None), |(min, max), ctts| {
            (
                if min.is_none_or(|min| ctts < min) {
                    Some(ctts)
                } else {
                    min
                },
                if max.is_none_or(|max| ctts > max) {
                    Some(ctts)
                } else {
                    max
                },
            )
        });
    let min_ctts = min_ctts
        .unwrap()
        .mul_div_round(timescale as i64, gst::ClockTime::SECOND.nseconds() as i64)
        .context("too big composition time offset")?;
    let max_ctts = max_ctts
        .unwrap()
        .mul_div_round(timescale as i64, gst::ClockTime::SECOND.nseconds() as i64)
        .context("too big composition time offset")?;

    // Composition to DTS shift
    v.extend((-min_ctts).to_be_bytes());

    // least decode to display delta
    v.extend(min_ctts.to_be_bytes());

    // greatest decode to display delta
    v.extend(max_ctts.to_be_bytes());

    // composition start time
    let composition_start_time = stream
        .earliest_pts
        .nseconds()
        .mul_div_round(timescale as u64, gst::ClockTime::SECOND.nseconds())
        .context("too earliest PTS")?;
    v.extend(composition_start_time.to_be_bytes());

    // composition end time
    let composition_end_time = stream
        .end_pts
        .nseconds()
        .mul_div_round(timescale as u64, gst::ClockTime::SECOND.nseconds())
        .context("too end PTS")?;
    v.extend(composition_end_time.to_be_bytes());

    Ok(())
}

fn write_stss(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    is_fragmented: bool,
) -> Result<(), Error> {
    if is_fragmented {
        // Entry count
        v.extend(0u32.to_be_bytes());
    } else {
        let entry_count_position = v.len();
        // Entry count, rewritten in the end
        v.extend(0u32.to_be_bytes());

        let mut num_entries = 0u32;
        for (idx, _sync_point) in stream
            .chunks
            .iter()
            .flat_map(|c| c.samples.iter().map(|b| b.sync_point))
            .enumerate()
            .filter(|(_idx, sync_point)| *sync_point)
        {
            v.extend((idx as u32 + 1).to_be_bytes());
            num_entries += 1;
        }

        // Rewrite entry count
        v[entry_count_position..][..4].copy_from_slice(&num_entries.to_be_bytes());
    }

    Ok(())
}

fn write_stsz(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    is_fragmented: bool,
) -> Result<(), Error> {
    if is_fragmented {
        // Sample size
        v.extend(0u32.to_be_bytes());

        // Sample count
        v.extend(0u32.to_be_bytes());
    } else {
        let first_sample_size = stream.chunks[0].samples[0].size;

        if stream
            .chunks
            .iter()
            .flat_map(|c| c.samples.iter().map(|b| b.size))
            .all(|size| size == first_sample_size)
        {
            // Sample size
            v.extend(first_sample_size.to_be_bytes());

            // Sample count
            let sample_count = stream
                .chunks
                .iter()
                .map(|c| c.samples.len() as u32)
                .sum::<u32>();
            v.extend(sample_count.to_be_bytes());
        } else {
            // Sample size
            v.extend(0u32.to_be_bytes());

            // Sample count, will be rewritten later
            let sample_count_position = v.len();
            let mut sample_count = 0u32;
            v.extend(0u32.to_be_bytes());

            for size in stream
                .chunks
                .iter()
                .flat_map(|c| c.samples.iter().map(|b| b.size))
            {
                v.extend(size.to_be_bytes());
                sample_count += 1;
            }

            v[sample_count_position..][..4].copy_from_slice(&sample_count.to_be_bytes());
        }
    }

    Ok(())
}

fn split_by_sample_length_or_desc_idx(
    chunks: &[Chunk],
) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let mut current_idx = 0;

    std::iter::from_fn(move || {
        if current_idx >= chunks.len() {
            return None;
        }

        let group_start = current_idx;
        let first_chunk = &chunks[current_idx];
        let current_samples_len = first_chunk.samples.len();
        let current_desc_idx = first_chunk.samples.first().map(|s| s.sample_desc_idx);

        // Check if first chunk has uniform sample description index.
        // Sample description index cannot change in the middle of a
        // chunk, each chunk must have a single sample description
        // index.
        assert!(
            first_chunk
                .samples
                .windows(2)
                .all(|w| w[0].sample_desc_idx == w[1].sample_desc_idx)
        );

        current_idx += 1;

        // Find the end of this group
        while current_idx < chunks.len() {
            let chunk = &chunks[current_idx];
            let chunk_samples_len = chunk.samples.len();

            let all_same_desc_idx = chunk
                .samples
                .windows(2)
                .all(|w| w[0].sample_desc_idx == w[1].sample_desc_idx);
            let chunk_desc_idx = chunk.samples.first().map(|s| s.sample_desc_idx);

            if !all_same_desc_idx
                || current_desc_idx != chunk_desc_idx
                || current_samples_len != chunk_samples_len
            {
                break;
            }

            current_idx += 1;
        }

        Some(group_start..current_idx)
    })
}

fn write_stsc(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    is_fragmented: bool,
) -> Result<(), Error> {
    if is_fragmented {
        // Entry count
        v.extend(0u32.to_be_bytes());
    } else {
        let entry_count_position = v.len();
        // Entry count, rewritten in the end
        v.extend(0u32.to_be_bytes());

        let mut num_entries = 0u32;
        let mut first_chunk = 1u32;

        for range in split_by_sample_length_or_desc_idx(&stream.chunks) {
            let chunks = &stream.chunks[range];

            if let Some(first) = chunks.first() {
                let samples_per_chunk = first.samples.len() as u32;
                let sample_desc_idx = first.samples.first().unwrap().sample_desc_idx;

                v.extend(first_chunk.to_be_bytes());
                v.extend(samples_per_chunk.to_be_bytes());
                v.extend(sample_desc_idx.to_be_bytes());

                first_chunk += chunks.len() as u32;
                num_entries += 1;
            }
        }

        // Rewrite entry count
        v[entry_count_position..][..4].copy_from_slice(&num_entries.to_be_bytes());
    }

    Ok(())
}

fn write_stco(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    co64: bool,
    is_fragmented: bool,
) -> Result<(), Error> {
    if is_fragmented {
        // Entry count
        v.extend(0u32.to_be_bytes());
    } else {
        // Entry count
        v.extend((stream.chunks.len() as u32).to_be_bytes());

        for chunk in &stream.chunks {
            if co64 {
                v.extend(chunk.offset.to_be_bytes());
            } else {
                v.extend(u32::try_from(chunk.offset).unwrap().to_be_bytes());
            }
        }
    }

    Ok(())
}

struct TrackReference {
    reference_type: [u8; 4],
    track_ids: Vec<u32>,
}

fn write_vmhd(v: &mut Vec<u8>) -> Result<(), Error> {
    // Graphics mode
    v.extend([0u8; 2]);

    // opcolor
    v.extend([0u8; 2 * 3]);

    Ok(())
}

fn write_smhd(v: &mut Vec<u8>) -> Result<(), Error> {
    // Balance
    v.extend([0u8; 2]);

    // Reserved
    v.extend([0u8; 2]);

    Ok(())
}

fn write_dinf(v: &mut Vec<u8>) -> Result<(), Error> {
    write_full_box(v, b"dref", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_dref(v)
    })?;

    Ok(())
}

const DREF_FLAGS_MEDIA_IN_SAME_FILE: u32 = 0x1;

fn write_dref(v: &mut Vec<u8>) -> Result<(), Error> {
    // Entry count
    v.extend(1u32.to_be_bytes());

    write_full_box(
        v,
        b"url ",
        FULL_BOX_VERSION_0,
        DREF_FLAGS_MEDIA_IN_SAME_FILE,
        |_v| Ok(()),
    )?;

    Ok(())
}

fn write_sample_entry_box<T, F: FnOnce(&mut Vec<u8>) -> Result<T, Error>>(
    v: &mut Vec<u8>,
    fourcc: impl std::borrow::Borrow<[u8; 4]>,
    content_func: F,
) -> Result<T, Error> {
    write_box(v, fourcc, move |v| {
        // Reserved
        v.extend([0u8; 6]);

        // Data reference index
        v.extend(1u16.to_be_bytes());

        content_func(v)
    })
}

fn write_dops(v: &mut Vec<u8>, caps: &gst::Caps) -> Result<(), Error> {
    let rate;
    let channels;
    let channel_mapping_family;
    let stream_count;
    let coupled_count;
    let pre_skip;
    let output_gain;
    let mut channel_mapping = [0; 256];

    match caps
        .structure(0)
        .unwrap()
        .get::<gst::ArrayRef>("streamheader")
        .ok()
        .and_then(|a| a.first().and_then(|v| v.get::<gst::Buffer>().ok()))
    {
        Some(header) => {
            (
                rate,
                channels,
                channel_mapping_family,
                stream_count,
                coupled_count,
                pre_skip,
                output_gain,
            ) = gst_pbutils::codec_utils_opus_parse_header(&header, Some(&mut channel_mapping))
                .unwrap();
        }
        _ => {
            (
                rate,
                channels,
                channel_mapping_family,
                stream_count,
                coupled_count,
            ) = gst_pbutils::codec_utils_opus_parse_caps(caps, Some(&mut channel_mapping)).unwrap();
            output_gain = 0;
            pre_skip = 0;
        }
    }

    write_box(v, b"dOps", move |v| {
        // Version number
        v.push(0);
        v.push(channels);
        v.extend(pre_skip.to_be_bytes());
        v.extend(rate.to_be_bytes());
        v.extend(output_gain.to_be_bytes());
        v.push(channel_mapping_family);
        if channel_mapping_family > 0 {
            v.push(stream_count);
            v.push(coupled_count);
            v.extend(&channel_mapping[..channels as usize]);
        }

        Ok(())
    })
}

fn write_xml_meta_data_sample_entry(
    v: &mut Vec<u8>,
    stream: &super::TrackConfiguration,
) -> Result<(), Error> {
    let s = stream.caps().structure(0).unwrap();
    let namespace = match s.name().as_str() {
        "application/x-onvif-metadata" => b"http://www.onvif.org/ver10/schema",
        _ => unreachable!(),
    };

    write_sample_entry_box(v, b"metx", move |v| {
        // content_encoding, empty string
        v.push(0);

        // namespace
        v.extend_from_slice(namespace);
        v.push(0);

        // schema_location, empty string list
        v.push(0);

        Ok(())
    })?;

    Ok(())
}

fn write_mvhd(
    v: &mut Vec<u8>,
    cfg: &PresentationConfiguration,
    tracks: &[TrackBoxData],
    creation_time: u64,
) -> Result<(), Error> {
    let timescale = cfg.to_timescale();
    // Creation time
    v.extend(creation_time.to_be_bytes());
    // Modification time
    v.extend(creation_time.to_be_bytes());
    // Timescale
    v.extend(timescale.to_be_bytes());

    // Duration
    // 8.2.2.3: the duration of the presentation is the duration of the longest
    // track. Fragmented tracks have a duration of 0 (8.3.2.1), so this is 0 as
    // recommended by 8.8.2.1; the MovieExtendsHeaderBox provides the overall
    // duration including fragments when written (8.8.2.1/8.8.2.3).
    let duration = tracks
        .iter()
        .map(|track| track.duration_ticks)
        .max()
        .unwrap_or(0);
    v.extend(duration.to_be_bytes());

    // Rate 1.0
    v.extend((1u32 << 16).to_be_bytes());
    // Volume 1.0
    v.extend((1u16 << 8).to_be_bytes());
    // Reserved
    v.extend([0u8; 2 + 2 * 4]);

    // Matrix
    v.extend(IDENTITY_MATRIX.iter().flatten());

    // Pre defined
    v.extend([0u8; 6 * 4]);

    // Next track id
    v.extend((cfg.tracks.len() as u32 + 1).to_be_bytes());

    Ok(())
}

pub(crate) fn write_hdlr_box(
    v: &mut Vec<u8>,
    handler_type: &[u8; 4],
    name: &str,
) -> Result<(), Error> {
    // Pre-defined
    v.extend([0u8; 4]);

    // Handler type
    v.extend(handler_type);

    // Reserved
    v.extend([0u8; 3 * 4]);

    // Name
    v.extend_from_slice(name.as_bytes());
    v.push(0);

    Ok(())
}

fn write_hdlr_for_stream(v: &mut Vec<u8>, stream: &TrackConfiguration) -> Result<(), Error> {
    let (handler_type, name) = if stream.is_video_track() {
        if stream.image_sequence {
            // See ISO/IEC 23008-12:2022 Section 7.2.2
            (b"pict", "PictureHandler")
        } else {
            (b"vide", "VideoHandler")
        }
    } else if stream.is_audio_track() {
        (b"soun", "SoundHandler")
    } else if stream.is_metadata_track() {
        (b"meta", "MetadataHandler")
    } else {
        unreachable!()
    };
    write_hdlr_box(v, handler_type, name)
}

fn find_width_and_height(caps: &[gst::Caps]) -> (u32, u32) {
    assert!(!caps.is_empty());

    // The width/height in the track header for video tracks should
    // be set to the one with the maximum number of pixels.
    // For compressed caps, width/height live inside original-caps.
    let resolved_caps: Vec<gst::Caps> = caps.iter().map(resolve_original_caps).collect();

    let (max_resolved, max_width, max_height, _) = resolved_caps
        .iter()
        .map(|c| {
            let s = c.structure(0).unwrap();
            let width = s.get::<i32>("width").unwrap() as u32;
            let height = s.get::<i32>("height").unwrap() as u32;
            let pixels = width as u64 * height as u64;

            (c, width, height, pixels)
        })
        .max_by_key(|(_, _, _, pixels)| *pixels)
        .unwrap();

    let par = max_resolved
        .structure(0)
        .unwrap()
        .get::<gst::Fraction>("pixel-aspect-ratio")
        .unwrap_or_else(|_| gst::Fraction::new(1, 1));

    let width = std::cmp::min(
        max_width
            .mul_div_round(par.numer() as u32, par.denom() as u32)
            .unwrap_or(u16::MAX as u32),
        u16::MAX as u32,
    );
    let height = std::cmp::min(max_height, u16::MAX as u32);

    (width, height)
}

// Per-track data derived once from the track configuration and shared by the
// `mvhd`, `tkhd` and `elst` boxes.
struct TrackBoxData {
    // The `elst` entries as `(edit_duration, media_time)` pairs, or `None` when
    // no edit list is written.
    elst_entries: Option<Vec<(u64, i64)>>,
    // The track duration in movie timescale ticks, as written to `tkhd` and
    // considered for the longest track in `mvhd`.
    duration_ticks: u64,
}

impl TrackBoxData {
    fn new(
        cfg: &PresentationConfiguration,
        stream: &TrackConfiguration,
        idx: usize,
        options: &MoovWriteOptions,
    ) -> Result<Self, Error> {
        // Only build the entries when an edit list is written. An empty list
        // is stored as `None`.
        let elst_entries = if cfg.write_edts {
            let mut entries = elst_entries(cfg, stream);
            if let Some(limit) = options
                .edit_entry_limits
                .as_ref()
                .and_then(|limits| limits.get(idx))
            {
                entries.truncate(*limit);
            }
            (!entries.is_empty()).then_some(entries)
        } else {
            None
        };

        // 8.3.2.1: for fragmented variants the duration only covers the media
        // in the enclosing MovieBox, of which there is none here.
        //
        // 8.3.2.3: otherwise it is the sum of the edit durations when an edit
        // list is written, and the media duration given in the MediaHeaderBox
        // converted into the movie timescale otherwise.
        let duration_ticks = if cfg.variant.is_fragmented() {
            0
        } else if let Some(entries) = &elst_entries {
            entries
                .iter()
                .map(|(edit_duration, _)| *edit_duration)
                .sum()
        } else {
            media_duration_ticks(stream)?
                .mul_div_round(cfg.to_timescale() as u64, stream.to_timescale() as u64)
                .context("too big track duration")?
        };

        Ok(Self {
            elst_entries,
            duration_ticks,
        })
    }
}

pub(crate) fn edit_entry_count(
    cfg: &PresentationConfiguration,
    stream: &TrackConfiguration,
    limit: Option<usize>,
) -> usize {
    if !cfg.write_edts {
        return 0;
    }

    let mut entries = elst_entries(cfg, stream);
    if let Some(limit) = limit {
        entries.truncate(limit);
    }
    entries.len()
}

fn write_tkhd(
    v: &mut Vec<u8>,
    idx: usize,
    stream: &TrackConfiguration,
    duration_ticks: u64,
    creation_time: u64,
) -> Result<(), Error> {
    // Creation time
    v.extend(creation_time.to_be_bytes());
    // Modification time
    v.extend(creation_time.to_be_bytes());
    // Track ID
    v.extend((idx as u32 + 1).to_be_bytes());
    // Reserved
    v.extend(0u32.to_be_bytes());
    // Duration, in movie timescale ticks (see `TrackBoxData`)
    v.extend(duration_ticks.to_be_bytes());
    // Reserved
    v.extend([0u8; 2 * 4]);

    // Layer
    v.extend(0u16.to_be_bytes());
    // Alternate group
    v.extend(0u16.to_be_bytes());

    // Volume
    if stream.is_audio_track() {
        v.extend((1u16 << 8).to_be_bytes());
    } else {
        v.extend(0u16.to_be_bytes());
    }

    // Reserved
    v.extend([0u8; 2]);

    // Per stream orientation matrix for video
    let matrix = if stream.caps_matches(|x| x.starts_with("video/") || x.starts_with("image/")) {
        stream.orientation
    } else {
        &crate::isobmff::transform_matrix::IDENTITY_MATRIX
    };
    v.extend(matrix.iter().flatten());

    // Width/height
    if stream.is_video_track() {
        let (width, height) = find_width_and_height(&stream.caps);

        v.extend((width << 16).to_be_bytes());
        v.extend((height << 16).to_be_bytes());
    } else {
        v.extend([0u8; 2 * 4]);
    }

    Ok(())
}

// The duration of the media in media timescale ticks, as written to `mdhd`.
fn media_duration_ticks(stream: &TrackConfiguration) -> Result<u64, Error> {
    let samples = stream.chunks.iter().flat_map(|c| c.samples.iter());
    if !samples
        .clone()
        .any(|sample| sample.duration_ticks.is_some())
    {
        return samples
            .map(|sample| sample.duration.nseconds())
            .sum::<u64>()
            .mul_div_round(
                stream.to_timescale() as u64,
                gst::ClockTime::SECOND.nseconds(),
            )
            .context("too big track duration");
    }

    let mut total = 0u64;
    for sample in samples {
        let ticks = match sample.duration_ticks {
            Some(ticks) => u64::from(ticks),
            None => sample
                .duration
                .nseconds()
                .mul_div_round(
                    stream.to_timescale() as u64,
                    gst::ClockTime::SECOND.nseconds(),
                )
                .context("too big track duration")?,
        };
        total = total.checked_add(ticks).context("too big track duration")?;
    }
    Ok(total)
}

fn write_mdhd(
    v: &mut Vec<u8>,
    cfg: &PresentationConfiguration,
    stream: &TrackConfiguration,
    creation_time: u64,
) -> Result<(), Error> {
    let timescale = stream.to_timescale();

    // Creation time
    v.extend(creation_time.to_be_bytes());
    // Modification time
    v.extend(creation_time.to_be_bytes());
    // Timescale
    v.extend(timescale.to_be_bytes());
    // Duration
    if cfg.variant.is_fragmented() {
        v.extend(0u64.to_be_bytes());
    } else {
        v.extend(media_duration_ticks(stream)?.to_be_bytes());
    }

    // Language as ISO-639-2/T
    if let Some(lang) = stream.language_code {
        v.extend(language_code(lang).to_be_bytes());
    } else {
        v.extend(language_code(b"und").to_be_bytes());
    }

    // Pre-defined
    v.extend([0u8; 2]);

    Ok(())
}

fn write_tref(v: &mut Vec<u8>, references: &[TrackReference]) -> Result<(), Error> {
    for reference in references {
        write_box(v, reference.reference_type, |v| {
            for track_id in &reference.track_ids {
                v.extend(track_id.to_be_bytes());
            }

            Ok(())
        })?;
    }

    Ok(())
}

fn language_code(lang: impl std::borrow::Borrow<[u8; 3]>) -> u16 {
    let lang = lang.borrow();

    assert!(lang.iter().all(u8::is_ascii_lowercase));

    (((lang[0] as u16 - 0x60) & 0x1F) << 10)
        + (((lang[1] as u16 - 0x60) & 0x1F) << 5)
        + ((lang[2] as u16 - 0x60) & 0x1F)
}

pub(crate) fn write_esds_aac(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    codec_data: &[u8],
) -> Result<(), Error> {
    let calculate_len = |mut len| {
        if len > 260144641 {
            bail!("too big descriptor length");
        }

        if len == 0 {
            return Ok(([0; 4], 1));
        }

        let mut idx = 0;
        let mut lens = [0u8; 4];
        while len > 0 {
            lens[idx] = ((if len > 0x7f { 0x80 } else { 0x00 }) | (len & 0x7f)) as u8;
            idx += 1;
            len >>= 7;
        }

        Ok((lens, idx))
    };

    write_full_box(
        v,
        b"esds",
        FULL_BOX_VERSION_0,
        FULL_BOX_FLAGS_NONE,
        move |v| {
            // Calculate all lengths bottom up

            // Decoder specific info
            let decoder_specific_info_len = calculate_len(codec_data.len())?;

            // Decoder config
            let decoder_config_len =
                calculate_len(13 + 1 + decoder_specific_info_len.1 + codec_data.len())?;

            // SL config
            let sl_config_len = calculate_len(1)?;

            // ES descriptor
            let es_descriptor_len = calculate_len(
                3 + 1
                    + decoder_config_len.1
                    + 13
                    + 1
                    + decoder_specific_info_len.1
                    + codec_data.len()
                    + 1
                    + sl_config_len.1
                    + 1,
            )?;

            // ES descriptor tag
            v.push(0x03);

            // Length
            v.extend_from_slice(&es_descriptor_len.0[..(es_descriptor_len.1)]);

            // Track ID
            v.extend(1u16.to_be_bytes());
            // Flags
            v.push(0u8);

            // Decoder config descriptor
            v.push(0x04);

            // Length
            v.extend_from_slice(&decoder_config_len.0[..(decoder_config_len.1)]);

            // Object type ESDS_OBJECT_TYPE_MPEG4_P3
            v.push(0x40);
            // Stream type ESDS_STREAM_TYPE_AUDIO
            v.push((0x05 << 2) | 0x01);

            // Buffer size db?
            v.extend([0u8; 3]);

            // Max bitrate
            v.extend(stream.max_bitrate.unwrap_or(0u32).to_be_bytes());

            // Avg bitrate
            v.extend(stream.avg_bitrate.unwrap_or(0u32).to_be_bytes());

            // Decoder specific info
            v.push(0x05);

            // Length
            v.extend_from_slice(&decoder_specific_info_len.0[..(decoder_specific_info_len.1)]);
            v.extend_from_slice(codec_data);

            // SL config descriptor
            v.push(0x06);

            // Length: 1 (tag) + 1 (length) + 1 (predefined)
            v.extend_from_slice(&sl_config_len.0[..(sl_config_len.1)]);

            // Predefined
            v.push(0x02);
            Ok(())
        },
    )
}

// The entries of the `elst` box as `(edit_duration, media_time)` pairs: the
// edit duration in movie timescale ticks, the media time in media timescale
// ticks (-1 for empty edits). Zero durations are dropped except for an
// unknown final media edit in a fragmented header.
pub(crate) fn elst_entries(
    cfg: &PresentationConfiguration,
    stream: &TrackConfiguration,
) -> Vec<(u64, i64)> {
    let movie_timescale = cfg.to_timescale();
    let track_timescale = stream.to_timescale();
    let unknown_duration = cfg.duration.is_none() && cfg.variant.is_fragmented();

    let mut entries = Vec::new();

    if stream.audio_elst_infos.is_empty() {
        let last_media_edit = stream
            .elst_infos
            .iter()
            .rposition(|info| info.start.is_some());
        for (index, elst_info) in stream.elst_infos.iter().enumerate() {
            let unknown_final_edit = unknown_duration && Some(index) == last_media_edit;
            // Convert the edit duration to movie timescale units.
            let edit_duration = match elst_info.duration {
                Some(duration) => duration
                    .nseconds()
                    .mul_div_round(movie_timescale as u64, gst::ClockTime::SECOND.nseconds())
                    .unwrap(),
                None if unknown_final_edit => 0,
                None => panic!("Should have been set by `get_elst_infos`"),
            };

            if edit_duration == 0 && !unknown_final_edit {
                continue;
            }

            // Convert the media position to track timescale units.
            let media_time = elst_info
                .start
                .map(|start| {
                    i64::try_from(start)
                        .unwrap()
                        .mul_div_round(
                            track_timescale as i64,
                            gst::ClockTime::SECOND.nseconds() as i64,
                        )
                        .unwrap()
                })
                .unwrap_or(-1i64);

            entries.push((edit_duration, media_time));
        }
        return entries;
    }

    // Keep edits that delay the start. Use the full audio timeline for the other edits.
    for elst_info in stream.elst_infos.iter().filter(|info| info.start.is_none()) {
        let edit_duration = elst_info
            .duration
            .expect("Should have been set by `get_elst_infos`")
            .nseconds()
            .mul_div_round(movie_timescale as u64, gst::ClockTime::SECOND.nseconds())
            .unwrap();
        if edit_duration != 0 {
            entries.push((edit_duration, -1));
        }
    }

    let mut audio_entries: Vec<(u64, i64)> = Vec::new();
    let mut last_media_end = None;
    let last_audio_edit = stream.audio_elst_infos.len().checked_sub(1);
    for (index, info) in stream.audio_elst_infos.iter().enumerate() {
        let unknown_final_edit = unknown_duration && Some(index) == last_audio_edit;
        if info.duration == 0 && !unknown_final_edit {
            continue;
        }

        // Combine adjacent edits before converting to movie timescale units.
        if !unknown_final_edit
            && last_media_end == Some(info.media_time)
            && let Some(entry) = audio_entries.last_mut()
        {
            entry.0 = entry.0.saturating_add(info.duration);
        } else {
            audio_entries.push((
                if unknown_final_edit { 0 } else { info.duration },
                info.media_time,
            ));
        }
        last_media_end = Some(
            info.media_time
                .saturating_add(i64::try_from(info.duration).unwrap_or(i64::MAX)),
        );
    }

    let audio_entry_count = audio_entries.len();
    for (index, (duration, media_time)) in audio_entries.into_iter().enumerate() {
        let unknown_final_edit = unknown_duration && index + 1 == audio_entry_count;
        let edit_duration = if unknown_final_edit {
            0
        } else {
            duration
                .mul_div_round(movie_timescale as u64, track_timescale as u64)
                .unwrap()
        };
        if edit_duration == 0 && !unknown_final_edit {
            continue;
        }
        entries.push((edit_duration, media_time));
    }

    entries
}

fn write_elst(v: &mut Vec<u8>, entries: &[(u64, i64)]) -> Result<(), Error> {
    write_full_box(v, b"elst", FULL_BOX_VERSION_1, 0, |v| {
        // Entry count
        v.extend((entries.len() as u32).to_be_bytes());

        for &(edit_duration, media_time) in entries {
            v.extend(edit_duration.to_be_bytes());
            v.extend(media_time.to_be_bytes());

            // Media rate
            v.extend(1u16.to_be_bytes());
            v.extend(0u16.to_be_bytes());
        }

        Ok(())
    })
}

pub(crate) fn write_stsd(v: &mut Vec<u8>, stream: &TrackConfiguration) -> Result<(), Error> {
    // Entry count
    v.extend((stream.stream_entry_count() as u32).to_be_bytes());

    if stream.is_video_track() {
        write_visual_sample_entry(v, stream)?;
    } else if stream.is_audio_track() {
        write_audio_sample_entry(v, stream)?;
    } else if stream.is_onvif_metadata() {
        write_xml_meta_data_sample_entry(v, stream)?;
    } else {
        unreachable!()
    }

    Ok(())
}

fn get_audio_fourcc(
    s: &gst::StructureRef,
    audio_info: &gst_audio::AudioInfo,
) -> Result<[u8; 4], Error> {
    let fourcc = match s.name().as_str() {
        "audio/mpeg" => b"mp4a",
        "audio/x-opus" => b"Opus",
        "audio/x-flac" => b"fLaC",
        "audio/x-alaw" => b"alaw",
        "audio/x-mulaw" => b"ulaw",
        "audio/x-adpcm" => {
            let layout = s.get::<&str>("layout").context("no ADPCM layout field")?;

            match layout {
                "g726" => b"ms\x00\x45",
                _ => unreachable!(),
            }
        }
        "audio/x-ac3" => b"ac-3",
        "audio/x-eac3" => b"ec-3",
        "audio/x-raw" => {
            if audio_info.is_float() {
                b"fpcm"
            } else {
                b"ipcm"
            }
        }
        _ => unreachable!(),
    };

    Ok(*fourcc)
}

fn get_video_fourcc(s: &gst::StructureRef) -> Result<&[u8; 4], Error> {
    let fourcc = match s.name().as_str() {
        "video/x-h264" => {
            let stream_format = s.get::<&str>("stream-format").context("no stream-format")?;
            match stream_format {
                "avc" => b"avc1",
                "avc3" => b"avc3",
                _ => unreachable!(),
            }
        }
        "video/x-h265" => {
            let stream_format = s.get::<&str>("stream-format").context("no stream-format")?;
            match stream_format {
                "hvc1" => b"hvc1",
                "hev1" => b"hev1",
                _ => unreachable!(),
            }
        }
        "video/x-h266" => {
            let stream_format = s.get::<&str>("stream-format").context("no stream-format")?;
            match stream_format {
                "vvc1" => b"vvc1",
                "vvi1" => b"vvi1",
                _ => unreachable!(),
            }
        }
        "image/jpeg" => b"jpeg",
        "video/x-vp8" => b"vp08",
        "video/x-vp9" => b"vp09",
        "video/x-av1" => b"av01",
        "video/x-raw" | "video/x-bayer" => b"uncv",
        // Generically-compressed video uses the restricted video sample entry
        // (ISO/IEC 14496-12, 8.12.5 + ISO/IEC 23001-17:2024/Amd. 2, 9.3)
        "application/x-zlib-compressed"
        | "application/x-deflate-compressed"
        | "application/x-brotli-compressed" => b"resv",
        _ => unreachable!(),
    };

    Ok(fourcc)
}

fn write_visual_sample_entry(v: &mut Vec<u8>, stream: &TrackConfiguration) -> Result<(), Error> {
    for idx in 0..stream.stream_entry_count() {
        let caps = stream.caps.get(idx).unwrap();
        let s = caps.structure(0).unwrap();
        let fourcc = get_video_fourcc(s).context("failed fourcc")?;

        // For compressed caps, width/height/framerate live inside original-caps.
        let inner_caps = resolve_original_caps(caps);
        let cll = gst_video::VideoContentLightLevel::from_caps(&inner_caps).ok();
        let mastering = gst_video::VideoMasteringDisplayInfo::from_caps(&inner_caps).ok();
        let s = inner_caps.structure(0).unwrap();

        write_sample_entry_box(v, fourcc, move |v| {
            // pre-defined
            v.extend([0u8; 2]);
            // Reserved
            v.extend([0u8; 2]);
            // pre-defined
            v.extend([0u8; 3 * 4]);

            // Width
            let width = u16::try_from(s.get::<i32>("width").context("no width")?)
                .context("too big width")?;
            v.extend(width.to_be_bytes());

            // Height
            let height = u16::try_from(s.get::<i32>("height").context("no height")?)
                .context("too big height")?;
            v.extend(height.to_be_bytes());

            // Horizontal resolution
            v.extend(0x00480000u32.to_be_bytes());

            // Vertical resolution
            v.extend(0x00480000u32.to_be_bytes());

            // Reserved
            v.extend([0u8; 4]);

            // Frame count
            v.extend(1u16.to_be_bytes());

            // Compressor name
            v.extend(match s.name().as_str() {
                "video/x-h264" => {
                    // ISO/IEC 14496-15:2024 Section 5.4.2.1.3
                    *b"\x0aAVC Coding\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                }
                "video/x-h265" => {
                    // ISO/IEC 14496-15:2024 Section 8.4.1.1.3
                    *b"\x0bHEVC Coding\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                }
                "video/x-av1" => {
                    // https://aomediacodec.github.io/av1-isobmff/#av1sampleentry-semantics
                    *b"\x0aAOM Coding\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                }
                "video/x-vp8" | "video/x-vp9" => {
                    // https://github.com/webmproject/vp9-dash/blob/main/VPCodecISOMediaFileFormatBinding.md#semantics
                    *b"\x0aVPC Coding\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                }
                "video/x-raw"
                | "video/x-bayer"
                | "application/x-zlib-compressed"
                | "application/x-deflate-compressed"
                | "application/x-brotli-compressed" => {
                    // ISO/IEC 23001-17:2024 Section 4.2
                    [0u8; 32]
                }
                _ => {
                    // ISO/IEC 14496-12:2022 Section 12.1.3.3, default
                    [0u8; 32]
                }
            });

            // Depth
            v.extend(0x0018u16.to_be_bytes());

            // Pre-defined
            v.extend((-1i16).to_be_bytes());

            // Codec specific boxes
            match s.name().as_str() {
                "video/x-h264" => {
                    let codec_data = s
                        .get::<&gst::BufferRef>("codec_data")
                        .context("no codec_data")?;
                    let map = codec_data
                        .map_readable()
                        .context("codec_data not mappable")?;
                    write_box(v, b"avcC", move |v| {
                        v.extend_from_slice(&map);
                        Ok(())
                    })?;
                }
                "video/x-h265" => {
                    let codec_data = s
                        .get::<&gst::BufferRef>("codec_data")
                        .context("no codec_data")?;
                    let map = codec_data
                        .map_readable()
                        .context("codec_data not mappable")?;
                    write_box(v, b"hvcC", move |v| {
                        v.extend_from_slice(&map);
                        Ok(())
                    })?;
                }
                "video/x-h266" => {
                    let codec_data = s
                        .get::<&gst::BufferRef>("codec_data")
                        .context("no codec_data")?;
                    let map = codec_data
                        .map_readable()
                        .context("codec_data not mappable")?;
                    write_full_box(v, b"vvcC", 0, 0, move |v| {
                        v.extend_from_slice(&map);
                        Ok(())
                    })?;
                }
                "video/x-vp8" | "video/x-vp9" => {
                    #[cfg(feature = "v1_30")]
                    {
                        let vpcc =
                            gst_pbutils::codec_utils_vpx_create_vpcc_from_caps(&caps.to_owned())
                                .context("failed to create vpcC from caps")?;
                        let map = vpcc.map_readable().context("vpcC not mappable")?;
                        write_box(v, b"vpcC", move |v| {
                            v.extend_from_slice(&map);
                            Ok(())
                        })?;
                    }
                    #[cfg(not(feature = "v1_30"))]
                    {
                        use anyhow::anyhow;
                        use std::str::FromStr;

                        let profile: u8 = match s.get::<&str>("profile").expect("no vpX profile") {
                            "0" => Some(0),
                            "1" => Some(1),
                            "2" => Some(2),
                            "3" => Some(3),
                            _ => None,
                        }
                        .context("unsupported vpX profile")?;

                        let colorimetry = gst_video::VideoColorimetry::from_str(
                            s.get::<&str>("colorimetry").expect("no colorimetry"),
                        )
                        .context("failed to parse colorimetry")?;

                        let video_full_range =
                            colorimetry.range() == gst_video::VideoColorRange::Range0_255;

                        let chroma_format: u8 = if s.name() == "video/x-vp8" {
                            // VP8 only supports a profile value of 0
                            // which is chroma-format 4:2:0 and 8-bits
                            // per sample.
                            0
                        } else {
                            match s.get::<&str>("chroma-format").expect("no chroma-format") {
                                "4:2:0" =>
                                // chroma-site is optional
                                {
                                    match s.get::<&str>("chroma-site").ok().and_then(|cs| {
                                        gst_video::VideoChromaSite::from_str(cs).ok()
                                    }) {
                                        Some(gst_video::VideoChromaSite::V_COSITED) => Some(0),
                                        // COSITED
                                        _ => Some(1),
                                    }
                                }
                                "4:2:2" => Some(2),
                                "4:4:4" => Some(3),
                                _ => None,
                            }
                            .context("unsupported chroma-format")?
                        };

                        let bit_depth: u8 = {
                            if s.name() == "video/x-vp8" {
                                // VP8 only supports a profile value of 0
                                // which is chroma-format 4:2:0 and 8-bits
                                // per sample.
                                8
                            } else {
                                let bit_depth_luma =
                                    s.get::<u32>("bit-depth-luma").expect("no bit-depth-luma");
                                let bit_depth_chroma = s
                                    .get::<u32>("bit-depth-chroma")
                                    .expect("no bit-depth-chroma");

                                if bit_depth_luma != bit_depth_chroma {
                                    return Err(anyhow!(
                                        "bit-depth-luma and bit-depth-chroma have different values which is an unsupported configuration"
                                    ));
                                }

                                bit_depth_luma as u8
                            }
                        };

                        write_full_box(v, b"vpcC", 1, 0, move |v| {
                            v.push(profile);
                            // XXX: hardcoded level 1
                            v.push(10);
                            let mut byte: u8 = 0;
                            byte |= (bit_depth & 0xF) << 4;
                            byte |= (chroma_format & 0x7) << 1;
                            byte |= video_full_range as u8;
                            v.push(byte);
                            v.push(colorimetry.primaries().to_iso() as u8);
                            v.push(colorimetry.transfer().to_iso() as u8);
                            v.push(colorimetry.matrix().to_iso() as u8);
                            // 16-bit length field for codec initialization, unused
                            v.push(0);
                            v.push(0);
                            Ok(())
                        })?;
                    }
                }
                "video/x-av1" => {
                    write_box(v, b"av1C", move |v| {
                        match s.get::<&gst::BufferRef>("codec_data") {
                            Ok(codec_data) => {
                                let map = codec_data
                                    .map_readable()
                                    .context("codec_data not mappable")?;

                                v.extend_from_slice(&map);
                            }
                            _ => {
                                let presentation_delay_minus_one = match s
                                    .get::<i32>("presentation-delay")
                                {
                                    Ok(presentation_delay) => Some(
                                        (1u8 << 5)
                                            | std::cmp::max(
                                                0xF,
                                                (presentation_delay.saturating_sub(1) & 0xF) as u8,
                                            ),
                                    ),
                                    _ => None,
                                };

                                let profile = match s.get::<&str>("profile").unwrap() {
                                    "main" => 0,
                                    "high" => 1,
                                    "professional" => 2,
                                    _ => unreachable!(),
                                };
                                let level = av1_seq_level_idx(s.get::<&str>("level").ok());
                                let tier = av1_tier(s.get::<&str>("tier").ok());
                                let (high_bitdepth, twelve_bit) =
                                    match s.get::<u32>("bit-depth-luma").unwrap() {
                                        8 => (false, false),
                                        10 => (true, false),
                                        12 => (true, true),
                                        _ => unreachable!(),
                                    };
                                let (monochrome, chroma_sub_x, chroma_sub_y) =
                                    match s.get::<&str>("chroma-format").unwrap() {
                                        "4:0:0" => (true, true, true),
                                        "4:2:0" => (false, true, true),
                                        "4:2:2" => (false, true, false),
                                        "4:4:4" => (false, false, false),
                                        _ => unreachable!(),
                                    };

                                let chrome_sample_position = match s.get::<&str>("chroma-site") {
                                    Ok("v-cosited") => 1,
                                    Ok("v-cosited+h-cosited") => 2,
                                    _ => 0,
                                };

                                let codec_data = [
                                    0x80 | 0x01,            // marker | version
                                    (profile << 5) | level, // profile | level
                                    (tier << 7)
                                        | ((high_bitdepth as u8) << 6)
                                        | ((twelve_bit as u8) << 5)
                                        | ((monochrome as u8) << 4)
                                        | ((chroma_sub_x as u8) << 3)
                                        | ((chroma_sub_y as u8) << 2)
                                        | chrome_sample_position, // tier | high bitdepth | twelve bit | monochrome | chroma sub x |
                                    // chroma sub y | chroma sample position
                                    if let Some(presentation_delay_minus_one) =
                                        presentation_delay_minus_one
                                    {
                                        0x10 | presentation_delay_minus_one // reserved | presentation delay present | presentation delay
                                    } else {
                                        0
                                    },
                                ];

                                v.extend_from_slice(&codec_data);
                            }
                        }

                        if let Some(extra_data) = &stream.extra_header_data {
                            // unsigned int(8) configOBUs[];
                            v.extend_from_slice(extra_data.as_slice());
                        }
                        Ok(())
                    })?;
                }
                "image/jpeg" => {
                    // Nothing to do here
                }
                "video/x-raw"
                | "video/x-bayer"
                | "application/x-zlib-compressed"
                | "application/x-deflate-compressed"
                | "application/x-brotli-compressed" => {
                    let format_info =
                        crate::isobmff::uncompressed::UncompressedFormatInfo::from_caps(caps)
                            .map_err(|e| anyhow::anyhow!("Failed to parse caps: {}", e))?;
                    write_uncompressed_sample_entries(v, format_info)?
                }
                _ => unreachable!(),
            }

            if let Ok(par) = s.get::<gst::Fraction>("pixel-aspect-ratio") {
                write_box(v, b"pasp", move |v| {
                    v.extend((par.numer() as u32).to_be_bytes());
                    v.extend((par.denom() as u32).to_be_bytes());
                    Ok(())
                })?;
            }

            if let Some(colorimetry) = s
                .get::<&str>("colorimetry")
                .ok()
                .and_then(|c| c.parse::<gst_video::VideoColorimetry>().ok())
            {
                write_box(v, b"colr", move |v| {
                    v.extend(b"nclx");
                    let (primaries, transfer, matrix) = {
                        (
                            (colorimetry.primaries().to_iso() as u16),
                            (colorimetry.transfer().to_iso() as u16),
                            (colorimetry.matrix().to_iso() as u16),
                        )
                    };

                    let full_range = match colorimetry.range() {
                        gst_video::VideoColorRange::Range0_255 => 0x80u8,
                        gst_video::VideoColorRange::Range16_235 => 0x00u8,
                        _ => 0x00,
                    };

                    v.extend(primaries.to_be_bytes());
                    v.extend(transfer.to_be_bytes());
                    v.extend(matrix.to_be_bytes());
                    v.push(full_range);

                    Ok(())
                })?;
            }

            if let Some(cll) = cll {
                write_box(v, b"clli", move |v| {
                    v.extend((cll.max_content_light_level()).to_be_bytes());
                    v.extend((cll.max_frame_average_light_level()).to_be_bytes());
                    Ok(())
                })?;
            }

            if let Some(mastering) = mastering {
                write_box(v, b"mdcv", move |v| {
                    for primary in mastering.display_primaries() {
                        v.extend(primary.x.to_be_bytes());
                        v.extend(primary.y.to_be_bytes());
                    }
                    v.extend(mastering.white_point().x.to_be_bytes());
                    v.extend(mastering.white_point().y.to_be_bytes());
                    v.extend(mastering.max_display_mastering_luminance().to_be_bytes());
                    v.extend(mastering.min_display_mastering_luminance().to_be_bytes());
                    Ok(())
                })?;
            }

            // Write fiel box for codecs that require it
            if ["image/jpeg"].contains(&s.name().as_str()) {
                let interlace_mode = s
                    .get::<&str>("interlace-mode")
                    .ok()
                    .map(gst_video::VideoInterlaceMode::from_string)
                    .unwrap_or(gst_video::VideoInterlaceMode::Progressive);
                let field_order = s
                    .get::<&str>("field-order")
                    .ok()
                    .map(gst_video::VideoFieldOrder::from_string)
                    .unwrap_or(gst_video::VideoFieldOrder::Unknown);

                write_box(v, b"fiel", move |v| {
                    let (interlace, field_order) = match interlace_mode {
                        gst_video::VideoInterlaceMode::Progressive => (1, 0),
                        gst_video::VideoInterlaceMode::Interleaved
                            if field_order == gst_video::VideoFieldOrder::TopFieldFirst =>
                        {
                            (2, 9)
                        }
                        gst_video::VideoInterlaceMode::Interleaved => (2, 14),
                        _ => (0, 0),
                    };

                    v.push(interlace);
                    v.push(field_order);
                    Ok(())
                })?;
            }

            if stream.image_sequence {
                match s.name().as_str() {
                    // intra formats
                    "video/x-vp9" | "video/x-vp8" | "image/jpeg" => {
                        let all_ref_pics_intra = 1u32; // 0 = don't know, 1 = reference pictures are only intra
                        let intra_pred_used = 1u32; // 0 = no, 1 = yes, or maybe
                        let max_ref_per_pic = 0u32; // none number
                        let packed_bits = (all_ref_pics_intra << 31)
                            | (intra_pred_used << 30)
                            | (max_ref_per_pic << 26);
                        write_full_box(v, b"ccst", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
                            v.extend(packed_bits.to_be_bytes());
                            Ok(())
                        })?;
                    }
                    // uncompressed and generically-compressed
                    "video/x-raw"
                    | "video/x-bayer"
                    | "application/x-zlib-compressed"
                    | "application/x-deflate-compressed"
                    | "application/x-brotli-compressed" => {
                        let all_ref_pics_intra = 1u32; // 0 = don't know, 1 = reference pictures are only intra
                        let intra_pred_used = 0u32; // 0 = no, 1 = yes, or maybe
                        let max_ref_per_pic = 0u32; // none
                        let packed_bits = (all_ref_pics_intra << 31)
                            | (intra_pred_used << 30)
                            | (max_ref_per_pic << 26);
                        write_full_box(v, b"ccst", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
                            v.extend(packed_bits.to_be_bytes());
                            Ok(())
                        })?;
                    }
                    _ => {
                        let all_ref_pics_intra = 0u32; // 0 = don't know, 1 = reference pictures are only intra
                        let intra_pred_used = 1u32; // 0 = no, 1 = yes, or maybe
                        let max_ref_per_pic = 15u32; // any number
                        let packed_bits = (all_ref_pics_intra << 31)
                            | (intra_pred_used << 30)
                            | (max_ref_per_pic << 26);
                        write_full_box(v, b"ccst", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
                            v.extend(packed_bits.to_be_bytes());
                            Ok(())
                        })?;
                    }
                }
            }

            if stream.avg_bitrate.is_some() || stream.max_bitrate.is_some() {
                write_box(v, b"btrt", |v| {
                    // Buffer size DB
                    // TODO
                    v.extend(0u32.to_be_bytes());

                    // Maximum bitrate
                    let max_bitrate = stream.max_bitrate.or(stream.avg_bitrate).unwrap();
                    v.extend(max_bitrate.to_be_bytes());

                    // Average bitrate
                    let avg_bitrate = stream.avg_bitrate.or(stream.max_bitrate).unwrap();
                    v.extend(avg_bitrate.to_be_bytes());

                    Ok(())
                })?;
            }

            #[cfg(feature = "v1_28")]
            if let Some(taic) = &stream.tai_clock_info {
                taic.write_taic_box(v)?;
            }

            Ok(())
        })?;
    }

    Ok(())
}

fn find_speaker_position(pos: gst_audio::AudioChannelPosition) -> Option<u8> {
    // As per ISO/IEC 23091-3
    const CHNL_POSITIONS: [gst_audio::AudioChannelPosition; 43] = [
        // 0
        gst_audio::AudioChannelPosition::FrontLeft,
        gst_audio::AudioChannelPosition::FrontRight,
        gst_audio::AudioChannelPosition::FrontCenter,
        gst_audio::AudioChannelPosition::Lfe1,
        gst_audio::AudioChannelPosition::SideLeft,
        gst_audio::AudioChannelPosition::SideRight,
        gst_audio::AudioChannelPosition::FrontLeftOfCenter,
        gst_audio::AudioChannelPosition::FrontRightOfCenter,
        gst_audio::AudioChannelPosition::RearLeft,
        gst_audio::AudioChannelPosition::RearRight,
        // 10
        gst_audio::AudioChannelPosition::RearCenter,
        gst_audio::AudioChannelPosition::SurroundLeft,
        gst_audio::AudioChannelPosition::SurroundRight,
        gst_audio::AudioChannelPosition::SideLeft,
        gst_audio::AudioChannelPosition::SideRight,
        gst_audio::AudioChannelPosition::WideLeft,
        gst_audio::AudioChannelPosition::WideRight,
        gst_audio::AudioChannelPosition::TopFrontLeft,
        gst_audio::AudioChannelPosition::TopFrontRight,
        gst_audio::AudioChannelPosition::TopFrontCenter,
        // 20
        gst_audio::AudioChannelPosition::TopRearLeft,
        gst_audio::AudioChannelPosition::TopRearRight,
        gst_audio::AudioChannelPosition::TopRearCenter,
        gst_audio::AudioChannelPosition::TopSideLeft,
        gst_audio::AudioChannelPosition::TopSideRight,
        gst_audio::AudioChannelPosition::TopCenter,
        gst_audio::AudioChannelPosition::Lfe2,
        gst_audio::AudioChannelPosition::BottomFrontLeft,
        gst_audio::AudioChannelPosition::BottomFrontRight,
        gst_audio::AudioChannelPosition::BottomFrontCenter,
        // 30
        gst_audio::AudioChannelPosition::TopSurroundLeft,
        gst_audio::AudioChannelPosition::TopSurroundRight,
        gst_audio::AudioChannelPosition::Invalid, // reserved
        gst_audio::AudioChannelPosition::Invalid, // reserved
        gst_audio::AudioChannelPosition::Invalid, // reserved
        gst_audio::AudioChannelPosition::Invalid, // reserved
        gst_audio::AudioChannelPosition::Invalid, // low frequency enhancement 3
        gst_audio::AudioChannelPosition::Invalid, // left edge of screen
        gst_audio::AudioChannelPosition::Invalid, // right edge of screen
        gst_audio::AudioChannelPosition::Invalid, // half-way between centre of screen and
        // left edge of screen
        // 40
        gst_audio::AudioChannelPosition::Invalid, // half-way between centre of screen and
        // right edge of screen
        gst_audio::AudioChannelPosition::Invalid, // left back surround
        gst_audio::AudioChannelPosition::Invalid, // right back surround
                                                  // 43-125 reserved
                                                  // 126 explicit position
                                                  // 127 unknown / undefined
    ];

    CHNL_POSITIONS
        .iter()
        .position(|&p| p == pos)
        .map(|idx| idx as u8)
}

pub(crate) fn generate_audio_channel_layout_info(
    audio_info: gst_audio::AudioInfo,
) -> Result<Option<ChnlLayoutInfo>, Error> {
    use gst_audio::{AudioChannelPosition, AudioChannelPosition::*};

    // Pre-defined channel layouts
    const CHNL_LAYOUTS: &[&[AudioChannelPosition]] = &[
        // 0
        &[],
        // 1
        &[FrontCenter],
        // 2
        &[FrontLeft, FrontRight],
        // 3
        &[FrontCenter, FrontLeft, FrontRight],
        // 4
        &[FrontCenter, FrontLeft, FrontRight, RearCenter],
        // 5
        &[FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight],
        // 6
        &[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SideLeft,
            SideRight,
            Lfe1,
        ],
        // 7
        &[
            FrontCenter,
            FrontLeftOfCenter,
            FrontRightOfCenter,
            FrontLeft,
            FrontRight,
            SideLeft,
            SideRight,
            Lfe1,
        ],
        // 8
        &[],
        // 9
        &[FrontLeft, FrontRight, RearCenter],
        // 10
        &[FrontLeft, FrontRight, SideLeft, SideRight],
        // 11
        &[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SideLeft,
            SideRight,
            RearCenter,
            Lfe1,
        ],
        // 12
        &[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SideLeft,
            SideRight,
            RearLeft,
            RearRight,
            Lfe1,
        ],
        // 13
        &[
            FrontCenter,
            FrontLeftOfCenter,
            FrontRightOfCenter,
            FrontLeft,
            FrontRight,
            SurroundLeft,
            SurroundRight,
            RearLeft,
            RearRight,
            RearCenter,
            Lfe1,
            Lfe2,
            TopFrontCenter,
            TopFrontLeft,
            TopFrontRight,
            TopSideLeft,
            TopSideRight,
            TopCenter,
            TopRearLeft,
            TopRearRight,
            TopRearCenter,
            BottomFrontCenter,
            BottomFrontLeft,
            BottomFrontRight,
        ],
        // 14
        &[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SideLeft,
            SideRight,
            Lfe1,
            TopFrontLeft,
            TopFrontRight,
        ],
    ];

    let n_channels = audio_info.channels() as usize;
    let Some(positions) = audio_info.positions() else {
        return Ok(Option::None);
    };

    for (idx, layout_positions) in CHNL_LAYOUTS.iter().enumerate() {
        if layout_positions.is_empty() {
            continue;
        }

        let mut omitted_channels_map = 0u64;
        let mut prefined_layout = Vec::new();

        for (i, &layout_pos) in layout_positions.iter().enumerate() {
            if positions.contains(&layout_pos) {
                prefined_layout.push(layout_pos);
            } else {
                // The omitted channel map defines which of the channels
                // of the pre-defined layout are *not* included.
                omitted_channels_map |= 1u64 << i;
            }
        }

        // Check if we found all channels from positions and no extras
        if prefined_layout.len() == positions.len() {
            let reorder_map = if positions != prefined_layout {
                let mut reorder_map = vec![0usize; n_channels];
                gst_audio::channel_reorder_map(positions, &prefined_layout, &mut reorder_map)
                    .context("channel reorder map failed")?;
                Some(reorder_map)
            } else {
                Option::None
            };

            return Ok(Some(ChnlLayoutInfo {
                audio_info,
                layout_idx: idx as u8,
                omitted_channels_map,
                reorder_map,
            }));
        }
    }

    Ok(Option::None)
}

pub(crate) fn write_chnl(
    v: &mut Vec<u8>,
    stream: &TrackConfiguration,
    audio_info: &gst_audio::AudioInfo,
) -> Result<(), Error> {
    let n_channels = audio_info.channels() as usize;

    // Handle cases where positions are not available or are unpositioned
    let (positions, is_unpositioned) = match audio_info.positions() {
        Some(pos) => (pos.to_vec(), false),
        None => (vec![], true),
    };

    // stream structure
    v.extend(1u8.to_be_bytes());

    if is_unpositioned {
        // defined layout
        v.extend(0u8.to_be_bytes());

        for _ in 0..n_channels {
            // As per ISO/IEC 23091-3, speaker_position = 127 (unknown/undefined)
            v.extend(127u8.to_be_bytes());
        }
    } else if let Some(ChnlLayoutInfo {
        layout_idx,
        omitted_channels_map,
        ..
    }) = stream.chnl_layout_info
    {
        gst::debug!(
            CAT,
            "Using predefined layout: {layout_idx}, omitted channels map: {omitted_channels_map} "
        );

        // Use predefined layout with omitted channels
        v.extend(layout_idx.to_be_bytes());
        v.extend_from_slice(&omitted_channels_map.to_be_bytes());
    } else {
        // Use explicit channel positions (defined_layout = 0)
        v.extend(0u8.to_be_bytes());

        for pos in positions {
            if let Some(speaker_pos) = find_speaker_position(pos) {
                v.extend(speaker_pos.to_be_bytes());
            } else {
                // As per ISO/IEC 23091-3, speaker_position = 127 (unknown/undefined)
                v.extend(127u8.to_be_bytes());
            }
        }
    }

    Ok(())
}

fn write_audio_sample_entry(v: &mut Vec<u8>, stream: &TrackConfiguration) -> Result<(), Error> {
    let audio_info = gst_audio::AudioInfo::from_caps(stream.caps()).context("failed AudioInfo")?;
    let s = stream.caps().structure(0).unwrap();
    let fourcc = get_audio_fourcc(s, &audio_info).context("failed fourcc")?;

    let sample_size = match s.name().as_str() {
        "audio/x-adpcm" => {
            let bitrate = s.get::<i32>("bitrate").context("no ADPCM bitrate field")?;
            (bitrate / 8000) as u16
        }
        "audio/x-flac" => {
            let (streamheader, _headers) =
                parse_flac_stream_header(stream.caps()).context("FLAC streamheader")?;
            streamheader.stream_info.bits_per_sample as u16
        }
        "audio/x-raw" => audio_info.width() as u16,
        _ => 16u16,
    };

    write_sample_entry_box(v, fourcc, move |v| {
        // Reserved
        v.extend([0u8; 2 * 4]);

        // Channel count
        let channels = u16::try_from(s.get::<i32>("channels").context("no channels")?)
            .context("too many channels")?;
        v.extend(channels.to_be_bytes());

        // Sample size
        v.extend(sample_size.to_be_bytes());

        // Pre-defined
        v.extend([0u8; 2]);

        // Reserved
        v.extend([0u8; 2]);

        // Sample rate
        let rate = u16::try_from(s.get::<i32>("rate").context("no rate")?).unwrap_or(0);
        v.extend((u32::from(rate) << 16).to_be_bytes());

        // Codec specific boxes
        match s.name().as_str() {
            "audio/mpeg" => {
                let codec_data = s
                    .get::<&gst::BufferRef>("codec_data")
                    .context("no codec_data")?;
                let map = codec_data
                    .map_readable()
                    .context("codec_data not mappable")?;
                if map.len() < 2 {
                    bail!("too small codec_data");
                }
                write_esds_aac(v, stream, &map)?;
            }
            "audio/x-opus" => {
                write_dops(v, stream.caps())?;
            }
            "audio/x-flac" => {
                write_dfla(v, stream.caps())?;
            }
            "audio/x-alaw" | "audio/x-mulaw" | "audio/x-adpcm" => {
                // Nothing to do here
            }
            "audio/x-ac3" => {
                assert!(!stream.codec_specific_boxes.is_empty());
                assert!(&stream.codec_specific_boxes[4..8] == b"dac3");
                v.extend_from_slice(&stream.codec_specific_boxes);
            }
            "audio/x-eac3" => {
                assert!(!stream.codec_specific_boxes.is_empty());
                assert!(&stream.codec_specific_boxes[4..8] == b"dec3");
                v.extend_from_slice(&stream.codec_specific_boxes);
            }
            "audio/x-raw" => {
                assert!(!stream.codec_specific_boxes.is_empty());
                assert!(&stream.codec_specific_boxes[4..8] == b"pcmC");
                v.extend_from_slice(&stream.codec_specific_boxes);
            }
            _ => unreachable!(),
        }

        if s.name().as_str() == "audio/x-raw" && audio_info.channels() > 1 {
            // ChannelLayout is mandatory if PCM channel count > 1.
            write_full_box(v, b"chnl", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
                write_chnl(v, stream, &audio_info)
            })?;
        }

        // If rate did not fit into 16 bits write a full `srat` box
        if rate == 0 {
            let rate = s.get::<i32>("rate").context("no rate")?;
            // FIXME: This is defined as full box?
            write_full_box(
                v,
                b"srat",
                FULL_BOX_VERSION_0,
                FULL_BOX_FLAGS_NONE,
                move |v| {
                    v.extend((rate as u32).to_be_bytes());
                    Ok(())
                },
            )?;
        }

        if stream.avg_bitrate.is_some() || stream.max_bitrate.is_some() {
            write_box(v, b"btrt", |v| {
                // Buffer size DB
                // TODO
                v.extend(0u32.to_be_bytes());

                // Maximum bitrate
                let max_bitrate = stream.max_bitrate.or(stream.avg_bitrate).unwrap();
                v.extend(max_bitrate.to_be_bytes());

                // Average bitrate
                let avg_bitrate = stream.avg_bitrate.or(stream.max_bitrate).unwrap();
                v.extend(avg_bitrate.to_be_bytes());

                Ok(())
            })?;
        }

        // TODO: `chnl` box for channel ordering? Probably not needed for AAC

        Ok(())
    })?;

    Ok(())
}

fn with_flac_metadata<R>(
    caps: &gst::Caps,
    cb: impl FnOnce(&[u8], &[gst::glib::SendValue]) -> R,
) -> Result<R, Error> {
    let caps = caps.structure(0).unwrap();
    let header = caps.get::<gst::ArrayRef>("streamheader").unwrap();
    let (streaminfo, remainder) = header.as_ref().split_first().unwrap();
    let streaminfo = streaminfo.get::<&gst::BufferRef>().unwrap();
    let streaminfo = streaminfo.map_readable().unwrap();
    // 13 bytes for the Ogg/FLAC prefix and 38 for the streaminfo itself.
    match <&[_; 13 + 38]>::try_from(streaminfo.as_slice()) {
        Ok(i) if i.starts_with(b"\x7FFLAC\x01\x00") => Ok(cb(&i[13..], remainder)),
        Ok(_) | Err(_) => bail!("Unknown streamheader format"),
    }
}

fn write_dfla(v: &mut Vec<u8>, caps: &gst::Caps) -> Result<(), Error> {
    write_full_box(v, b"dfLa", 0, 0, move |v| {
        with_flac_metadata(caps, |streaminfo, remainder| {
            v.extend(streaminfo);
            for metadata in remainder {
                let metadata = metadata.get::<&gst::BufferRef>().unwrap();
                let metadata = metadata.map_readable().unwrap();
                v.extend(&metadata[..]);
            }
        })
    })
}

/// Offset between UNIX epoch and Jan 1 1601 epoch in seconds.
/// 1601 = UNIX + UNIX_1601_OFFSET.
const UNIX_1601_OFFSET: u64 = 11_644_473_600;

pub(crate) fn write_cstb(cfg: &PresentationConfiguration, v: &mut Vec<u8>) -> Result<(), Error> {
    write_box(v, b"cstb", |v| {
        // entry count
        v.extend(1u32.to_be_bytes());

        // track id
        v.extend(0u32.to_be_bytes());

        // start UTC time in 100ns units since Jan 1 1601
        // This is the UTC time of the earliest stream, which has to be converted to
        // the correct epoch and scale.
        let start_utc_time = cfg
            .tracks
            .iter()
            .map(|s| s.earliest_pts)
            .min()
            .unwrap()
            .nseconds()
            / 100;
        let start_utc_time = start_utc_time + UNIX_1601_OFFSET * 10_000_000;
        v.extend(start_utc_time.to_be_bytes());

        Ok(())
    })
}

pub(crate) fn write_onvif_metabox(
    cfg: &PresentationConfiguration,
    v: &mut Vec<u8>,
) -> Result<(), Error> {
    write_full_box(v, b"meta", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
        write_full_box(v, b"hdlr", FULL_BOX_VERSION_0, FULL_BOX_FLAGS_NONE, |v| {
            write_hdlr_box(v, b"null", "MetadataHandler")
        })?;

        write_cstb(cfg, v)
    })?;
    Ok(())
}

/// Create AC-3 `dac3` box.
pub(crate) fn create_dac3(buffer: &gst::BufferRef) -> Result<Vec<u8>, Error> {
    use bitstream_io::{BitRead as _, BitWrite as _};

    let map = buffer
        .map_readable()
        .context("Mapping AC-3 buffer readable")?;
    let mut reader = bitstream_io::BitReader::endian(
        std::io::Cursor::new(map.as_slice()),
        bitstream_io::BigEndian,
    );

    let header = reader
        .parse::<ac3::Header>()
        .context("Parsing AC-3 header")?;

    let mut dac3 = Vec::with_capacity(11);
    let mut writer = bitstream_io::BitWriter::endian(&mut dac3, bitstream_io::BigEndian);
    writer
        .build(&ac3::Dac3 { header })
        .context("Writing dac3 box")?;

    Ok(dac3)
}

/// Create EAC-3 `dec3` box.
pub(crate) fn create_dec3(buffer: &gst::BufferRef) -> Result<Vec<u8>, Error> {
    use bitstream_io::{BitRead as _, BitWrite as _};

    let map = buffer
        .map_readable()
        .context("Mapping EAC-3 buffer readable")?;

    let mut slice = map.as_slice();
    let mut headers = Vec::new();

    while !slice.is_empty() {
        let mut reader =
            bitstream_io::BitReader::endian(std::io::Cursor::new(slice), bitstream_io::BigEndian);
        let header = reader
            .parse::<eac3::Header>()
            .context("Parsing EAC-3 header")?;

        let framesize = (header.bsi.frmsiz as usize + 1) * 2;
        if slice.len() < framesize {
            bail!("Incomplete EAC-3 frame");
        }

        headers.push(header);

        slice = &slice[framesize..];
    }

    let mut dec3 = Vec::new();
    let mut writer = bitstream_io::BitWriter::endian(&mut dec3, bitstream_io::BigEndian);
    writer
        .build(&eac3::Dec3 { headers })
        .context("Writing dec3 box")?;

    Ok(dec3)
}

/// Create `pcmC` box for raw audio.
pub(crate) fn create_pcmc(audio_info: &gst_audio::AudioInfo) -> Result<Vec<u8>, Error> {
    let mut v = Vec::<u8>::new();

    write_full_box(
        &mut v,
        b"pcmC",
        FULL_BOX_VERSION_0,
        FULL_BOX_FLAGS_NONE,
        move |v| {
            // As per ISO/IEC 23003-5
            if audio_info.is_little_endian() {
                // format_flags, 0x01 if little endian
                v.extend(1u8.to_be_bytes());
            } else {
                v.extend(0u8.to_be_bytes());
            }

            // Sample size
            v.extend((audio_info.width() as u8).to_be_bytes());

            Ok(())
        },
    )?;

    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isobmff::{AudioElstInfo, DeltaFrames, ElstInfo, Sample};
    use mp4_atom::{Atom, ReadAtom as _, ReadFrom as _};
    use std::collections::BTreeMap;

    fn mono_pcm_track(elst_infos: Vec<ElstInfo>) -> TrackConfiguration {
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("channels", 1i32)
            .field("rate", 48_000i32)
            .field("layout", "interleaved")
            .build();
        let audio_info = gst_audio::AudioInfo::from_caps(&caps).unwrap();

        TrackConfiguration {
            caps: vec![caps],
            delta_frames: DeltaFrames::IntraOnly,
            trak_timescale: 48_000,
            extra_header_data: None,
            codec_specific_boxes: create_pcmc(&audio_info).unwrap(),
            language_code: None,
            orientation: &IDENTITY_MATRIX,
            avg_bitrate: None,
            max_bitrate: None,
            elst_infos,
            audio_elst_infos: Vec::new(),
            earliest_pts: gst::ClockTime::ZERO,
            end_pts: gst::ClockTime::from_seconds(2),
            chunks: Vec::new(),
            image_sequence: false,
            #[cfg(feature = "v1_28")]
            tai_clock_info: None,
            auxiliary_info: BTreeMap::new(),
            chnl_layout_info: None,
        }
    }

    fn chunk(duration: gst::ClockTime) -> Chunk {
        Chunk {
            offset: 0,
            samples: vec![Sample {
                sync_point: true,
                duration,
                composition_time_offset: None,
                size: 4,
                sample_desc_idx: 1,
                duration_ticks: None,
            }],
        }
    }

    fn one_chunk() -> Chunk {
        chunk(gst::ClockTime::from_seconds(2))
    }

    fn make_moov(
        variant: Variant,
        write_edts: bool,
        tracks: Vec<TrackConfiguration>,
    ) -> gst::Buffer {
        create_moov(
            PresentationConfiguration {
                variant,
                update: false,
                movie_timescale: 1_000,
                tracks,
                write_mehd: false,
                duration: None,
                write_edts,
            },
            0,
            None,
            None,
        )
        .unwrap()
    }

    fn parse_moov(buffer: &gst::Buffer) -> mp4_atom::Moov {
        let map = buffer.map_readable().unwrap();
        let mut input = map.as_slice();

        let header = mp4_atom::Header::read_from(&mut input).unwrap();
        assert_eq!(header.kind, mp4_atom::Moov::KIND);
        mp4_atom::Moov::read_atom(&header, &mut input).unwrap()
    }

    fn parse_trak(buffer: &gst::Buffer) -> mp4_atom::Trak {
        parse_moov(buffer)
            .trak
            .into_iter()
            .next()
            .expect("one track")
    }

    #[test]
    fn moov_options_limit_entries_and_add_free_padding() {
        gst::init().unwrap();

        let mut track = mono_pcm_track(Vec::new());
        track.trak_timescale = 1000;
        track.elst_infos = vec![
            ElstInfo {
                start: Some(gst::Signed::Positive(gst::ClockTime::ZERO)),
                duration: Some(gst::ClockTime::from_mseconds(1)),
            },
            ElstInfo {
                start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(2))),
                duration: Some(gst::ClockTime::from_mseconds(1)),
            },
            ElstInfo {
                start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(4))),
                duration: Some(gst::ClockTime::from_mseconds(1)),
            },
        ];
        let cfg = PresentationConfiguration {
            variant: Variant::FragmentedISO,
            update: true,
            movie_timescale: 1000,
            tracks: vec![track],
            write_mehd: true,
            duration: Some(gst::ClockTime::from_seconds(1)),
            write_edts: true,
        };
        let untruncated =
            create_moov_with_options(&cfg, 0, None, None, MoovWriteOptions::default()).unwrap();
        let limited = create_moov_with_options(
            &cfg,
            0,
            None,
            None,
            MoovWriteOptions {
                free_padding: None,
                edit_entry_limits: Some(vec![1]),
            },
        )
        .unwrap();
        let padded = create_moov_with_options(
            &cfg,
            0,
            None,
            None,
            MoovWriteOptions {
                free_padding: Some(32),
                edit_entry_limits: Some(vec![1]),
            },
        )
        .unwrap();

        assert_eq!(padded.size(), limited.size() + 32 + 8);
        const ELST_ENTRY_SIZE: usize = 20;
        assert_eq!(untruncated.size(), limited.size() + 2 * ELST_ENTRY_SIZE);
        let moov = parse_moov(&limited);
        assert!(moov.mvex.as_ref().unwrap().mehd.is_none());
        assert!(parse_moov(&untruncated).mvex.unwrap().mehd.is_some());
        let entries = &moov.trak[0]
            .edts
            .as_ref()
            .unwrap()
            .elst
            .as_ref()
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 1);
        assert!(
            padded
                .map_readable()
                .unwrap()
                .as_slice()
                .windows(4)
                .any(|window| window == b"free")
        );
    }

    #[test]
    fn fragment_roll_indices_use_fragment_local_base() {
        let (runs, descriptions) = fragment_roll_runs(&[0, -1, -1, -2]);

        assert_eq!(descriptions, vec![-1, -2]);
        assert_eq!(runs, vec![(1, 0), (2, 0x10001), (1, 0x10002)]);

        let (runs, _) = roll_runs(&[0, -1, -1, -2]);
        assert_eq!(runs, vec![(1, 0), (2, 1), (1, 2)]);
    }

    #[test]
    fn audio_elst_combines_adjacent_edits() {
        gst::init().unwrap();

        let mut track = mono_pcm_track(Vec::new());
        track.trak_timescale = 3;
        track.audio_elst_infos = (0..3)
            .map(|media_time| AudioElstInfo {
                media_time,
                duration: 1,
            })
            .collect();
        track.elst_infos = vec![ElstInfo {
            start: None,
            duration: Some(gst::ClockTime::from_seconds(1)),
        }];
        let cfg = PresentationConfiguration {
            variant: Variant::ISO,
            update: false,
            movie_timescale: 1,
            tracks: Vec::new(),
            write_mehd: false,
            duration: None,
            write_edts: true,
        };

        assert_eq!(elst_entries(&cfg, &track), vec![(1, -1), (1, 0)]);
    }

    // `write_edts` gates the `edts` the same way for both variants: no
    // edit list when it is off, and an `edts` wrapping the `elst` when
    // it is on. Also covers the regression where fragmented files got
    // a bare `elst` outside any `edts` (8.6.6.1: the container of an
    // `elst` is the EditBox).
    #[test]
    fn write_edts_flag_gates_edts_for_both_variants() {
        gst::init().unwrap();

        for variant in [Variant::FragmentedISO, Variant::ISO] {
            for write_edts in [false, true] {
                let elst_infos = vec![
                    // An empty edit delaying the presentation start by 250ms.
                    ElstInfo {
                        start: None,
                        duration: Some(gst::ClockTime::from_mseconds(250)),
                    },
                    // Then the media from 250ms in, to its end at 2s. The edit
                    // durations add up to the 2s track duration.
                    ElstInfo {
                        start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(250))),
                        duration: Some(gst::ClockTime::from_mseconds(1750)),
                    },
                ];
                let mut track = mono_pcm_track(elst_infos);
                if !variant.is_fragmented() {
                    // The non-fragmented sample tables are built from the chunks.
                    track.chunks = vec![one_chunk()];
                }

                let trak = parse_trak(&make_moov(variant, write_edts, vec![track]));
                assert_eq!(
                    trak.edts.is_some(),
                    write_edts,
                    "variant {variant:?} with write_edts {write_edts}"
                );

                if write_edts {
                    let elst = trak
                        .edts
                        .as_ref()
                        .expect("edts box")
                        .elst
                        .as_ref()
                        .expect("elst box");
                    assert_eq!(elst.entries.len(), 2);

                    let rate = mp4_atom::FixedPoint::new(1i16, 0i16);

                    // 8.6.6.3: edit_duration is in movie timescale units.
                    assert_eq!(elst.entries[0].segment_duration, 250);
                    assert!(elst.entries[0].media_time.is_none());
                    assert_eq!(elst.entries[0].media_rate, rate);

                    // 8.6.6.3: media_time is in media timescale units, 250ms at
                    // 48000 is 12000. Scaling with the movie timescale would
                    // give 250.
                    assert_eq!(elst.entries[1].segment_duration, 1_750);
                    assert_eq!(elst.entries[1].media_time, Some(12_000));
                    assert_eq!(elst.entries[1].media_rate, rate);
                }

                // The 8.3.2.3 tkhd duration rules are covered by the tkhd_*
                // tests below.
                if variant.is_fragmented() {
                    // 8.3.2.1: the tkhd duration only covers media in the
                    // MovieBox, of which there is none in a fragmented file.
                    assert_eq!(trak.tkhd.duration, 0);
                }
            }
        }
    }

    #[test]
    fn tkhd_duration_is_sum_of_edit_durations() {
        gst::init().unwrap();

        // The edits cover only 1.75s of the 2s track: a 250ms empty edit
        // delaying the start, then 1.5s of media from 250ms in.
        let elst_infos = vec![
            ElstInfo {
                start: None,
                duration: Some(gst::ClockTime::from_mseconds(250)),
            },
            ElstInfo {
                start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(250))),
                duration: Some(gst::ClockTime::from_mseconds(1500)),
            },
        ];
        let mut track = mono_pcm_track(elst_infos);
        track.chunks = vec![one_chunk()];

        let trak = parse_trak(&make_moov(Variant::ISO, true, vec![track]));

        let elst = trak
            .edts
            .as_ref()
            .expect("edts box")
            .elst
            .as_ref()
            .expect("elst box");
        let edit_duration_sum = elst.entries.iter().map(|e| e.segment_duration).sum::<u64>();
        assert_eq!(edit_duration_sum, 1_750);

        // 8.3.2.3: with an edit list, the tkhd duration is the sum of the edit
        // durations, not the 2s media duration.
        assert_eq!(trak.tkhd.duration, edit_duration_sum);
    }

    #[test]
    fn tkhd_duration_without_edit_list_is_media_duration() {
        gst::init().unwrap();

        let elst_infos = vec![ElstInfo {
            start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(250))),
            duration: Some(gst::ClockTime::from_mseconds(1500)),
        }];
        let mut track = mono_pcm_track(elst_infos);
        track.chunks = vec![one_chunk()];
        // Make the presentation span differ from the 2s media duration.
        track.end_pts = gst::ClockTime::from_seconds(3);

        let trak = parse_trak(&make_moov(Variant::ISO, false, vec![track]));

        assert!(trak.edts.is_none());
        // 8.3.2.3: without an edit list, the tkhd duration is the media
        // duration given in the MediaHeaderBox, converted into the movie
        // timescale: 2s of samples.
        assert_eq!(trak.tkhd.duration, 2_000);
    }

    #[test]
    fn no_edts_when_all_edits_are_dropped() {
        gst::init().unwrap();

        // 100us rounds to zero edit duration at movie timescale 1000 (1ms
        // ticks), so the entry is dropped and no edit list is written.
        let elst_infos = vec![ElstInfo {
            start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(250))),
            duration: Some(gst::ClockTime::from_nseconds(100_000)),
        }];
        let mut track = mono_pcm_track(elst_infos);
        track.chunks = vec![one_chunk()];

        let trak = parse_trak(&make_moov(Variant::ISO, true, vec![track]));

        assert!(trak.edts.is_none());
        // Without an edit list, the tkhd duration is the media duration.
        assert_eq!(trak.tkhd.duration, 2_000);
    }

    #[test]
    fn mvhd_duration_is_longest_track() {
        gst::init().unwrap();

        // Track A presents 1s.
        let mut track_a = mono_pcm_track(vec![ElstInfo {
            start: Some(gst::Signed::Positive(gst::ClockTime::ZERO)),
            duration: Some(gst::ClockTime::from_mseconds(1000)),
        }]);

        // Track B presents 1.75s: a 250ms empty edit delaying the start, then
        // 1.5s of media from 250ms in. It is deliberately the middle track, so
        // that using the first or last track would give the wrong result.
        let mut track_b = mono_pcm_track(vec![
            ElstInfo {
                start: None,
                duration: Some(gst::ClockTime::from_mseconds(250)),
            },
            ElstInfo {
                start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(250))),
                duration: Some(gst::ClockTime::from_mseconds(1500)),
            },
        ]);

        // Track C presents 1.25s.
        let mut track_c = mono_pcm_track(vec![ElstInfo {
            start: Some(gst::Signed::Positive(gst::ClockTime::ZERO)),
            duration: Some(gst::ClockTime::from_mseconds(1250)),
        }]);

        // The non-fragmented sample tables are built from the chunks.
        track_a.chunks = vec![one_chunk()];
        track_b.chunks = vec![one_chunk()];
        track_c.chunks = vec![one_chunk()];

        let moov = parse_moov(&make_moov(
            Variant::ISO,
            true,
            vec![track_a, track_b, track_c],
        ));

        // 8.2.2.3: the presentation duration is the duration of the longest
        // track, i.e. the largest tkhd duration.
        let tkhd_durations: Vec<u64> = moov.trak.iter().map(|trak| trak.tkhd.duration).collect();
        assert_eq!(tkhd_durations, vec![1_000, 1_750, 1_250]);
        assert_eq!(moov.mvhd.duration, 1_750);
    }

    #[test]
    fn mvhd_duration_without_edit_list_is_longest_media_duration() {
        gst::init().unwrap();

        // Track A has a 2s media duration but a 5s presentation span, so a
        // span-based duration would give the wrong result.
        let mut track_a = mono_pcm_track(vec![ElstInfo {
            start: Some(gst::Signed::Positive(gst::ClockTime::from_mseconds(250))),
            duration: Some(gst::ClockTime::from_mseconds(1500)),
        }]);
        track_a.chunks = vec![one_chunk()];
        track_a.end_pts = gst::ClockTime::from_seconds(5);

        // Track B is the longest at 3s of media, and is the second track so
        // that using the first track would give the wrong result.
        let mut track_b = mono_pcm_track(Vec::new());
        track_b.chunks = vec![chunk(gst::ClockTime::from_seconds(3))];

        let moov = parse_moov(&make_moov(Variant::ISO, false, vec![track_a, track_b]));

        // 8.2.2.3: without edit lists the duration is the media duration, 3s
        // for the longest track.
        assert_eq!(moov.mvhd.duration, 3_000);
    }
}
