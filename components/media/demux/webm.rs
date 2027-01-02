/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust streaming EBML / Matroska / WebM demuxer.
//!
//! Designed for progressive playback and Media Source Extensions (MSE) byte
//! streams where bytes arrive in arbitrary chunks (down to 1 byte at a time)
//! and `Segment` / `Cluster` elements may use the EBML unknown-size sentinel
//! (`0x01FFFFFFFFFFFFFF` or any shorter all-ones VINT data value).
//!
//! Supported container features:
//! * `EBML` header validation (`DocType` `"webm"` or `"matroska"`).
//! * `Segment` (known or unknown size), skipping `SeekHead`, `Cues`, `Tags`,
//!   `Chapters`, `Attachments`, `Void`, and `CRC32` without buffering them.
//! * `Info` (`TimestampScale`, `Duration`, `MuxingApp`, `WritingApp`, `Title`).
//! * `Tracks` / `TrackEntry` (`TrackNumber`, `TrackUID`, `TrackType`,
//!   `CodecID` mapping `V_VP9`, `V_AV1`, `V_VP8`, `V_MPEG4/ISO/AVC`,
//!   `V_MPEGH/ISO/HEVC`, `A_OPUS`, `A_VORBIS`, `A_AAC`, `CodecPrivate`,
//!   `CodecDelay`, `SeekPreRoll`, `DefaultDuration`, `Video` dimensions, and
//!   `Audio` sampling frequency / channels / bit depth).
//! * `Cluster` (known or unknown size), `Timestamp`, `SimpleBlock` (keyframe
//!   bit `0x80`, discardable bit `0x01`, Xiph / fixed-size / EBML lacing), and
//!   `BlockGroup` (`Block`, `BlockDuration`, `ReferenceBlock`, `DiscardPadding`).
//! * [`WebmDemuxer::reset_for_seek`] drops buffered cluster state while keeping
//!   parsed `Info` and `Tracks`.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::time::Duration;

pub use crate::DemuxSample;
use crate::{DemuxError, TrackCodecConfig, TrackKind};

// Top-level (Level 0) EBML element IDs.
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;

// Global EBML element IDs valid at any level.
const ID_VOID: u32 = 0xEC;
const ID_CRC32: u32 = 0xBF;

// EBML Header child element IDs.
const ID_EBML_READ_VERSION: u32 = 0x42F7;
const ID_EBML_MAX_ID_LENGTH: u32 = 0x42F2;
const ID_EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
const ID_DOC_TYPE: u32 = 0x4282;

// Segment (Level 1) element IDs.
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_INFO: u32 = 0x1549_A966;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_CHAPTERS: u32 = 0x1043_A770;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_ATTACHMENTS: u32 = 0x1941_A469;
const ID_TAGS: u32 = 0x1254_C367;

// Info child element IDs.
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const ID_DURATION: u32 = 0x4489;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;
const ID_TITLE: u32 = 0x7BA9;

// Tracks / TrackEntry child element IDs.
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_FLAG_ENABLED: u32 = 0xB9;
const ID_FLAG_DEFAULT: u32 = 0x88;
const ID_DEFAULT_DURATION: u32 = 0x23E3_83;
const ID_NAME: u32 = 0x536E;
const ID_LANGUAGE: u32 = 0x22B5_9C;
const ID_LANGUAGE_BCP47: u32 = 0x22B5_9D;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_CODEC_DELAY: u32 = 0x56AA;
const ID_SEEK_PRE_ROLL: u32 = 0x56BB;
const ID_VIDEO: u32 = 0xE0;
const ID_AUDIO: u32 = 0xE1;
const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const ID_CONTENT_ENCODING: u32 = 0x6240;
const ID_CONTENT_COMPRESSION: u32 = 0x5034;
const ID_CONTENT_ENCRYPTION: u32 = 0x5035;

// Video child element IDs.
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_DISPLAY_WIDTH: u32 = 0x54B0;
const ID_DISPLAY_HEIGHT: u32 = 0x54BA;

// Audio child element IDs.
const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
const ID_OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
const ID_CHANNELS: u32 = 0x9F;
const ID_BIT_DEPTH: u32 = 0x6264;

// Cluster child element IDs.
const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;

// BlockGroup child element IDs.
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;
const ID_REFERENCE_BLOCK: u32 = 0xFB;
const ID_DISCARD_PADDING: u32 = 0x75A2;

// TrackType numeric constants from RFC 9559.
const TRACK_TYPE_VIDEO: u64 = 1;
const TRACK_TYPE_AUDIO: u64 = 2;

// Default Matroska/WebM timestamp scale: 1_000_000 ns (1 ms).
const DEFAULT_TIMESTAMP_SCALE_NS: u64 = 1_000_000;
const NANOS_PER_SECOND: u64 = 1_000_000_000;

// Hard safety caps against hostile allocations.
const MAX_METADATA_ELEMENT_SIZE: u64 = 16 * 1024 * 1024;
const MAX_BLOCK_ELEMENT_SIZE: u64 = 64 * 1024 * 1024;
const COMPACT_THRESHOLD: usize = 64 * 1024;

/// Whether `data` starts with the 4-byte EBML header ID (`0x1A 0x45 0xDF 0xA3`).
#[inline]
pub fn is_webm(data: &[u8]) -> bool {
    data.len() >= 4 && data[..4] == [0x1A, 0x45, 0xDF, 0xA3]
}

/// Segment-level timing and descriptive metadata parsed from the `Info` element.
#[derive(Clone, Debug, PartialEq)]
pub struct WebmInfo {
    /// Timestamp scale in nanoseconds per tick (default `1_000_000` ns = 1 ms).
    pub timestamp_scale: u64,
    /// Raw segment duration in `timestamp_scale` ticks, when declared.
    pub duration_ticks: Option<f64>,
    /// Whole-segment duration computed from `duration_ticks * timestamp_scale`.
    pub duration: Option<Duration>,
    pub muxing_app: Option<String>,
    pub writing_app: Option<String>,
    pub title: Option<String>,
}

impl Default for WebmInfo {
    fn default() -> Self {
        Self {
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE_NS,
            duration_ticks: None,
            duration: None,
            muxing_app: None,
            writing_app: None,
            title: None,
        }
    }
}

/// Codec identifier mapped from a Matroska/WebM `CodecID` string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebmCodec {
    Vp8,
    Vp9,
    Av1,
    H264,
    Hevc,
    Opus,
    Vorbis,
    Aac,
    Unknown,
}

/// Video-specific track parameters from the `Video` (`0xE0`) master element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebmVideoInfo {
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub display_width: Option<u32>,
    pub display_height: Option<u32>,
}

/// Audio-specific track parameters from the `Audio` (`0xE1`) master element.
#[derive(Clone, Debug, PartialEq)]
pub struct WebmAudioInfo {
    pub sampling_frequency: f64,
    pub output_sampling_frequency: Option<f64>,
    pub channels: u32,
    pub bit_depth: Option<u32>,
}

/// Metadata for a single `TrackEntry` parsed from `Tracks`.
#[derive(Clone, Debug, PartialEq)]
pub struct WebmTrack {
    pub track_number: u64,
    pub track_uid: Option<u64>,
    pub track_type: u64,
    pub kind: TrackKind,
    pub codec_id: String,
    pub codec: WebmCodec,
    pub codec_private: Vec<u8>,
    pub codec_config: TrackCodecConfig,
    /// Codec delay in nanoseconds (e.g. Opus pre-skip).
    pub codec_delay_ns: u64,
    /// Seek pre-roll in nanoseconds (e.g. 80_000_000 ns for Opus).
    pub seek_pre_roll_ns: u64,
    /// Default duration of a single frame in nanoseconds, when declared.
    pub default_duration_ns: Option<u64>,
    pub video: Option<WebmVideoInfo>,
    pub audio: Option<WebmAudioInfo>,
    pub is_default: bool,
    pub is_enabled: bool,
    pub language: Option<String>,
    pub name: Option<String>,
}

/// Parsed segment header (`DocType`, `Info`, and all `TrackEntry` records).
#[derive(Clone, Debug, PartialEq)]
pub struct WebmTracks {
    pub doc_type: String,
    pub info: WebmInfo,
    pub tracks: Vec<WebmTrack>,
}

impl WebmTracks {
    pub fn as_slice(&self) -> &[WebmTrack] {
        &self.tracks
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, WebmTrack> {
        self.tracks.iter()
    }

    pub fn find_by_number(&self, track_number: u64) -> Option<&WebmTrack> {
        self.tracks
            .iter()
            .find(|track| track.track_number == track_number)
    }
}

/// Result of attempting to parse an EBML VINT from a streaming slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VintParse<T> {
    Complete { value: T, consumed: usize },
    Incomplete,
}

/// Parse an EBML Element ID (1..=4 bytes; marker bit preserved in the returned `u32`).
#[inline]
fn parse_element_id(input: &[u8]) -> Result<VintParse<u32>, DemuxError> {
    let Some(&first) = input.first() else {
        return Ok(VintParse::Incomplete);
    };
    let leading_zeros = first.leading_zeros() as usize;
    let len = leading_zeros + 1;
    if len > 4 {
        return Err(DemuxError::Malformed("EBML element ID exceeds 4 bytes"));
    }
    if input.len() < len {
        return Ok(VintParse::Incomplete);
    }
    let mut raw: u32 = 0;
    for &byte in &input[..len] {
        raw = (raw << 8) | u32::from(byte);
    }
    // Validate RFC 8794 §5: VINT_DATA bits of an element ID may not be all 0 or all 1.
    let data_mask = (1u32 << (7 * len)) - 1;
    let data_bits = raw & data_mask;
    if data_bits == 0 || data_bits == data_mask {
        return Err(DemuxError::Malformed("reserved EBML element ID"));
    }
    Ok(VintParse::Complete {
        value: raw,
        consumed: len,
    })
}

/// Parse an EBML Element Data Size VINT (1..=8 bytes).
///
/// Returns `Some(size)` for a known size or `None` for the EBML unknown-size
/// sentinel (all `7 * len` data bits set to `1`, e.g. `0x01FFFFFFFFFFFFFF`).
#[inline]
fn parse_element_size(input: &[u8]) -> Result<VintParse<Option<u64>>, DemuxError> {
    let Some(&first) = input.first() else {
        return Ok(VintParse::Incomplete);
    };
    if first == 0 {
        return Err(DemuxError::Malformed(
            "invalid EBML size VINT (leading zero)",
        ));
    }
    let leading_zeros = first.leading_zeros() as usize;
    let len = leading_zeros + 1;
    if input.len() < len {
        return Ok(VintParse::Incomplete);
    }
    let mut value = u64::from(first & (0x7Fu8 >> leading_zeros));
    for &byte in &input[1..len] {
        value = (value << 8) | u64::from(byte);
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    let size = if value == all_ones { None } else { Some(value) };
    Ok(VintParse::Complete {
        value: size,
        consumed: len,
    })
}

/// Parse an unsigned EBML VINT value (1..=8 bytes; used for block TrackNumber
/// and the first frame size in EBML lacing).
#[inline]
fn parse_vint_u64(input: &[u8]) -> Result<(u64, usize), DemuxError> {
    let Some(&first) = input.first() else {
        return Err(DemuxError::Malformed("truncated EBML VINT"));
    };
    if first == 0 {
        return Err(DemuxError::Malformed("invalid EBML VINT (leading zero)"));
    }
    let leading_zeros = first.leading_zeros() as usize;
    let len = leading_zeros + 1;
    if input.len() < len {
        return Err(DemuxError::Malformed("truncated EBML VINT"));
    }
    let mut value = u64::from(first & (0x7Fu8 >> leading_zeros));
    for &byte in &input[1..len] {
        value = (value << 8) | u64::from(byte);
    }
    Ok((value, len))
}

/// Parse a signed EBML VINT delta (1..=8 bytes; RFC 9559 §10.3.3.3 EBML lacing).
#[inline]
fn parse_vint_i64(input: &[u8]) -> Result<(i64, usize), DemuxError> {
    let (raw, len) = parse_vint_u64(input)?;
    let bias = (1i64 << (7 * len - 1)) - 1;
    let signed = (raw as i64)
        .checked_sub(bias)
        .ok_or(DemuxError::Malformed("signed EBML VINT overflows"))?;
    Ok((signed, len))
}

/// Parse an EBML element header `(id, size, header_len)`.
#[inline]
fn parse_element_header(input: &[u8]) -> Result<VintParse<(u32, Option<u64>)>, DemuxError> {
    let VintParse::Complete {
        value: id,
        consumed: id_len,
    } = parse_element_id(input)?
    else {
        return Ok(VintParse::Incomplete);
    };
    let VintParse::Complete {
        value: size,
        consumed: size_len,
    } = parse_element_size(&input[id_len..])?
    else {
        return Ok(VintParse::Incomplete);
    };
    Ok(VintParse::Complete {
        value: (id, size),
        consumed: id_len + size_len,
    })
}

/// Read an EBML unsigned integer payload (0..=8 bytes, big-endian).
fn read_ebml_uint(bytes: &[u8]) -> Result<u64, DemuxError> {
    if bytes.len() > 8 {
        return Err(DemuxError::Malformed(
            "EBML unsigned integer exceeds 8 bytes",
        ));
    }
    let mut value: u64 = 0;
    for &byte in bytes {
        value = (value << 8) | u64::from(byte);
    }
    Ok(value)
}

/// Read an EBML signed integer payload (0..=8 bytes, sign-extended big-endian).
fn read_ebml_sint(bytes: &[u8]) -> Result<i64, DemuxError> {
    if bytes.is_empty() {
        return Ok(0);
    }
    if bytes.len() > 8 {
        return Err(DemuxError::Malformed("EBML signed integer exceeds 8 bytes"));
    }
    let fill = if bytes[0] & 0x80 != 0 { 0xFFu8 } else { 0x00u8 };
    let mut buf = [fill; 8];
    let start = 8 - bytes.len();
    buf[start..].copy_from_slice(bytes);
    Ok(i64::from_be_bytes(buf))
}

/// Read an EBML floating-point payload (0, 4, or 8 bytes, IEEE 754 big-endian).
fn read_ebml_float(bytes: &[u8]) -> Result<f64, DemuxError> {
    match bytes.len() {
        0 => Ok(0.0),
        4 => {
            let raw: [u8; 4] = bytes
                .try_into()
                .map_err(|_| DemuxError::Malformed("invalid EBML f32 length"))?;
            Ok(f64::from(f32::from_be_bytes(raw)))
        },
        8 => {
            let raw: [u8; 8] = bytes
                .try_into()
                .map_err(|_| DemuxError::Malformed("invalid EBML f64 length"))?;
            Ok(f64::from_be_bytes(raw))
        },
        _ => Err(DemuxError::Malformed("invalid EBML float length")),
    }
}

/// Read an EBML ASCII/UTF-8 string, stripping trailing NUL padding per RFC 8794 §7.3.
fn read_ebml_string(bytes: &[u8]) -> Result<String, DemuxError> {
    let trimmed = match bytes.iter().position(|&b| b == 0) {
        Some(pos) => &bytes[..pos],
        None => bytes,
    };
    let s = std::str::from_utf8(trimmed)
        .map_err(|_| DemuxError::Malformed("invalid UTF-8 in EBML string"))?;
    Ok(s.to_owned())
}

/// Iterate complete child elements inside a bounded master element payload.
struct ElementIter<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> ElementIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn next_element(&mut self) -> Result<Option<(u32, &'a [u8])>, DemuxError> {
        if self.offset >= self.data.len() {
            return Ok(None);
        }
        let slice = &self.data[self.offset..];
        let VintParse::Complete {
            value: (id, size),
            consumed,
        } = parse_element_header(slice)?
        else {
            return Err(DemuxError::Malformed("truncated EBML child header"));
        };
        let Some(size) = size else {
            return Err(DemuxError::Malformed(
                "unknown-size element not allowed inside bounded master",
            ));
        };
        let payload_start = self
            .offset
            .checked_add(consumed)
            .ok_or(DemuxError::Malformed("EBML element offset overflows"))?;
        let size_usize = usize::try_from(size)
            .map_err(|_| DemuxError::Malformed("EBML child element size overflows"))?;
        let payload_end = payload_start
            .checked_add(size_usize)
            .ok_or(DemuxError::Malformed("EBML child element end overflows"))?;
        if payload_end > self.data.len() {
            return Err(DemuxError::Malformed(
                "EBML child element exceeds parent bounds",
            ));
        }
        self.offset = payload_end;
        Ok(Some((id, &self.data[payload_start..payload_end])))
    }
}

/// Whether `id` is a Level-0 (top-level) EBML element.
fn is_level0_id(id: u32) -> bool {
    matches!(id, ID_EBML | ID_SEGMENT)
}

/// Whether `id` is a Level-1 (`Segment`-level) Matroska/WebM element.
fn is_level1_id(id: u32) -> bool {
    matches!(
        id,
        ID_SEEK_HEAD
            | ID_INFO
            | ID_TRACKS
            | ID_CHAPTERS
            | ID_CLUSTER
            | ID_CUES
            | ID_ATTACHMENTS
            | ID_TAGS
    )
}

fn parse_ebml_header_body(body: &[u8]) -> Result<String, DemuxError> {
    let mut doc_type: Option<String> = None;
    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_DOC_TYPE => {
                doc_type = Some(read_ebml_string(payload)?);
            },
            ID_EBML_READ_VERSION => {
                let version = read_ebml_uint(payload)?;
                if version > 1 {
                    return Err(DemuxError::Unsupported("unsupported EBMLReadVersion"));
                }
            },
            ID_EBML_MAX_ID_LENGTH => {
                let max_id = read_ebml_uint(payload)?;
                if max_id == 0 || max_id > 4 {
                    return Err(DemuxError::Unsupported("unsupported EBMLMaxIDLength"));
                }
            },
            ID_EBML_MAX_SIZE_LENGTH => {
                let max_size = read_ebml_uint(payload)?;
                if max_size == 0 || max_size > 8 {
                    return Err(DemuxError::Unsupported("unsupported EBMLMaxSizeLength"));
                }
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }
    let dt = doc_type.ok_or(DemuxError::Malformed("EBML header missing DocType"))?;
    if dt != "webm" && dt != "matroska" {
        return Err(DemuxError::Unsupported("unsupported EBML DocType"));
    }
    Ok(dt)
}

fn parse_info_body(body: &[u8]) -> Result<WebmInfo, DemuxError> {
    let mut info = WebmInfo::default();
    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_TIMESTAMP_SCALE => {
                let scale = read_ebml_uint(payload)?;
                if scale == 0 {
                    return Err(DemuxError::Malformed("EBML TimestampScale is zero"));
                }
                info.timestamp_scale = scale;
            },
            ID_DURATION => {
                let dur = read_ebml_float(payload)?;
                if !dur.is_finite() || dur < 0.0 {
                    return Err(DemuxError::Malformed("invalid EBML Duration float"));
                }
                info.duration_ticks = Some(dur);
            },
            ID_MUXING_APP => {
                info.muxing_app = Some(read_ebml_string(payload)?);
            },
            ID_WRITING_APP => {
                info.writing_app = Some(read_ebml_string(payload)?);
            },
            ID_TITLE => {
                info.title = Some(read_ebml_string(payload)?);
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }
    if let Some(ticks) = info.duration_ticks {
        let secs = ticks * (info.timestamp_scale as f64) / (NANOS_PER_SECOND as f64);
        if secs.is_finite() && secs >= 0.0 {
            info.duration = Duration::try_from_secs_f64(secs).ok();
        }
    }
    Ok(info)
}

fn parse_video_body(body: &[u8]) -> Result<WebmVideoInfo, DemuxError> {
    let mut pixel_width: u32 = 0;
    let mut pixel_height: u32 = 0;
    let mut display_width: Option<u32> = None;
    let mut display_height: Option<u32> = None;

    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_PIXEL_WIDTH => {
                let w = read_ebml_uint(payload)?;
                pixel_width = u32::try_from(w)
                    .map_err(|_| DemuxError::Malformed("Video PixelWidth overflows u32"))?;
            },
            ID_PIXEL_HEIGHT => {
                let h = read_ebml_uint(payload)?;
                pixel_height = u32::try_from(h)
                    .map_err(|_| DemuxError::Malformed("Video PixelHeight overflows u32"))?;
            },
            ID_DISPLAY_WIDTH => {
                let w = read_ebml_uint(payload)?;
                display_width = Some(
                    u32::try_from(w)
                        .map_err(|_| DemuxError::Malformed("Video DisplayWidth overflows u32"))?,
                );
            },
            ID_DISPLAY_HEIGHT => {
                let h = read_ebml_uint(payload)?;
                display_height = Some(
                    u32::try_from(h)
                        .map_err(|_| DemuxError::Malformed("Video DisplayHeight overflows u32"))?,
                );
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }
    Ok(WebmVideoInfo {
        pixel_width,
        pixel_height,
        display_width,
        display_height,
    })
}

fn parse_audio_body(body: &[u8]) -> Result<WebmAudioInfo, DemuxError> {
    // Per RFC 9559, Audio defaults are SamplingFrequency = 8000.0 and Channels = 1.
    let mut sampling_frequency: f64 = 8000.0;
    let mut output_sampling_frequency: Option<f64> = None;
    let mut channels: u32 = 1;
    let mut bit_depth: Option<u32> = None;

    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_SAMPLING_FREQUENCY => {
                let hz = read_ebml_float(payload)?;
                if !hz.is_finite() || hz <= 0.0 {
                    return Err(DemuxError::Malformed("invalid Audio SamplingFrequency"));
                }
                sampling_frequency = hz;
            },
            ID_OUTPUT_SAMPLING_FREQUENCY => {
                let hz = read_ebml_float(payload)?;
                if !hz.is_finite() || hz <= 0.0 {
                    return Err(DemuxError::Malformed(
                        "invalid Audio OutputSamplingFrequency",
                    ));
                }
                output_sampling_frequency = Some(hz);
            },
            ID_CHANNELS => {
                let ch = read_ebml_uint(payload)?;
                channels = u32::try_from(ch)
                    .map_err(|_| DemuxError::Malformed("Audio Channels overflows u32"))?;
            },
            ID_BIT_DEPTH => {
                let bd = read_ebml_uint(payload)?;
                bit_depth = Some(
                    u32::try_from(bd)
                        .map_err(|_| DemuxError::Malformed("Audio BitDepth overflows u32"))?,
                );
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }
    Ok(WebmAudioInfo {
        sampling_frequency,
        output_sampling_frequency,
        channels,
        bit_depth,
    })
}

fn check_content_encodings(body: &[u8]) -> Result<(), DemuxError> {
    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        if id == ID_CONTENT_ENCODING {
            let mut inner = ElementIter::new(payload);
            while let Some((inner_id, _)) = inner.next_element()? {
                match inner_id {
                    ID_CONTENT_ENCRYPTION => {
                        return Err(DemuxError::Unsupported("encrypted WebM track"));
                    },
                    ID_CONTENT_COMPRESSION => {
                        return Err(DemuxError::Unsupported("compressed WebM track"));
                    },
                    _ => {},
                }
            }
        }
    }
    Ok(())
}

fn map_codec_and_config(
    codec_id: &str,
    codec_private: &[u8],
    video: Option<&WebmVideoInfo>,
    audio: Option<&WebmAudioInfo>,
) -> (WebmCodec, TrackCodecConfig) {
    match codec_id {
        "V_VP9" => (
            WebmCodec::Vp9,
            TrackCodecConfig::Vp9(codec_private.to_vec()),
        ),
        "V_AV1" => (
            WebmCodec::Av1,
            TrackCodecConfig::Av1(codec_private.to_vec()),
        ),
        "V_VP8" => (WebmCodec::Vp8, TrackCodecConfig::Other),
        "V_MPEG4/ISO/AVC" => {
            let (width, height) = video
                .map(|v| (v.pixel_width, v.pixel_height))
                .unwrap_or((0, 0));
            let cfg = if codec_private.is_empty() {
                TrackCodecConfig::Other
            } else {
                TrackCodecConfig::Avc {
                    avcc: codec_private.to_vec(),
                    width,
                    height,
                }
            };
            (WebmCodec::H264, cfg)
        },
        "V_MPEGH/ISO/HEVC" => (
            WebmCodec::Hevc,
            TrackCodecConfig::Hevc(codec_private.to_vec()),
        ),
        "A_OPUS" => (
            WebmCodec::Opus,
            TrackCodecConfig::Opus(codec_private.to_vec()),
        ),
        "A_VORBIS" => (
            WebmCodec::Vorbis,
            TrackCodecConfig::Vorbis(codec_private.to_vec()),
        ),
        id if id == "A_AAC" || id.starts_with("A_AAC/") => {
            let cfg = if codec_private.is_empty() {
                TrackCodecConfig::Other
            } else {
                let sample_rate = audio
                    .map(|a| {
                        let hz = a.output_sampling_frequency.unwrap_or(a.sampling_frequency);
                        hz.round().clamp(0.0, f64::from(u32::MAX)) as u32
                    })
                    .unwrap_or(0);
                let channels = audio
                    .map(|a| a.channels.min(u32::from(u16::MAX)) as u16)
                    .unwrap_or(0);
                TrackCodecConfig::Aac {
                    decoder_specific_config: codec_private.to_vec(),
                    sample_rate,
                    channels,
                }
            };
            (WebmCodec::Aac, cfg)
        },
        _ => (WebmCodec::Unknown, TrackCodecConfig::Other),
    }
}

fn parse_track_entry_body(body: &[u8]) -> Result<WebmTrack, DemuxError> {
    let mut track_number: u64 = 0;
    let mut track_uid: Option<u64> = None;
    let mut track_type: u64 = 0;
    let mut codec_id = String::new();
    let mut codec_private = Vec::new();
    let mut codec_delay_ns: u64 = 0;
    let mut seek_pre_roll_ns: u64 = 0;
    let mut default_duration_ns: Option<u64> = None;
    let mut video: Option<WebmVideoInfo> = None;
    let mut audio: Option<WebmAudioInfo> = None;
    let mut is_default = true;
    let mut is_enabled = true;
    let mut language: Option<String> = None;
    let mut language_bcp47: Option<String> = None;
    let mut name: Option<String> = None;

    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_TRACK_NUMBER => {
                track_number = read_ebml_uint(payload)?;
            },
            ID_TRACK_UID => {
                track_uid = Some(read_ebml_uint(payload)?);
            },
            ID_TRACK_TYPE => {
                track_type = read_ebml_uint(payload)?;
            },
            ID_FLAG_ENABLED => {
                is_enabled = read_ebml_uint(payload)? != 0;
            },
            ID_FLAG_DEFAULT => {
                is_default = read_ebml_uint(payload)? != 0;
            },
            ID_DEFAULT_DURATION => {
                let dur = read_ebml_uint(payload)?;
                if dur > 0 {
                    default_duration_ns = Some(dur);
                }
            },
            ID_NAME => {
                name = Some(read_ebml_string(payload)?);
            },
            ID_LANGUAGE => {
                language = Some(read_ebml_string(payload)?);
            },
            ID_LANGUAGE_BCP47 => {
                language_bcp47 = Some(read_ebml_string(payload)?);
            },
            ID_CODEC_ID => {
                codec_id = read_ebml_string(payload)?;
            },
            ID_CODEC_PRIVATE => {
                codec_private = payload.to_vec();
            },
            ID_CODEC_DELAY => {
                codec_delay_ns = read_ebml_uint(payload)?;
            },
            ID_SEEK_PRE_ROLL => {
                seek_pre_roll_ns = read_ebml_uint(payload)?;
            },
            ID_VIDEO => {
                video = Some(parse_video_body(payload)?);
            },
            ID_AUDIO => {
                audio = Some(parse_audio_body(payload)?);
            },
            ID_CONTENT_ENCODINGS => {
                check_content_encodings(payload)?;
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }

    if track_number == 0 {
        return Err(DemuxError::Malformed(
            "WebM TrackEntry missing non-zero TrackNumber",
        ));
    }
    if codec_id.is_empty() {
        return Err(DemuxError::Malformed("WebM TrackEntry missing CodecID"));
    }

    let kind = match track_type {
        TRACK_TYPE_VIDEO => TrackKind::Video,
        TRACK_TYPE_AUDIO => TrackKind::Audio,
        _ => TrackKind::Other,
    };
    let (codec, codec_config) =
        map_codec_and_config(&codec_id, &codec_private, video.as_ref(), audio.as_ref());

    Ok(WebmTrack {
        track_number,
        track_uid,
        track_type,
        kind,
        codec_id,
        codec,
        codec_private,
        codec_config,
        codec_delay_ns,
        seek_pre_roll_ns,
        default_duration_ns,
        video,
        audio,
        is_default,
        is_enabled,
        language: language_bcp47.or(language),
        name,
    })
}

fn parse_tracks_body(body: &[u8]) -> Result<Vec<WebmTrack>, DemuxError> {
    let mut tracks = Vec::new();
    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_TRACK_ENTRY => {
                let entry = parse_track_entry_body(payload)?;
                if tracks
                    .iter()
                    .any(|existing: &WebmTrack| existing.track_number == entry.track_number)
                {
                    return Err(DemuxError::Malformed("duplicate WebM TrackNumber"));
                }
                tracks.push(entry);
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }
    if tracks.is_empty() {
        return Err(DemuxError::Malformed("WebM Tracks element has no tracks"));
    }
    Ok(tracks)
}

enum DelacedFrames<'a> {
    Single(&'a [u8]),
    Laced(Vec<&'a [u8]>),
}

impl<'a> DelacedFrames<'a> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Laced(frames) => frames.len(),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[&'a [u8]] {
        match self {
            Self::Single(frame) => std::slice::from_ref(frame),
            Self::Laced(frames) => frames.as_slice(),
        }
    }
}

/// Split laced block payload into individual frame byte slices (zero heap
/// allocation for unlaced `SimpleBlock` / `Block` payloads).
fn delace_block_frames(payload: &[u8], lacing: u8) -> Result<DelacedFrames<'_>, DemuxError> {
    match lacing {
        // 0b00: no lacing (99%+ of WebM blocks -> zero heap allocation).
        0 => Ok(DelacedFrames::Single(payload)),
        // 0b01: Xiph lacing.
        1 => {
            let Some(&num_minus_1) = payload.first() else {
                return Err(DemuxError::Malformed("truncated Xiph laced block"));
            };
            let num_frames = usize::from(num_minus_1) + 1;
            let mut pos = 1usize;
            let mut sizes = Vec::with_capacity(num_frames);
            let mut total_prefix: usize = 0;
            for _ in 0..num_frames - 1 {
                let mut frame_size: usize = 0;
                loop {
                    let Some(&byte) = payload.get(pos) else {
                        return Err(DemuxError::Malformed("truncated Xiph lacing size"));
                    };
                    pos += 1;
                    frame_size = frame_size
                        .checked_add(usize::from(byte))
                        .ok_or(DemuxError::Malformed("Xiph lacing size overflows"))?;
                    if byte < 255 {
                        break;
                    }
                }
                total_prefix = total_prefix
                    .checked_add(frame_size)
                    .ok_or(DemuxError::Malformed("Xiph lacing total size overflows"))?;
                sizes.push(frame_size);
            }
            let remaining = payload.len().saturating_sub(pos);
            if total_prefix > remaining {
                return Err(DemuxError::Malformed(
                    "Xiph laced frame sizes exceed block payload",
                ));
            }
            sizes.push(remaining - total_prefix);
            let mut frames = Vec::with_capacity(num_frames);
            for size in sizes {
                let end = pos
                    .checked_add(size)
                    .ok_or(DemuxError::Malformed("Xiph frame offset overflows"))?;
                let slice = payload
                    .get(pos..end)
                    .ok_or(DemuxError::Malformed("Xiph frame exceeds block bounds"))?;
                frames.push(slice);
                pos = end;
            }
            Ok(DelacedFrames::Laced(frames))
        },
        // 0b10: fixed-size lacing.
        2 => {
            let Some(&num_minus_1) = payload.first() else {
                return Err(DemuxError::Malformed("truncated fixed-size laced block"));
            };
            let num_frames = usize::from(num_minus_1) + 1;
            let data = &payload[1..];
            if data.len() % num_frames != 0 {
                return Err(DemuxError::Malformed(
                    "fixed-size laced block length not divisible by frame count",
                ));
            }
            let frame_size = data.len() / num_frames;
            if num_frames == 1 {
                return Ok(DelacedFrames::Single(data));
            }
            let mut frames = Vec::with_capacity(num_frames);
            for i in 0..num_frames {
                let start = i * frame_size;
                frames.push(&data[start..start + frame_size]);
            }
            Ok(DelacedFrames::Laced(frames))
        },
        // 0b11: EBML lacing.
        3 => {
            let Some(&num_minus_1) = payload.first() else {
                return Err(DemuxError::Malformed("truncated EBML laced block"));
            };
            let num_frames = usize::from(num_minus_1) + 1;
            let mut pos = 1usize;
            let mut sizes = Vec::with_capacity(num_frames);
            let mut total_prefix: usize = 0;

            if num_frames > 1 {
                let (first_size_u64, consumed) = parse_vint_u64(&payload[pos..])?;
                pos += consumed;
                let mut current_size = usize::try_from(first_size_u64)
                    .map_err(|_| DemuxError::Malformed("EBML lacing size overflows"))?;
                total_prefix = total_prefix
                    .checked_add(current_size)
                    .ok_or(DemuxError::Malformed("EBML lacing total size overflows"))?;
                sizes.push(current_size);

                for _ in 1..num_frames - 1 {
                    let (delta, consumed) = parse_vint_i64(&payload[pos..])?;
                    pos += consumed;
                    let next_size_i128 = i128::from(current_size as u64) + i128::from(delta);
                    if next_size_i128 < 0 {
                        return Err(DemuxError::Malformed("negative EBML lacing frame size"));
                    }
                    current_size = usize::try_from(next_size_i128)
                        .map_err(|_| DemuxError::Malformed("EBML lacing frame size overflows"))?;
                    total_prefix = total_prefix
                        .checked_add(current_size)
                        .ok_or(DemuxError::Malformed("EBML lacing total size overflows"))?;
                    sizes.push(current_size);
                }
            }

            let remaining = payload.len().saturating_sub(pos);
            if total_prefix > remaining {
                return Err(DemuxError::Malformed(
                    "EBML laced frame sizes exceed block payload",
                ));
            }
            sizes.push(remaining - total_prefix);
            let mut frames = Vec::with_capacity(num_frames);
            for size in sizes {
                let end = pos
                    .checked_add(size)
                    .ok_or(DemuxError::Malformed("EBML frame offset overflows"))?;
                let slice = payload
                    .get(pos..end)
                    .ok_or(DemuxError::Malformed("EBML frame exceeds block bounds"))?;
                frames.push(slice);
                pos = end;
            }
            Ok(DelacedFrames::Laced(frames))
        },
        _ => Err(DemuxError::Malformed("invalid Matroska block lacing mode")),
    }
}

/// Parse a `SimpleBlock` or `Block` binary body into one or more [`DemuxSample`]s.
fn parse_block_samples(
    body: &[u8],
    is_simple_block: bool,
    block_group_keyframe: bool,
    block_duration_ns: Option<u64>,
    cluster_timestamp: u64,
    tracks: &WebmTracks,
    out: &mut VecDeque<DemuxSample>,
) -> Result<(), DemuxError> {
    let (track_number, tn_len) = parse_vint_u64(body)?;
    if track_number == 0 {
        return Err(DemuxError::Malformed("block has zero TrackNumber"));
    }
    let header_end = tn_len
        .checked_add(3)
        .ok_or(DemuxError::Malformed("block header offset overflows"))?;
    if body.len() < header_end {
        return Err(DemuxError::Malformed("truncated WebM block header"));
    }
    let rel_ts = i16::from_be_bytes([body[tn_len], body[tn_len + 1]]);
    let flags = body[tn_len + 2];

    let is_keyframe = if is_simple_block {
        (flags & 0x80) != 0
    } else {
        block_group_keyframe
    };
    let is_discardable = is_simple_block && (flags & 0x01) != 0;
    let lacing = (flags >> 1) & 0x03;

    let track = tracks
        .find_by_number(track_number)
        .ok_or(DemuxError::Malformed(
            "WebM block references unknown TrackNumber",
        ))?;

    let frames = delace_block_frames(&body[header_end..], lacing)?;
    let num_frames = frames.len() as u64;

    let timestamp_scale = tracks.info.timestamp_scale;
    let base_ticks = i128::from(cluster_timestamp) + i128::from(rel_ts);
    let base_ns_128 = base_ticks
        .checked_mul(i128::from(timestamp_scale))
        .ok_or(DemuxError::Malformed("WebM block timestamp overflows"))?;

    let per_frame_dur_ns: Option<u64> = match block_duration_ns {
        Some(total_ns) if num_frames > 0 => Some(total_ns / num_frames),
        _ => track.default_duration_ns,
    };

    for (index, &frame_bytes) in frames.as_slice().iter().enumerate() {
        let frame_offset_ns = match per_frame_dur_ns {
            Some(dur) => i128::from(index as u64)
                .checked_mul(i128::from(dur))
                .ok_or(DemuxError::Malformed(
                    "WebM laced frame timestamp overflows",
                ))?,
            None => 0,
        };
        let pts_ns_128 = base_ns_128
            .checked_add(frame_offset_ns)
            .ok_or(DemuxError::Malformed("WebM sample timestamp overflows"))?;
        let pts_ns = i64::try_from(pts_ns_128)
            .map_err(|_| DemuxError::Malformed("WebM sample timestamp overflows i64"))?;
        let pts_us = pts_ns / 1_000;

        let frame_dur_ns = match (block_duration_ns, per_frame_dur_ns) {
            (Some(total_ns), Some(per_frame)) if (index as u64) + 1 == num_frames => {
                // Absorb any integer-division remainder into the last laced frame.
                Some(total_ns.saturating_sub(per_frame.saturating_mul(index as u64)))
            },
            (_, Some(per_frame)) => Some(per_frame),
            (_, None) => None,
        };
        let duration_us = frame_dur_ns.map(|ns| ns / 1_000).unwrap_or(0);
        let frame_keyframe = is_keyframe && (index == 0 || track.kind == TrackKind::Audio);

        out.push_back(DemuxSample {
            track_id: track_number,
            track_kind: track.kind,
            pts_us,
            dts_us: pts_us,
            duration_us,
            pts: pts_ns,
            dts: pts_ns,
            duration: frame_dur_ns,
            timescale: NANOS_PER_SECOND,
            is_keyframe: frame_keyframe,
            is_discardable,
            data: frame_bytes.to_vec(),
        });
    }
    Ok(())
}

fn parse_block_group_samples(
    body: &[u8],
    cluster_timestamp: u64,
    tracks: &WebmTracks,
    out: &mut VecDeque<DemuxSample>,
) -> Result<(), DemuxError> {
    let mut block_body: Option<&[u8]> = None;
    let mut block_duration_ticks: Option<u64> = None;
    let mut has_reference_block = false;

    let mut iter = ElementIter::new(body);
    while let Some((id, payload)) = iter.next_element()? {
        match id {
            ID_BLOCK => {
                block_body = Some(payload);
            },
            ID_BLOCK_DURATION => {
                block_duration_ticks = Some(read_ebml_uint(payload)?);
            },
            ID_REFERENCE_BLOCK => {
                let _ = read_ebml_sint(payload)?;
                has_reference_block = true;
            },
            ID_DISCARD_PADDING => {
                let _ = read_ebml_sint(payload)?;
            },
            ID_VOID | ID_CRC32 | _ => {},
        }
    }

    let block = block_body.ok_or(DemuxError::Malformed("WebM BlockGroup missing Block"))?;
    let block_duration_ns = match block_duration_ticks {
        Some(ticks) => Some(
            ticks
                .checked_mul(tracks.info.timestamp_scale)
                .ok_or(DemuxError::Malformed("WebM BlockDuration overflows"))?,
        ),
        None => None,
    };

    parse_block_samples(
        block,
        false,
        !has_reference_block,
        block_duration_ns,
        cluster_timestamp,
        tracks,
        out,
    )
}

#[derive(Clone, Copy, Debug)]
struct ClusterState {
    /// Absolute stream offset where this Cluster ends, or `None` if unknown-size.
    end: Option<u64>,
    /// Cluster `Timestamp` (`0xE7`) in `TimestampScale` ticks.
    timestamp: u64,
}

#[derive(Clone, Copy, Debug)]
enum ParserState {
    /// Expecting top-level elements (`EBML`, `Segment`, `Void`, `CRC32`).
    TopLevel,
    /// Inside a `Segment` (known or unknown size), expecting Level-1 elements.
    InSegment { end: Option<u64> },
    /// Inside a `Cluster` (known or unknown size), expecting Cluster children.
    InCluster {
        segment_end: Option<u64>,
        cluster: ClusterState,
    },
}

/// Streaming pure-Rust EBML / Matroska / WebM demuxer.
pub struct WebmDemuxer {
    buf: Vec<u8>,
    buf_pos: usize,
    stream_pos: u64,
    skip_remaining: u64,
    state: ParserState,
    doc_type: Option<String>,
    info: WebmInfo,
    tracks: Option<WebmTracks>,
    ready_samples: VecDeque<DemuxSample>,
}

impl Default for WebmDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl WebmDemuxer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            buf_pos: 0,
            stream_pos: 0,
            skip_remaining: 0,
            state: ParserState::TopLevel,
            doc_type: None,
            info: WebmInfo::default(),
            tracks: None,
            ready_samples: VecDeque::new(),
        }
    }

    /// Push an arbitrary byte chunk into the streaming demuxer and parse every
    /// complete header, metadata element, and media block now available.
    pub fn push(&mut self, mut data: &[u8]) -> Result<(), DemuxError> {
        if self.skip_remaining > 0 {
            let to_skip = (data.len() as u64).min(self.skip_remaining) as usize;
            self.skip_remaining -= to_skip as u64;
            self.stream_pos = self
                .stream_pos
                .checked_add(to_skip as u64)
                .ok_or(DemuxError::Malformed("WebM stream offset overflows"))?;
            data = &data[to_skip..];
            if self.skip_remaining > 0 {
                return Ok(());
            }
        }

        if !data.is_empty() {
            self.buf.extend_from_slice(data);
        }
        self.parse_loop()?;
        self.compact_buffer();
        Ok(())
    }

    /// Parsed track metadata and segment `Info`, once the `Tracks` element has arrived.
    pub fn tracks(&self) -> Option<&WebmTracks> {
        self.tracks.as_ref()
    }

    /// Parsed segment `Info` (defaults to Matroska `TimestampScale = 1_000_000` ns
    /// until an `Info` element is received).
    pub fn info(&self) -> &WebmInfo {
        &self.info
    }

    /// Pull the next demuxed sample in stream order, or `Ok(None)` when more
    /// bytes must be pushed before another complete frame is available.
    pub fn next_sample(&mut self) -> Result<Option<DemuxSample>, DemuxError> {
        let sample = self.ready_samples.pop_front();
        if self.ready_samples.is_empty() && self.ready_samples.capacity() > 1024 {
            self.ready_samples.shrink_to(64);
        }
        Ok(sample)
    }

    /// Drop all buffered cluster bytes and queued samples while keeping parsed
    /// `Info` and `Tracks`, ready to resume from a seek target `Cluster` (or a
    /// fresh `EBML` initialization segment).
    pub fn reset_for_seek(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > COMPACT_THRESHOLD {
            self.buf = Vec::new();
        }
        self.buf_pos = 0;
        self.stream_pos = 0;
        self.skip_remaining = 0;
        self.ready_samples.clear();
        if self.ready_samples.capacity() > 64 {
            self.ready_samples = VecDeque::new();
        }
        self.state = if self.tracks.is_some() {
            ParserState::InSegment { end: None }
        } else {
            ParserState::TopLevel
        };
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

    #[inline]
    fn available(&self) -> &[u8] {
        &self.buf[self.buf_pos..]
    }

    #[inline]
    fn consume(&mut self, n: usize) -> Result<(), DemuxError> {
        self.buf_pos = self
            .buf_pos
            .checked_add(n)
            .ok_or(DemuxError::Malformed("WebM buffer cursor overflows"))?;
        self.stream_pos = self
            .stream_pos
            .checked_add(n as u64)
            .ok_or(DemuxError::Malformed("WebM stream offset overflows"))?;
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

    /// Skip `len` bytes starting at the current read cursor, draining immediately
    /// from `self.buf` and recording any remainder in `self.skip_remaining`.
    fn skip_payload(&mut self, len: u64) -> Result<(), DemuxError> {
        let avail = self.available().len() as u64;
        if avail >= len {
            let step = usize::try_from(len)
                .map_err(|_| DemuxError::Malformed("EBML skip length overflows"))?;
            self.consume(step)?;
        } else {
            let step = avail as usize;
            self.consume(step)?;
            self.skip_remaining = len - avail;
        }
        Ok(())
    }

    fn validate_child_end(
        &self,
        header_len: usize,
        size: u64,
        parent_end: Option<u64>,
    ) -> Result<u64, DemuxError> {
        let payload_start = self
            .stream_pos
            .checked_add(header_len as u64)
            .ok_or(DemuxError::Malformed("EBML element offset overflows"))?;
        let element_end = payload_start
            .checked_add(size)
            .ok_or(DemuxError::Malformed("EBML element size overflows"))?;
        if let Some(limit) = parent_end {
            if element_end > limit {
                return Err(DemuxError::Malformed(
                    "EBML child element exceeds parent size",
                ));
            }
        }
        Ok(element_end)
    }

    fn parse_loop(&mut self) -> Result<(), DemuxError> {
        loop {
            if self.skip_remaining > 0 {
                let avail = self.available().len() as u64;
                if avail == 0 {
                    return Ok(());
                }
                let take = avail.min(self.skip_remaining) as usize;
                self.consume(take)?;
                self.skip_remaining -= take as u64;
                if self.skip_remaining > 0 {
                    return Ok(());
                }
            }

            // Close known-size containers whose end offset we have reached.
            match self.state {
                ParserState::InCluster {
                    segment_end,
                    cluster:
                        ClusterState {
                            end: Some(cluster_end),
                            ..
                        },
                } if self.stream_pos >= cluster_end => {
                    self.state = ParserState::InSegment { end: segment_end };
                    continue;
                },
                ParserState::InCluster {
                    segment_end: Some(segment_end),
                    cluster: ClusterState { end: None, .. },
                } if self.stream_pos >= segment_end => {
                    self.state = ParserState::TopLevel;
                    continue;
                },
                ParserState::InSegment {
                    end: Some(segment_end),
                } if self.stream_pos >= segment_end => {
                    self.state = ParserState::TopLevel;
                    continue;
                },
                _ => {},
            }

            if self.available().is_empty() {
                return Ok(());
            }

            let container_end = match self.state {
                ParserState::TopLevel => None,
                ParserState::InSegment { end } => end,
                ParserState::InCluster {
                    segment_end,
                    cluster,
                } => cluster.end.or(segment_end),
            };
            let parse_slice = match container_end {
                Some(end) => {
                    let rem =
                        usize::try_from(end.saturating_sub(self.stream_pos)).unwrap_or(usize::MAX);
                    let avail = self.available();
                    &avail[..avail.len().min(rem)]
                },
                None => self.available(),
            };

            let VintParse::Complete {
                value: (id, size),
                consumed: header_len,
            } = parse_element_header(parse_slice)?
            else {
                if let Some(end) = container_end {
                    let rem = end.saturating_sub(self.stream_pos);
                    if (self.available().len() as u64) >= rem {
                        return Err(DemuxError::Malformed(
                            "truncated EBML element header inside container",
                        ));
                    }
                }
                return Ok(());
            };

            match self.state {
                ParserState::TopLevel => {
                    if !self.handle_top_level(id, size, header_len)? {
                        return Ok(());
                    }
                },
                ParserState::InSegment { end: segment_end } => {
                    // A Level-0 element ends an unknown-size Segment without being consumed here.
                    if is_level0_id(id) && segment_end.is_none() {
                        self.state = ParserState::TopLevel;
                        continue;
                    }
                    if !self.handle_segment_child(id, size, header_len, segment_end)? {
                        return Ok(());
                    }
                },
                ParserState::InCluster {
                    segment_end,
                    cluster,
                } => {
                    // Any Level-0 or Level-1 element ends an unknown-size Cluster.
                    if (is_level0_id(id) || is_level1_id(id)) && cluster.end.is_none() {
                        self.state = ParserState::InSegment { end: segment_end };
                        continue;
                    }
                    if !self.handle_cluster_child(id, size, header_len, segment_end, cluster)? {
                        return Ok(());
                    }
                },
            }
        }
    }

    /// Returns `Ok(true)` if progress was made and parsing should continue,
    /// `Ok(false)` if more input bytes are required.
    fn handle_top_level(
        &mut self,
        id: u32,
        size: Option<u64>,
        header_len: usize,
    ) -> Result<bool, DemuxError> {
        match id {
            ID_EBML => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "EBML header cannot have unknown size",
                    ));
                };
                if size > MAX_METADATA_ELEMENT_SIZE {
                    return Err(DemuxError::Unsupported("EBML header exceeds size limit"));
                }
                let size_usize = usize::try_from(size)
                    .map_err(|_| DemuxError::Malformed("EBML header size overflows"))?;
                let total = header_len
                    .checked_add(size_usize)
                    .ok_or(DemuxError::Malformed("EBML header size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let dt = parse_ebml_header_body(&self.available()[header_len..total])?;
                self.doc_type = Some(dt);
                self.info = WebmInfo::default();
                self.consume(total)?;
                Ok(true)
            },
            ID_SEGMENT => {
                if self.doc_type.is_none() {
                    return Err(DemuxError::Malformed(
                        "WebM Segment arrived before EBML header",
                    ));
                }
                let segment_end = match size {
                    Some(sz) => Some(self.validate_child_end(header_len, sz, None)?),
                    None => None,
                };
                self.consume(header_len)?;
                self.state = ParserState::InSegment { end: segment_end };
                Ok(true)
            },
            ID_VOID | ID_CRC32 => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "Void/CRC32 element cannot have unknown size",
                    ));
                };
                self.consume(header_len)?;
                self.skip_payload(size)?;
                Ok(true)
            },
            _ => Err(DemuxError::Malformed("unexpected top-level EBML element")),
        }
    }

    fn handle_segment_child(
        &mut self,
        id: u32,
        size: Option<u64>,
        header_len: usize,
        segment_end: Option<u64>,
    ) -> Result<bool, DemuxError> {
        match id {
            ID_INFO => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "Info element cannot have unknown size",
                    ));
                };
                self.validate_child_end(header_len, size, segment_end)?;
                if size > MAX_METADATA_ELEMENT_SIZE {
                    return Err(DemuxError::Unsupported("Info element exceeds size limit"));
                }
                let size_usize = usize::try_from(size)
                    .map_err(|_| DemuxError::Malformed("Info element size overflows"))?;
                let total = header_len
                    .checked_add(size_usize)
                    .ok_or(DemuxError::Malformed("Info element size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let parsed_info = parse_info_body(&self.available()[header_len..total])?;
                self.info = parsed_info.clone();
                if let Some(tracks) = self.tracks.as_mut() {
                    tracks.info = parsed_info;
                }
                self.consume(total)?;
                Ok(true)
            },
            ID_TRACKS => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "Tracks element cannot have unknown size",
                    ));
                };
                self.validate_child_end(header_len, size, segment_end)?;
                if size > MAX_METADATA_ELEMENT_SIZE {
                    return Err(DemuxError::Unsupported("Tracks element exceeds size limit"));
                }
                let size_usize = usize::try_from(size)
                    .map_err(|_| DemuxError::Malformed("Tracks element size overflows"))?;
                let total = header_len
                    .checked_add(size_usize)
                    .ok_or(DemuxError::Malformed("Tracks element size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let entries = parse_tracks_body(&self.available()[header_len..total])?;
                let doc_type = self.doc_type.clone().unwrap_or_else(|| "webm".to_owned());
                self.tracks = Some(WebmTracks {
                    doc_type,
                    info: self.info.clone(),
                    tracks: entries,
                });
                self.consume(total)?;
                Ok(true)
            },
            ID_CLUSTER => {
                if self.tracks.is_none() {
                    return Err(DemuxError::Malformed("WebM Cluster arrived before Tracks"));
                }
                let cluster_end = match size {
                    Some(sz) => Some(self.validate_child_end(header_len, sz, segment_end)?),
                    None => None,
                };
                self.consume(header_len)?;
                self.state = ParserState::InCluster {
                    segment_end,
                    cluster: ClusterState {
                        end: cluster_end,
                        timestamp: 0,
                    },
                };
                Ok(true)
            },
            // Skipped Segment-level elements (`SeekHead`, `Cues`, `Tags`, `Chapters`,
            // `Attachments`, `Void`, `CRC32`, and any unknown future Level-1 elements).
            _ => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "unknown-size element not allowed for skipped Segment child",
                    ));
                };
                self.validate_child_end(header_len, size, segment_end)?;
                self.consume(header_len)?;
                self.skip_payload(size)?;
                Ok(true)
            },
        }
    }

    fn handle_cluster_child(
        &mut self,
        id: u32,
        size: Option<u64>,
        header_len: usize,
        segment_end: Option<u64>,
        mut cluster: ClusterState,
    ) -> Result<bool, DemuxError> {
        let bound = cluster.end.or(segment_end);
        match id {
            ID_CLUSTER_TIMESTAMP => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "Cluster Timestamp cannot have unknown size",
                    ));
                };
                self.validate_child_end(header_len, size, bound)?;
                if size > 8 {
                    return Err(DemuxError::Malformed("Cluster Timestamp exceeds 8 bytes"));
                }
                let total = header_len + size as usize;
                if self.available().len() < total {
                    return Ok(false);
                }
                cluster.timestamp = read_ebml_uint(&self.available()[header_len..total])?;
                self.consume(total)?;
                self.state = ParserState::InCluster {
                    segment_end,
                    cluster,
                };
                Ok(true)
            },
            ID_SIMPLE_BLOCK => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "SimpleBlock cannot have unknown size",
                    ));
                };
                self.validate_child_end(header_len, size, bound)?;
                if size > MAX_BLOCK_ELEMENT_SIZE {
                    return Err(DemuxError::Unsupported("SimpleBlock exceeds size limit"));
                }
                let size_usize = usize::try_from(size)
                    .map_err(|_| DemuxError::Malformed("SimpleBlock size overflows"))?;
                let total = header_len
                    .checked_add(size_usize)
                    .ok_or(DemuxError::Malformed("SimpleBlock size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let tracks = self
                    .tracks
                    .as_ref()
                    .ok_or(DemuxError::Malformed("SimpleBlock arrived before Tracks"))?;
                let block_slice = &self.buf[self.buf_pos + header_len..self.buf_pos + total];
                parse_block_samples(
                    block_slice,
                    true,
                    false,
                    None,
                    cluster.timestamp,
                    tracks,
                    &mut self.ready_samples,
                )?;
                self.consume(total)?;
                Ok(true)
            },
            ID_BLOCK_GROUP => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed("BlockGroup cannot have unknown size"));
                };
                self.validate_child_end(header_len, size, bound)?;
                if size > MAX_BLOCK_ELEMENT_SIZE {
                    return Err(DemuxError::Unsupported("BlockGroup exceeds size limit"));
                }
                let size_usize = usize::try_from(size)
                    .map_err(|_| DemuxError::Malformed("BlockGroup size overflows"))?;
                let total = header_len
                    .checked_add(size_usize)
                    .ok_or(DemuxError::Malformed("BlockGroup size overflows"))?;
                if self.available().len() < total {
                    return Ok(false);
                }
                let tracks = self
                    .tracks
                    .as_ref()
                    .ok_or(DemuxError::Malformed("BlockGroup arrived before Tracks"))?;
                let group_slice = &self.buf[self.buf_pos + header_len..self.buf_pos + total];
                parse_block_group_samples(
                    group_slice,
                    cluster.timestamp,
                    tracks,
                    &mut self.ready_samples,
                )?;
                self.consume(total)?;
                Ok(true)
            },
            // Skip `Position`, `PrevSize`, `Void`, `CRC32`, or unknown Cluster children.
            _ => {
                let Some(size) = size else {
                    return Err(DemuxError::Malformed(
                        "unknown-size element not allowed inside Cluster",
                    ));
                };
                self.validate_child_end(header_len, size, bound)?;
                self.consume(header_len)?;
                self.skip_payload(size)?;
                Ok(true)
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_id(id: u32) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        bytes[first_nz..].to_vec()
    }

    fn encode_vint_size(size: u64) -> Vec<u8> {
        for len in 1..=8usize {
            let max = (1u64 << (7 * len)) - 2;
            if size <= max {
                let mut out = vec![0u8; len];
                let mut v = size;
                for i in (0..len).rev() {
                    out[i] = (v & 0xFF) as u8;
                    v >>= 8;
                }
                out[0] |= 0x80u8 >> (len - 1);
                return out;
            }
        }
        panic!("size too large for EBML VINT");
    }

    fn encode_vint_u64_raw(value: u64) -> Vec<u8> {
        for len in 1..=8usize {
            let max = (1u64 << (7 * len)) - 1;
            if value <= max {
                let mut out = vec![0u8; len];
                let mut v = value;
                for i in (0..len).rev() {
                    out[i] = (v & 0xFF) as u8;
                    v >>= 8;
                }
                out[0] |= 0x80u8 >> (len - 1);
                return out;
            }
        }
        panic!("value too large for VINT");
    }

    fn encode_vint_i64(delta: i64) -> Vec<u8> {
        for len in 1..=8usize {
            let bias = (1i64 << (7 * len - 1)) - 1;
            let shifted = delta + bias;
            let max = (1i64 << (7 * len)) - 1;
            if (0..=max).contains(&shifted) {
                let mut out = vec![0u8; len];
                let mut v = shifted as u64;
                for i in (0..len).rev() {
                    out[i] = (v & 0xFF) as u8;
                    v >>= 8;
                }
                out[0] |= 0x80u8 >> (len - 1);
                return out;
            }
        }
        panic!("delta out of range");
    }

    fn ebml_element(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = encode_id(id);
        out.extend_from_slice(&encode_vint_size(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    fn ebml_unknown_header(id: u32) -> Vec<u8> {
        let mut out = encode_id(id);
        out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out
    }

    fn ebml_uint(id: u32, value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
        ebml_element(id, &bytes[start..])
    }

    fn ebml_f64(id: u32, value: f64) -> Vec<u8> {
        ebml_element(id, &value.to_be_bytes())
    }

    fn ebml_str(id: u32, s: &str) -> Vec<u8> {
        ebml_element(id, s.as_bytes())
    }

    fn build_ebml_header(doc_type: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&ebml_uint(0x4286, 1));
        body.extend_from_slice(&ebml_uint(ID_EBML_READ_VERSION, 1));
        body.extend_from_slice(&ebml_uint(ID_EBML_MAX_ID_LENGTH, 4));
        body.extend_from_slice(&ebml_uint(ID_EBML_MAX_SIZE_LENGTH, 8));
        body.extend_from_slice(&ebml_str(ID_DOC_TYPE, doc_type));
        ebml_element(ID_EBML, &body)
    }

    fn build_simple_block(track_num: u64, rel_ts: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut body = encode_vint_u64_raw(track_num);
        body.extend_from_slice(&rel_ts.to_be_bytes());
        body.push(flags);
        body.extend_from_slice(payload);
        ebml_element(ID_SIMPLE_BLOCK, &body)
    }

    fn build_synthetic_vp9_opus_init(unknown_segment: bool) -> Vec<u8> {
        let mut out = build_ebml_header("webm");

        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_uint(ID_TIMESTAMP_SCALE, 1_000_000));
        info_body.extend_from_slice(&ebml_f64(ID_DURATION, 2500.0));
        info_body.extend_from_slice(&ebml_str(ID_MUXING_APP, "servo-test"));
        let info = ebml_element(ID_INFO, &info_body);

        // Track 1: VP9 video 1280x720.
        let mut video_body = Vec::new();
        video_body.extend_from_slice(&ebml_uint(ID_PIXEL_WIDTH, 1280));
        video_body.extend_from_slice(&ebml_uint(ID_PIXEL_HEIGHT, 720));
        let mut t1 = Vec::new();
        t1.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 1));
        t1.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_VIDEO));
        t1.extend_from_slice(&ebml_str(ID_CODEC_ID, "V_VP9"));
        t1.extend_from_slice(&ebml_element(ID_CODEC_PRIVATE, &[0x01, 0x01, 0x00]));
        t1.extend_from_slice(&ebml_uint(ID_DEFAULT_DURATION, 33_333_333));
        t1.extend_from_slice(&ebml_element(ID_VIDEO, &video_body));

        // Track 2: Opus audio 48kHz stereo with CodecPrivate OpusHead, CodecDelay, SeekPreRoll.
        let opus_head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
        let mut audio_body = Vec::new();
        audio_body.extend_from_slice(&ebml_f64(ID_SAMPLING_FREQUENCY, 48_000.0));
        audio_body.extend_from_slice(&ebml_uint(ID_CHANNELS, 2));
        let mut t2 = Vec::new();
        t2.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 2));
        t2.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_AUDIO));
        t2.extend_from_slice(&ebml_str(ID_CODEC_ID, "A_OPUS"));
        t2.extend_from_slice(&ebml_element(ID_CODEC_PRIVATE, opus_head));
        t2.extend_from_slice(&ebml_uint(ID_CODEC_DELAY, 6_500_000));
        t2.extend_from_slice(&ebml_uint(ID_SEEK_PRE_ROLL, 80_000_000));
        t2.extend_from_slice(&ebml_element(ID_AUDIO, &audio_body));

        let mut tracks_body = Vec::new();
        tracks_body.extend_from_slice(&ebml_element(ID_TRACK_ENTRY, &t1));
        tracks_body.extend_from_slice(&ebml_element(ID_TRACK_ENTRY, &t2));
        let tracks = ebml_element(ID_TRACKS, &tracks_body);

        if unknown_segment {
            out.extend_from_slice(&ebml_unknown_header(ID_SEGMENT));
            out.extend_from_slice(&info);
            out.extend_from_slice(&tracks);
        } else {
            let mut seg = Vec::new();
            seg.extend_from_slice(&info);
            seg.extend_from_slice(&tracks);
            out.extend_from_slice(&ebml_element(ID_SEGMENT, &seg));
        }
        out
    }

    #[test]
    fn sniffs_webm_ebml_magic() {
        assert!(is_webm(&[0x1A, 0x45, 0xDF, 0xA3, 0x9F]));
        assert!(!is_webm(&[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p']));
        assert!(!is_webm(&[0x1A, 0x45, 0xDF]));
    }

    #[test]
    fn parses_vp9_opus_multi_cluster_unknown_size_and_byte_by_byte() {
        let mut stream = build_synthetic_vp9_opus_init(true);

        // Cluster 1: unknown-size streaming cluster (0x01FFFFFFFFFFFFFF) at t=0ms.
        stream.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        stream.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 0));
        stream.extend_from_slice(&build_simple_block(1, 0, 0x80, b"vp9-key-0"));
        stream.extend_from_slice(&build_simple_block(2, 0, 0x80, b"opus-pkt-0"));
        stream.extend_from_slice(&build_simple_block(1, 33, 0x01, b"vp9-delta-33"));

        // Cluster 2: known-size cluster at t=1000ms with a BlockGroup (Block + BlockDuration + ReferenceBlock).
        let mut c2_body = Vec::new();
        c2_body.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 1000));
        // Keyframe BlockGroup (no ReferenceBlock) with BlockDuration = 20 ms.
        let mut bg1 = Vec::new();
        let mut blk1 = encode_vint_u64_raw(2);
        blk1.extend_from_slice(&0i16.to_be_bytes());
        blk1.push(0x00);
        blk1.extend_from_slice(b"opus-bg-key");
        bg1.extend_from_slice(&ebml_element(ID_BLOCK, &blk1));
        bg1.extend_from_slice(&ebml_uint(ID_BLOCK_DURATION, 20));
        c2_body.extend_from_slice(&ebml_element(ID_BLOCK_GROUP, &bg1));

        // Non-keyframe BlockGroup (has ReferenceBlock = -33) with negative relative ts = -10 ms.
        let mut bg2 = Vec::new();
        let mut blk2 = encode_vint_u64_raw(1);
        blk2.extend_from_slice(&(-10i16).to_be_bytes());
        blk2.push(0x00);
        blk2.extend_from_slice(b"vp9-bg-ref");
        bg2.extend_from_slice(&ebml_element(ID_BLOCK, &blk2));
        bg2.extend_from_slice(&ebml_element(ID_REFERENCE_BLOCK, &(-33i16).to_be_bytes()));
        bg2.extend_from_slice(&ebml_uint(ID_BLOCK_DURATION, 33));
        c2_body.extend_from_slice(&ebml_element(ID_BLOCK_GROUP, &bg2));

        stream.extend_from_slice(&ebml_element(ID_CLUSTER, &c2_body));

        // Feed 1 byte at a time to exercise every incomplete VINT / payload boundary.
        let mut demuxer = WebmDemuxer::new();
        let mut samples = Vec::new();
        for byte in &stream {
            demuxer
                .push(std::slice::from_ref(byte))
                .expect("byte-by-byte push succeeds");
            while let Some(sample) = demuxer.next_sample().expect("next_sample") {
                samples.push(sample);
            }
        }

        let tracks = demuxer.tracks().expect("tracks parsed");
        assert_eq!(tracks.doc_type, "webm");
        assert_eq!(tracks.info.timestamp_scale, 1_000_000);
        assert_eq!(tracks.info.duration, Some(Duration::from_millis(2500)));
        assert_eq!(tracks.len(), 2);

        let vp9 = tracks.find_by_number(1).expect("vp9 track");
        assert_eq!(vp9.kind, TrackKind::Video);
        assert_eq!(vp9.codec, WebmCodec::Vp9);
        assert_eq!(
            vp9.codec_config,
            TrackCodecConfig::Vp9(vec![0x01, 0x01, 0x00])
        );
        assert_eq!(
            vp9.video,
            Some(WebmVideoInfo {
                pixel_width: 1280,
                pixel_height: 720,
                display_width: None,
                display_height: None,
            })
        );

        let opus = tracks.find_by_number(2).expect("opus track");
        assert_eq!(opus.kind, TrackKind::Audio);
        assert_eq!(opus.codec, WebmCodec::Opus);
        assert_eq!(opus.codec_delay_ns, 6_500_000);
        assert_eq!(opus.seek_pre_roll_ns, 80_000_000);
        assert!(
            matches!(opus.codec_config, TrackCodecConfig::Opus(ref b) if b.starts_with(b"OpusHead"))
        );
        assert_eq!(
            opus.audio,
            Some(WebmAudioInfo {
                sampling_frequency: 48_000.0,
                output_sampling_frequency: None,
                channels: 2,
                bit_depth: None,
            })
        );

        assert_eq!(samples.len(), 5);
        assert_eq!(samples[0].track_id, 1);
        assert_eq!(samples[0].pts_us, 0);
        assert!(samples[0].is_keyframe);
        assert!(!samples[0].is_discardable);
        assert_eq!(samples[0].data, b"vp9-key-0");

        assert_eq!(samples[1].track_id, 2);
        assert_eq!(samples[1].pts_us, 0);
        assert!(samples[1].is_keyframe);
        assert_eq!(samples[1].data, b"opus-pkt-0");

        assert_eq!(samples[2].track_id, 1);
        assert_eq!(samples[2].pts_us, 33_000);
        assert!(!samples[2].is_keyframe);
        assert!(samples[2].is_discardable);
        assert_eq!(samples[2].data, b"vp9-delta-33");

        assert_eq!(samples[3].track_id, 2);
        assert_eq!(samples[3].pts_us, 1_000_000);
        assert_eq!(samples[3].duration_us, 20_000);
        assert!(samples[3].is_keyframe);
        assert_eq!(samples[3].data, b"opus-bg-key");

        assert_eq!(samples[4].track_id, 1);
        assert_eq!(samples[4].pts_us, 990_000);
        assert_eq!(samples[4].duration_us, 33_000);
        assert!(!samples[4].is_keyframe);
        assert_eq!(samples[4].data, b"vp9-bg-ref");
    }

    #[test]
    fn delaces_xiph_fixed_and_ebml_lacing() {
        let mut stream = build_synthetic_vp9_opus_init(true);
        stream.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        stream.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 100));

        // 1) Xiph lacing (flags lacing bits = 0b01 -> 0x02): 3 frames (260 bytes, 3 bytes, 4 bytes).
        let xiph_f0 = vec![0xAAu8; 260];
        let xiph_f1 = b"xyz";
        let xiph_f2 = b"tail";
        let mut xiph_payload = vec![2u8]; // 3 - 1 frames
        xiph_payload.extend_from_slice(&[255, 5]); // 260
        xiph_payload.push(3); // 3
        xiph_payload.extend_from_slice(&xiph_f0);
        xiph_payload.extend_from_slice(xiph_f1);
        xiph_payload.extend_from_slice(xiph_f2);
        stream.extend_from_slice(&build_simple_block(2, 0, 0x80 | 0x02, &xiph_payload));

        // 2) Fixed-size lacing (lacing bits = 0b10 -> 0x04): 3 frames of 4 bytes each.
        let mut fixed_payload = vec![2u8]; // 3 - 1 frames
        fixed_payload.extend_from_slice(b"AAAABBBBCCCC");
        stream.extend_from_slice(&build_simple_block(2, 20, 0x80 | 0x04, &fixed_payload));

        // 3) EBML lacing (lacing bits = 0b11 -> 0x06): 3 frames of sizes 5, 3 (delta -2), 6 (remainder).
        let mut ebml_payload = vec![2u8]; // 3 - 1 frames
        ebml_payload.extend_from_slice(&encode_vint_u64_raw(5));
        ebml_payload.extend_from_slice(&encode_vint_i64(-2));
        ebml_payload.extend_from_slice(b"12345abcDEFGHI");
        stream.extend_from_slice(&build_simple_block(2, 40, 0x80 | 0x06, &ebml_payload));

        let mut demuxer = WebmDemuxer::new();
        demuxer.push(&stream).expect("laced blocks parse");
        let mut got = Vec::new();
        while let Some(s) = demuxer.next_sample().expect("next_sample") {
            got.push(s);
        }
        assert_eq!(got.len(), 9);
        assert_eq!(got[0].data, xiph_f0);
        assert_eq!(got[1].data, b"xyz");
        assert_eq!(got[2].data, b"tail");
        assert_eq!(got[3].data, b"AAAA");
        assert_eq!(got[4].data, b"BBBB");
        assert_eq!(got[5].data, b"CCCC");
        assert_eq!(got[6].data, b"12345");
        assert_eq!(got[7].data, b"abc");
        assert_eq!(got[8].data, b"DEFGHI");
    }

    #[test]
    fn reset_for_seek_preserves_tracks_and_drops_partial_cluster() {
        let mut demuxer = WebmDemuxer::new();
        let mut part1 = build_synthetic_vp9_opus_init(true);
        part1.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        part1.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 0));
        part1.extend_from_slice(&build_simple_block(1, 0, 0x80, b"old-frame"));
        // Append a truncated second block at the end.
        let mut truncated = build_simple_block(1, 33, 0x00, b"truncated-frame-payload");
        truncated.truncate(6);
        part1.extend_from_slice(&truncated);

        demuxer.push(&part1).expect("initial push");
        assert!(demuxer.tracks().is_some());
        assert_eq!(demuxer.queued_samples(), 1);
        assert!(demuxer.buffered_len() > 0);

        demuxer.reset_for_seek();
        assert!(demuxer.tracks().is_some());
        assert_eq!(demuxer.queued_samples(), 0);
        assert_eq!(demuxer.buffered_len(), 0);

        // Push a seeked cluster directly starting at t = 5000 ms.
        let mut seek_cluster = Vec::new();
        seek_cluster.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 5000));
        seek_cluster.extend_from_slice(&build_simple_block(1, 0, 0x80, b"seeked-keyframe"));
        let cluster_box = ebml_element(ID_CLUSTER, &seek_cluster);
        demuxer.push(&cluster_box).expect("seeked cluster parses");

        let sample = demuxer
            .next_sample()
            .expect("next_sample")
            .expect("sample exists");
        assert_eq!(sample.pts_us, 5_000_000);
        assert!(sample.is_keyframe);
        assert_eq!(sample.data, b"seeked-keyframe");
    }

    #[test]
    fn maps_av1_vp8_vorbis_and_matroska_doctype() {
        let mut stream = build_ebml_header("matroska");
        let mut t1 = Vec::new();
        t1.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 1));
        t1.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_VIDEO));
        t1.extend_from_slice(&ebml_str(ID_CODEC_ID, "V_AV1"));
        t1.extend_from_slice(&ebml_element(ID_CODEC_PRIVATE, &[0x81, 0x04, 0x0C, 0x00]));

        let mut t2 = Vec::new();
        t2.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 2));
        t2.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_VIDEO));
        t2.extend_from_slice(&ebml_str(ID_CODEC_ID, "V_VP8"));

        let mut t3 = Vec::new();
        t3.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 3));
        t3.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_AUDIO));
        t3.extend_from_slice(&ebml_str(ID_CODEC_ID, "A_VORBIS"));
        t3.extend_from_slice(&ebml_element(ID_CODEC_PRIVATE, &[0x02, 0x1E, 0x20]));

        let mut tracks_body = Vec::new();
        tracks_body.extend_from_slice(&ebml_element(ID_TRACK_ENTRY, &t1));
        tracks_body.extend_from_slice(&ebml_element(ID_TRACK_ENTRY, &t2));
        tracks_body.extend_from_slice(&ebml_element(ID_TRACK_ENTRY, &t3));

        let seg = ebml_element(ID_SEGMENT, &ebml_element(ID_TRACKS, &tracks_body));
        stream.extend_from_slice(&seg);

        let mut demuxer = WebmDemuxer::new();
        demuxer.push(&stream).expect("matroska parses");
        let tracks = demuxer.tracks().expect("tracks");
        assert_eq!(tracks.doc_type, "matroska");
        assert_eq!(tracks.find_by_number(1).unwrap().codec, WebmCodec::Av1);
        assert_eq!(
            tracks.find_by_number(1).unwrap().codec_config,
            TrackCodecConfig::Av1(vec![0x81, 0x04, 0x0C, 0x00])
        );
        assert_eq!(tracks.find_by_number(2).unwrap().codec, WebmCodec::Vp8);
        assert_eq!(tracks.find_by_number(3).unwrap().codec, WebmCodec::Vorbis);
        assert_eq!(
            tracks.find_by_number(3).unwrap().codec_config,
            TrackCodecConfig::Vorbis(vec![0x02, 0x1E, 0x20])
        );
    }

    #[test]
    fn hostile_vints_overflows_and_malformed_lacing_never_panic() {
        // Leading zero VINT ID.
        let mut d = WebmDemuxer::new();
        assert!(d.push(&[0x00, 0x01, 0x02]).is_err());

        // Reserved all-ones / all-zeros element IDs.
        let mut d = WebmDemuxer::new();
        assert!(d.push(&[0xFF, 0x81, 0x00]).is_err());
        let mut d = WebmDemuxer::new();
        assert!(d.push(&[0x80, 0x81, 0x00]).is_err());

        // Unsupported DocType.
        let mut d = WebmDemuxer::new();
        assert!(matches!(
            d.push(&build_ebml_header("invalid-doc")),
            Err(DemuxError::Unsupported(_))
        ));

        // Huge EBML header size claim (exceeds MAX_METADATA_ELEMENT_SIZE) rejected immediately.
        let mut d = WebmDemuxer::new();
        let mut huge = encode_id(ID_EBML);
        huge.extend_from_slice(&encode_vint_size(100 * 1024 * 1024));
        assert!(matches!(d.push(&huge), Err(DemuxError::Unsupported(_))));

        // Zero TimestampScale rejected.
        let mut bad_info = build_ebml_header("webm");
        bad_info.extend_from_slice(&ebml_unknown_header(ID_SEGMENT));
        bad_info.extend_from_slice(&ebml_element(ID_INFO, &ebml_uint(ID_TIMESTAMP_SCALE, 0)));
        let mut d = WebmDemuxer::new();
        assert!(matches!(d.push(&bad_info), Err(DemuxError::Malformed(_))));

        // Hostile EBML lacing with huge negative delta underflow.
        let mut bad_lace = build_synthetic_vp9_opus_init(true);
        bad_lace.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        let mut lace_payload = vec![2u8]; // 3 frames
        lace_payload.extend_from_slice(&encode_vint_u64_raw(2)); // frame 0 = 2
        lace_payload.extend_from_slice(&encode_vint_i64(-50)); // frame 1 = -48 -> malformed!
        lace_payload.extend_from_slice(b"abcdef");
        bad_lace.extend_from_slice(&build_simple_block(2, 0, 0x80 | 0x06, &lace_payload));
        let mut d = WebmDemuxer::new();
        assert!(matches!(d.push(&bad_lace), Err(DemuxError::Malformed(_))));

        // Hostile fixed-size lacing not evenly divisible.
        let mut bad_fixed = build_synthetic_vp9_opus_init(true);
        bad_fixed.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        bad_fixed.extend_from_slice(&build_simple_block(2, 0, 0x80 | 0x04, &[2, 1, 2, 3, 4]));
        let mut d = WebmDemuxer::new();
        assert!(matches!(d.push(&bad_fixed), Err(DemuxError::Malformed(_))));

        // Timestamp overflow (huge Cluster Timestamp * TimestampScale).
        let mut bad_ts = build_synthetic_vp9_opus_init(true);
        bad_ts.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        bad_ts.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, u64::MAX));
        bad_ts.extend_from_slice(&build_simple_block(1, 0, 0x80, b"boom"));
        let mut d = WebmDemuxer::new();
        assert!(matches!(d.push(&bad_ts), Err(DemuxError::Malformed(_))));
    }

    #[test]
    fn parses_real_wpt_webm_fixtures() {
        let audio_webm =
            include_bytes!("../../../tests/wpt/tests/media-source/webm/test-a-1s.webm");
        let mut d = WebmDemuxer::new();
        for chunk in audio_webm.chunks(257) {
            d.push(chunk).expect("real WPT audio webm parses");
        }
        let tracks = d.tracks().expect("tracks");
        assert_eq!(tracks.doc_type, "webm");
        assert!(!tracks.is_empty());
        let mut count = 0usize;
        while let Some(sample) = d.next_sample().expect("next_sample") {
            assert!(!sample.data.is_empty());
            count += 1;
        }
        assert!(count > 0, "expected samples from test-a-1s.webm");

        let av_webm = include_bytes!(
            "../../../tests/wpt/tests/media-source/webm/test-av-384k-44100Hz-1ch-320x240-30fps-10kfr.webm"
        );
        let mut d2 = WebmDemuxer::new();
        for chunk in av_webm.chunks(513) {
            d2.push(chunk).expect("real WPT A/V webm parses");
        }
        let tracks2 = d2.tracks().expect("tracks");
        assert_eq!(tracks2.len(), 2);
        let mut video_count = 0usize;
        let mut audio_count = 0usize;
        while let Some(sample) = d2.next_sample().expect("next_sample") {
            match sample.track_kind {
                TrackKind::Video => video_count += 1,
                TrackKind::Audio => audio_count += 1,
                TrackKind::Other => {},
            }
        }
        assert!(video_count > 0);
        assert!(audio_count > 0);
    }

    #[test]
    fn custom_timestamp_scale_f32_floats_and_concatenated_mse_init_segments() {
        let mut seg1 = build_ebml_header("webm");
        seg1.extend_from_slice(&ebml_unknown_header(ID_SEGMENT));
        let mut info1 = Vec::new();
        info1.extend_from_slice(&ebml_uint(ID_TIMESTAMP_SCALE, 500_000)); // 0.5 ms per tick
        info1.extend_from_slice(&ebml_element(ID_DURATION, &2000.0f32.to_be_bytes())); // 1.0 s
        seg1.extend_from_slice(&ebml_element(ID_INFO, &info1));

        let mut audio_body = Vec::new();
        audio_body.extend_from_slice(&ebml_element(
            ID_SAMPLING_FREQUENCY,
            &44_100.0f32.to_be_bytes(),
        ));
        audio_body.extend_from_slice(&ebml_uint(ID_CHANNELS, 1));
        let mut t1 = Vec::new();
        t1.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 1));
        t1.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_AUDIO));
        t1.extend_from_slice(&ebml_str(ID_CODEC_ID, "A_OPUS"));
        t1.extend_from_slice(&ebml_element(ID_AUDIO, &audio_body));
        seg1.extend_from_slice(&ebml_element(ID_TRACKS, &ebml_element(ID_TRACK_ENTRY, &t1)));
        seg1.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        seg1.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 100)); // 50 ms
        seg1.extend_from_slice(&build_simple_block(1, 20, 0x80, b"first-seg")); // 60 ms

        // Concatenated second MSE init segment + cluster (standard 1 ms TimestampScale).
        let mut seg2 = build_synthetic_vp9_opus_init(true);
        seg2.extend_from_slice(&ebml_unknown_header(ID_CLUSTER));
        seg2.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, 200));
        seg2.extend_from_slice(&build_simple_block(1, 0, 0x80, b"second-seg"));

        let mut demuxer = WebmDemuxer::new();
        demuxer.push(&seg1).expect("segment 1 parses");
        let tracks1 = demuxer.tracks().expect("tracks 1");
        assert_eq!(tracks1.info.timestamp_scale, 500_000);
        assert_eq!(tracks1.info.duration, Some(Duration::from_secs(1)));
        assert_eq!(
            tracks1
                .find_by_number(1)
                .unwrap()
                .audio
                .as_ref()
                .unwrap()
                .sampling_frequency,
            44_100.0
        );
        let s1 = demuxer.next_sample().expect("ok").expect("sample 1");
        assert_eq!(s1.pts_us, 60_000);
        assert_eq!(s1.data, b"first-seg");

        demuxer.push(&seg2).expect("concatenated segment 2 parses");
        let tracks2 = demuxer.tracks().expect("tracks 2");
        assert_eq!(tracks2.len(), 2);
        assert_eq!(tracks2.info.timestamp_scale, 1_000_000);
        let s2 = demuxer.next_sample().expect("ok").expect("sample 2");
        assert_eq!(s2.pts_us, 200_000);
        assert_eq!(s2.data, b"second-seg");
    }

    #[test]
    fn rejects_encrypted_track_and_truncated_cluster_boundary() {
        // Encrypted track rejected as Unsupported.
        let mut enc = build_ebml_header("webm");
        enc.extend_from_slice(&ebml_unknown_header(ID_SEGMENT));
        let mut t1 = Vec::new();
        t1.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 1));
        t1.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, TRACK_TYPE_VIDEO));
        t1.extend_from_slice(&ebml_str(ID_CODEC_ID, "V_VP9"));
        let ce = ebml_element(
            ID_CONTENT_ENCODING,
            &ebml_element(ID_CONTENT_ENCRYPTION, &[]),
        );
        t1.extend_from_slice(&ebml_element(ID_CONTENT_ENCODINGS, &ce));
        enc.extend_from_slice(&ebml_element(ID_TRACKS, &ebml_element(ID_TRACK_ENTRY, &t1)));
        let mut d = WebmDemuxer::new();
        assert!(matches!(
            d.push(&enc),
            Err(DemuxError::Unsupported("encrypted WebM track"))
        ));

        // Known-size Cluster ending mid-header before next sibling Cluster.
        let mut bad = build_synthetic_vp9_opus_init(true);
        let mut c1 = ebml_uint(ID_CLUSTER_TIMESTAMP, 0);
        c1.push(0x42); // Truncated 2-byte element ID right at end of known-size Cluster!
        bad.extend_from_slice(&ebml_element(ID_CLUSTER, &c1));
        bad.extend_from_slice(&ebml_element(
            ID_CLUSTER,
            &ebml_uint(ID_CLUSTER_TIMESTAMP, 10),
        ));
        let mut d2 = WebmDemuxer::new();
        assert!(matches!(
            d2.push(&bad),
            Err(DemuxError::Malformed(
                "truncated EBML element header inside container"
            ))
        ));
    }
}
