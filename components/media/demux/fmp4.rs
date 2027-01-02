/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust streaming ISO BMFF Fragmented MP4 (fMP4 / MSE) demuxer.
//!
//! Parses initialization segments (`ftyp` + `moov`) and media segments
//! (`styp` / `sidx` + `moof` + `mdat`) incrementally as MSE `appendBuffer()`
//! pushes arbitrary byte slices, with zero external dependencies and
//! `#![forbid(unsafe_code)]`.
//!
//! Supported boxes:
//! * Initialization segments: `ftyp`, `moov` → `mvhd` (v0/v1), `mvex` (`mehd`
//!   v0/v1, `trex`), and `trak` → `tkhd` (v0/v1), `mdia` → `mdhd` (v0/v1),
//!   `hdlr`, `minf` → `stbl` → `stsd` extracting `avcC`, `hvcC`, `vpcC`,
//!   `av1C`, `esds` (`AudioSpecificConfig`), and `dOps` (Opus).
//! * Media segments: optional `styp`/`sidx`/`free`/`skip`, `moof` → `mfhd`,
//!   `traf` → `tfhd` (`base-data-offset`, `default-sample-*`,
//!   `default-base-is-moof`, `duration-is-empty`), `tfdt` (v0/v1), `trun`
//!   (v0 unsigned CTO and v1 signed negative/positive CTO, `data-offset`,
//!   `first-sample-flags`, per-sample duration/size/flags/CTO), paired with
//!   `mdat` (known size or EOF-sized).
//! * Checked integer arithmetic throughout with strict allocation ceilings
//!   against hostile `trun` / box-size claims.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::time::Duration;

pub use crate::DemuxSample;
use crate::{DemuxError, TrackCodecConfig, TrackKind};

// Hard safety caps against hostile allocations or huge metadata claims.
const MAX_METADATA_BOX_SIZE: u64 = 32 * 1024 * 1024;
const MAX_FRAGMENT_BUFFER_SIZE: u64 = 64 * 1024 * 1024;
const MAX_SAMPLES_PER_FRAGMENT: usize = 1_000_000;
const MAX_ZERO_SIZE_SAMPLES_PER_FRAGMENT: usize = 65_536;
const COMPACT_THRESHOLD: usize = 64 * 1024;

// `tfhd` flags (ISO/IEC 14496-12 §8.8.7).
const TFHD_BASE_DATA_OFFSET_PRESENT: u32 = 0x00_0001;
const TFHD_SAMPLE_DESC_INDEX_PRESENT: u32 = 0x00_0002;
const TFHD_DEFAULT_SAMPLE_DURATION_PRESENT: u32 = 0x00_0008;
const TFHD_DEFAULT_SAMPLE_SIZE_PRESENT: u32 = 0x00_0010;
const TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0020;
const TFHD_DURATION_IS_EMPTY: u32 = 0x01_0000;
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;

// `trun` flags (ISO/IEC 14496-12 §8.8.8).
const TRUN_DATA_OFFSET_PRESENT: u32 = 0x00_0001;
const TRUN_FIRST_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0004;
const TRUN_SAMPLE_DURATION_PRESENT: u32 = 0x00_0100;
const TRUN_SAMPLE_SIZE_PRESENT: u32 = 0x00_0200;
const TRUN_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0400;
const TRUN_SAMPLE_CTO_PRESENT: u32 = 0x00_0800;

// ISO 14496-3 AudioSpecificConfig standard sampling frequency table.
const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Whether `data` begins with an ISOBMFF initialization segment box (`ftyp` or `moov`).
pub fn is_fmp4_init_segment(data: &[u8]) -> bool {
    data.len() >= 8 && (&data[4..8] == b"ftyp" || &data[4..8] == b"moov")
}

/// Whether `data` begins with an ISOBMFF media segment box (`styp`, `sidx`, or `moof`).
pub fn is_fmp4_media_segment(data: &[u8]) -> bool {
    data.len() >= 8 && (&data[4..8] == b"styp" || &data[4..8] == b"sidx" || &data[4..8] == b"moof")
}

/// Fragment defaults from `mvex`/`trex` (ISO/IEC 14496-12 §8.8.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackExtendsDefaults {
    pub track_id: u32,
    pub default_sample_description_index: u32,
    pub default_sample_duration: u32,
    pub default_sample_size: u32,
    pub default_sample_flags: u32,
}

/// Static metadata for one track extracted from an fMP4 `moov` initialization segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fmp4Track {
    pub track_id: u32,
    pub kind: TrackKind,
    /// FourCC of the first sample entry in `stsd` (e.g. `*b"avc1"`, `*b"vp09"`, `*b"Opus"`).
    pub codec_fourcc: [u8; 4],
    /// Normalized codec label (`"H264"`, `"HEVC"`, `"VP9"`, `"VP8"`, `"AV1"`, `"AAC"`, `"Opus"`, ...).
    pub codec: String,
    /// Media timescale from `mdhd` (ticks per second).
    pub timescale: u32,
    /// Track duration from `mdhd`, when non-zero and known.
    pub duration: Option<Duration>,
    /// Coded width in pixels (visual sample entry, falling back to `tkhd` 16.16).
    pub width: u32,
    /// Coded height in pixels (visual sample entry, falling back to `tkhd` 16.16).
    pub height: u32,
    /// Audio sample rate in Hz (from `esds`, `dOps`, or audio sample entry).
    pub sample_rate: u32,
    /// Audio channel count (from `esds`, `dOps`, or audio sample entry).
    pub channels: u16,
    /// Decoder configuration record (`avcC`/`hvcC`/`vpcC`/`av1C`/`esds`/`dOps`).
    pub codec_config: TrackCodecConfig,
    /// Fragment sample defaults from `mvex`/`trex`.
    pub defaults: TrackExtendsDefaults,
}

/// Parsed initialization segment (`ftyp` + `moov`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fmp4InitSegment {
    pub major_brand: Option<[u8; 4]>,
    pub compatible_brands: Vec<[u8; 4]>,
    /// Movie timescale from `mvhd`.
    pub movie_timescale: u32,
    /// Whole-movie duration from `mehd` (preferred) or `mvhd`, when known.
    pub duration: Option<Duration>,
    pub tracks: Vec<Fmp4Track>,
}

impl Fmp4InitSegment {
    pub fn find_track(&self, track_id: u32) -> Option<&Fmp4Track> {
        self.tracks.iter().find(|t| t.track_id == track_id)
    }
}

// --- Big-endian safe slice readers ---

#[inline]
fn read_u16(data: &[u8], offset: usize) -> Result<u16, DemuxError> {
    let end = offset
        .checked_add(2)
        .ok_or(DemuxError::Malformed("u16 read offset overflows"))?;
    let slice: [u8; 2] = data
        .get(offset..end)
        .ok_or(DemuxError::Malformed("unexpected EOF reading u16"))?
        .try_into()
        .map_err(|_| DemuxError::Malformed("unexpected EOF reading u16"))?;
    Ok(u16::from_be_bytes(slice))
}

#[inline]
fn read_u32(data: &[u8], offset: usize) -> Result<u32, DemuxError> {
    let end = offset
        .checked_add(4)
        .ok_or(DemuxError::Malformed("u32 read offset overflows"))?;
    let slice: [u8; 4] = data
        .get(offset..end)
        .ok_or(DemuxError::Malformed("unexpected EOF reading u32"))?
        .try_into()
        .map_err(|_| DemuxError::Malformed("unexpected EOF reading u32"))?;
    Ok(u32::from_be_bytes(slice))
}

#[inline]
fn read_i32(data: &[u8], offset: usize) -> Result<i32, DemuxError> {
    let end = offset
        .checked_add(4)
        .ok_or(DemuxError::Malformed("i32 read offset overflows"))?;
    let slice: [u8; 4] = data
        .get(offset..end)
        .ok_or(DemuxError::Malformed("unexpected EOF reading i32"))?
        .try_into()
        .map_err(|_| DemuxError::Malformed("unexpected EOF reading i32"))?;
    Ok(i32::from_be_bytes(slice))
}

#[inline]
fn read_u64(data: &[u8], offset: usize) -> Result<u64, DemuxError> {
    let end = offset
        .checked_add(8)
        .ok_or(DemuxError::Malformed("u64 read offset overflows"))?;
    let slice: [u8; 8] = data
        .get(offset..end)
        .ok_or(DemuxError::Malformed("unexpected EOF reading u64"))?
        .try_into()
        .map_err(|_| DemuxError::Malformed("unexpected EOF reading u64"))?;
    Ok(u64::from_be_bytes(slice))
}

#[inline]
fn read_f64(data: &[u8], offset: usize) -> Result<f64, DemuxError> {
    let end = offset
        .checked_add(8)
        .ok_or(DemuxError::Malformed("f64 read offset overflows"))?;
    let slice: [u8; 8] = data
        .get(offset..end)
        .ok_or(DemuxError::Malformed("unexpected EOF reading f64"))?
        .try_into()
        .map_err(|_| DemuxError::Malformed("unexpected EOF reading f64"))?;
    Ok(f64::from_be_bytes(slice))
}

#[inline]
fn read_fourcc(data: &[u8], offset: usize) -> Result<[u8; 4], DemuxError> {
    let end = offset
        .checked_add(4)
        .ok_or(DemuxError::Malformed("fourcc read offset overflows"))?;
    data.get(offset..end)
        .ok_or(DemuxError::Malformed("unexpected EOF reading fourcc"))?
        .try_into()
        .map_err(|_| DemuxError::Malformed("unexpected EOF reading fourcc"))
}

#[inline]
fn read_fullbox_header(body: &[u8]) -> Result<(u8, u32, &[u8]), DemuxError> {
    if body.len() < 4 {
        return Err(DemuxError::Malformed("truncated FullBox header"));
    }
    let version = body[0];
    let flags = u32::from_be_bytes([0, body[1], body[2], body[3]]);
    Ok((version, flags, &body[4..]))
}

#[inline]
fn is_plausible_top_level_fourcc(kind: &[u8; 4]) -> bool {
    kind.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
}

#[inline]
fn scaled_duration(units: u64, timescale: u32) -> Option<Duration> {
    if timescale == 0 || units == 0 {
        return None;
    }
    let nanos = u128::from(units) * 1_000_000_000 / u128::from(timescale);
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

#[inline]
fn ticks_to_us_signed(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let scaled = i128::from(ticks) * 1_000_000 / i128::from(timescale);
    scaled.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[inline]
fn ticks_to_us_unsigned(ticks: u64, timescale: u32) -> u64 {
    if timescale == 0 {
        return 0;
    }
    let scaled = u128::from(ticks) * 1_000_000 / u128::from(timescale);
    scaled.min(u128::from(u64::MAX)) as u64
}

#[inline]
fn sample_flags_is_keyframe(flags: u32) -> bool {
    let is_non_sync = (flags & 0x0001_0000) != 0;
    let depends_on = (flags >> 24) & 0x03;
    !is_non_sync && depends_on != 1
}

/// Parsed streaming box header.
#[derive(Clone, Copy, Debug)]
struct BoxHeader {
    kind: [u8; 4],
    header_len: usize,
    /// Total box size including header, or `None` when `size32 == 0` (extends to EOF / parent end).
    total_size: Option<u64>,
}

enum HeaderParse {
    Complete(BoxHeader),
    Incomplete,
}

fn parse_top_level_header(data: &[u8]) -> Result<HeaderParse, DemuxError> {
    if data.len() < 8 {
        return Ok(HeaderParse::Incomplete);
    }
    let size32 = read_u32(data, 0)?;
    let kind = read_fourcc(data, 4)?;
    if !is_plausible_top_level_fourcc(&kind) {
        return Err(DemuxError::Malformed("invalid top-level MP4 box type"));
    }
    let (mut header_len, total_size) = match size32 {
        0 => (8usize, None),
        1 => {
            if data.len() < 16 {
                return Ok(HeaderParse::Incomplete);
            }
            let size64 = read_u64(data, 8)?;
            if size64 < 16 {
                return Err(DemuxError::Malformed("invalid 64-bit MP4 box size"));
            }
            (16usize, Some(size64))
        },
        2..=7 => return Err(DemuxError::Malformed("invalid top-level MP4 box size")),
        n => (8usize, Some(u64::from(n))),
    };
    if kind == *b"uuid" {
        header_len += 16;
        if data.len() < header_len {
            return Ok(HeaderParse::Incomplete);
        }
        if let Some(sz) = total_size {
            if sz < header_len as u64 {
                return Err(DemuxError::Malformed("invalid uuid box size"));
            }
        }
    }
    Ok(HeaderParse::Complete(BoxHeader {
        kind,
        header_len,
        total_size,
    }))
}

/// Iterator over child boxes inside a bounded parent box payload.
struct BoxIter<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> BoxIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn next_box(&mut self) -> Result<Option<([u8; 4], &'a [u8])>, DemuxError> {
        if self.offset >= self.data.len() {
            return Ok(None);
        }
        if self.data.len() - self.offset < 8 {
            return Err(DemuxError::Malformed("truncated child box header"));
        }
        let size32 = read_u32(self.data, self.offset)?;
        let kind = read_fourcc(self.data, self.offset + 4)?;
        let (mut header_len, total_size) = match size32 {
            0 => (8usize, (self.data.len() - self.offset) as u64),
            1 => {
                if self.data.len() - self.offset < 16 {
                    return Err(DemuxError::Malformed("truncated 64-bit child box header"));
                }
                let size64 = read_u64(self.data, self.offset + 8)?;
                if size64 < 16 {
                    return Err(DemuxError::Malformed("invalid 64-bit child box size"));
                }
                (16usize, size64)
            },
            2..=7 => return Err(DemuxError::Malformed("invalid child box size")),
            n => (8usize, u64::from(n)),
        };
        if kind == *b"uuid" {
            header_len += 16;
            if total_size < header_len as u64 {
                return Err(DemuxError::Malformed("invalid uuid child box size"));
            }
        }
        let size_usize = usize::try_from(total_size)
            .map_err(|_| DemuxError::Malformed("child box size overflows"))?;
        let box_end = self
            .offset
            .checked_add(size_usize)
            .ok_or(DemuxError::Malformed("child box end overflows"))?;
        if box_end > self.data.len() {
            return Err(DemuxError::Malformed("child box exceeds parent bounds"));
        }
        let payload_start = self
            .offset
            .checked_add(header_len)
            .ok_or(DemuxError::Malformed("child box payload offset overflows"))?;
        if payload_start > box_end {
            return Err(DemuxError::Malformed("invalid child box header length"));
        }
        self.offset = box_end;
        Ok(Some((kind, &self.data[payload_start..box_end])))
    }
}

// --- Initialization Segment (`ftyp` + `moov`) Parsing ---

fn parse_ftyp(body: &[u8]) -> Result<([u8; 4], Vec<[u8; 4]>), DemuxError> {
    if body.len() < 8 {
        return Err(DemuxError::Malformed("truncated ftyp box"));
    }
    let major = read_fourcc(body, 0)?;
    // Skip minor_version (4 bytes); remaining 4-byte chunks are compatible brands.
    let mut brands = Vec::new();
    let mut pos = 8usize;
    while pos + 4 <= body.len() {
        brands.push(read_fourcc(body, pos)?);
        pos += 4;
    }
    Ok((major, brands))
}

fn parse_mvhd(body: &[u8]) -> Result<(u32, Option<Duration>), DemuxError> {
    let (version, _flags, rest) = read_fullbox_header(body)?;
    match version {
        0 => {
            if rest.len() < 16 {
                return Err(DemuxError::Malformed("truncated mvhd v0 box"));
            }
            let timescale = read_u32(rest, 8)?;
            let raw_dur = read_u32(rest, 12)?;
            let duration = if raw_dur == u32::MAX || raw_dur == 0 {
                None
            } else {
                scaled_duration(u64::from(raw_dur), timescale)
            };
            Ok((timescale, duration))
        },
        1 => {
            if rest.len() < 28 {
                return Err(DemuxError::Malformed("truncated mvhd v1 box"));
            }
            let timescale = read_u32(rest, 16)?;
            let raw_dur = read_u64(rest, 20)?;
            let duration = if raw_dur == u64::MAX || raw_dur == 0 {
                None
            } else {
                scaled_duration(raw_dur, timescale)
            };
            Ok((timescale, duration))
        },
        _ => Err(DemuxError::Malformed("unsupported mvhd version")),
    }
}

fn parse_mehd(body: &[u8]) -> Result<u64, DemuxError> {
    let (version, _flags, rest) = read_fullbox_header(body)?;
    match version {
        0 => Ok(u64::from(read_u32(rest, 0)?)),
        1 => read_u64(rest, 0),
        _ => Err(DemuxError::Malformed("unsupported mehd version")),
    }
}

fn parse_trex(body: &[u8]) -> Result<TrackExtendsDefaults, DemuxError> {
    let (_version, _flags, rest) = read_fullbox_header(body)?;
    if rest.len() < 20 {
        return Err(DemuxError::Malformed("truncated trex box"));
    }
    Ok(TrackExtendsDefaults {
        track_id: read_u32(rest, 0)?,
        default_sample_description_index: read_u32(rest, 4)?,
        default_sample_duration: read_u32(rest, 8)?,
        default_sample_size: read_u32(rest, 12)?,
        default_sample_flags: read_u32(rest, 16)?,
    })
}

fn parse_mvex(body: &[u8]) -> Result<(Option<u64>, Vec<TrackExtendsDefaults>), DemuxError> {
    let mut fragment_duration: Option<u64> = None;
    let mut trex_list = Vec::new();
    let mut iter = BoxIter::new(body);
    while let Some((kind, payload)) = iter.next_box()? {
        match &kind {
            b"mehd" => {
                let dur = parse_mehd(payload)?;
                if dur > 0 {
                    fragment_duration = Some(dur);
                }
            },
            b"trex" => {
                trex_list.push(parse_trex(payload)?);
            },
            _ => {},
        }
    }
    Ok((fragment_duration, trex_list))
}

fn parse_tkhd(body: &[u8]) -> Result<(u32, u32, u32), DemuxError> {
    let (version, _flags, rest) = read_fullbox_header(body)?;
    let (track_id, width_off) = match version {
        0 => {
            if rest.len() < 80 {
                return Err(DemuxError::Malformed("truncated tkhd v0 box"));
            }
            (read_u32(rest, 8)?, 72usize)
        },
        1 => {
            if rest.len() < 92 {
                return Err(DemuxError::Malformed("truncated tkhd v1 box"));
            }
            (read_u32(rest, 16)?, 84usize)
        },
        _ => return Err(DemuxError::Malformed("unsupported tkhd version")),
    };
    let width = read_u32(rest, width_off)? >> 16;
    let height = read_u32(rest, width_off + 4)? >> 16;
    Ok((track_id, width, height))
}

fn parse_mdhd(body: &[u8]) -> Result<(u32, Option<Duration>), DemuxError> {
    let (version, _flags, rest) = read_fullbox_header(body)?;
    match version {
        0 => {
            if rest.len() < 16 {
                return Err(DemuxError::Malformed("truncated mdhd v0 box"));
            }
            let timescale = read_u32(rest, 8)?;
            let raw_dur = read_u32(rest, 12)?;
            let duration = if raw_dur == u32::MAX || raw_dur == 0 {
                None
            } else {
                scaled_duration(u64::from(raw_dur), timescale)
            };
            Ok((timescale, duration))
        },
        1 => {
            if rest.len() < 28 {
                return Err(DemuxError::Malformed("truncated mdhd v1 box"));
            }
            let timescale = read_u32(rest, 16)?;
            let raw_dur = read_u64(rest, 20)?;
            let duration = if raw_dur == u64::MAX || raw_dur == 0 {
                None
            } else {
                scaled_duration(raw_dur, timescale)
            };
            Ok((timescale, duration))
        },
        _ => Err(DemuxError::Malformed("unsupported mdhd version")),
    }
}

fn parse_hdlr(body: &[u8]) -> Result<TrackKind, DemuxError> {
    let (_version, _flags, rest) = read_fullbox_header(body)?;
    if rest.len() < 8 {
        return Err(DemuxError::Malformed("truncated hdlr box"));
    }
    let handler = read_fourcc(rest, 4)?;
    Ok(match &handler {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        _ => TrackKind::Other,
    })
}

/// Read an ISO 14496-1 expandable descriptor header `(tag, payload_slice, next_offset)`.
fn read_iso_descriptor(data: &[u8], offset: usize) -> Result<(u8, &[u8], usize), DemuxError> {
    let Some(&tag) = data.get(offset) else {
        return Err(DemuxError::Malformed("truncated ISO descriptor tag"));
    };
    let mut pos = offset + 1;
    let mut size: usize = 0;
    let mut count = 0usize;
    loop {
        if count >= 4 {
            return Err(DemuxError::Malformed(
                "ISO descriptor length exceeds 4 bytes",
            ));
        }
        let Some(&byte) = data.get(pos) else {
            return Err(DemuxError::Malformed("truncated ISO descriptor length"));
        };
        pos += 1;
        count += 1;
        size = (size << 7) | usize::from(byte & 0x7F);
        if (byte & 0x80) == 0 {
            break;
        }
    }
    let end = pos
        .checked_add(size)
        .ok_or(DemuxError::Malformed("ISO descriptor size overflows"))?;
    let payload = data
        .get(pos..end)
        .ok_or(DemuxError::Malformed("ISO descriptor exceeds box bounds"))?;
    Ok((tag, payload, end))
}

/// Extract `(sample_rate, channels)` from an ISO 14496-3 `AudioSpecificConfig`.
fn parse_aac_asc(asc: &[u8]) -> (Option<u32>, Option<u16>) {
    if asc.len() < 2 {
        return (None, None);
    }
    let read_bits = |bit_pos: &mut usize, count: usize| -> Option<u32> {
        let mut val: u32 = 0;
        for _ in 0..count {
            let byte_idx = *bit_pos / 8;
            let bit_in_byte = 7 - (*bit_pos % 8);
            let byte = *asc.get(byte_idx)?;
            val = (val << 1) | u32::from((byte >> bit_in_byte) & 1);
            *bit_pos += 1;
        }
        Some(val)
    };

    let mut bit_pos = 0usize;
    let Some(aot) = read_bits(&mut bit_pos, 5) else {
        return (None, None);
    };
    if aot == 31 && read_bits(&mut bit_pos, 6).is_none() {
        return (None, None);
    }
    let Some(freq_idx) = read_bits(&mut bit_pos, 4) else {
        return (None, None);
    };
    let sample_rate = if freq_idx == 15 {
        read_bits(&mut bit_pos, 24)
    } else {
        AAC_SAMPLE_RATES.get(freq_idx as usize).copied()
    };
    let channels = read_bits(&mut bit_pos, 4).and_then(|cfg| match cfg {
        1..=6 => Some(cfg as u16),
        7 => Some(8),
        _ => None,
    });
    (sample_rate, channels)
}

/// Parse an `esds` FullBox and extract the `DecoderSpecificInfo` (`AudioSpecificConfig`)
/// along with `object_type_indication`, sample rate, and channel count.
fn parse_esds(body: &[u8]) -> Result<Option<(u8, Vec<u8>, Option<u32>, Option<u16>)>, DemuxError> {
    let (_version, _flags, rest) = read_fullbox_header(body)?;
    if rest.is_empty() {
        return Ok(None);
    }
    let (tag, es_payload, _) = read_iso_descriptor(rest, 0)?;
    if tag != 0x03 {
        return Ok(None);
    }
    if es_payload.len() < 3 {
        return Err(DemuxError::Malformed("truncated ES_Descriptor in esds"));
    }
    let flags = es_payload[2];
    let mut pos = 3usize;
    if (flags & 0x80) != 0 {
        pos = pos
            .checked_add(2)
            .ok_or(DemuxError::Malformed("esds offset overflows"))?;
    }
    if (flags & 0x40) != 0 {
        let Some(&url_len) = es_payload.get(pos) else {
            return Err(DemuxError::Malformed("truncated ES_Descriptor URL"));
        };
        pos = pos
            .checked_add(1 + usize::from(url_len))
            .ok_or(DemuxError::Malformed("esds URL offset overflows"))?;
    }
    if (flags & 0x20) != 0 {
        pos = pos
            .checked_add(2)
            .ok_or(DemuxError::Malformed("esds OCR offset overflows"))?;
    }
    if pos > es_payload.len() {
        return Err(DemuxError::Malformed("truncated ES_Descriptor fields"));
    }

    // Walk child descriptors looking for DecoderConfigDescriptor (tag 0x04).
    while pos < es_payload.len() {
        let (child_tag, child_payload, next_pos) = read_iso_descriptor(es_payload, pos)?;
        pos = next_pos;
        if child_tag == 0x04 {
            if child_payload.len() < 13 {
                return Err(DemuxError::Malformed(
                    "truncated DecoderConfigDescriptor in esds",
                ));
            }
            let object_type = child_payload[0];
            let mut dpos = 13usize;
            while dpos < child_payload.len() {
                let (sub_tag, sub_payload, next_dpos) = read_iso_descriptor(child_payload, dpos)?;
                dpos = next_dpos;
                if sub_tag == 0x05 {
                    let (sr, ch) = parse_aac_asc(sub_payload);
                    return Ok(Some((object_type, sub_payload.to_vec(), sr, ch)));
                }
            }
            return Ok(None);
        }
    }
    Ok(None)
}

#[derive(Default)]
struct ParsedStsdEntry {
    codec_fourcc: [u8; 4],
    codec: String,
    width: u32,
    height: u32,
    sample_rate: u32,
    channels: u16,
    codec_config: Option<TrackCodecConfig>,
}

fn parse_visual_sample_entry(
    fourcc: [u8; 4],
    payload: &[u8],
) -> Result<ParsedStsdEntry, DemuxError> {
    if payload.len() < 78 {
        return Err(DemuxError::Malformed("truncated VisualSampleEntry"));
    }
    let width = u32::from(read_u16(payload, 24)?);
    let height = u32::from(read_u16(payload, 26)?);
    let mut codec_config: Option<TrackCodecConfig> = None;

    let mut iter = BoxIter::new(&payload[78..]);
    while let Some((child_kind, child_payload)) = iter.next_box()? {
        match (&fourcc, &child_kind) {
            (b"avc1" | b"avc3", b"avcC") if !child_payload.is_empty() => {
                codec_config = Some(TrackCodecConfig::Avc {
                    avcc: child_payload.to_vec(),
                    width,
                    height,
                });
            },
            (b"hvc1" | b"hev1", b"hvcC") if !child_payload.is_empty() => {
                codec_config = Some(TrackCodecConfig::Hevc(child_payload.to_vec()));
            },
            (b"vp09", b"vpcC") if !child_payload.is_empty() => {
                codec_config = Some(TrackCodecConfig::Vp9(child_payload.to_vec()));
            },
            (b"av01", b"av1C") if !child_payload.is_empty() => {
                codec_config = Some(TrackCodecConfig::Av1(child_payload.to_vec()));
            },
            _ => {},
        }
    }

    let codec = match &fourcc {
        b"avc1" | b"avc3" => "H264".to_owned(),
        b"hvc1" | b"hev1" => "HEVC".to_owned(),
        b"vp09" => "VP9".to_owned(),
        b"vp08" => "VP8".to_owned(),
        b"av01" => "AV1".to_owned(),
        _ => String::from_utf8_lossy(&fourcc).into_owned(),
    };

    Ok(ParsedStsdEntry {
        codec_fourcc: fourcc,
        codec,
        width,
        height,
        sample_rate: 0,
        channels: 0,
        codec_config: Some(codec_config.unwrap_or(TrackCodecConfig::Other)),
    })
}

fn find_esds_in_boxes(
    data: &[u8],
) -> Result<Option<(u8, Vec<u8>, Option<u32>, Option<u16>)>, DemuxError> {
    let mut iter = BoxIter::new(data);
    while let Some((child_kind, child_payload)) = iter.next_box()? {
        match &child_kind {
            b"esds" => {
                if let Some(parsed) = parse_esds(child_payload)? {
                    return Ok(Some(parsed));
                }
            },
            b"wave" => {
                if let Some(parsed) = find_esds_in_boxes(child_payload)? {
                    return Ok(Some(parsed));
                }
            },
            _ => {},
        }
    }
    Ok(None)
}

fn parse_audio_sample_entry(
    fourcc: [u8; 4],
    payload: &[u8],
) -> Result<ParsedStsdEntry, DemuxError> {
    if payload.len() < 28 {
        return Err(DemuxError::Malformed("truncated AudioSampleEntry"));
    }
    let qt_version = read_u16(payload, 8)?;
    let (mut channels, mut sample_rate, children_offset) = match qt_version {
        0 => {
            let ch = read_u16(payload, 16)?;
            let sr = read_u32(payload, 24)? >> 16;
            (ch, sr, 28usize)
        },
        1 => {
            if payload.len() < 44 {
                return Err(DemuxError::Malformed("truncated AudioSampleEntry v1"));
            }
            let ch = read_u16(payload, 16)?;
            let sr = read_u32(payload, 24)? >> 16;
            (ch, sr, 44usize)
        },
        2 => {
            if payload.len() < 64 {
                return Err(DemuxError::Malformed("truncated AudioSampleEntry v2"));
            }
            let sr_f64 = read_f64(payload, 36)?;
            let sr = if sr_f64.is_finite() && sr_f64 > 0.0 {
                sr_f64.round().min(f64::from(u32::MAX)) as u32
            } else {
                0
            };
            let ch = read_u32(payload, 44)?.min(u32::from(u16::MAX)) as u16;
            (ch, sr, 64usize)
        },
        _ => {
            let ch = read_u16(payload, 16)?;
            let sr = read_u32(payload, 24)? >> 16;
            (ch, sr, 28usize)
        },
    };

    let children = &payload[children_offset..];
    let mut codec_config = TrackCodecConfig::Other;
    let mut codec = match &fourcc {
        b"mp4a" => "AAC".to_owned(),
        b"Opus" | b"opus" => "Opus".to_owned(),
        b"fLaC" => "FLAC".to_owned(),
        _ => String::from_utf8_lossy(&fourcc).into_owned(),
    };

    match &fourcc {
        b"mp4a" => {
            if let Some((obj_type, dsc, asc_sr, asc_ch)) = find_esds_in_boxes(children)? {
                if let Some(sr) = asc_sr {
                    sample_rate = sr;
                }
                if let Some(ch) = asc_ch {
                    channels = ch;
                }
                if !dsc.is_empty() {
                    if obj_type == 0xDD {
                        codec = "Vorbis".to_owned();
                        codec_config = TrackCodecConfig::Vorbis(dsc);
                    } else {
                        codec_config = TrackCodecConfig::Aac {
                            decoder_specific_config: dsc,
                            sample_rate,
                            channels,
                        };
                    }
                }
            }
        },
        b"Opus" | b"opus" => {
            let mut iter = BoxIter::new(children);
            while let Some((child_kind, child_payload)) = iter.next_box()? {
                if &child_kind == b"dOps" {
                    if child_payload.len() < 11 {
                        return Err(DemuxError::Malformed("truncated dOps box"));
                    }
                    if child_payload[0] != 0 {
                        return Err(DemuxError::Unsupported("unsupported dOps version"));
                    }
                    let dops_ch = u16::from(child_payload[1]);
                    if dops_ch > 0 {
                        channels = dops_ch;
                    }
                    let input_sr = read_u32(child_payload, 4)?;
                    if sample_rate == 0 {
                        sample_rate = if input_sr > 0 { input_sr } else { 48_000 };
                    }
                    codec_config = TrackCodecConfig::Opus(child_payload.to_vec());
                    break;
                }
            }
        },
        _ => {},
    }

    Ok(ParsedStsdEntry {
        codec_fourcc: fourcc,
        codec,
        width: 0,
        height: 0,
        sample_rate,
        channels,
        codec_config: Some(codec_config),
    })
}

fn parse_stsd(body: &[u8], track_kind: TrackKind) -> Result<Option<ParsedStsdEntry>, DemuxError> {
    let (_version, _flags, rest) = read_fullbox_header(body)?;
    if rest.len() < 4 {
        return Err(DemuxError::Malformed("truncated stsd box"));
    }
    let entry_count = read_u32(rest, 0)?;
    if entry_count == 0 {
        return Ok(None);
    }
    let mut iter = BoxIter::new(&rest[4..]);
    let Some((fourcc, payload)) = iter.next_box()? else {
        return Err(DemuxError::Malformed("stsd entry_count > 0 but no entries"));
    };
    if &fourcc == b"encv" || &fourcc == b"enca" {
        return Err(DemuxError::Unsupported("encrypted fMP4 track"));
    }
    match track_kind {
        TrackKind::Video => Ok(Some(parse_visual_sample_entry(fourcc, payload)?)),
        TrackKind::Audio => Ok(Some(parse_audio_sample_entry(fourcc, payload)?)),
        TrackKind::Other => Ok(Some(ParsedStsdEntry {
            codec_fourcc: fourcc,
            codec: String::from_utf8_lossy(&fourcc).into_owned(),
            codec_config: Some(TrackCodecConfig::Other),
            ..ParsedStsdEntry::default()
        })),
    }
}

fn parse_stbl(body: &[u8], track_kind: TrackKind) -> Result<Option<ParsedStsdEntry>, DemuxError> {
    let mut iter = BoxIter::new(body);
    while let Some((kind, payload)) = iter.next_box()? {
        if &kind == b"stsd" {
            return parse_stsd(payload, track_kind);
        }
    }
    Ok(None)
}

fn parse_minf(body: &[u8], track_kind: TrackKind) -> Result<Option<ParsedStsdEntry>, DemuxError> {
    let mut iter = BoxIter::new(body);
    while let Some((kind, payload)) = iter.next_box()? {
        if &kind == b"stbl" {
            return parse_stbl(payload, track_kind);
        }
    }
    Ok(None)
}

fn parse_trak(body: &[u8]) -> Result<Fmp4Track, DemuxError> {
    let mut tkhd_info: Option<(u32, u32, u32)> = None;
    let mut mdia_payload: Option<&[u8]> = None;

    let mut iter = BoxIter::new(body);
    while let Some((kind, payload)) = iter.next_box()? {
        match &kind {
            b"tkhd" => tkhd_info = Some(parse_tkhd(payload)?),
            b"mdia" => mdia_payload = Some(payload),
            _ => {},
        }
    }

    let (track_id, tkhd_w, tkhd_h) =
        tkhd_info.ok_or(DemuxError::Malformed("trak missing tkhd box"))?;
    if track_id == 0 {
        return Err(DemuxError::Malformed("tkhd has zero track_id"));
    }
    let mdia = mdia_payload.ok_or(DemuxError::Malformed("trak missing mdia box"))?;

    let mut mdhd_info: Option<(u32, Option<Duration>)> = None;
    let mut track_kind = TrackKind::Other;
    let mut minf_payload: Option<&[u8]> = None;

    let mut mdia_iter = BoxIter::new(mdia);
    while let Some((kind, payload)) = mdia_iter.next_box()? {
        match &kind {
            b"mdhd" => mdhd_info = Some(parse_mdhd(payload)?),
            b"hdlr" => track_kind = parse_hdlr(payload)?,
            b"minf" => minf_payload = Some(payload),
            _ => {},
        }
    }

    let (timescale, duration) = mdhd_info.ok_or(DemuxError::Malformed("mdia missing mdhd box"))?;
    let stsd_entry = match minf_payload {
        Some(minf) => parse_minf(minf, track_kind)?,
        None => None,
    };

    let (codec_fourcc, codec, mut width, mut height, sample_rate, channels, codec_config) =
        match stsd_entry {
            Some(entry) => (
                entry.codec_fourcc,
                entry.codec,
                entry.width,
                entry.height,
                entry.sample_rate,
                entry.channels,
                entry.codec_config.unwrap_or(TrackCodecConfig::Other),
            ),
            None => (
                [0; 4],
                "unknown".to_owned(),
                0,
                0,
                0,
                0,
                TrackCodecConfig::Other,
            ),
        };

    if track_kind == TrackKind::Video {
        if width == 0 {
            width = tkhd_w;
        }
        if height == 0 {
            height = tkhd_h;
        }
    }

    Ok(Fmp4Track {
        track_id,
        kind: track_kind,
        codec_fourcc,
        codec,
        timescale,
        duration,
        width,
        height,
        sample_rate,
        channels,
        codec_config,
        defaults: TrackExtendsDefaults {
            track_id,
            ..TrackExtendsDefaults::default()
        },
    })
}

fn parse_moov(
    body: &[u8],
    major_brand: Option<[u8; 4]>,
    compatible_brands: Vec<[u8; 4]>,
) -> Result<Fmp4InitSegment, DemuxError> {
    let mut movie_timescale: u32 = 0;
    let mut mvhd_duration: Option<Duration> = None;
    let mut mehd_duration_units: Option<u64> = None;
    let mut trex_list: Vec<TrackExtendsDefaults> = Vec::new();
    let mut tracks: Vec<Fmp4Track> = Vec::new();

    let mut iter = BoxIter::new(body);
    while let Some((kind, payload)) = iter.next_box()? {
        match &kind {
            b"pssh" => {
                return Err(DemuxError::Unsupported("encrypted fMP4 (pssh present)"));
            },
            b"mvhd" => {
                let (ts, dur) = parse_mvhd(payload)?;
                movie_timescale = ts;
                mvhd_duration = dur;
            },
            b"mvex" => {
                let (mehd, trexs) = parse_mvex(payload)?;
                mehd_duration_units = mehd;
                trex_list.extend(trexs);
            },
            b"trak" => {
                let track = parse_trak(payload)?;
                if tracks
                    .iter()
                    .any(|existing| existing.track_id == track.track_id)
                {
                    return Err(DemuxError::Malformed("duplicate track_id in moov"));
                }
                tracks.push(track);
            },
            _ => {},
        }
    }

    if tracks.is_empty() {
        return Err(DemuxError::Malformed("moov contains no tracks"));
    }

    for trex in trex_list {
        if let Some(track) = tracks.iter_mut().find(|t| t.track_id == trex.track_id) {
            track.defaults = trex;
        }
    }

    let duration = mehd_duration_units
        .and_then(|units| scaled_duration(units, movie_timescale))
        .or(mvhd_duration);

    Ok(Fmp4InitSegment {
        major_brand,
        compatible_brands,
        movie_timescale,
        duration,
        tracks,
    })
}

// --- Media Segment (`moof` + `mdat`) Parsing ---

#[derive(Clone, Copy, Debug)]
struct TfhdBox {
    track_id: u32,
    base_data_offset: Option<u64>,
    default_sample_duration: Option<u32>,
    default_sample_size: Option<u32>,
    default_sample_flags: Option<u32>,
    duration_is_empty: bool,
    default_base_is_moof: bool,
}

fn parse_tfhd(body: &[u8]) -> Result<TfhdBox, DemuxError> {
    let (_version, flags, rest) = read_fullbox_header(body)?;
    if rest.len() < 4 {
        return Err(DemuxError::Malformed("truncated tfhd box"));
    }
    let track_id = read_u32(rest, 0)?;
    let mut pos = 4usize;

    let base_data_offset = if (flags & TFHD_BASE_DATA_OFFSET_PRESENT) != 0 {
        let v = read_u64(rest, pos)?;
        pos += 8;
        Some(v)
    } else {
        None
    };

    if (flags & TFHD_SAMPLE_DESC_INDEX_PRESENT) != 0 {
        let _sample_desc_idx = read_u32(rest, pos)?;
        pos += 4;
    }

    let default_sample_duration = if (flags & TFHD_DEFAULT_SAMPLE_DURATION_PRESENT) != 0 {
        let v = read_u32(rest, pos)?;
        pos += 4;
        Some(v)
    } else {
        None
    };

    let default_sample_size = if (flags & TFHD_DEFAULT_SAMPLE_SIZE_PRESENT) != 0 {
        let v = read_u32(rest, pos)?;
        pos += 4;
        Some(v)
    } else {
        None
    };

    let default_sample_flags = if (flags & TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT) != 0 {
        let v = read_u32(rest, pos)?;
        Some(v)
    } else {
        None
    };

    Ok(TfhdBox {
        track_id,
        base_data_offset,
        default_sample_duration,
        default_sample_size,
        default_sample_flags,
        duration_is_empty: (flags & TFHD_DURATION_IS_EMPTY) != 0,
        default_base_is_moof: (flags & TFHD_DEFAULT_BASE_IS_MOOF) != 0,
    })
}

fn parse_tfdt(body: &[u8]) -> Result<u64, DemuxError> {
    let (version, _flags, rest) = read_fullbox_header(body)?;
    match version {
        0 => Ok(u64::from(read_u32(rest, 0)?)),
        1 => read_u64(rest, 0),
        _ => Err(DemuxError::Malformed("unsupported tfdt version")),
    }
}

fn parse_mfhd(body: &[u8]) -> Result<u32, DemuxError> {
    let (_version, _flags, rest) = read_fullbox_header(body)?;
    read_u32(rest, 0)
}

#[derive(Clone, Copy, Debug)]
struct PlannedSample {
    track_id: u32,
    track_kind: TrackKind,
    timescale: u32,
    /// Absolute stream byte offset of this sample inside `mdat`.
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    duration: u32,
    is_keyframe: bool,
}

#[derive(Debug)]
struct PendingFragment {
    sequence_number: u32,
    samples: Vec<PlannedSample>,
    /// Minimum sample byte offset (valid when `!samples.is_empty()`).
    min_offset: u64,
    /// Maximum exclusive sample end byte offset (`max(offset + size)`).
    max_end: u64,
}

fn parse_moof(
    body: &[u8],
    moof_offset: u64,
    init: &Fmp4InitSegment,
    track_decode_times: &mut [u64],
) -> Result<PendingFragment, DemuxError> {
    let mut sequence_number: Option<u32> = None;
    let mut samples: Vec<PlannedSample> = Vec::new();
    let mut min_offset = u64::MAX;
    let mut max_end: u64 = 0;
    let mut prev_traf_end: Option<u64> = None;
    let mut stack_decode_times = [0u64; 8];
    let mut heap_decode_times: Vec<u64>;
    let updated_decode_times: &mut [u64] = if track_decode_times.len() <= stack_decode_times.len() {
        let slot = &mut stack_decode_times[..track_decode_times.len()];
        slot.copy_from_slice(track_decode_times);
        slot
    } else {
        heap_decode_times = track_decode_times.to_vec();
        heap_decode_times.as_mut_slice()
    };
    let mut zero_size_count: usize = 0;

    let mut iter = BoxIter::new(body);
    while let Some((kind, payload)) = iter.next_box()? {
        match &kind {
            b"pssh" => {
                return Err(DemuxError::Unsupported("encrypted fMP4 (pssh present)"));
            },
            b"mfhd" => {
                sequence_number = Some(parse_mfhd(payload)?);
            },
            b"traf" => {
                let mut tfhd: Option<TfhdBox> = None;
                let mut tfdt: Option<u64> = None;
                let mut truns: Vec<&[u8]> = Vec::new();

                let mut traf_iter = BoxIter::new(payload);
                while let Some((tkind, tpayload)) = traf_iter.next_box()? {
                    match &tkind {
                        b"senc" => {
                            return Err(DemuxError::Unsupported(
                                "encrypted sample fragment (senc present)",
                            ));
                        },
                        b"tfhd" => tfhd = Some(parse_tfhd(tpayload)?),
                        b"tfdt" => tfdt = Some(parse_tfdt(tpayload)?),
                        b"trun" => truns.push(tpayload),
                        _ => {},
                    }
                }

                let tfhd = tfhd.ok_or(DemuxError::Malformed("traf missing tfhd box"))?;
                let (track_index, track) = init
                    .tracks
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.track_id == tfhd.track_id)
                    .ok_or(DemuxError::Malformed("tfhd references unknown track_id"))?;

                if tfhd.duration_is_empty && truns.is_empty() {
                    continue;
                }

                // ISO/IEC 14496-12 §8.8.7 base_data_offset resolution:
                // 1) Explicit `base-data-offset-present`
                // 2) `default-base-is-moof` -> start of enclosing `moof`
                // 3) Implicit: first `traf` -> `moof_offset`; subsequent `traf` -> end of previous `traf`.
                let base_data_offset = if let Some(explicit) = tfhd.base_data_offset {
                    explicit
                } else if tfhd.default_base_is_moof {
                    moof_offset
                } else {
                    prev_traf_end.unwrap_or(moof_offset)
                };

                let default_duration = tfhd
                    .default_sample_duration
                    .unwrap_or(track.defaults.default_sample_duration);
                let default_size = tfhd
                    .default_sample_size
                    .unwrap_or(track.defaults.default_sample_size);
                let default_flags = tfhd
                    .default_sample_flags
                    .unwrap_or(track.defaults.default_sample_flags);

                let mut decode_time = tfdt.unwrap_or(updated_decode_times[track_index]);
                let mut current_offset = base_data_offset;
                let mut traf_wrote_bytes = false;

                for trun_body in truns {
                    let (version, flags, rest) = read_fullbox_header(trun_body)?;
                    if version > 1 {
                        return Err(DemuxError::Malformed("unsupported trun version"));
                    }
                    if rest.len() < 4 {
                        return Err(DemuxError::Malformed("truncated trun box"));
                    }
                    let sample_count_u32 = read_u32(rest, 0)?;
                    let mut pos = 4usize;

                    let has_data_offset = (flags & TRUN_DATA_OFFSET_PRESENT) != 0;
                    let has_first_flags = (flags & TRUN_FIRST_SAMPLE_FLAGS_PRESENT) != 0;
                    let has_dur = (flags & TRUN_SAMPLE_DURATION_PRESENT) != 0;
                    let has_size = (flags & TRUN_SAMPLE_SIZE_PRESENT) != 0;
                    let has_flags = (flags & TRUN_SAMPLE_FLAGS_PRESENT) != 0;
                    let has_cto = (flags & TRUN_SAMPLE_CTO_PRESENT) != 0;

                    if has_data_offset {
                        let rel = read_i32(rest, pos)?;
                        pos += 4;
                        current_offset = base_data_offset
                            .checked_add_signed(i64::from(rel))
                            .ok_or(DemuxError::Malformed("trun data_offset overflows"))?;
                    }
                    let first_sample_flags = if has_first_flags {
                        let v = read_u32(rest, pos)?;
                        pos += 4;
                        Some(v)
                    } else {
                        None
                    };

                    // Validate exact per-sample table byte length BEFORE allocating.
                    let fields_per_sample = usize::from(has_dur)
                        + usize::from(has_size)
                        + usize::from(has_flags)
                        + usize::from(has_cto);
                    let bytes_per_sample = fields_per_sample * 4;
                    let needed_bytes = u64::from(sample_count_u32)
                        .checked_mul(bytes_per_sample as u64)
                        .ok_or(DemuxError::Malformed("trun entry table size overflows"))?;
                    let remaining_bytes = (rest.len() - pos) as u64;
                    if needed_bytes > remaining_bytes {
                        return Err(DemuxError::Malformed("truncated trun sample entries"));
                    }

                    let sample_count = usize::try_from(sample_count_u32)
                        .map_err(|_| DemuxError::Unsupported("trun sample_count overflows"))?;
                    let new_total = samples
                        .len()
                        .checked_add(sample_count)
                        .ok_or(DemuxError::Unsupported("fragment sample count overflows"))?;
                    if new_total > MAX_SAMPLES_PER_FRAGMENT {
                        return Err(DemuxError::Unsupported(
                            "fragment exceeds maximum sample budget",
                        ));
                    }
                    if !has_size && default_size == 0 {
                        zero_size_count = zero_size_count.saturating_add(sample_count);
                        if zero_size_count > MAX_ZERO_SIZE_SAMPLES_PER_FRAGMENT {
                            return Err(DemuxError::Unsupported(
                                "fragment claims too many zero-size samples",
                            ));
                        }
                    }

                    samples
                        .try_reserve_exact(sample_count)
                        .map_err(|_| DemuxError::Unsupported("out of memory for trun samples"))?;

                    for idx in 0..sample_count {
                        let duration = if has_dur {
                            let v = read_u32(rest, pos)?;
                            pos += 4;
                            v
                        } else {
                            default_duration
                        };
                        let size = if has_size {
                            let v = read_u32(rest, pos)?;
                            pos += 4;
                            v
                        } else {
                            default_size
                        };
                        let sample_flags = if has_flags {
                            let v = read_u32(rest, pos)?;
                            pos += 4;
                            v
                        } else if idx == 0 {
                            first_sample_flags.unwrap_or(default_flags)
                        } else {
                            default_flags
                        };
                        let cto: i64 = if has_cto {
                            let v = if version == 0 {
                                i64::from(read_u32(rest, pos)?)
                            } else {
                                i64::from(read_i32(rest, pos)?)
                            };
                            pos += 4;
                            v
                        } else {
                            0
                        };

                        let dts = i64::try_from(decode_time)
                            .map_err(|_| DemuxError::Malformed("fMP4 DTS overflows i64"))?;
                        let pts = dts
                            .checked_add(cto)
                            .ok_or(DemuxError::Malformed("fMP4 PTS overflows i64"))?;
                        decode_time = decode_time
                            .checked_add(u64::from(duration))
                            .ok_or(DemuxError::Malformed("fMP4 decode time overflows"))?;

                        let sample_offset = current_offset;
                        let sample_end = sample_offset
                            .checked_add(u64::from(size))
                            .ok_or(DemuxError::Malformed("fMP4 sample byte range overflows"))?;
                        current_offset = sample_end;
                        traf_wrote_bytes = true;

                        min_offset = min_offset.min(sample_offset);
                        max_end = max_end.max(sample_end);

                        samples.push(PlannedSample {
                            track_id: track.track_id,
                            track_kind: track.kind,
                            timescale: track.timescale,
                            offset: sample_offset,
                            size,
                            dts,
                            pts,
                            duration,
                            is_keyframe: sample_flags_is_keyframe(sample_flags),
                        });
                    }
                }

                if traf_wrote_bytes {
                    prev_traf_end = Some(current_offset);
                }
                updated_decode_times[track_index] = decode_time;
            },
            _ => {},
        }
    }

    let sequence_number = sequence_number.ok_or(DemuxError::Malformed("moof missing mfhd box"))?;
    track_decode_times.copy_from_slice(updated_decode_times);

    Ok(PendingFragment {
        sequence_number,
        samples,
        min_offset,
        max_end,
    })
}

#[derive(Debug)]
enum ParserState {
    TopLevel,
    SkippingBox {
        remaining: u64,
    },
    ReadingMdat {
        payload_start: u64,
        payload_end: Option<u64>,
        fragment: PendingFragment,
        samples_extracted: bool,
    },
}

/// Streaming pure-Rust ISO BMFF Fragmented MP4 (fMP4 / MSE) demuxer.
pub struct Fmp4Demuxer {
    buf: Vec<u8>,
    buf_pos: usize,
    stream_pos: u64,
    state: ParserState,
    pending_ftyp: Option<([u8; 4], Vec<[u8; 4]>)>,
    init_segment: Option<Fmp4InitSegment>,
    track_decode_times: Vec<u64>,
    pending_fragment: Option<PendingFragment>,
    last_sequence_number: Option<u32>,
    ready_samples: VecDeque<DemuxSample>,
}

impl Default for Fmp4Demuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl Fmp4Demuxer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            buf_pos: 0,
            stream_pos: 0,
            state: ParserState::TopLevel,
            pending_ftyp: None,
            init_segment: None,
            track_decode_times: Vec::new(),
            pending_fragment: None,
            last_sequence_number: None,
            ready_samples: VecDeque::new(),
        }
    }

    /// Push an arbitrary byte chunk (e.g. from MSE `SourceBuffer.appendBuffer`).
    pub fn push(&mut self, mut data: &[u8]) -> Result<(), DemuxError> {
        if let ParserState::SkippingBox { remaining } = &mut self.state {
            let take = (data.len() as u64).min(*remaining) as usize;
            *remaining -= take as u64;
            self.stream_pos = self
                .stream_pos
                .checked_add(take as u64)
                .ok_or(DemuxError::Malformed("fMP4 stream offset overflows"))?;
            data = &data[take..];
            if *remaining > 0 {
                return Ok(());
            }
            self.state = ParserState::TopLevel;
        }

        if !data.is_empty() {
            self.buf.extend_from_slice(data);
        }
        self.parse_loop()?;
        self.compact_buffer();
        Ok(())
    }

    /// Parsed initialization segment (`ftyp` + `moov`), once received.
    pub fn init_segment(&self) -> Option<&Fmp4InitSegment> {
        self.init_segment.as_ref()
    }

    /// Parsed tracks from the active initialization segment, once received.
    pub fn tracks(&self) -> Option<&[Fmp4Track]> {
        self.init_segment
            .as_ref()
            .map(|init| init.tracks.as_slice())
    }

    /// Pull the next demuxed sample in fragment order, or `Ok(None)` when more
    /// bytes must be pushed before another fragment's samples are ready.
    pub fn next_sample(&mut self) -> Result<Option<DemuxSample>, DemuxError> {
        let sample = self.ready_samples.pop_front();
        if self.ready_samples.is_empty() && self.ready_samples.capacity() > 1024 {
            self.ready_samples.shrink_to(64);
        }
        Ok(sample)
    }

    /// Finalize the current segment boundary (completing an EOF-sized `mdat`
    /// whose samples have already been extracted, or reporting an error if a
    /// box / `mdat` was truncated mid-segment).
    pub fn flush_segment(&mut self) -> Result<(), DemuxError> {
        match &self.state {
            ParserState::ReadingMdat {
                samples_extracted: true,
                ..
            } => {
                self.buf.clear();
                self.buf_pos = 0;
                if self.buf.capacity() > 256 * 1024 {
                    self.buf.shrink_to(COMPACT_THRESHOLD);
                }
                self.state = ParserState::TopLevel;
                Ok(())
            },
            ParserState::ReadingMdat {
                samples_extracted: false,
                ..
            } => Err(DemuxError::Malformed("truncated mdat segment")),
            ParserState::SkippingBox { remaining } if *remaining > 0 => {
                Err(DemuxError::Malformed("truncated box at end of segment"))
            },
            ParserState::SkippingBox { .. } => {
                self.state = ParserState::TopLevel;
                Ok(())
            },
            ParserState::TopLevel => {
                if !self.available().is_empty() {
                    return Err(DemuxError::Malformed("incomplete box at end of segment"));
                }
                if let Some(frag) = self.pending_fragment.as_ref() {
                    if !frag.samples.is_empty() {
                        return Err(DemuxError::Malformed(
                            "moof segment ended without matching mdat",
                        ));
                    }
                    self.pending_fragment = None;
                }
                Ok(())
            },
        }
    }

    /// Reset parser state per W3C MSE "Reset Parser State": discards incomplete
    /// bytes, pending fragment state, and queued samples while preserving the
    /// active initialization segment (`moov` / `trex` track definitions).
    pub fn reset_parser_state(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > COMPACT_THRESHOLD {
            self.buf = Vec::new();
        }
        self.buf_pos = 0;
        self.stream_pos = 0;
        self.state = ParserState::TopLevel;
        self.pending_fragment = None;
        self.ready_samples.clear();
        if self.ready_samples.capacity() > 64 {
            self.ready_samples = VecDeque::new();
        }
        for dt in &mut self.track_decode_times {
            *dt = 0;
        }
    }

    /// Number of unparsed bytes currently retained in the input buffer.
    #[inline]
    pub fn buffered_len(&self) -> usize {
        self.buf.len().saturating_sub(self.buf_pos)
    }

    /// Number of demuxed samples currently queued for [`Self::next_sample`].
    #[inline]
    pub fn queued_samples(&self) -> usize {
        self.ready_samples.len()
    }

    /// Approximate heap bytes currently owned by this streaming demuxer.
    pub fn heap_size_bytes(&self) -> usize {
        let samples_payload: usize = self.ready_samples.iter().map(|s| s.data.capacity()).sum();
        self.buf
            .capacity()
            .saturating_add(
                self.ready_samples
                    .capacity()
                    .saturating_mul(std::mem::size_of::<DemuxSample>()),
            )
            .saturating_add(samples_payload)
    }

    /// `mfhd.sequence_number` from the most recently parsed `moof`, if any.
    #[inline]
    pub fn last_sequence_number(&self) -> Option<u32> {
        self.last_sequence_number
    }

    #[inline]
    fn available(&self) -> &[u8] {
        &self.buf[self.buf_pos..]
    }

    #[inline]
    fn consume(&mut self, n: usize) -> Result<(), DemuxError> {
        self.buf_pos = self
            .buf_pos
            .checked_add(n)
            .ok_or(DemuxError::Malformed("fMP4 buffer cursor overflows"))?;
        self.stream_pos = self
            .stream_pos
            .checked_add(n as u64)
            .ok_or(DemuxError::Malformed("fMP4 stream offset overflows"))?;
        Ok(())
    }

    fn compact_buffer(&mut self) {
        if self.buf_pos == self.buf.len() {
            self.buf.clear();
            self.buf_pos = 0;
            if self.buf.capacity() > 256 * 1024 {
                self.buf.shrink_to(COMPACT_THRESHOLD);
            }
        } else if self.buf_pos >= COMPACT_THRESHOLD {
            self.buf.drain(..self.buf_pos);
            self.buf_pos = 0;
            if self.buf.capacity() > 256 * 1024 && self.buf.len() * 4 < self.buf.capacity() {
                self.buf.shrink_to(self.buf.len().max(COMPACT_THRESHOLD));
            }
        }
    }

    fn start_skipping(&mut self, len: u64) -> Result<(), DemuxError> {
        let avail = self.available().len() as u64;
        if avail >= len {
            let step = usize::try_from(len)
                .map_err(|_| DemuxError::Malformed("fMP4 skip length overflows"))?;
            self.consume(step)?;
            self.state = ParserState::TopLevel;
        } else {
            let step = avail as usize;
            self.consume(step)?;
            self.state = ParserState::SkippingBox {
                remaining: len - avail,
            };
        }
        Ok(())
    }

    fn parse_loop(&mut self) -> Result<(), DemuxError> {
        loop {
            let state = std::mem::replace(&mut self.state, ParserState::TopLevel);
            match state {
                ParserState::SkippingBox { mut remaining } => {
                    let avail = self.available().len() as u64;
                    if avail == 0 {
                        self.state = ParserState::SkippingBox { remaining };
                        return Ok(());
                    }
                    let take = avail.min(remaining) as usize;
                    remaining -= take as u64;
                    self.consume(take)?;
                    if remaining > 0 {
                        self.state = ParserState::SkippingBox { remaining };
                        return Ok(());
                    }
                },
                ParserState::ReadingMdat {
                    payload_start,
                    payload_end,
                    fragment,
                    samples_extracted: true,
                } => {
                    // EOF-sized `mdat` whose planned samples were already extracted:
                    // discard trailing bytes until `flush_segment()` resets to `TopLevel`.
                    let avail = self.available().len();
                    if avail > 0 {
                        self.consume(avail)?;
                    }
                    self.state = ParserState::ReadingMdat {
                        payload_start,
                        payload_end,
                        fragment,
                        samples_extracted: true,
                    };
                    return Ok(());
                },
                ParserState::ReadingMdat {
                    payload_start,
                    payload_end,
                    fragment,
                    samples_extracted: false,
                } => {
                    let max_end = fragment.max_end;
                    let avail_len = self.available().len() as u64;
                    let buffered_end = self
                        .stream_pos
                        .checked_add(avail_len)
                        .ok_or(DemuxError::Malformed("fMP4 stream offset overflows"))?;
                    if buffered_end < max_end {
                        self.state = ParserState::ReadingMdat {
                            payload_start,
                            payload_end,
                            fragment,
                            samples_extracted: false,
                        };
                        return Ok(());
                    }

                    // Extract every planned sample from `self.available()`.
                    let avail = &self.buf[self.buf_pos..];
                    for planned in &fragment.samples {
                        let rel_start = usize::try_from(planned.offset - payload_start)
                            .map_err(|_| DemuxError::Malformed("sample offset overflows"))?;
                        let rel_end = rel_start
                            .checked_add(planned.size as usize)
                            .ok_or(DemuxError::Malformed("sample end overflows"))?;
                        let slice = avail
                            .get(rel_start..rel_end)
                            .ok_or(DemuxError::Malformed("sample exceeds buffered mdat"))?;
                        let pts_us = ticks_to_us_signed(planned.pts, planned.timescale);
                        let dts_us = ticks_to_us_signed(planned.dts, planned.timescale);
                        let duration_us =
                            ticks_to_us_unsigned(u64::from(planned.duration), planned.timescale);
                        self.ready_samples.push_back(DemuxSample {
                            track_id: u64::from(planned.track_id),
                            track_kind: planned.track_kind,
                            pts_us,
                            dts_us,
                            duration_us,
                            pts: planned.pts,
                            dts: planned.dts,
                            duration: Some(u64::from(planned.duration)),
                            timescale: u64::from(planned.timescale),
                            is_keyframe: planned.is_keyframe,
                            is_discardable: false,
                            data: slice.to_vec(),
                        });
                    }

                    let consumed = usize::try_from(max_end - payload_start)
                        .map_err(|_| DemuxError::Malformed("mdat consume length overflows"))?;
                    self.consume(consumed)?;

                    match payload_end {
                        Some(end) => {
                            let trailing = end - max_end;
                            if trailing > 0 {
                                self.start_skipping(trailing)?;
                            }
                        },
                        None => {
                            self.state = ParserState::ReadingMdat {
                                payload_start,
                                payload_end: None,
                                fragment,
                                samples_extracted: true,
                            };
                        },
                    }
                },
                ParserState::TopLevel => {
                    if !self.parse_top_level_box()? {
                        return Ok(());
                    }
                },
            }
        }
    }

    fn parse_top_level_box(&mut self) -> Result<bool, DemuxError> {
        let HeaderParse::Complete(header) = parse_top_level_header(self.available())? else {
            return Ok(false);
        };

        match &header.kind {
            b"ftyp" => {
                let Some(total_u64) = header.total_size else {
                    return Err(DemuxError::Malformed("ftyp box cannot have size 0"));
                };
                if total_u64 > MAX_METADATA_BOX_SIZE {
                    return Err(DemuxError::Unsupported("ftyp box exceeds size limit"));
                }
                let total = usize::try_from(total_u64)
                    .map_err(|_| DemuxError::Malformed("ftyp box size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let parsed = parse_ftyp(&self.available()[header.header_len..total])?;
                self.pending_ftyp = Some(parsed);
                self.consume(total)?;
                Ok(true)
            },
            b"moov" => {
                let Some(total_u64) = header.total_size else {
                    return Err(DemuxError::Malformed("moov box cannot have size 0"));
                };
                if total_u64 > MAX_METADATA_BOX_SIZE {
                    return Err(DemuxError::Unsupported("moov box exceeds size limit"));
                }
                let total = usize::try_from(total_u64)
                    .map_err(|_| DemuxError::Malformed("moov box size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let (major, compat) = self
                    .pending_ftyp
                    .take()
                    .map(|(m, c)| (Some(m), c))
                    .unwrap_or((None, Vec::new()));
                let init = parse_moov(&self.available()[header.header_len..total], major, compat)?;
                self.track_decode_times = vec![0u64; init.tracks.len()];
                self.init_segment = Some(init);
                self.pending_fragment = None;
                self.consume(total)?;
                Ok(true)
            },
            b"moof" => {
                let Some(total_u64) = header.total_size else {
                    return Err(DemuxError::Malformed("moof box cannot have size 0"));
                };
                if total_u64 > MAX_METADATA_BOX_SIZE {
                    return Err(DemuxError::Unsupported("moof box exceeds size limit"));
                }
                let total = usize::try_from(total_u64)
                    .map_err(|_| DemuxError::Malformed("moof box size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                if let Some(prev) = self.pending_fragment.as_ref() {
                    if !prev.samples.is_empty() {
                        return Err(DemuxError::Malformed(
                            "moof followed by another moof without mdat",
                        ));
                    }
                }
                let Some(init) = self.init_segment.as_ref() else {
                    return Err(DemuxError::Malformed(
                        "moof arrived before moov initialization segment",
                    ));
                };
                let moof_offset = self.stream_pos;
                let moof_body = &self.buf[self.buf_pos + header.header_len..self.buf_pos + total];
                let fragment =
                    parse_moof(moof_body, moof_offset, init, &mut self.track_decode_times)?;
                self.last_sequence_number = Some(fragment.sequence_number);
                self.pending_fragment = Some(fragment);
                self.consume(total)?;
                Ok(true)
            },
            b"mdat" => {
                let mdat_start = self.stream_pos;
                let payload_start = mdat_start
                    .checked_add(header.header_len as u64)
                    .ok_or(DemuxError::Malformed("mdat payload offset overflows"))?;
                let payload_end = match header.total_size {
                    Some(sz) => Some(
                        mdat_start
                            .checked_add(sz)
                            .ok_or(DemuxError::Malformed("mdat end offset overflows"))?,
                    ),
                    None => None,
                };
                let Some(fragment) = self.pending_fragment.take() else {
                    return Err(DemuxError::Malformed("mdat box without preceding moof"));
                };
                self.consume(header.header_len)?;

                if fragment.samples.is_empty() {
                    match payload_end {
                        Some(end) => {
                            self.start_skipping(end - payload_start)?;
                        },
                        None => {
                            self.state = ParserState::ReadingMdat {
                                payload_start,
                                payload_end: None,
                                fragment,
                                samples_extracted: true,
                            };
                        },
                    }
                    return Ok(true);
                }

                // Validate every planned sample lies inside this `mdat` payload and within budget.
                if fragment.min_offset < payload_start {
                    return Err(DemuxError::Malformed("sample offset precedes mdat payload"));
                }
                if let Some(end) = payload_end {
                    if fragment.max_end > end {
                        return Err(DemuxError::Malformed("sample extends past end of mdat"));
                    }
                }
                let needed_span = fragment
                    .max_end
                    .checked_sub(payload_start)
                    .ok_or(DemuxError::Malformed("mdat span underflows"))?;
                if needed_span > MAX_FRAGMENT_BUFFER_SIZE {
                    return Err(DemuxError::Unsupported(
                        "mdat fragment exceeds maximum buffer budget",
                    ));
                }

                self.state = ParserState::ReadingMdat {
                    payload_start,
                    payload_end,
                    fragment,
                    samples_extracted: false,
                };
                Ok(true)
            },
            b"pssh" => Err(DemuxError::Unsupported("encrypted fMP4 (pssh present)")),
            // Optional / ignorable top-level boxes (`styp`, `sidx`, `free`, `skip`, `emsg`, `prft`, `mfra`, ...).
            _ => {
                let Some(total_u64) = header.total_size else {
                    return Err(DemuxError::Unsupported(
                        "EOF-sized non-mdat top-level box not supported in streaming mode",
                    ));
                };
                let payload_len = total_u64 - header.header_len as u64;
                self.consume(header.header_len)?;
                self.start_skipping(payload_len)?;
                Ok(true)
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mp4_fullbox(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(4 + payload.len());
        body.push(version);
        body.extend_from_slice(&flags.to_be_bytes()[1..4]);
        body.extend_from_slice(payload);
        mp4_box(kind, &body)
    }

    fn build_mvhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 96];
        b[8..12].copy_from_slice(&timescale.to_be_bytes());
        b[12..16].copy_from_slice(&duration.to_be_bytes());
        mp4_fullbox(b"mvhd", 0, 0, &b)
    }

    fn build_tkhd(track_id: u32, width: u32, height: u32) -> Vec<u8> {
        let mut b = vec![0u8; 80];
        b[8..12].copy_from_slice(&track_id.to_be_bytes());
        b[72..76].copy_from_slice(&(width << 16).to_be_bytes());
        b[76..80].copy_from_slice(&(height << 16).to_be_bytes());
        mp4_fullbox(b"tkhd", 0, 3, &b)
    }

    fn build_mdhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 20];
        b[8..12].copy_from_slice(&timescale.to_be_bytes());
        b[12..16].copy_from_slice(&duration.to_be_bytes());
        mp4_fullbox(b"mdhd", 0, 0, &b)
    }

    fn build_hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut b = vec![0u8; 21];
        b[4..8].copy_from_slice(handler);
        mp4_fullbox(b"hdlr", 0, 0, &b)
    }

    fn build_visual_stsd(entry_fourcc: &[u8; 4], w: u16, h: u16, cfg_box: &[u8]) -> Vec<u8> {
        let mut entry = vec![0u8; 78];
        entry[6..8].copy_from_slice(&1u16.to_be_bytes());
        entry[24..26].copy_from_slice(&w.to_be_bytes());
        entry[26..28].copy_from_slice(&h.to_be_bytes());
        entry.extend_from_slice(cfg_box);
        let entry_box = mp4_box(entry_fourcc, &entry);
        let mut stsd = Vec::new();
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&entry_box);
        mp4_fullbox(b"stsd", 0, 0, &stsd)
    }

    fn build_audio_stsd(
        entry_fourcc: &[u8; 4],
        channels: u16,
        sample_rate: u32,
        cfg_box: &[u8],
    ) -> Vec<u8> {
        let mut entry = vec![0u8; 28];
        entry[6..8].copy_from_slice(&1u16.to_be_bytes());
        entry[16..18].copy_from_slice(&channels.to_be_bytes());
        entry[18..20].copy_from_slice(&16u16.to_be_bytes());
        entry[24..28].copy_from_slice(&(sample_rate << 16).to_be_bytes());
        entry.extend_from_slice(cfg_box);
        let entry_box = mp4_box(entry_fourcc, &entry);
        let mut stsd = Vec::new();
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&entry_box);
        mp4_fullbox(b"stsd", 0, 0, &stsd)
    }

    fn build_esds_box(asc: &[u8]) -> Vec<u8> {
        let mut dsi = vec![0x05u8, asc.len() as u8];
        dsi.extend_from_slice(asc);

        let mut dcd = vec![0x04u8, (13 + dsi.len()) as u8, 0x40, 0x15];
        dcd.extend_from_slice(&[0u8; 11]);
        dcd.extend_from_slice(&dsi);

        let mut esd = vec![0x03u8, (3 + dcd.len()) as u8, 0x00, 0x01, 0x00];
        esd.extend_from_slice(&dcd);
        mp4_fullbox(b"esds", 0, 0, &esd)
    }

    fn build_trak(
        track_id: u32,
        handler: &[u8; 4],
        timescale: u32,
        w: u32,
        h: u32,
        stsd: Vec<u8>,
    ) -> Vec<u8> {
        let stbl = mp4_box(b"stbl", &stsd);
        let minf = mp4_box(b"minf", &stbl);
        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&build_mdhd(timescale, 0));
        mdia_body.extend_from_slice(&build_hdlr(handler));
        mdia_body.extend_from_slice(&minf);
        let mdia = mp4_box(b"mdia", &mdia_body);

        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&build_tkhd(track_id, w, h));
        trak_body.extend_from_slice(&mdia);
        mp4_box(b"trak", &trak_body)
    }

    fn build_trex(track_id: u32, def_dur: u32, def_size: u32, def_flags: u32) -> Vec<u8> {
        let mut b = Vec::with_capacity(20);
        b.extend_from_slice(&track_id.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&def_dur.to_be_bytes());
        b.extend_from_slice(&def_size.to_be_bytes());
        b.extend_from_slice(&def_flags.to_be_bytes());
        mp4_fullbox(b"trex", 0, 0, &b)
    }

    fn build_ftyp() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"iso5");
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(b"iso5");
        b.extend_from_slice(b"dash");
        mp4_box(b"ftyp", &b)
    }

    /// Build a 4-track synthetic fMP4 init segment covering H.264 (`avcC`),
    /// AAC (`esds`), VP9 (`vpcC`), and Opus (`dOps`), plus HEVC (`hvcC`) and AV1 (`av1C`).
    fn build_synthetic_multi_codec_init() -> Vec<u8> {
        let avcc = vec![0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x02, 0x67, 0x64];
        let t1 = build_trak(
            1,
            b"vide",
            90_000,
            1920,
            1080,
            build_visual_stsd(b"avc1", 1920, 1080, &mp4_box(b"avcC", &avcc)),
        );

        // AAC-LC 48 kHz stereo ASC: 0x11, 0x90 (AOT=2, freq_idx=3 [48000], ch=2).
        let aac_asc = vec![0x11, 0x90];
        let t2 = build_trak(
            2,
            b"soun",
            48_000,
            0,
            0,
            build_audio_stsd(b"mp4a", 2, 48_000, &build_esds_box(&aac_asc)),
        );

        // VP9 vpcC (FullBox payload: version=1, flags=0, profile=0, level=31, bitdepth/chroma, color, 0 init).
        let vpcc = vec![
            0x01, 0x00, 0x00, 0x00, 0x00, 0x1F, 0x80, 0x01, 0x01, 0x01, 0x00, 0x00,
        ];
        let t3 = build_trak(
            3,
            b"vide",
            30_000,
            1280,
            720,
            build_visual_stsd(b"vp09", 1280, 720, &mp4_box(b"vpcC", &vpcc)),
        );

        // Opus dOps: ver=0, ch=2, preskip=312, input_sr=48000, gain=0, mapping=0.
        let dops = vec![
            0x00, 0x02, 0x01, 0x38, 0x00, 0x00, 0xBB, 0x80, 0x00, 0x00, 0x00,
        ];
        let t4 = build_trak(
            4,
            b"soun",
            48_000,
            0,
            0,
            build_audio_stsd(b"Opus", 2, 48_000, &mp4_box(b"dOps", &dops)),
        );

        // HEVC hvcC + AV1 av1C tracks.
        let hvcc = vec![0x01, 0x01, 0x60, 0x00, 0x00, 0x00];
        let t5 = build_trak(
            5,
            b"vide",
            90_000,
            3840,
            2160,
            build_visual_stsd(b"hvc1", 3840, 2160, &mp4_box(b"hvcC", &hvcc)),
        );
        let av1c = vec![0x81, 0x04, 0x0C, 0x00];
        let t6 = build_trak(
            6,
            b"vide",
            60_000,
            1920,
            1080,
            build_visual_stsd(b"av01", 1920, 1080, &mp4_box(b"av1C", &av1c)),
        );

        let mut mvex_body = Vec::new();
        mvex_body.extend_from_slice(&mp4_fullbox(b"mehd", 0, 0, &5000u32.to_be_bytes()));
        mvex_body.extend_from_slice(&build_trex(1, 3000, 0, 0x0101_0000));
        mvex_body.extend_from_slice(&build_trex(2, 1024, 0, 0x0200_0000));
        mvex_body.extend_from_slice(&build_trex(3, 1000, 0, 0x0101_0000));
        mvex_body.extend_from_slice(&build_trex(4, 960, 0, 0x0200_0000));
        mvex_body.extend_from_slice(&build_trex(5, 3000, 0, 0x0101_0000));
        mvex_body.extend_from_slice(&build_trex(6, 1000, 0, 0x0101_0000));
        let mvex = mp4_box(b"mvex", &mvex_body);

        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&build_mvhd(1000, 0));
        moov_body.extend_from_slice(&t1);
        moov_body.extend_from_slice(&t2);
        moov_body.extend_from_slice(&t3);
        moov_body.extend_from_slice(&t4);
        moov_body.extend_from_slice(&t5);
        moov_body.extend_from_slice(&t6);
        moov_body.extend_from_slice(&mvex);

        let mut out = build_ftyp();
        out.extend_from_slice(&mp4_box(b"moov", &moov_body));
        out
    }

    /// Build a single-track `styp` + `moof` + `mdat` fragment with `trun` v1 signed CTO.
    fn build_fragment(
        seq: u32,
        track_id: u32,
        base_dts: u64,
        tfdt_v1: bool,
        samples: &[(&[u8], u32, u32, i32)], // (payload, duration, flags, signed_cto)
    ) -> Vec<u8> {
        let mfhd = mp4_fullbox(b"mfhd", 0, 0, &seq.to_be_bytes());
        let tfhd = mp4_fullbox(
            b"tfhd",
            0,
            TFHD_DEFAULT_BASE_IS_MOOF,
            &track_id.to_be_bytes(),
        );
        let tfdt = if tfdt_v1 {
            mp4_fullbox(b"tfdt", 1, 0, &base_dts.to_be_bytes())
        } else {
            mp4_fullbox(b"tfdt", 0, 0, &(base_dts as u32).to_be_bytes())
        };

        let trun_flags = TRUN_DATA_OFFSET_PRESENT
            | TRUN_SAMPLE_DURATION_PRESENT
            | TRUN_SAMPLE_SIZE_PRESENT
            | TRUN_SAMPLE_FLAGS_PRESENT
            | TRUN_SAMPLE_CTO_PRESENT;

        // Compute `moof` size first so `data_offset` = moof_size + 8 (mdat header).
        let build_trun = |data_offset: i32| {
            let mut b = Vec::new();
            b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
            b.extend_from_slice(&data_offset.to_be_bytes());
            for &(data, dur, flags, cto) in samples {
                b.extend_from_slice(&dur.to_be_bytes());
                b.extend_from_slice(&(data.len() as u32).to_be_bytes());
                b.extend_from_slice(&flags.to_be_bytes());
                b.extend_from_slice(&cto.to_be_bytes());
            }
            mp4_fullbox(b"trun", 1, trun_flags, &b)
        };

        let dummy_trun = build_trun(0);
        let mut dummy_traf = Vec::new();
        dummy_traf.extend_from_slice(&tfhd);
        dummy_traf.extend_from_slice(&tfdt);
        dummy_traf.extend_from_slice(&dummy_trun);
        let dummy_moof_size = 8 + mfhd.len() + 8 + dummy_traf.len();

        let real_trun = build_trun((dummy_moof_size + 8) as i32);
        let mut traf_body = Vec::new();
        traf_body.extend_from_slice(&tfhd);
        traf_body.extend_from_slice(&tfdt);
        traf_body.extend_from_slice(&real_trun);
        let traf = mp4_box(b"traf", &traf_body);

        let mut moof_body = Vec::new();
        moof_body.extend_from_slice(&mfhd);
        moof_body.extend_from_slice(&traf);
        let moof = mp4_box(b"moof", &moof_body);
        assert_eq!(moof.len(), dummy_moof_size);

        let mut mdat_payload = Vec::new();
        for &(data, _, _, _) in samples {
            mdat_payload.extend_from_slice(data);
        }
        let mdat = mp4_box(b"mdat", &mdat_payload);

        let mut seg = mp4_box(b"styp", b"msdh\x00\x00\x00\x00msdhmsix");
        seg.extend_from_slice(&moof);
        seg.extend_from_slice(&mdat);
        seg
    }

    #[test]
    fn sniffs_fmp4_segments() {
        let init = build_synthetic_multi_codec_init();
        assert!(is_fmp4_init_segment(&init));
        assert!(!is_fmp4_media_segment(&init));
        let frag = build_fragment(1, 1, 0, false, &[(b"abc", 3000, 0x0200_0000, 0)]);
        assert!(is_fmp4_media_segment(&frag));
        assert!(!is_fmp4_init_segment(&frag));
    }

    #[test]
    fn parses_multi_codec_init_and_multi_fragment_byte_by_byte_with_negative_cto() {
        let init = build_synthetic_multi_codec_init();
        // Fragment 1: H.264 B-frame reordering with negative signed trun v1 CTO (-3000 ticks @ 90kHz).
        let frag1 = build_fragment(
            1,
            1,
            90_000,
            true,
            &[
                (b"idr-frame", 3000, 0x0200_0000, 6000), // DTS=90000, PTS=96000 (keyframe)
                (b"p-frame", 3000, 0x0101_0000, 3000),   // DTS=93000, PTS=96000
                (b"b-frame-neg", 3000, 0x0101_0000, -3000), // DTS=96000, PTS=93000 (negative CTO!)
            ],
        );
        // Fragment 2: Opus audio track 4 with negative initial CTO resulting in negative PTS!
        let frag2 = build_fragment(
            2,
            4,
            0,
            false,
            &[
                (b"opus-0", 960, 0x0200_0000, -480), // DTS=0, PTS=-480 (-10000 us)
                (b"opus-1", 960, 0x0200_0000, 0),    // DTS=960, PTS=960 (20000 us)
            ],
        );
        // Fragment 3: VP9 track 3.
        let frag3 = build_fragment(3, 3, 0, false, &[(b"vp9-key", 1000, 0x0200_0000, 0)]);

        let mut full = Vec::new();
        full.extend_from_slice(&init);
        full.extend_from_slice(&frag1);
        full.extend_from_slice(&frag2);
        full.extend_from_slice(&frag3);

        // Push 1 byte at a time!
        let mut demuxer = Fmp4Demuxer::new();
        let mut samples = Vec::new();
        for b in &full {
            demuxer
                .push(std::slice::from_ref(b))
                .expect("byte-by-byte push succeeds");
            while let Some(s) = demuxer.next_sample().expect("next_sample") {
                samples.push(s);
            }
        }
        demuxer.flush_segment().expect("clean segment boundary");

        let parsed_init = demuxer.init_segment().expect("init parsed");
        assert_eq!(parsed_init.major_brand, Some(*b"iso5"));
        assert_eq!(parsed_init.duration, Some(Duration::from_secs(5)));
        assert_eq!(parsed_init.tracks.len(), 6);

        let t1 = parsed_init.find_track(1).unwrap();
        assert_eq!(t1.codec, "H264");
        assert!(matches!(
            t1.codec_config,
            TrackCodecConfig::Avc {
                width: 1920,
                height: 1080,
                ..
            }
        ));

        let t2 = parsed_init.find_track(2).unwrap();
        assert_eq!(t2.codec, "AAC");
        assert_eq!(
            t2.codec_config,
            TrackCodecConfig::Aac {
                decoder_specific_config: vec![0x11, 0x90],
                sample_rate: 48_000,
                channels: 2,
            }
        );

        let t3 = parsed_init.find_track(3).unwrap();
        assert_eq!(t3.codec, "VP9");
        assert!(matches!(t3.codec_config, TrackCodecConfig::Vp9(ref v) if v.len() == 12));

        let t4 = parsed_init.find_track(4).unwrap();
        assert_eq!(t4.codec, "Opus");
        assert_eq!(t4.channels, 2);
        assert!(matches!(t4.codec_config, TrackCodecConfig::Opus(ref v) if v.len() == 11));

        let t5 = parsed_init.find_track(5).unwrap();
        assert_eq!(t5.codec, "HEVC");
        assert!(matches!(t5.codec_config, TrackCodecConfig::Hevc(_)));

        let t6 = parsed_init.find_track(6).unwrap();
        assert_eq!(t6.codec, "AV1");
        assert!(matches!(t6.codec_config, TrackCodecConfig::Av1(_)));

        assert_eq!(demuxer.last_sequence_number(), Some(3));
        assert_eq!(samples.len(), 6);

        // Check H.264 B-frame PTS vs DTS with negative CTO.
        assert_eq!(samples[0].track_id, 1);
        assert_eq!(samples[0].dts, 90_000);
        assert_eq!(samples[0].pts, 96_000);
        assert!(samples[0].is_keyframe);
        assert_eq!(samples[0].data, b"idr-frame");

        assert_eq!(samples[2].track_id, 1);
        assert_eq!(samples[2].dts, 96_000);
        assert_eq!(samples[2].pts, 93_000);
        assert_eq!(samples[2].pts_us, 1_033_333);
        assert_eq!(samples[2].dts_us, 1_066_666);
        assert!(!samples[2].is_keyframe);
        assert_eq!(samples[2].data, b"b-frame-neg");

        // Check negative absolute PTS on Opus sample 0.
        assert_eq!(samples[3].track_id, 4);
        assert_eq!(samples[3].dts, 0);
        assert_eq!(samples[3].pts, -480);
        assert_eq!(samples[3].pts_us, -10_000);
        assert_eq!(samples[3].data, b"opus-0");

        assert_eq!(samples[5].track_id, 3);
        assert_eq!(samples[5].data, b"vp9-key");
    }

    #[test]
    fn reset_parser_state_and_flush_segment_behavior() {
        let init = build_synthetic_multi_codec_init();
        let frag1 = build_fragment(1, 1, 0, false, &[(b"frame-1", 3000, 0x0200_0000, 0)]);

        let mut demuxer = Fmp4Demuxer::new();
        demuxer.push(&init).expect("init");
        // Push only half of frag1 (truncated inside mdat), flush must report error.
        let half = frag1.len() - 3;
        demuxer.push(&frag1[..half]).expect("partial push");
        assert!(matches!(
            demuxer.flush_segment(),
            Err(DemuxError::Malformed(_))
        ));

        // Reset parser state keeps init segment intact and lets a fresh fragment parse cleanly.
        demuxer.reset_parser_state();
        assert!(demuxer.init_segment().is_some());
        assert_eq!(demuxer.buffered_len(), 0);
        assert_eq!(demuxer.queued_samples(), 0);

        let frag2 = build_fragment(2, 2, 48_000, false, &[(b"aac-ok", 1024, 0x0200_0000, 0)]);
        demuxer.push(&frag2).expect("fresh fragment after reset");
        demuxer.flush_segment().expect("clean boundary");
        let sample = demuxer
            .next_sample()
            .expect("next_sample")
            .expect("sample exists");
        assert_eq!(sample.track_id, 2);
        assert_eq!(sample.dts_us, 1_000_000);
        assert_eq!(sample.data, b"aac-ok");
    }

    #[test]
    fn hostile_truncated_and_overflowing_trun_never_panic() {
        let init = build_synthetic_multi_codec_init();

        // 1) Truncated trun claiming 100_000 samples with per-sample sizes in a tiny box.
        let mut bad_trun_body = Vec::new();
        bad_trun_body.extend_from_slice(&100_000u32.to_be_bytes());
        bad_trun_body.extend_from_slice(&100i32.to_be_bytes()); // data_offset
        let bad_trun = mp4_fullbox(
            b"trun",
            0,
            TRUN_DATA_OFFSET_PRESENT | TRUN_SAMPLE_SIZE_PRESENT,
            &bad_trun_body,
        );
        let mut traf_body = Vec::new();
        traf_body.extend_from_slice(&mp4_fullbox(
            b"tfhd",
            0,
            TFHD_DEFAULT_BASE_IS_MOOF,
            &1u32.to_be_bytes(),
        ));
        traf_body.extend_from_slice(&bad_trun);
        let mut moof_body = Vec::new();
        moof_body.extend_from_slice(&mp4_fullbox(b"mfhd", 0, 0, &1u32.to_be_bytes()));
        moof_body.extend_from_slice(&mp4_box(b"traf", &traf_body));
        let bad_moof = mp4_box(b"moof", &moof_body);

        let mut d = Fmp4Demuxer::new();
        d.push(&init).expect("init");
        assert!(matches!(
            d.push(&bad_moof),
            Err(DemuxError::Malformed("truncated trun sample entries"))
        ));

        // 2) Hostile zero-size trun claiming u32::MAX samples with no per-sample fields.
        let mut bomb_trun_body = Vec::new();
        bomb_trun_body.extend_from_slice(&u32::MAX.to_be_bytes());
        let bomb_trun = mp4_fullbox(b"trun", 0, 0, &bomb_trun_body);
        let mut traf_body = Vec::new();
        traf_body.extend_from_slice(&mp4_fullbox(
            b"tfhd",
            0,
            TFHD_DEFAULT_BASE_IS_MOOF,
            &1u32.to_be_bytes(),
        ));
        traf_body.extend_from_slice(&bomb_trun);
        let mut moof_body = Vec::new();
        moof_body.extend_from_slice(&mp4_fullbox(b"mfhd", 0, 0, &1u32.to_be_bytes()));
        moof_body.extend_from_slice(&mp4_box(b"traf", &traf_body));
        let bomb_moof = mp4_box(b"moof", &moof_body);

        let mut d = Fmp4Demuxer::new();
        d.push(&init).expect("init");
        assert!(matches!(
            d.push(&bomb_moof),
            Err(DemuxError::Unsupported(_))
        ));

        // 3) Hostile trun with data_offset pointing before mdat payload.
        let mut neg_trun_body = Vec::new();
        neg_trun_body.extend_from_slice(&1u32.to_be_bytes());
        neg_trun_body.extend_from_slice(&(-10i32).to_be_bytes());
        neg_trun_body.extend_from_slice(&4u32.to_be_bytes());
        let neg_trun = mp4_fullbox(
            b"trun",
            0,
            TRUN_DATA_OFFSET_PRESENT | TRUN_SAMPLE_SIZE_PRESENT,
            &neg_trun_body,
        );
        let mut traf_body = Vec::new();
        traf_body.extend_from_slice(&mp4_fullbox(
            b"tfhd",
            0,
            TFHD_DEFAULT_BASE_IS_MOOF,
            &1u32.to_be_bytes(),
        ));
        traf_body.extend_from_slice(&neg_trun);
        let mut moof_body = Vec::new();
        moof_body.extend_from_slice(&mp4_fullbox(b"mfhd", 0, 0, &1u32.to_be_bytes()));
        moof_body.extend_from_slice(&mp4_box(b"traf", &traf_body));
        let mut bad_seg = mp4_box(b"moof", &moof_body);
        bad_seg.extend_from_slice(&mp4_box(b"mdat", b"1234"));

        let mut d = Fmp4Demuxer::new();
        d.push(&init).expect("init");
        assert!(matches!(
            d.push(&bad_seg),
            Err(DemuxError::Malformed("sample offset precedes mdat payload"))
        ));

        // 4) Huge 64-bit box size overflow rejected immediately.
        let mut overflow = Vec::new();
        overflow.extend_from_slice(&1u32.to_be_bytes());
        overflow.extend_from_slice(b"moov");
        overflow.extend_from_slice(&u64::MAX.to_be_bytes());
        let mut d = Fmp4Demuxer::new();
        assert!(matches!(d.push(&overflow), Err(DemuxError::Unsupported(_))));

        // 5) PTS i64 overflow from huge tfdt v1 + positive CTO rejected cleanly.
        let overflow_frag =
            build_fragment(1, 1, i64::MAX as u64, true, &[(b"x", 1, 0x0200_0000, 10)]);
        let mut d = Fmp4Demuxer::new();
        d.push(&init).expect("init");
        assert!(matches!(
            d.push(&overflow_frag),
            Err(DemuxError::Malformed("fMP4 PTS overflows i64"))
        ));
    }

    #[test]
    fn parses_real_wpt_fmp4_fixtures() {
        // Real multi-track H.264 + AAC MSE fragmented MP4 from WPT.
        let wpt_av = include_bytes!("../../../tests/wpt/tests/media-source/mp4/test.mp4");
        let mut d = Fmp4Demuxer::new();
        for chunk in wpt_av.chunks(1021) {
            d.push(chunk).expect("WPT test.mp4 parses incrementally");
        }
        d.flush_segment().expect("WPT test.mp4 ends cleanly");
        let tracks = d.tracks().expect("tracks parsed");
        assert_eq!(tracks.len(), 2);
        let video_track = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .expect("video track in test.mp4");
        assert!(matches!(
            video_track.codec_config,
            TrackCodecConfig::Avc { ref avcc, width, height }
                if !avcc.is_empty() && width > 0 && height > 0
        ));
        let audio_track = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .expect("audio track in test.mp4");
        assert!(matches!(
            audio_track.codec_config,
            TrackCodecConfig::Aac {
                ref decoder_specific_config,
                sample_rate,
                channels,
            } if !decoder_specific_config.is_empty() && sample_rate > 0 && channels > 0
        ));

        let mut video_samples = 0usize;
        let mut audio_samples = 0usize;
        while let Some(sample) = d.next_sample().expect("next_sample") {
            assert!(!sample.data.is_empty());
            match sample.track_kind {
                TrackKind::Video => video_samples += 1,
                TrackKind::Audio => audio_samples += 1,
                TrackKind::Other => {},
            }
        }
        assert!(video_samples > 0, "expected video samples in test.mp4");
        assert!(audio_samples > 0, "expected audio samples in test.mp4");

        // Real Opus-in-fMP4 dual-track init segment from WPT.
        let wpt_opus = include_bytes!(
            "../../../tests/wpt/tests/media-source/mp4/test-two-audiotracks-opus.mp4"
        );
        let mut d_opus = Fmp4Demuxer::new();
        d_opus.push(wpt_opus).expect("WPT Opus init segment parses");
        let opus_tracks = d_opus.tracks().expect("opus tracks");
        assert_eq!(opus_tracks.len(), 2);
        for track in opus_tracks {
            assert_eq!(track.kind, TrackKind::Audio);
            assert_eq!(track.codec, "Opus");
            assert!(matches!(track.codec_config, TrackCodecConfig::Opus(ref b) if b.len() >= 11));
        }

        // Real single-track H.264 fMP4 from WPT.
        let wpt_blue =
            include_bytes!("../../../tests/wpt/tests/media-source/mp4/test-v-1s-blue.mp4");
        let mut d_blue = Fmp4Demuxer::new();
        for chunk in wpt_blue.chunks(64) {
            d_blue.push(chunk).expect("WPT test-v-1s-blue.mp4 parses");
        }
        d_blue.flush_segment().expect("clean end");
        let mut blue_count = 0usize;
        while let Some(sample) = d_blue.next_sample().expect("next_sample") {
            assert_eq!(sample.track_kind, TrackKind::Video);
            blue_count += 1;
        }
        assert!(blue_count > 0);

        // Real WPT clear audio fMP4 (`test-a-1s.mp4`).
        let wpt_audio = include_bytes!("../../../tests/wpt/tests/media-source/mp4/test-a-1s.mp4");
        let mut d_audio = Fmp4Demuxer::new();
        for chunk in wpt_audio.chunks(251) {
            d_audio.push(chunk).expect("WPT test-a-1s.mp4 parses");
        }
        d_audio.flush_segment().expect("test-a-1s.mp4 ends cleanly");
        let audio_tracks = d_audio.tracks().expect("audio tracks");
        assert_eq!(audio_tracks.len(), 1);
        assert!(matches!(
            audio_tracks[0].codec_config,
            TrackCodecConfig::Aac {
                ref decoder_specific_config,
                sample_rate,
                channels,
            } if !decoder_specific_config.is_empty() && sample_rate > 0 && channels > 0
        ));
        let mut aac_samples = 0usize;
        while let Some(s) = d_audio.next_sample().expect("next_sample") {
            assert_eq!(s.track_kind, TrackKind::Audio);
            assert!(!s.data.is_empty());
            aac_samples += 1;
        }
        assert!(aac_samples > 0);

        // Real WPT encrypted init segment (`h264-starvation-init.mp4` carries a `pssh` box)
        // must be cleanly rejected as Unsupported.
        let enc_init =
            include_bytes!("../../../tests/wpt/tests/media-source/mp4/h264-starvation-init.mp4");
        let mut d_enc = Fmp4Demuxer::new();
        assert!(matches!(
            d_enc.push(enc_init),
            Err(DemuxError::Unsupported("encrypted fMP4 (pssh present)"))
        ));
    }

    #[test]
    fn supports_trex_defaults_first_sample_flags_largesize_and_eof_mdat_and_rejects_pssh() {
        let init = build_synthetic_multi_codec_init();

        // Fragment 1: uses `trex` default duration (3000) + `tfhd` default size (4) + `trun` first_sample_flags (keyframe)
        // with a 64-bit `largesize` `mdat` box (header_len = 16).
        let mfhd1 = mp4_fullbox(b"mfhd", 0, 0, &1u32.to_be_bytes());
        let mut tfhd1_body = Vec::new();
        tfhd1_body.extend_from_slice(&1u32.to_be_bytes()); // track_id = 1
        tfhd1_body.extend_from_slice(&4u32.to_be_bytes()); // default_sample_size = 4
        let tfhd1 = mp4_fullbox(
            b"tfhd",
            0,
            TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
            &tfhd1_body,
        );
        let tfdt1 = mp4_fullbox(b"tfdt", 0, 0, &0u32.to_be_bytes());
        // Calculate moof1 size; `mdat` has 16-byte largesize header!
        let make_trun1 = |data_offset: i32| {
            let mut b = Vec::new();
            b.extend_from_slice(&2u32.to_be_bytes()); // 2 samples
            b.extend_from_slice(&data_offset.to_be_bytes());
            b.extend_from_slice(&0x0200_0000u32.to_be_bytes()); // first_sample_flags = keyframe
            mp4_fullbox(
                b"trun",
                0,
                TRUN_DATA_OFFSET_PRESENT | TRUN_FIRST_SAMPLE_FLAGS_PRESENT,
                &b,
            )
        };
        let dummy_trun1 = make_trun1(0);
        let moof1_size = 8 + mfhd1.len() + 8 + tfhd1.len() + tfdt1.len() + dummy_trun1.len();
        let trun1 = make_trun1((moof1_size + 16) as i32);
        let mut traf1 = Vec::new();
        traf1.extend_from_slice(&tfhd1);
        traf1.extend_from_slice(&tfdt1);
        traf1.extend_from_slice(&trun1);
        let mut moof1_body = Vec::new();
        moof1_body.extend_from_slice(&mfhd1);
        moof1_body.extend_from_slice(&mp4_box(b"traf", &traf1));
        let moof1 = mp4_box(b"moof", &moof1_body);

        // 64-bit largesize mdat (16-byte header + 8 bytes payload + 4 bytes trailing padding).
        let mut mdat1 = Vec::new();
        mdat1.extend_from_slice(&1u32.to_be_bytes());
        mdat1.extend_from_slice(b"mdat");
        mdat1.extend_from_slice(&(16u64 + 12).to_be_bytes());
        mdat1.extend_from_slice(b"KEY0DLT1XXXX");

        // Fragment 2: omits `tfdt` (must inherit DTS = 6000 from fragment 1!) and uses EOF-sized `mdat` (`size32 == 0`).
        let mfhd2 = mp4_fullbox(b"mfhd", 0, 0, &2u32.to_be_bytes());
        let tfhd2 = mp4_fullbox(
            b"tfhd",
            0,
            TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
            &[0, 0, 0, 1, 0, 0, 0, 3], // track 1, default_size = 3
        );
        let make_trun2 = |data_offset: i32| {
            let mut b = Vec::new();
            b.extend_from_slice(&1u32.to_be_bytes());
            b.extend_from_slice(&data_offset.to_be_bytes());
            mp4_fullbox(b"trun", 0, TRUN_DATA_OFFSET_PRESENT, &b)
        };
        let moof2_size = 8 + mfhd2.len() + 8 + tfhd2.len() + make_trun2(0).len();
        let mut traf2 = Vec::new();
        traf2.extend_from_slice(&tfhd2);
        traf2.extend_from_slice(&make_trun2((moof2_size + 8) as i32));
        let mut moof2_body = Vec::new();
        moof2_body.extend_from_slice(&mfhd2);
        moof2_body.extend_from_slice(&mp4_box(b"traf", &traf2));
        let moof2 = mp4_box(b"moof", &moof2_body);
        let mut mdat2 = Vec::new();
        mdat2.extend_from_slice(&0u32.to_be_bytes()); // size32 == 0 (extends to EOF)
        mdat2.extend_from_slice(b"mdat");
        mdat2.extend_from_slice(b"ENDpadding");

        let mut d = Fmp4Demuxer::new();
        d.push(&init).expect("init");
        d.push(&moof1).expect("moof1");
        d.push(&mdat1).expect("mdat1");
        d.push(&moof2).expect("moof2");
        d.push(&mdat2).expect("mdat2");
        d.flush_segment().expect("EOF-sized mdat finalizes cleanly");

        let s0 = d.next_sample().expect("ok").expect("s0");
        assert_eq!(s0.dts, 0);
        assert_eq!(s0.duration, Some(3000));
        assert!(s0.is_keyframe);
        assert_eq!(s0.data, b"KEY0");

        let s1 = d.next_sample().expect("ok").expect("s1");
        assert_eq!(s1.dts, 3000);
        assert!(!s1.is_keyframe); // fell back to trex default_sample_flags = 0x0101_0000
        assert_eq!(s1.data, b"DLT1");

        let s2 = d.next_sample().expect("ok").expect("s2");
        assert_eq!(s2.dts, 6000); // inherited across fragments without tfdt!
        assert_eq!(s2.data, b"END");

        // Top-level `pssh` rejected as Unsupported.
        let mut d_enc = Fmp4Demuxer::new();
        let pssh = mp4_fullbox(b"pssh", 0, 0, &[0u8; 20]);
        assert!(matches!(
            d_enc.push(&pssh),
            Err(DemuxError::Unsupported("encrypted fMP4 (pssh present)"))
        ));
    }
}
