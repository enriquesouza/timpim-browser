/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Minimal ISOBMFF (MP4) demuxer built on Mozilla's `mp4parse`.
//!
//! `mp4parse::read_mp4` only returns the raw sample tables of the
//! `moov` box; this crate turns them into what a player actually
//! needs: per-track metadata ([`TrackInfo`]) and an ordered stream of
//! samples with byte ranges and decode/presentation timestamps
//! ([`SampleInfo`] / [`Sample`]).
//!
//! Scope of this first slice, deliberately matching what the tables
//! can prove:
//!
//! * Progressive (non-fragmented) files only. Fragmented MP4
//!   (`moof`/`traf`/`trun`, as used by MediaSource) keeps its samples
//!   outside the `stbl` tables, so such files are rejected as
//!   unsupported and stay on the existing GStreamer path.
//! * Incremental "faststart" parsing. When `moov` precedes `mdat`
//!   (the layout a progressive player needs: sample tables are known
//!   before any media byte), `push`/`try_parse` parse the `moov` as
//!   soon as its top-level box is fully buffered, and
//!   [`Mp4Demuxer::next_sample_state`] reports
//!   [`NextSample::WaitingForData`] until each sample's byte range
//!   has arrived. A file with `moov` at the end still works through
//!   [`Mp4Demuxer::finish`] once the whole input has been pushed.
//! * Sample bytes are returned as stored (e.g. length-prefixed
//!   AVCC/HVCC). Annex-B conversion and parameter-set splitting stay
//!   the decoder consumer's job; the codec setup records are exposed
//!   on [`TrackInfo::codec_config`] — [`TrackCodecConfig::Avc`] holds
//!   the complete `AVCDecoderConfigurationRecord` from `avcC` (ready
//!   for `CMVideoFormatDescriptionCreateFromH264ParameterSets`) and
//!   [`TrackCodecConfig::Aac`] the `AudioSpecificConfig` from `esds`.
//!   The parsed [`mp4parse::Track`] tables stay reachable through
//!   [`Mp4Demuxer::context`] for anything else.
//! * Edit lists are not applied to timestamps. The first edit's
//!   `media_time` is exposed on [`TrackInfo`] so the consumer can
//!   shift presentation timestamps; applying it here without a
//!   consumer would guess at the A/V sync policy.
//! * Encrypted files (`pssh` present) are rejected: Servo has no EME,
//!   and the caller is expected to fall back to the existing backend
//!   exactly as `SymphoniaAudioDecoder` falls back to GStreamer.
//!
//! Nothing in the tree calls this crate yet. It is the testable
//! demux layer a future Rust player backend will sit on; the current
//! GStreamer `Player` implementation is untouched.

use std::fmt;
use std::io::Cursor;
use std::time::Duration;

use servo_media_player::metadata::Metadata;

pub mod fmp4;
pub mod webm;

/// Minimum number of samples a file may expand to no matter how few
/// bytes have been buffered: a tiny but legitimate MP4 has a compact
/// `moov` and only a handful of samples.
const MIN_SAMPLE_BUDGET: usize = 4096;
/// Hard ceiling on samples expanded across all tracks of one file.
/// [`SampleInfo`] is 40 bytes, so this bounds the demuxer's largest
/// allocation to ~40 MB even for a huge legitimate file; the Rust
/// player only feeds the demuxer progressively streamed files well
/// under that size anyway.
const MAX_SAMPLE_BUDGET: usize = 1_000_000;
/// Samples allowed per buffered byte.
///
/// A per-sample `stsz` table costs 4 bytes per sample inside `moov`, so
/// any track carrying one stays below a quarter of this budget. The
/// only way a tiny `moov` could claim millions of samples is a huge
/// `stts` run count or a uniform `stsz` plus a huge `stsc`
/// `samples_per_chunk`; tying the budget to the bytes actually
/// buffered keeps that expansion proportional to what was received (a
/// ~200-byte `moov` can claim at most [`MIN_SAMPLE_BUDGET`] samples),
/// while giving compact uniform-size tables headroom.
const SAMPLES_PER_BUFFERED_BYTE: usize = 4;

/// How many samples (summed over every track) one file may expand to,
/// given how many bytes of that file are buffered/parsed so far.
fn sample_budget(buffered: usize) -> usize {
    buffered
        .saturating_mul(SAMPLES_PER_BUFFERED_BYTE)
        .max(MIN_SAMPLE_BUDGET)
        .min(MAX_SAMPLE_BUDGET)
}

#[derive(Clone, Debug, PartialEq)]
pub enum DemuxError {
    /// `mp4parse` rejected the input (not ISOBMFF, truncated, ...).
    Parse(String),
    /// A sample/metadata accessor was called before the `moov` was
    /// parsed (see [`Mp4Demuxer::try_parse`] / [`Mp4Demuxer::finish`]).
    NotParsed,
    /// The sample tables are internally inconsistent.
    Malformed(&'static str),
    /// A feature this demuxer does not implement (encryption, ...).
    Unsupported(&'static str),
    /// No track with this index exists.
    InvalidTrack(usize),
}

impl fmt::Display for DemuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DemuxError::Parse(why) => write!(f, "mp4parse failed: {why}"),
            DemuxError::NotParsed => write!(f, "demuxer has not parsed the input yet"),
            DemuxError::Malformed(why) => write!(f, "malformed MP4: {why}"),
            DemuxError::Unsupported(why) => write!(f, "unsupported MP4 feature: {why}"),
            DemuxError::InvalidTrack(index) => write!(f, "no track at index {index}"),
        }
    }
}

impl std::error::Error for DemuxError {}

pub type Result<T> = std::result::Result<T, DemuxError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Video,
    Other,
}

/// Decoder configuration records extracted from a track's sample
/// entry, in the shape the Rust decoder backends consume.
///
/// * [`Avc`]: the `avcC` payload — the complete
///   `AVCDecoderConfigurationRecord` (version, profile, compatibility,
///   level, `lengthSizeMinusOne`, length-prefixed SPS list and
///   length-prefixed PPS list). `lengthSizeMinusOne` tells the
///   consumer how the NAL units inside each sample are length-prefixed
///   (normally `3` → 4-byte lengths, i.e. AVCC). This is exactly the
///   record `CMVideoFormatDescriptionCreateFromH264ParameterSets`
///   wants, split into its parameter-set array.
/// * [`Aac`]: the `AudioSpecificConfig` bytes from the `esds`
///   `DecoderSpecificInfo` (raw ASC, ready for Symphonia's
///   `DecoderParameters`/`AudioSpecificConfig`), plus the sample rate
///   in Hz and the channel count decoded from that same
///   configuration.
/// * `Hevc`: raw `HEVCDecoderConfigurationRecord` (`hvcC` / `CodecPrivate`).
/// * `Vp9`: raw `VPCodecConfigurationRecord` (`vpcC` / WebM VP9 `CodecPrivate`).
/// * `Av1`: raw `AV1CodecConfigurationRecord` (`av1C` / WebM AV1 `CodecPrivate`).
/// * `Opus`: raw Opus decoder config (`OpusHead` in WebM, `dOps` in fMP4).
/// * `Vorbis`: raw Vorbis setup headers (`CodecPrivate` in WebM / `esds`).
/// * `Other`: a codec this demuxer does not extract a config for.
///
/// [`Avc`]: TrackCodecConfig::Avc
/// [`Aac`]: TrackCodecConfig::Aac
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackCodecConfig {
    Avc {
        avcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    Aac {
        decoder_specific_config: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
    Hevc(Vec<u8>),
    Vp9(Vec<u8>),
    Av1(Vec<u8>),
    Opus(Vec<u8>),
    Vorbis(Vec<u8>),
    Other,
}

/// An owned demuxed media sample produced by streaming demuxers
/// ([`webm::WebmDemuxer`] and [`fmp4::Fmp4Demuxer`]).
///
/// Timestamps are provided both in microseconds (`pts_us`, `dts_us`,
/// `duration_us`) for direct playback / MSE scheduling and in native
/// container timescale units (`pts`, `dts`, `duration`, `timescale`)
/// for lossless precision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemuxSample {
    /// Container track identifier (`TrackNumber` in WebM, `tkhd.track_id` in fMP4).
    pub track_id: u64,
    /// Track media kind (audio, video, other).
    pub track_kind: TrackKind,
    /// Presentation timestamp in microseconds (may be negative, e.g. signed fMP4 CTO).
    pub pts_us: i64,
    /// Decode timestamp in microseconds.
    pub dts_us: i64,
    /// Sample duration in microseconds (`0` when unspecified by the container).
    pub duration_us: u64,
    /// Presentation timestamp in native container timescale units.
    pub pts: i64,
    /// Decode timestamp in native container timescale units.
    pub dts: i64,
    /// Sample duration in native container timescale units (`None` when unspecified).
    pub duration: Option<u64>,
    /// Container timescale in ticks per second (`1_000_000_000` for WebM scaled ns,
    /// or `mdhd.timescale` for fMP4).
    pub timescale: u64,
    /// Whether decoding can start cleanly at this sample (keyframe / sync sample).
    pub is_keyframe: bool,
    /// Whether the container marked this sample discardable (WebM `SimpleBlock` `0x01`).
    pub is_discardable: bool,
    /// Encoded frame payload bytes.
    pub data: Vec<u8>,
}

/// Static per-track facts, derived once at parse time.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackInfo {
    /// Index of the track within the file (matches `MediaContext` order).
    pub index: usize,
    /// The `tkhd` track id, when present.
    pub track_id: Option<u32>,
    pub kind: TrackKind,
    /// Codec as reported by `mp4parse` for the first sample entry
    /// (its `CodecType` debug name, e.g. `"H264"`, `"AAC"`), or
    /// `"unknown"`.
    pub codec: String,
    /// Media timescale (units per second) from `mdhd`; 0 when absent.
    pub timescale: u64,
    /// Track duration from the `mdhd`/sample tables, when known.
    pub duration: Option<Duration>,
    /// First edit-list entry's `media_time`, in media timescale
    /// units. Presentation timestamps here are *not* shifted by it.
    pub media_time: Option<u64>,
    /// Coded width/height for video tracks (from the sample entry,
    /// falling back to `tkhd`); 0 for non-video tracks.
    pub width: u32,
    pub height: u32,
    pub sample_count: usize,
    /// Decoder setup record for the first sample description: `Some`
    /// with [`TrackCodecConfig::Avc`] / [`TrackCodecConfig::Aac`] when
    /// the track carries a usable H.264 / AAC config,
    /// [`TrackCodecConfig::Other`] for a known sample entry of another
    /// codec, and `None` when there is no sample description at all.
    pub codec_config: Option<TrackCodecConfig>,
}

/// One sample's location and timing within the buffered file.
///
/// `dts`/`cts` are in the track's media timescale units. `cts` is
/// signed because composition offsets (`ctts` version 1) may be
/// negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleInfo {
    pub offset: u64,
    pub size: u32,
    pub dts: u64,
    pub cts: i64,
    /// Sample duration in media timescale units (the `stts` delta).
    pub duration: u32,
    /// Whether decoding can start at this sample (`stss`; samples of
    /// a track without an `stss` box are all sync samples).
    pub is_sync: bool,
}

/// A sample borrowed from the demuxer's buffer.
#[derive(Clone, Copy, Debug)]
pub struct Sample<'a> {
    pub info: SampleInfo,
    pub data: &'a [u8],
}

/// Result of asking a track for its next sample, distinguishing "the
/// track ended" from "the sample's bytes have not been pushed yet".
///
/// Returned by [`Mp4Demuxer::next_sample_state`].
#[derive(Clone, Copy, Debug)]
pub enum NextSample<'a> {
    /// The next sample in decode order; the track cursor has advanced
    /// past it.
    Sample(Sample<'a>),
    /// The next sample's byte range is not fully buffered yet; the
    /// cursor does not move, so the same sample is returned once more
    /// bytes have been pushed.
    WaitingForData,
    /// Every sample of the track has been returned.
    End,
}

/// Whether `data` starts with an ISOBMFF `ftyp` box.
pub fn is_mp4(data: &[u8]) -> bool {
    data.len() >= 8 && &data[4..8] == b"ftyp"
}

fn read_be_u32(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn read_be_u64(data: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let bytes: [u8; 8] = data.get(offset..end)?.try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

/// Whether a 4-byte top-level box type consists of printable ASCII bytes
/// (ISOBMFF / QuickTime top-level fourccs are always printable ASCII).
fn is_plausible_box_type(kind: &[u8]) -> bool {
    kind.len() == 4
        && kind
            .iter()
            .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
}

/// Whether `data` contains a top-level box of the given type, by
/// walking box headers (so type bytes inside `mdat` never match).
/// Malformed sizes stop the walk; `mp4parse` reports those.
fn has_top_level_box(data: &[u8], kind: &[u8; 4]) -> bool {
    let mut offset = 0usize;
    while data.len().saturating_sub(offset) >= 8 {
        let Some(size32) = read_be_u32(data, offset) else {
            break;
        };
        if &data[offset + 4..offset + 8] == kind {
            return true;
        }
        let remaining = data.len() - offset;
        let (size, header) = match size32 {
            1 => match read_be_u64(data, offset + 8) {
                Some(size64) => (size64, 16u64),
                None => break,
            },
            0 => (remaining as u64, 8u64),
            size => (u64::from(size), 8u64),
        };
        if size < header || size > remaining as u64 {
            break;
        }
        let Ok(step) = usize::try_from(size) else {
            break;
        };
        let Some(next) = offset.checked_add(step) else {
            break;
        };
        offset = next;
    }
    false
}

/// Length of a leading `ftyp` box when it sits at offset 0 and ends at
/// or before `limit`; 0 when the buffer does not start with a complete
/// `ftyp` box.
fn leading_ftyp_len(data: &[u8], limit: usize) -> usize {
    if limit < 8 || data.len() < 8 || &data[4..8] != b"ftyp" {
        return 0;
    }
    let Some(size32) = read_be_u32(data, 0) else {
        return 0;
    };
    let (size, header) = match size32 {
        1 if limit >= 16 => match read_be_u64(data, 8) {
            Some(size64) => (size64, 16u64),
            None => return 0,
        },
        1 => return 0,
        size => (u64::from(size), 8u64),
    };
    if size >= header && size <= limit as u64 {
        usize::try_from(size).unwrap_or(0)
    } else {
        0
    }
}

/// Walk the top-level boxes of `data` looking for a `moov` box whose
/// complete payload is already buffered. Returns the `(start, end)`
/// byte offsets of the box (header included), or `Ok(None)` while the
/// `moov` has not arrived in full — including the case where the
/// buffer still ends inside an earlier box (e.g. `mdat`), because the
/// walk cannot know what lies past it yet.
///
/// Rejects obviously non-MP4 / corrupted top-level headers immediately
/// (non-printable box type, `size < header`, or size overflow) and
/// fragmented MP4 (`moof`) so streaming callers do not buffer megabytes
/// of non-MP4 or fragmented input before falling back.
///
/// A top-level box with size 0 means "until end of file": while
/// streaming (`allow_eof_zero_size == false`) nothing after it can be
/// located, whereas in [`Mp4Demuxer::finish`] (`allow_eof_zero_size == true`)
/// a trailing `moov` with size 0 is bounded by `data.len()`.
fn find_complete_moov(data: &[u8], allow_eof_zero_size: bool) -> Result<Option<(usize, usize)>> {
    let mut offset = 0usize;
    while data.len().saturating_sub(offset) >= 8 {
        let Some(size32) = read_be_u32(data, offset) else {
            return Ok(None);
        };
        let kind = &data[offset + 4..offset + 8];
        if !is_plausible_box_type(kind) {
            return Err(DemuxError::Malformed("invalid top-level box type"));
        }
        if kind == b"moof" {
            return Err(DemuxError::Unsupported("fragmented MP4 (moof present)"));
        }
        let (size, header) = match size32 {
            1 => {
                let Some(size64) = read_be_u64(data, offset + 8) else {
                    return Ok(None);
                };
                (size64, 16u64)
            },
            0 => {
                if allow_eof_zero_size && kind == b"moov" {
                    return Ok(Some((offset, data.len())));
                }
                // "Extends to end of file": no later top-level box can be
                // located by walking headers.
                return Ok(None);
            },
            size => (u64::from(size), 8u64),
        };
        if size < header {
            return Err(DemuxError::Malformed("invalid top-level box size"));
        }
        let end = (offset as u64)
            .checked_add(size)
            .ok_or(DemuxError::Malformed("top-level box size overflows"))?;
        if end > data.len() as u64 {
            // This box (possibly the `moov` itself) is not buffered in
            // full yet; wait for more bytes.
            return Ok(None);
        }
        let end = usize::try_from(end)
            .map_err(|_| DemuxError::Malformed("top-level box size overflows"))?;
        if kind == b"moov" {
            return Ok(Some((offset, end)));
        }
        offset = end;
    }
    Ok(None)
}

/// Parse `moov` (plus the leading `ftyp`, when present) out of `data`.
///
/// Only those box bytes are fed to `mp4parse`, never an `mdat` payload
/// that happens to sit before `moov`: chunk offsets in `stco`/`co64`
/// are absolute file offsets, so the sample tables come out identical
/// whether or not the media data is in the reader.
fn parse_moov_prefix(
    data: &[u8],
    moov_start: usize,
    moov_end: usize,
) -> Result<mp4parse::MediaContext> {
    let ftyp_len = leading_ftyp_len(data, moov_start);
    let moov_len = moov_end.saturating_sub(moov_start);
    let mut prefix = Vec::with_capacity(ftyp_len.saturating_add(moov_len));
    prefix.extend_from_slice(&data[..ftyp_len]);
    prefix.extend_from_slice(&data[moov_start..moov_end]);
    // ISO 14496-12 §4.2 allows a final top-level box to declare size 0
    // ("extends to end of file"), which `mp4parse::read_mp4` does not
    // accept directly. When `finish()` supplies the known EOF extent,
    // materialize the exact box size in the temporary parse buffer.
    if moov_len >= 8 && read_be_u32(&prefix, ftyp_len) == Some(0) {
        if let Ok(len32) = u32::try_from(moov_len) {
            prefix[ftyp_len..ftyp_len + 4].copy_from_slice(&len32.to_be_bytes());
        }
    }
    let mut cursor = Cursor::new(prefix.as_slice());
    mp4parse::read_mp4(&mut cursor).map_err(|e| DemuxError::Parse(format!("{e:?}")))
}

/// Turn a parsed `MediaContext` into the tracked tables, rejecting what
/// this demuxer does not support. `buffered` is how many bytes of the
/// file the caller has handed us so far; it caps how many samples the
/// tables may expand to (see [`sample_budget`]).
fn build_parsed(
    context: mp4parse::MediaContext,
    buffered: usize,
    moov_end: usize,
) -> Result<Parsed> {
    if context.mvex.is_some() {
        return Err(DemuxError::Unsupported("fragmented MP4 (mvex present)"));
    }
    if !context.psshs.is_empty() {
        return Err(DemuxError::Unsupported("encrypted content (pssh present)"));
    }
    if context.tracks.is_empty() {
        return Err(DemuxError::Malformed("no tracks found"));
    }
    let mut budget = sample_budget(buffered);
    let mut infos = Vec::with_capacity(context.tracks.len());
    let mut samples = Vec::with_capacity(context.tracks.len());
    let mut sync_lookups = Vec::with_capacity(context.tracks.len());
    let mut total_samples: usize = 0;
    for (index, track) in context.tracks.iter().enumerate() {
        let track_samples = build_samples(track, budget)?;
        budget = budget.saturating_sub(track_samples.len());
        total_samples += track_samples.len();
        sync_lookups.push(build_sync_lookup(&track_samples, track.stss.is_some()));
        infos.push(build_track_info(index, track, track_samples.len()));
        samples.push(track_samples);
    }
    if total_samples == 0 {
        return Err(DemuxError::Unsupported(
            "no samples in any track (fragmented or empty file)",
        ));
    }
    let cursors = vec![0; infos.len()];
    Ok(Parsed {
        context: Some(context),
        infos,
        samples,
        sync_lookups,
        cursors,
        moov_end,
    })
}

enum SyncLookup {
    /// Every sample in the track is a sync sample (`stss` absent) and `cts`
    /// is monotonically non-decreasing (`O(log N)` binary search, 0 extra RAM).
    AllMonotonic,
    /// Sorted 0-based indices of sync samples whose `cts` values are
    /// monotonically non-decreasing (`O(log K)` binary search).
    IndicesMonotonic(Vec<u32>),
    /// Fallback for tracks whose sync samples have non-monotonic `cts`
    /// (`ctts` reordering across sync samples): sorted `(cts, prefix_max_idx)`
    /// preserving exact greatest-index `is_sync && cts <= target` semantics in
    /// `O(log K)`.
    ByCtsMaxIndex {
        first_sync: u32,
        cts_to_max_idx: Vec<(i64, u32)>,
    },
}

fn build_sync_lookup(samples: &[SampleInfo], has_sync_box: bool) -> Option<SyncLookup> {
    if samples.is_empty() {
        return None;
    }
    if !has_sync_box {
        if samples.windows(2).all(|w| w[0].cts <= w[1].cts) {
            return Some(SyncLookup::AllMonotonic);
        }
        let mut pairs: Vec<(i64, u32)> = samples
            .iter()
            .enumerate()
            .map(|(idx, s)| (s.cts, idx as u32))
            .collect();
        pairs.sort_unstable_by_key(|&(cts, idx)| (cts, idx));
        let mut max_idx = 0u32;
        for entry in &mut pairs {
            max_idx = max_idx.max(entry.1);
            entry.1 = max_idx;
        }
        return Some(SyncLookup::ByCtsMaxIndex {
            first_sync: 0,
            cts_to_max_idx: pairs,
        });
    }

    let sync_indices: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| s.is_sync.then_some(idx as u32))
        .collect();
    let first_sync = *sync_indices.first()?;
    if sync_indices
        .windows(2)
        .all(|w| samples[w[0] as usize].cts <= samples[w[1] as usize].cts)
    {
        return Some(SyncLookup::IndicesMonotonic(sync_indices));
    }

    let mut pairs: Vec<(i64, u32)> = sync_indices
        .into_iter()
        .map(|idx| (samples[idx as usize].cts, idx))
        .collect();
    pairs.sort_unstable_by_key(|&(cts, idx)| (cts, idx));
    let mut max_idx = 0u32;
    for entry in &mut pairs {
        max_idx = max_idx.max(entry.1);
        entry.1 = max_idx;
    }
    Some(SyncLookup::ByCtsMaxIndex {
        first_sync,
        cts_to_max_idx: pairs,
    })
}

struct Parsed {
    context: Option<mp4parse::MediaContext>,
    infos: Vec<TrackInfo>,
    samples: Vec<Vec<SampleInfo>>,
    sync_lookups: Vec<Option<SyncLookup>>,
    cursors: Vec<usize>,
    moov_end: usize,
}

/// An accumulating MP4 demuxer: push bytes as they arrive (the shape
/// of `servo_media_player::Player::push_data`), then pull samples.
///
/// For "faststart" files (`moov` before `mdat`) the `moov` is parsed as
/// soon as its bytes are buffered — [`is_ready`] becomes true and the
/// track tables are usable — and feeding more chunks lets
/// [`next_sample_state`] return samples as their byte ranges arrive.
/// For files with `moov` at the end, call [`finish`] once the whole
/// file has been pushed.
///
/// [`is_ready`]: Mp4Demuxer::is_ready
/// [`next_sample_state`]: Mp4Demuxer::next_sample_state
/// [`finish`]: Mp4Demuxer::finish
#[derive(Default)]
pub struct Mp4Demuxer {
    buffer: Vec<u8>,
    parsed: Option<Parsed>,
}

impl Mp4Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct an `Mp4Demuxer` taking ownership of an already-buffered byte
    /// vector without copying (`try_parse` / `finish` parses in place).
    pub fn from_buffer(buffer: Vec<u8>) -> Self {
        Self {
            buffer,
            parsed: None,
        }
    }

    /// Demux a complete in-memory file in one shot.
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let mut demuxer = Self::from_buffer(data.to_vec());
        demuxer.finish()?;
        Ok(demuxer)
    }

    /// Append the next chunk of the file.
    ///
    /// Parsing is attempted whenever the `moov` box might now be
    /// complete, so a faststart file becomes ready without an explicit
    /// call. Errors are not lost: they are surfaced again by the next
    /// [`try_parse`] or [`finish`] call (`push` has no error channel).
    /// A parse that already succeeded is kept — pushing more bytes
    /// after [`is_ready`] only grows the buffer.
    ///
    /// [`try_parse`]: Mp4Demuxer::try_parse
    /// [`is_ready`]: Mp4Demuxer::is_ready
    pub fn push(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
        if self.parsed.is_none() {
            let _ = self.try_parse();
        }
    }

    /// Append bytes without triggering an eager `try_parse` pass (useful when
    /// the caller immediately calls [`Self::try_parse`] or [`Self::finish`]).
    pub fn append_bytes(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// Borrow the raw bytes buffered so far.
    #[inline]
    pub fn buffered_bytes(&self) -> &[u8] {
        &self.buffer
    }

    /// Consume the demuxer and return its underlying raw byte buffer without
    /// copying (e.g. for zero-copy handoff to an fMP4 or audio demuxer).
    #[inline]
    pub fn into_buffer(self) -> Vec<u8> {
        self.buffer
    }

    /// Drop the retained `mp4parse::MediaContext` once codec setup has been
    /// extracted, freeing duplicate raw `stbl` vectors while keeping expanded
    /// [`TrackInfo`] and [`SampleInfo`] tables intact.
    pub fn drop_context(&mut self) {
        if let Some(parsed) = self.parsed.as_mut() {
            parsed.context = None;
        }
    }

    /// Release unused `Vec` doubling capacity on the raw byte buffer (e.g. at
    /// end-of-stream).
    pub fn shrink_buffer_to_fit(&mut self) {
        self.buffer.shrink_to_fit();
    }

    /// Approximate heap bytes owned by this demuxer (raw buffer capacity plus
    /// expanded sample & sync-index tables), for `MallocSizeOf` accounting.
    pub fn heap_size_bytes(&self) -> usize {
        let mut total = self.buffer.capacity();
        if let Some(parsed) = self.parsed.as_ref() {
            total = total.saturating_add(
                parsed
                    .infos
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TrackInfo>()),
            );
            for track_samples in &parsed.samples {
                total = total.saturating_add(
                    track_samples
                        .capacity()
                        .saturating_mul(std::mem::size_of::<SampleInfo>()),
                );
            }
            for lookup in &parsed.sync_lookups {
                match lookup {
                    Some(SyncLookup::IndicesMonotonic(v)) => {
                        total = total
                            .saturating_add(v.capacity().saturating_mul(std::mem::size_of::<u32>()))
                    },
                    Some(SyncLookup::ByCtsMaxIndex { cts_to_max_idx, .. }) => {
                        total = total.saturating_add(
                            cts_to_max_idx
                                .capacity()
                                .saturating_mul(std::mem::size_of::<(i64, u32)>()),
                        )
                    },
                    Some(SyncLookup::AllMonotonic) | None => {},
                }
            }
        }
        total
    }

    /// How many bytes have been pushed so far.
    #[inline]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Whether the `moov` box has been parsed: [`tracks`],
    /// [`metadata`], [`context`] and the sample accessors are usable.
    ///
    /// [`tracks`]: Mp4Demuxer::tracks
    /// [`metadata`]: Mp4Demuxer::metadata
    /// [`context`]: Mp4Demuxer::context
    #[inline]
    pub fn is_ready(&self) -> bool {
        self.parsed.is_some()
    }

    /// Try to parse the `moov` box out of the bytes pushed so far.
    ///
    /// * `Ok(true)` — the top-level `moov` box is complete and its
    ///   track tables have been parsed (incremental "faststart"
    ///   parsing: the `mdat` does not need to have arrived). Calling
    ///   this again while ready is a cheap no-op returning `Ok(true)`.
    /// * `Ok(false)` — more bytes are still needed to complete the
    ///   `moov` box (nothing is committed; call again after `push`).
    /// * `Err(_)` — a real parse/malformed/unsupported error, including
    ///   sample tables claiming more samples than the buffered bytes
    ///   allow (see [`sample_budget`]).
    pub fn try_parse(&mut self) -> Result<bool> {
        if let Some(parsed) = self.parsed.as_ref() {
            if parsed.moov_end <= self.buffer.len()
                && has_top_level_box(&self.buffer[parsed.moov_end..], b"moof")
            {
                self.parsed = None;
                return Err(DemuxError::Unsupported("fragmented MP4 (moof present)"));
            }
            return Ok(true);
        }
        // `find_complete_moov` already walks every top-level box from offset 0
        // and rejects `moof` before `moov`; only scan `moov_end..` if `moov`
        // was found so incomplete chunks are walked once instead of twice.
        let Some((moov_start, moov_end)) = find_complete_moov(&self.buffer, false)? else {
            return Ok(false);
        };
        if has_top_level_box(&self.buffer[moov_end..], b"moof") {
            return Err(DemuxError::Unsupported("fragmented MP4 (moof present)"));
        }
        let context = parse_moov_prefix(&self.buffer, moov_start, moov_end)?;
        self.parsed = Some(build_parsed(context, self.buffer.len(), moov_end)?);
        Ok(true)
    }

    /// Parse everything pushed so far. For "faststart" files this is
    /// equivalent to [`try_parse`]; for files with `moov` at the end
    /// the whole file must have been pushed first (as before).
    /// Fragmented input (`moof` or `mvex` present) is rejected as
    /// unsupported.
    ///
    /// [`try_parse`]: Mp4Demuxer::try_parse
    pub fn finish(&mut self) -> Result<()> {
        if self.try_parse()? {
            self.buffer.shrink_to_fit();
            return Ok(());
        }
        // A final `moov` box with size 0 ("extends to end of file") can now
        // be bounded because the entire file is buffered.
        if let Some((moov_start, moov_end)) = find_complete_moov(&self.buffer, true)? {
            if has_top_level_box(&self.buffer[moov_end..], b"moof") {
                return Err(DemuxError::Unsupported("fragmented MP4 (moof present)"));
            }
            let context = parse_moov_prefix(&self.buffer, moov_start, moov_end)?;
            self.parsed = Some(build_parsed(context, self.buffer.len(), moov_end)?);
            self.buffer.shrink_to_fit();
            return Ok(());
        }
        if has_top_level_box(&self.buffer, b"moof") {
            self.parsed = None;
            return Err(DemuxError::Unsupported("fragmented MP4 (moof present)"));
        }
        // The top-level walk did not find a complete `moov` (truncated
        // input, or a box layout the walker cannot follow). Feed the
        // whole buffer to mp4parse as before so it can report what is
        // actually missing.
        let mut cursor = Cursor::new(self.buffer.as_slice());
        let context =
            mp4parse::read_mp4(&mut cursor).map_err(|e| DemuxError::Parse(format!("{e:?}")))?;
        self.parsed = Some(build_parsed(context, self.buffer.len(), self.buffer.len())?);
        self.buffer.shrink_to_fit();
        Ok(())
    }

    /// The raw `mp4parse` result, for consumers that need anything
    /// beyond [`TrackInfo`]; available once [`is_ready`] is true (unless
    /// explicitly released via [`drop_context`]).
    ///
    /// [`is_ready`]: Mp4Demuxer::is_ready
    /// [`drop_context`]: Mp4Demuxer::drop_context
    pub fn context(&self) -> Option<&mp4parse::MediaContext> {
        self.parsed
            .as_ref()
            .and_then(|parsed| parsed.context.as_ref())
    }

    pub fn tracks(&self) -> Result<&[TrackInfo]> {
        Ok(&self.parsed()?.infos)
    }

    /// The whole-file metadata in the player's shape, ready to be
    /// surfaced as `PlayerEvent::MetadataUpdated` by a future backend.
    pub fn metadata(&self) -> Result<Metadata> {
        let infos = self.tracks()?;
        let (mut width, mut height) = (0, 0);
        let mut duration: Option<Duration> = None;
        let mut video_tracks = Vec::new();
        let mut audio_tracks = Vec::new();
        for info in infos {
            if let Some(candidate) = info.duration {
                duration = Some(match duration {
                    Some(current) => current.max(candidate),
                    None => candidate,
                });
            }
            match info.kind {
                TrackKind::Video => {
                    if width == 0 {
                        width = info.width;
                        height = info.height;
                    }
                    video_tracks.push(info.codec.clone());
                },
                TrackKind::Audio => audio_tracks.push(info.codec.clone()),
                TrackKind::Other => {},
            }
        }
        Ok(Metadata {
            duration,
            width,
            height,
            format: "mp4".to_owned(),
            is_seekable: true,
            video_tracks,
            audio_tracks,
            is_live: false,
            title: None,
        })
    }

    fn parsed(&self) -> Result<&Parsed> {
        self.parsed.as_ref().ok_or(DemuxError::NotParsed)
    }

    fn sample_data(&self, info: SampleInfo) -> Result<Sample<'_>> {
        let start = usize::try_from(info.offset)
            .map_err(|_| DemuxError::Malformed("sample offset does not fit in memory"))?;
        let size = usize::try_from(info.size)
            .map_err(|_| DemuxError::Malformed("sample size does not fit in memory"))?;
        let end = start
            .checked_add(size)
            .ok_or(DemuxError::Malformed("sample range overflows"))?;
        let data = self.buffer.get(start..end).ok_or(DemuxError::Malformed(
            "sample lies outside the buffered data",
        ))?;
        Ok(Sample { info, data })
    }

    /// The `index`-th sample of a track, without moving its cursor.
    ///
    /// Unlike [`next_sample_state`], this does not wait for more data:
    /// a sample whose bytes have not been pushed yet is
    /// [`DemuxError::Malformed`] ("sample lies outside the buffered
    /// data"), exactly as before incremental parsing existed.
    ///
    /// [`next_sample_state`]: Mp4Demuxer::next_sample_state
    pub fn sample_at(&self, track: usize, index: usize) -> Result<Option<Sample<'_>>> {
        let parsed = self.parsed()?;
        let samples = parsed
            .samples
            .get(track)
            .ok_or(DemuxError::InvalidTrack(track))?;
        match samples.get(index) {
            Some(info) => Ok(Some(self.sample_data(*info)?)),
            None => Ok(None),
        }
    }

    /// The next sample of a track in decode order, reporting whether
    /// its bytes have arrived yet:
    ///
    /// * [`NextSample::Sample`] — the sample is buffered; the track
    ///   cursor has advanced past it.
    /// * [`NextSample::WaitingForData`] — the sample's byte range
    ///   (`offset + size`) is not fully buffered yet; the cursor does
    ///   not move, so calling this again after more `push`es returns
    ///   the same sample.
    /// * [`NextSample::End`] — the track has no more samples.
    pub fn next_sample_state(&mut self, track: usize) -> Result<NextSample<'_>> {
        let buffered_len = self.buffer.len() as u64;
        let info = {
            let parsed = self.parsed.as_mut().ok_or(DemuxError::NotParsed)?;
            let cursor = parsed
                .cursors
                .get_mut(track)
                .ok_or(DemuxError::InvalidTrack(track))?;
            let samples = &parsed.samples[track];
            match samples.get(*cursor) {
                Some(info) => {
                    let end = info
                        .offset
                        .checked_add(u64::from(info.size))
                        .ok_or(DemuxError::Malformed("sample range overflows"))?;
                    if end > buffered_len {
                        return Ok(NextSample::WaitingForData);
                    }
                    *cursor += 1;
                    *info
                },
                None => return Ok(NextSample::End),
            }
        };
        Ok(NextSample::Sample(self.sample_data(info)?))
    }

    /// The next sample of a track in decode order, advancing its
    /// cursor. `Ok(None)` means the track is exhausted *or* the next
    /// sample's bytes have not been pushed yet — use
    /// [`next_sample_state`] when the difference matters.
    ///
    /// [`next_sample_state`]: Mp4Demuxer::next_sample_state
    pub fn next_sample(&mut self, track: usize) -> Result<Option<Sample<'_>>> {
        match self.next_sample_state(track)? {
            NextSample::Sample(sample) => Ok(Some(sample)),
            NextSample::WaitingForData | NextSample::End => Ok(None),
        }
    }

    /// Reset a track's [`next_sample`] cursor to `index` (clamped to
    /// the track's sample count).
    ///
    /// [`next_sample`]: Mp4Demuxer::next_sample
    pub fn seek_to_sample(&mut self, track: usize, index: usize) -> Result<()> {
        let parsed = self.parsed.as_mut().ok_or(DemuxError::NotParsed)?;
        let count = parsed
            .samples
            .get(track)
            .ok_or(DemuxError::InvalidTrack(track))?
            .len();
        parsed.cursors[track] = index.min(count);
        Ok(())
    }

    /// Index of the sync sample at or before `time` — where a seek to
    /// `time` should start decoding. Before the first presentation
    /// timestamp this is the first sync sample; a track with no
    /// samples yields `None`.
    pub fn sample_index_at_time(&self, track: usize, time: Duration) -> Result<Option<usize>> {
        let parsed = self.parsed()?;
        let info = parsed
            .infos
            .get(track)
            .ok_or(DemuxError::InvalidTrack(track))?;
        let samples = &parsed.samples[track];
        if samples.is_empty() || info.timescale == 0 {
            return Ok(None);
        }
        // Target in media timescale units, split into whole seconds and
        // sub-second nanoseconds so `(Duration::MAX, u64::MAX)` cannot
        // overflow `u128`, and saturating into `i64::MAX` so seeks past the
        // end land on the last sync sample instead of wrapping negative.
        let timescale = u128::from(info.timescale);
        let secs_units = u128::from(time.as_secs()).checked_mul(timescale);
        let subsec_units = u128::from(time.subsec_nanos()) * timescale / 1_000_000_000;
        let target = secs_units
            .and_then(|units| units.checked_add(subsec_units))
            .and_then(|units| i64::try_from(units).ok())
            .unwrap_or(i64::MAX);
        let candidate = match &parsed.sync_lookups[track] {
            None => None,
            Some(SyncLookup::AllMonotonic) => {
                let pos = samples.partition_point(|s| s.cts <= target);
                Some(if pos == 0 { 0 } else { pos - 1 })
            },
            Some(SyncLookup::IndicesMonotonic(indices)) => {
                let pos = indices.partition_point(|&idx| samples[idx as usize].cts <= target);
                Some(if pos == 0 {
                    indices[0] as usize
                } else {
                    indices[pos - 1] as usize
                })
            },
            Some(SyncLookup::ByCtsMaxIndex {
                first_sync,
                cts_to_max_idx,
            }) => {
                let pos = cts_to_max_idx.partition_point(|&(cts, _)| cts <= target);
                Some(if pos == 0 {
                    *first_sync as usize
                } else {
                    cts_to_max_idx[pos - 1].1 as usize
                })
            },
        };
        Ok(candidate)
    }
}

fn scaled_duration(units: u64, timescale: u64) -> Option<Duration> {
    if timescale == 0 {
        return None;
    }
    let nanos = u128::from(units) * 1_000_000_000 / u128::from(timescale);
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

fn build_track_info(index: usize, track: &mp4parse::Track, sample_count: usize) -> TrackInfo {
    let kind = match track.track_type {
        mp4parse::TrackType::Audio => TrackKind::Audio,
        mp4parse::TrackType::Video | mp4parse::TrackType::AuxiliaryVideo => TrackKind::Video,
        _ => TrackKind::Other,
    };
    let timescale = track.timescale.map(|scale| scale.0).unwrap_or(0);
    let duration = track
        .duration
        // `mp4parse` only maps the all-ones "unknown" `mdhd` duration to
        // `None`; a literal `mdhd` duration of 0 (common in files whose
        // muxer left it unset) would otherwise win over the `stts`
        // fallback and report a zero-length track.
        .filter(|duration| duration.0 != 0)
        .and_then(|duration| scaled_duration(duration.0, timescale))
        .or_else(|| {
            track.stts.as_ref().and_then(|stts| {
                let units = stts.samples.iter().try_fold(0u64, |sum, sample| {
                    sum.checked_add(u64::from(sample.sample_count) * u64::from(sample.sample_delta))
                })?;
                scaled_duration(units, timescale)
            })
        });
    let (mut codec, mut width, mut height) = ("unknown".to_owned(), 0, 0);
    let description = track
        .stsd
        .as_ref()
        .and_then(|stsd| stsd.descriptions.iter().next());
    match description {
        Some(mp4parse::SampleEntry::Audio(audio)) => {
            codec = format!("{:?}", audio.codec_type);
        },
        Some(mp4parse::SampleEntry::Video(video)) => {
            codec = format!("{:?}", video.codec_type);
            width = u32::from(video.width);
            height = u32::from(video.height);
        },
        Some(mp4parse::SampleEntry::Unknown) | None => {},
    }
    if width == 0 || height == 0 {
        if let Some(tkhd) = &track.tkhd {
            // mp4parse surfaces `tkhd` dimensions as raw 16.16 fixed
            // point; the sample entry above is preferred when present.
            if width == 0 {
                width = tkhd.width >> 16;
            }
            if height == 0 {
                height = tkhd.height >> 16;
            }
        }
    }
    let codec_config = match description {
        Some(mp4parse::SampleEntry::Audio(audio)) => Some(audio_codec_config(audio)),
        Some(mp4parse::SampleEntry::Video(video)) => Some(video_codec_config(video, width, height)),
        Some(mp4parse::SampleEntry::Unknown) | None => None,
    };
    TrackInfo {
        index,
        track_id: track.track_id,
        kind,
        codec,
        timescale,
        duration,
        media_time: track.media_time.map(|time| time.0),
        width,
        height,
        sample_count,
        codec_config,
    }
}

/// Decoder configuration for a video sample entry.
///
/// For AVC (H.264; sample entry `avc1`/`avc3`) the `avcC` payload that
/// `mp4parse` exposes as `VideoCodecSpecific::AVCConfig` is already the
/// complete `AVCDecoderConfigurationRecord`: version, profile,
/// compatibility, level, `lengthSizeMinusOne`, length-prefixed SPS
/// list and length-prefixed PPS list — exactly what
/// `CMVideoFormatDescriptionCreateFromH264ParameterSets` consumes
/// once the SPS/PPS are split out in order. It is passed through
/// verbatim (it starts with `0x01`). Every other video codec, or an
/// H.264 entry without an `avcC`, maps to `Other`.
fn video_codec_config(
    video: &mp4parse::VideoSampleEntry,
    width: u32,
    height: u32,
) -> TrackCodecConfig {
    if video.codec_type != mp4parse::CodecType::H264 {
        return TrackCodecConfig::Other;
    }
    match &video.codec_specific {
        mp4parse::VideoCodecSpecific::AVCConfig(avcc) if !avcc.is_empty() => {
            TrackCodecConfig::Avc {
                avcc: avcc.iter().copied().collect(),
                width,
                height,
            }
        },
        _ => TrackCodecConfig::Other,
    }
}

/// Decoder configuration for an audio sample entry.
///
/// For AAC (`mp4a` with an `esds`) the `AudioSpecificConfig` bytes are
/// the `DecoderSpecificInfo` payload `mp4parse` stores in
/// `ES_Descriptor::decoder_specific_data`. Sample rate and channel
/// count come from the same descriptor — authoritative over the
/// `mp4a` sample entry header, which muxers sometimes fill in
/// inconsistently — falling back to the sample entry when the
/// descriptor omits them. (`mp4parse` maps the ASC frequency index
/// through its standard-rate table, so standard rates are exact.)
/// Every other audio codec, or AAC without a usable `esds`, maps to
/// `Other`.
fn audio_codec_config(audio: &mp4parse::AudioSampleEntry) -> TrackCodecConfig {
    if audio.codec_type != mp4parse::CodecType::AAC {
        return TrackCodecConfig::Other;
    }
    let mp4parse::AudioCodecSpecific::ES_Descriptor(esds) = &audio.codec_specific else {
        return TrackCodecConfig::Other;
    };
    if esds.decoder_specific_data.is_empty() {
        return TrackCodecConfig::Other;
    }
    let sample_rate = esds.audio_sample_rate.unwrap_or_else(|| {
        if audio.samplerate.is_finite() && audio.samplerate > 0.0 {
            audio.samplerate.round().min(f64::from(u32::MAX)) as u32
        } else {
            0
        }
    });
    let channels = esds
        .audio_channel_count
        .unwrap_or_else(|| audio.channelcount.min(u32::from(u16::MAX)) as u16);
    TrackCodecConfig::Aac {
        decoder_specific_config: esds.decoder_specific_data.iter().copied().collect(),
        sample_rate,
        channels,
    }
}

/// Verify that the `stsc`/`stco` tables describe at least the first
/// `total` samples, without expanding anything. `runs` are the
/// `(first_chunk, samples_per_chunk)` pairs in file order and
/// `chunk_count` is the number of `stco`/`co64` entries.
fn validate_chunk_tables(runs: &[(u32, u32)], chunk_count: usize, total: u64) -> Result<()> {
    if runs.first().is_some_and(|run| run.0 != 1) {
        return Err(DemuxError::Malformed(
            "first sample-to-chunk run does not start at chunk 1",
        ));
    }
    for (run_index, &(first_chunk, _)) in runs.iter().enumerate() {
        if run_index > 0 && first_chunk <= runs[run_index - 1].0 {
            return Err(DemuxError::Malformed(
                "sample-to-chunk runs are not increasing",
            ));
        }
        if first_chunk == 0 {
            return Err(DemuxError::Malformed(
                "sample-to-chunk run starts at chunk 0",
            ));
        }
    }
    let chunk_count = chunk_count as u64;
    let end_sentinel = chunk_count.saturating_add(1);
    let mut covered: u64 = 0;
    for (run_index, &(first_chunk, per_chunk)) in runs.iter().enumerate() {
        if covered >= total {
            break;
        }
        let next_first = runs
            .get(run_index + 1)
            .map(|run| u64::from(run.0))
            .unwrap_or(end_sentinel);
        let first_chunk = u64::from(first_chunk);
        let per_chunk = u64::from(per_chunk);
        // A run whose chunk range is empty (it starts past `stco`, or
        // past the next run), or that packs zero samples per chunk,
        // contributes no samples.
        if next_first <= first_chunk || per_chunk == 0 {
            continue;
        }
        let chunks_in_run = next_first - first_chunk;
        let samples_in_run = chunks_in_run
            .checked_mul(per_chunk)
            .ok_or(DemuxError::Malformed(
                "sample-to-chunk runs cover too many samples",
            ))?;
        let needed = (total - covered).min(samples_in_run);
        let needed_chunks = needed.div_ceil(per_chunk);
        let last_chunk = first_chunk
            .checked_add(needed_chunks.saturating_sub(1))
            .ok_or(DemuxError::Malformed("chunk offset out of range"))?;
        if last_chunk > chunk_count {
            return Err(DemuxError::Malformed("chunk offset out of range"));
        }
        covered = covered.saturating_add(samples_in_run);
    }
    if covered < total {
        return Err(DemuxError::Malformed(
            "chunk tables do not cover every sample",
        ));
    }
    Ok(())
}

/// Expand a track's `stbl` tables into per-sample locations/times.
///
/// Tracks whose samples live outside `stbl` (fragmented files) or
/// that are missing a table are `Unsupported`, not empty: an empty
/// success would be indistinguishable from a legitimately empty
/// track, and the caller must fall back to another demuxer for the
/// file instead of treating it as fully demuxed.
///
/// `budget` is how many samples all tracks of this file may expand to
/// in total (derived from the bytes actually buffered, see
/// [`sample_budget`]). Every table is validated against the sample
/// count — and the sample count against the budget — *before* the
/// output vector is allocated, and the samples are produced in a single
/// pass without per-table intermediate vectors. A tiny hostile `moov`
/// therefore cannot turn a handful of bytes into hundreds of megabytes
/// of expansion.
fn build_samples(track: &mp4parse::Track, budget: usize) -> Result<Vec<SampleInfo>> {
    let (Some(stts), Some(stsc), Some(stsz), Some(stco)) =
        (&track.stts, &track.stsc, &track.stsz, &track.stco)
    else {
        return Err(DemuxError::Unsupported(
            "track has no sample tables (fragmented file?)",
        ));
    };

    // Sample count from the `stts` run counts, checked before anything
    // is allocated.
    let total: u64 = stts
        .samples
        .iter()
        .try_fold(0u64, |sum, run| {
            sum.checked_add(u64::from(run.sample_count))
        })
        .ok_or(DemuxError::Unsupported("track has too many samples"))?;
    if total > budget as u64 {
        return Err(DemuxError::Unsupported("track has too many samples"));
    }
    let total = total as usize;
    if total == 0 {
        return Ok(Vec::new());
    }

    // The size table must describe exactly `total` samples: a uniform
    // `sample_size` covers all of them, otherwise the per-sample table
    // must have one entry per sample. Validated before allocating.
    let uniform_size = stsz.sample_size;
    if uniform_size == 0 && stsz.sample_sizes.len() != total {
        return Err(DemuxError::Malformed(
            "sample size table does not match time-to-sample table",
        ));
    }

    // The chunk tables are copied once (their size is bounded by the
    // `moov` bytes mp4parse already parsed, never by an expanded
    // count) and validated to cover `total` samples before allocation.
    let chunk_offsets: Vec<u64> = stco.offsets.iter().copied().collect();
    let runs: Vec<(u32, u32)> = stsc
        .samples
        .iter()
        .map(|run| (run.first_chunk, run.samples_per_chunk))
        .collect();
    validate_chunk_tables(&runs, chunk_offsets.len(), total as u64)?;

    // Composition offsets, when present, must cover every sample too;
    // checked before allocating so a short or long `ctts` rejects
    // cheaply.
    if let Some(ctts) = &track.ctts {
        let ctts_total = ctts
            .samples
            .iter()
            .try_fold(0u64, |sum, run| {
                sum.checked_add(u64::from(run.sample_count))
            })
            .ok_or(DemuxError::Malformed(
                "composition offset table does not cover every sample",
            ))?;
        if ctts_total != total as u64 {
            return Err(DemuxError::Malformed(
                "composition offset table does not cover every sample",
            ));
        }
    }

    // Sync samples (`stss`, 1-based); absent box = all sync. Sort and dedup
    // defensively because `mp4parse` does not enforce ordering on `stss`.
    // Copying the box payload is bounded by the parsed `moov` bytes.
    let has_sync_box = track.stss.is_some();
    let mut sync_samples: Vec<u32> = track
        .stss
        .as_ref()
        .map(|stss| stss.samples.iter().copied().collect())
        .unwrap_or_default();
    sync_samples.sort_unstable();
    sync_samples.dedup();

    // Single forward pass: the only allocation proportional to `total`
    // is the result itself (40 bytes per `SampleInfo`).
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(total)
        .map_err(|_| DemuxError::Unsupported("out of memory for sample table"))?;

    let mut stts_runs = stts.samples.iter();
    let mut stts_remaining: u32 = 0;
    let mut stts_delta: u32 = 0;
    let mut dts: u64 = 0;

    let mut size_table = stsz.sample_sizes.iter().copied();

    let mut ctts_runs = track.ctts.as_ref().map(|ctts| ctts.samples.iter());
    let mut ctts_remaining: u32 = 0;
    let mut ctts_offset: i64 = 0;

    // Chunk walk state: `chunk_index` is the 1-based chunk whose samples
    // are being emitted and `next_offset` the byte offset of the next
    // sample within it (samples are stored back to back inside a chunk,
    // so each starts right after the previous one ends).
    let mut run_index = 0usize;
    let mut chunk_index = 0usize;
    let mut chunk_remaining: u32 = 0;
    let mut next_offset: u64 = 0;
    let chunk_count = chunk_offsets.len() as u64;

    let mut sync_pos = 0usize;

    for index in 0..total {
        // Decode timestamp and duration from the `stts` runs.
        while stts_remaining == 0 {
            let run = stts_runs.next().ok_or(DemuxError::Malformed(
                "time-to-sample table does not cover every sample",
            ))?;
            stts_remaining = run.sample_count;
            stts_delta = run.sample_delta;
        }
        stts_remaining -= 1;
        let sample_dts = dts;
        dts = dts
            .checked_add(u64::from(stts_delta))
            .ok_or(DemuxError::Malformed("decode timestamp overflows"))?;

        // Sample size: the uniform value or the next table entry.
        let size = if uniform_size != 0 {
            uniform_size
        } else {
            size_table.next().ok_or(DemuxError::Malformed(
                "sample size table does not match time-to-sample table",
            ))?
        };

        // Composition offset from the `ctts` runs, if present.
        let composition = match ctts_runs.as_mut() {
            None => 0i64,
            Some(runs) => {
                while ctts_remaining == 0 {
                    let run = runs.next().ok_or(DemuxError::Malformed(
                        "composition offset table does not cover every sample",
                    ))?;
                    ctts_remaining = run.sample_count;
                    ctts_offset = match run.time_offset {
                        mp4parse::TimeOffsetVersion::Version0(value) => i64::from(value),
                        mp4parse::TimeOffsetVersion::Version1(value) => i64::from(value),
                    };
                }
                ctts_remaining -= 1;
                ctts_offset
            },
        };

        // Byte offset by walking chunks (`stsc` runs over `stco`).
        while chunk_remaining == 0 {
            let Some(&(first_chunk, per_chunk)) = runs.get(run_index) else {
                return Err(DemuxError::Malformed(
                    "chunk tables do not cover every sample",
                ));
            };
            let next_first = runs
                .get(run_index + 1)
                .map(|run| u64::from(run.0))
                .unwrap_or(chunk_count.saturating_add(1));
            let next_chunk = chunk_index + 1;
            if next_first <= u64::from(first_chunk) || next_chunk as u64 >= next_first {
                run_index += 1;
                continue;
            }
            if per_chunk == 0 {
                let skip_to = next_first.saturating_sub(1).min(chunk_count) as usize;
                chunk_index = chunk_index.max(skip_to);
                run_index += 1;
                continue;
            }
            let offset = *chunk_offsets
                .get(next_chunk - 1)
                .ok_or(DemuxError::Malformed("chunk offset out of range"))?;
            chunk_index = next_chunk;
            chunk_remaining = per_chunk;
            next_offset = offset;
        }
        let offset = next_offset;
        next_offset = offset
            .checked_add(u64::from(size))
            .ok_or(DemuxError::Malformed("sample offset overflows"))?;
        chunk_remaining -= 1;

        // Sync flag: `stss` holds 1-based sample numbers in order.
        let is_sync = if has_sync_box {
            let one_based = index as u32 + 1;
            while sync_pos < sync_samples.len() && sync_samples[sync_pos] < one_based {
                sync_pos += 1;
            }
            sync_samples.get(sync_pos) == Some(&one_based)
        } else {
            true
        };

        let cts = i64::try_from(sample_dts)
            .ok()
            .and_then(|base| base.checked_add(composition))
            .ok_or(DemuxError::Malformed("composition timestamp overflows"))?;
        samples.push(SampleInfo {
            offset,
            size,
            dts: sample_dts,
            cts,
            duration: stts_delta,
            is_sync,
        });
    }

    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1231-byte progressive MP4, one audio (`mp4a`) track, `moov`
    // after `mdat`. Inspected by hand: mdhd timescale 44100,
    // stts = (1 x 1024) + (1 x 441), stsc = 2 samples in chunk 1,
    // stco = [44], stsz = [193, 203], elst media_time = 1024,
    // no stss/ctts. So: sample 0 at bytes 44..237 (dts 0),
    // sample 1 at bytes 237..440 (dts 1024), both sync, cts == dts.
    const FIXTURE: &[u8] =
        include_bytes!("../../../tests/wpt/tests/mimesniff/media/resources/mp4.mp4");

    #[test]
    fn sniffs_ftyp() {
        assert!(is_mp4(FIXTURE));
        assert!(!is_mp4(b"not an mp4 at all"));
        assert!(!is_mp4(b"fty"));
    }

    #[test]
    fn parses_tracks_and_samples() {
        let demuxer = Mp4Demuxer::from_bytes(FIXTURE).expect("fixture parses");
        let tracks = demuxer.tracks().expect("tracks available after finish");
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(track.kind, TrackKind::Audio);
        assert_eq!(track.track_id, Some(1));
        assert_eq!(track.timescale, 44_100);
        assert_eq!(track.sample_count, 2);
        assert_eq!(track.media_time, Some(1024));
        assert_ne!(track.codec, "unknown");
        assert!(track.duration.is_some());

        let first = demuxer
            .sample_at(0, 0)
            .expect("no error")
            .expect("sample 0");
        assert_eq!(first.info.offset, 44);
        assert_eq!(first.info.size, 193);
        assert_eq!(first.info.dts, 0);
        assert_eq!(first.info.cts, 0);
        assert_eq!(first.info.duration, 1024);
        assert!(first.info.is_sync);
        assert_eq!(first.data.len(), 193);
        assert_eq!(first.data, &FIXTURE[44..237]);

        let second = demuxer
            .sample_at(0, 1)
            .expect("no error")
            .expect("sample 1");
        assert_eq!(second.info.offset, 237);
        assert_eq!(second.info.size, 203);
        assert_eq!(second.info.dts, 1024);
        assert_eq!(second.info.cts, 1024);
        assert_eq!(second.data, &FIXTURE[237..440]);

        assert!(demuxer.sample_at(0, 2).expect("no error").is_none());
        assert!(matches!(
            demuxer.sample_at(1, 0),
            Err(DemuxError::InvalidTrack(1))
        ));
    }

    #[test]
    fn incremental_push_matches_one_shot() {
        let mut demuxer = Mp4Demuxer::new();
        // Accessors before finish report NotParsed, never panic.
        assert!(matches!(demuxer.tracks(), Err(DemuxError::NotParsed)));
        for chunk in FIXTURE.chunks(100) {
            demuxer.push(chunk);
        }
        assert_eq!(demuxer.buffered_len(), FIXTURE.len());
        demuxer.finish().expect("chunked input parses");
        assert_eq!(demuxer.tracks().map(<[TrackInfo]>::len), Ok(1));

        let mut seen = Vec::new();
        while let Some(sample) = demuxer.next_sample(0).expect("no error") {
            seen.push((sample.info.offset, sample.data.len()));
        }
        assert_eq!(seen, [(44, 193), (237, 203)]);
        // The cursor can be rewound for a second pass.
        demuxer.seek_to_sample(0, 0).expect("rewind");
        assert_eq!(
            demuxer
                .next_sample(0)
                .expect("no error")
                .map(|s| s.info.offset),
            Some(44)
        );
    }

    #[test]
    fn seek_index_at_time() {
        let demuxer = Mp4Demuxer::from_bytes(FIXTURE).expect("fixture parses");
        // Sample 1 presents at 1024/44100 s ~= 23.2 ms.
        assert_eq!(demuxer.sample_index_at_time(0, Duration::ZERO), Ok(Some(0)));
        assert_eq!(
            demuxer.sample_index_at_time(0, Duration::from_millis(10)),
            Ok(Some(0))
        );
        assert_eq!(
            demuxer.sample_index_at_time(0, Duration::from_millis(30)),
            Ok(Some(1))
        );
    }

    #[test]
    fn metadata_maps_to_player_shape() {
        let demuxer = Mp4Demuxer::from_bytes(FIXTURE).expect("fixture parses");
        let metadata = demuxer.metadata().expect("metadata available");
        assert_eq!(metadata.format, "mp4");
        assert!(metadata.is_seekable);
        assert!(!metadata.is_live);
        assert_eq!(metadata.audio_tracks.len(), 1);
        assert!(metadata.video_tracks.is_empty());
        assert_eq!((metadata.width, metadata.height), (0, 0));
        assert!(metadata.duration.is_some());
    }

    #[test]
    fn rejects_garbage_and_truncations_never_panic() {
        assert!(Mp4Demuxer::from_bytes(b"not an mp4 at all").is_err());
        assert!(Mp4Demuxer::from_bytes(b"").is_err());
        // Every truncation must at worst error. (`moov` ends at the
        // final byte of this fixture, so strict prefixes cannot
        // yield a usable track table either way.)
        for cut in [8, 36, 100, 440, 800, FIXTURE.len() - 1] {
            let _ = Mp4Demuxer::from_bytes(&FIXTURE[..cut]);
        }
    }

    #[test]
    fn fragmented_input_is_unsupported_not_empty_success() {
        // MSE-style fragmented file (moov + moof/mdat segments):
        // samples live outside `stbl`. This must be a clean error so
        // the caller keeps the stream on the GStreamer path — an Ok
        // with zero samples would look like a fully demuxed file.
        let fragmented = include_bytes!("../../../tests/wpt/tests/media-source/mp4/test.mp4");
        assert!(
            matches!(
                Mp4Demuxer::from_bytes(fragmented),
                Err(DemuxError::Unsupported("fragmented MP4 (moof present)"))
            ),
            "fragmented input must not demux as an empty success"
        );
    }

    fn find_box(haystack: &[u8], kind: &[u8; 4]) -> usize {
        haystack
            .windows(4)
            .position(|window| window == kind)
            .expect("fixture contains the box")
    }

    #[test]
    fn stsc_first_run_must_start_at_chunk_one() {
        let mut hostile = FIXTURE.to_vec();
        // stsc body: version/flags (4) + entry_count (4), then the
        // first entry starts with `first_chunk` (1-based per spec).
        let first_chunk_at = find_box(&hostile, b"stsc") + 4 + 4 + 4;
        hostile[first_chunk_at..first_chunk_at + 4].copy_from_slice(&5u32.to_be_bytes());
        assert!(matches!(
            Mp4Demuxer::from_bytes(&hostile),
            Err(DemuxError::Malformed(
                "first sample-to-chunk run does not start at chunk 1"
            )) | Err(DemuxError::Parse(_))
        ));
    }

    #[test]
    fn tkhd_dimensions_are_16_16_fixed_point() {
        let mut patched = FIXTURE.to_vec();
        let box_at = find_box(&patched, b"tkhd") - 4;
        // Width/height sit after the matrix; version 1 headers carry
        // 64-bit times/duration, shifting them by 12 bytes.
        let version = patched[box_at + 8];
        let width_at = box_at + if version == 1 { 96 } else { 84 };
        // A raw value of 320 is 0.0049 pixels in 16.16 fixed point,
        // not a 320-pixel track; only the shifted value is a size.
        patched[width_at..width_at + 4].copy_from_slice(&320u32.to_be_bytes());
        patched[width_at + 4..width_at + 8].copy_from_slice(&(240u32 << 16).to_be_bytes());
        let demuxer = Mp4Demuxer::from_bytes(&patched).expect("patched fixture parses");
        let track = &demuxer.tracks().expect("tracks")[0];
        assert_eq!(track.width, 0);
        assert_eq!(track.height, 240);
    }

    /// 31.6 KB progressive MP4 in "faststart" layout: `ftyp` 0..24,
    /// `moov` 24..2206, `mdat` 2206..31556, `free` 31556..31603.
    /// Track 0: video `avc1` (H.264 Constrained Baseline, 320x240, 120
    /// samples, first at 2214..2982 of 768 bytes). Track 1: audio
    /// `mp4a` (AAC-LC, 22050 Hz mono, 111 samples, first at
    /// 3130..3142, last at 31543..31556).
    const MOVIE_5: &[u8] = include_bytes!("../../../tests/wpt/tests/media/movie_5.mp4");

    /// The complete `AVCDecoderConfigurationRecord` (`avcC` payload) of
    /// `MOVIE_5`'s video track: version 1, Constrained Baseline (0x42),
    /// compatibility 0xc0, level 3.0 (0x1e), 4-byte NAL lengths (0xff),
    /// one 23-byte SPS and one 5-byte PPS, length-prefixed.
    const MOVIE_5_AVCC: [u8; 39] = [
        0x01, 0x42, 0xc0, 0x1e, 0xff, 0xe1, 0x00, 0x17, 0x67, 0x42, 0xc0, 0x1e, 0x9a, 0x72, 0x02,
        0x83, 0xf6, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x06, 0x11, 0xe2, 0xc5,
        0xc9, 0x01, 0x00, 0x05, 0x68, 0xce, 0x06, 0xcb, 0x20,
    ];

    /// 13.9 KB MP4 with `moov` at the end: `ftyp` 0..32, `free` 32..40,
    /// `mdat` 40..11465, `moov` 11465..13932.
    /// Track 0: video `avc1` (H.264 High, 320x240, 31 samples, first at
    /// 48..5523 of 5475 bytes). Track 1: audio `mp4a` (AAC-LC,
    /// 44100 Hz stereo, 45 samples).
    const TEST_1S: &[u8] = include_bytes!("../../../tests/wpt/tests/media/test-1s.mp4");

    #[test]
    fn faststart_moov_parses_as_soon_as_box_is_complete() {
        let mut demuxer = Mp4Demuxer::new();
        // 2048 bytes: still inside the `moov` box (24..2206).
        demuxer.push(&MOVIE_5[..1024]);
        assert!(!demuxer.is_ready());
        assert_eq!(demuxer.try_parse(), Ok(false));
        demuxer.push(&MOVIE_5[1024..2048]);
        assert!(!demuxer.is_ready());
        assert_eq!(demuxer.try_parse(), Ok(false));
        assert!(matches!(demuxer.tracks(), Err(DemuxError::NotParsed)));
        assert!(demuxer.metadata().is_err());
        assert!(demuxer.context().is_none());

        // The third 1024-byte chunk completes `moov` (ends at 2206)
        // while almost all of `mdat` (2206..31556) is still missing.
        demuxer.push(&MOVIE_5[2048..3072]);
        assert!(demuxer.is_ready());
        assert_eq!(demuxer.try_parse(), Ok(true));
        assert_eq!(demuxer.buffered_len(), 3072);

        let tracks = demuxer.tracks().expect("tracks after moov");
        assert_eq!(tracks.len(), 2);

        let video = &tracks[0];
        assert_eq!(video.kind, TrackKind::Video);
        assert_eq!(video.codec, "H264");
        assert_eq!((video.width, video.height), (320, 240));
        assert_eq!(video.sample_count, 120);
        match &video.codec_config {
            Some(TrackCodecConfig::Avc {
                avcc,
                width,
                height,
            }) => {
                assert_eq!(avcc.as_slice(), &MOVIE_5_AVCC[..]);
                assert_eq!(avcc[0], 0x01);
                assert_eq!((*width, *height), (320, 240));
            },
            other => panic!("video track should carry Avc config, got {other:?}"),
        }

        let audio = &tracks[1];
        assert_eq!(audio.kind, TrackKind::Audio);
        assert_eq!(audio.codec, "AAC");
        assert_eq!(audio.sample_count, 111);
        // 13 88 56 e5 00 = AAC-LC (AOT 2), frequency index 7
        // (22050 Hz), channel configuration 1 (mono). The mp4a sample
        // entry header says samplerate 22050 too, so this checks the
        // descriptor-derived values.
        assert_eq!(
            audio.codec_config,
            Some(TrackCodecConfig::Aac {
                decoder_specific_config: vec![0x13, 0x88, 0x56, 0xe5, 0x00],
                sample_rate: 22_050,
                channels: 1,
            })
        );

        let metadata = demuxer.metadata().expect("metadata after moov");
        assert_eq!((metadata.width, metadata.height), (320, 240));
        assert_eq!(metadata.video_tracks, vec!["H264".to_owned()]);
        assert_eq!(metadata.audio_tracks, vec!["AAC".to_owned()]);
        assert!(metadata.duration.is_some());

        let context = demuxer.context().expect("context after moov");
        assert_eq!(context.tracks.len(), 2);
    }

    #[test]
    fn moov_only_prefix_is_ready_but_samples_wait_for_mdat() {
        let mut demuxer = Mp4Demuxer::new();
        // Exactly through the end of `moov` (24 + 2182 = 2206): the
        // `mdat` box header is not even buffered yet.
        demuxer.push(&MOVIE_5[..2206]);
        assert!(demuxer.is_ready());
        assert_eq!(demuxer.buffered_len(), 2206);
        assert_eq!(demuxer.tracks().expect("tracks").len(), 2);

        for track in 0..2 {
            assert!(matches!(
                demuxer.next_sample_state(track),
                Ok(NextSample::WaitingForData)
            ));
            // The legacy accessor maps waiting to Ok(None) without
            // advancing the cursor.
            assert!(demuxer.next_sample(track).expect("no error").is_none());
        }
        // `sample_at` is unchanged: an unbuffered sample is an error.
        assert!(matches!(
            demuxer.sample_at(0, 0),
            Err(DemuxError::Malformed(
                "sample lies outside the buffered data"
            ))
        ));

        // Pushing more bytes keeps the existing parse (and cursors)
        // and unlocks the samples as their byte ranges arrive.
        demuxer.push(&MOVIE_5[2206..3000]);
        assert!(demuxer.is_ready());
        assert_eq!(demuxer.tracks().expect("tracks").len(), 2);
        match demuxer.next_sample_state(0).expect("no error") {
            NextSample::Sample(sample) => {
                assert_eq!(sample.info.offset, 2214);
                assert_eq!(sample.info.size, 768);
                assert_eq!(sample.data, &MOVIE_5[2214..2982]);
            },
            other => panic!("expected video sample, got {other:?}"),
        }
        // Audio sample 0 at 3130..3142 is still unbuffered at 3000.
        assert!(matches!(
            demuxer.next_sample_state(1),
            Ok(NextSample::WaitingForData)
        ));
    }

    #[test]
    fn next_sample_state_waits_for_mdat_and_streams_in_order() {
        let mut demuxer = Mp4Demuxer::new();
        // Through the end of `moov` (byte 2206) plus the first 866 bytes
        // of `mdat`: the buffer ends at 3072.
        demuxer.push(&MOVIE_5[..3072]);
        assert!(demuxer.is_ready());

        // Video sample 0 lives at 2214..2982 and is already buffered.
        let first_video_offset = match demuxer.next_sample_state(0).expect("no error") {
            NextSample::Sample(sample) => {
                assert_eq!(sample.info.offset, 2214);
                assert_eq!(sample.info.size, 768);
                assert_eq!(sample.data, &MOVIE_5[2214..2982]);
                sample.info.offset
            },
            other => panic!("expected video sample, got {other:?}"),
        };

        // Audio sample 0 lives at 3130..3142: past the buffered prefix.
        assert!(matches!(
            demuxer.next_sample_state(1),
            Ok(NextSample::WaitingForData)
        ));
        // Waiting never advances the cursor.
        assert!(matches!(
            demuxer.next_sample_state(1),
            Ok(NextSample::WaitingForData)
        ));
        assert!(demuxer.next_sample(1).expect("no error").is_none());

        // Push the rest in 4096-byte chunks.
        for chunk in MOVIE_5[3072..].chunks(4096) {
            demuxer.push(chunk);
        }
        let counts: Vec<usize> = demuxer
            .tracks()
            .expect("tracks")
            .iter()
            .map(|track| track.sample_count)
            .collect();
        assert_eq!(counts, vec![120, 111]);

        // The sample that was waiting is the first one returned now,
        // unchanged (same offset, cursor did not move).
        let first_audio_offset = match demuxer.next_sample_state(1).expect("no error") {
            NextSample::Sample(sample) => {
                assert_eq!(sample.info.offset, 3130);
                assert_eq!(sample.info.size, 12);
                assert_eq!(sample.data, &MOVIE_5[3130..3142]);
                sample.info.offset
            },
            other => panic!("expected audio sample, got {other:?}"),
        };

        // Drain both tracks: decode order, byte ranges matching the
        // file, never WaitingForData once the whole file is buffered.
        for (track, (count, first_offset)) in [
            (1usize, (counts[1], first_audio_offset)),
            (0, (counts[0], first_video_offset)),
        ] {
            let mut seen = 1usize;
            let mut last_offset = first_offset;
            loop {
                match demuxer.next_sample_state(track).expect("no error") {
                    NextSample::Sample(sample) => {
                        assert!(sample.info.offset > last_offset);
                        assert_eq!(sample.data.len(), sample.info.size as usize);
                        let start = sample.info.offset as usize;
                        assert_eq!(
                            sample.data,
                            &MOVIE_5[start..start + sample.info.size as usize]
                        );
                        last_offset = sample.info.offset;
                        seen += 1;
                    },
                    NextSample::End => break,
                    NextSample::WaitingForData => panic!("whole file is buffered"),
                }
            }
            assert_eq!(seen, count);
            // End is sticky.
            assert!(matches!(
                demuxer.next_sample_state(track),
                Ok(NextSample::End)
            ));
        }
    }

    #[test]
    fn moov_at_end_parses_with_finish_after_full_file() {
        let mut demuxer = Mp4Demuxer::new();
        let mut pushed = 0usize;
        // `moov` starts at 11465, after the whole `mdat`: while the
        // file is incomplete, try_parse keeps saying "need more bytes".
        while pushed + 4096 < TEST_1S.len() {
            let end = pushed + 4096;
            demuxer.push(&TEST_1S[pushed..end]);
            pushed = end;
            assert!(!demuxer.is_ready());
            assert_eq!(demuxer.try_parse(), Ok(false));
        }
        demuxer.push(&TEST_1S[pushed..]);
        assert_eq!(demuxer.buffered_len(), TEST_1S.len());
        demuxer
            .finish()
            .expect("full file with moov at the end parses");

        let tracks = demuxer.tracks().expect("tracks");
        assert_eq!(tracks.len(), 2);
        let video = &tracks[0];
        assert_eq!(video.kind, TrackKind::Video);
        assert_eq!(video.codec, "H264");
        assert_eq!((video.width, video.height), (320, 240));
        assert_eq!(video.sample_count, 31);
        match &video.codec_config {
            Some(TrackCodecConfig::Avc { avcc, .. }) => {
                assert_eq!(avcc.len(), 39);
                assert_eq!(avcc[0], 0x01);
                // H.264 High profile (0x64), level 1.3 (0x0d).
                assert_eq!(&avcc[..4], &[0x01u8, 0x64, 0x00, 0x0d]);
            },
            other => panic!("video track should carry Avc config, got {other:?}"),
        }
        let audio = &tracks[1];
        assert_eq!(audio.kind, TrackKind::Audio);
        assert_eq!(audio.codec, "AAC");
        assert_eq!(audio.sample_count, 45);
        // 12 10 56 e5 00 = AAC-LC, frequency index 4 (44100 Hz),
        // channel configuration 2 (stereo).
        assert_eq!(
            audio.codec_config,
            Some(TrackCodecConfig::Aac {
                decoder_specific_config: vec![0x12, 0x10, 0x56, 0xe5, 0x00],
                sample_rate: 44_100,
                channels: 2,
            })
        );

        // Every byte is buffered, so the video track streams straight
        // through from its 5475-byte keyframe at offset 48.
        let mut count = 0usize;
        loop {
            match demuxer.next_sample_state(0).expect("no error") {
                NextSample::Sample(sample) => {
                    if count == 0 {
                        assert_eq!(sample.info.offset, 48);
                        assert_eq!(sample.info.size, 5475);
                        assert!(sample.info.is_sync);
                        assert_eq!(sample.data, &TEST_1S[48..48 + 5475]);
                    }
                    count += 1;
                },
                NextSample::End => break,
                NextSample::WaitingForData => panic!("whole file is buffered"),
            }
        }
        assert_eq!(count, 31);
    }

    #[test]
    fn complete_faststart_file_streams_through_next_sample() {
        let mut demuxer = Mp4Demuxer::from_bytes(MOVIE_5).expect("movie_5 parses");
        assert!(demuxer.is_ready());
        assert_eq!(demuxer.try_parse(), Ok(true));

        // The pre-existing pull API still works over the same state.
        let counts: Vec<usize> = demuxer
            .tracks()
            .expect("tracks")
            .iter()
            .map(|track| track.sample_count)
            .collect();
        let mut total = 0usize;
        for (track, count) in counts.iter().enumerate() {
            for _ in 0..*count {
                let sample = demuxer
                    .next_sample(track)
                    .expect("no error")
                    .expect("sample available");
                assert_eq!(sample.data.len(), sample.info.size as usize);
                total += 1;
            }
            assert!(demuxer.next_sample(track).expect("no error").is_none());
        }
        assert_eq!(total, 120 + 111);
    }

    #[test]
    fn next_sample_state_reports_not_parsed_and_invalid_track() {
        let mut demuxer = Mp4Demuxer::new();
        assert!(!demuxer.is_ready());
        assert!(matches!(
            demuxer.next_sample_state(0),
            Err(DemuxError::NotParsed)
        ));
        assert!(matches!(demuxer.next_sample(0), Err(DemuxError::NotParsed)));
        demuxer.push(&MOVIE_5[..2206]);
        assert!(demuxer.is_ready());
        assert!(matches!(
            demuxer.next_sample_state(2),
            Err(DemuxError::InvalidTrack(2))
        ));
    }

    fn patch_u32(data: &mut [u8], at: usize, value: u32) {
        data[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }

    /// Build a variant of `FIXTURE` whose single track claims `total`
    /// samples using only compact tables: one `stts` run (plus the
    /// fixture's trailing one-sample run), a uniform `stsz` (no
    /// per-sample table) and an `stsc` run packing every sample into
    /// the single `stco` chunk. That is the layout that used to expand
    /// into hundreds of MB from a ~1.2 KB file.
    fn uniform_claim(total: u32) -> Vec<u8> {
        assert!(total >= 1, "the fixture's second stts run adds one sample");
        let mut bytes = FIXTURE.to_vec();
        let stts = find_box(&bytes, b"stts");
        patch_u32(&mut bytes, stts + 12, total - 1);
        let stsc = find_box(&bytes, b"stsc");
        patch_u32(&mut bytes, stsc + 16, total);
        let stsz = find_box(&bytes, b"stsz");
        patch_u32(&mut bytes, stsz + 8, 193); // uniform sample_size
        patch_u32(&mut bytes, stsz + 12, 0); // no per-sample table
        bytes
    }

    #[test]
    fn hostile_tiny_moov_with_millions_of_samples_is_rejected_before_expansion() {
        // Reviewer repro: ~1.2 KB file whose stts run claims 10M
        // samples, uniform stsz and 10M samples per chunk over one
        // stco entry. It used to allocate ~700 MB of intermediate
        // vectors before validating; now it must fail up front.
        let hostile = uniform_claim(10_000_000);
        assert_eq!(hostile.len(), FIXTURE.len());
        assert!(
            matches!(
                Mp4Demuxer::from_bytes(&hostile),
                Err(DemuxError::Unsupported("track has too many samples"))
            ),
            "ten million samples claimed by a tiny moov must be rejected"
        );

        // Variant from the review: stts claims 10M samples with an
        // empty per-sample stsz (sample_size = 0, count = 0), which
        // used to allocate ~160 MB of timestamps before failing on the
        // size table.
        let mut hostile = FIXTURE.to_vec();
        let stts = find_box(&hostile, b"stts");
        patch_u32(&mut hostile, stts + 12, 9_999_999); // +1 = 10M
        let stsz = find_box(&hostile, b"stsz");
        patch_u32(&mut hostile, stsz + 12, 0); // empty per-sample table
        assert!(
            matches!(
                Mp4Demuxer::from_bytes(&hostile),
                Err(DemuxError::Unsupported("track has too many samples"))
            ),
            "a huge stts count must be rejected before the size table is read"
        );
    }

    #[test]
    fn hostile_sample_budget_scales_with_buffered_bytes() {
        // 50k samples is far below any global cap, but a 1231-byte
        // file may only expand to 4 * 1231 = 4924 samples: rejected
        // before allocating.
        let hostile = uniform_claim(50_000);
        assert!(
            matches!(
                Mp4Demuxer::from_bytes(&hostile),
                Err(DemuxError::Unsupported("track has too many samples"))
            ),
            "the budget must scale with the bytes actually buffered"
        );

        // The same tables are accepted once enough bytes are buffered
        // (13000 * 4 = 52000 >= 50000), proving the budget — not a
        // hardcoded small cap — is what rejected the tiny file, and
        // that the single-pass expansion produces the expected table.
        let mut padded = hostile;
        padded.resize(13_000, 0);
        let mut demuxer =
            Mp4Demuxer::from_bytes(&padded).expect("50k samples fit a 13KB buffer's budget");
        let tracks = demuxer.tracks().expect("tracks");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].sample_count, 50_000);
        match demuxer.next_sample_state(0).expect("no error") {
            NextSample::Sample(sample) => {
                assert_eq!(sample.info.offset, 44);
                assert_eq!(sample.info.size, 193);
                assert_eq!(sample.info.dts, 0);
                assert_eq!(sample.data, &FIXTURE[44..237]);
            },
            other => panic!("expected first sample, got {other:?}"),
        }
        match demuxer.next_sample_state(0).expect("no error") {
            NextSample::Sample(sample) => {
                assert_eq!(sample.info.offset, 44 + 193);
                assert_eq!(sample.info.size, 193);
                assert_eq!(sample.info.dts, 1024);
            },
            other => panic!("expected second sample, got {other:?}"),
        }
    }

    #[test]
    fn hostile_size_table_mismatch_is_rejected_before_allocation() {
        // 100 samples claimed by stts (inside the budget for this
        // 1231-byte file) while stsz still describes only 2: the size
        // table is checked against the expected count before any
        // per-sample vector is allocated.
        let mut hostile = FIXTURE.to_vec();
        let stts = find_box(&hostile, b"stts");
        patch_u32(&mut hostile, stts + 12, 99); // +1 = 100
        assert!(matches!(
            Mp4Demuxer::from_bytes(&hostile),
            Err(DemuxError::Malformed(
                "sample size table does not match time-to-sample table"
            ))
        ));
    }

    #[test]
    fn zero_mdhd_duration_falls_back_to_stts() {
        // Sanity: with the `mdhd` duration present (441 units @ 44100
        // Hz) that is the reported track duration.
        let normal = Mp4Demuxer::from_bytes(FIXTURE).expect("fixture parses");
        assert_eq!(
            normal.tracks().expect("tracks")[0].duration,
            Some(Duration::from_nanos(10_000_000))
        );
        assert_eq!(
            normal.metadata().expect("metadata").duration,
            Some(Duration::from_nanos(10_000_000))
        );

        // A literal zero `mdhd` duration (left unset by some muxers)
        // must not beat the `stts` sum (1024 + 441 = 1465 units @
        // 44100 Hz => 33_219_954 ns), and `metadata().duration` must
        // follow the same value.
        let mut zeroed = FIXTURE.to_vec();
        let mdhd_box = find_box(&zeroed, b"mdhd") - 4;
        // Box header (8) + version/flags (4) + creation/modification
        // (8) + timescale (4) = 24 bytes before the duration field.
        patch_u32(&mut zeroed, mdhd_box + 24, 0);
        let demuxer = Mp4Demuxer::from_bytes(&zeroed).expect("zeroed fixture parses");
        let track = &demuxer.tracks().expect("tracks")[0];
        assert_eq!(track.duration, Some(Duration::from_nanos(33_219_954)));
        assert_eq!(
            demuxer.metadata().expect("metadata").duration,
            Some(Duration::from_nanos(33_219_954))
        );
    }

    #[test]
    fn sample_index_at_time_saturates_without_overflow_for_large_durations() {
        let demuxer = Mp4Demuxer::from_bytes(FIXTURE).expect("fixture parses");
        // Previously `(Duration::MAX.as_nanos() * timescale) / 1e9` overflowed
        // u128 in debug builds and wrapped to a negative i64 in release builds,
        // jumping back to sample 0 instead of the last sync sample.
        assert_eq!(demuxer.sample_index_at_time(0, Duration::MAX), Ok(Some(1)));
        assert_eq!(
            demuxer.sample_index_at_time(0, Duration::from_secs(u64::MAX / 2)),
            Ok(Some(1))
        );

        let test_1s = Mp4Demuxer::from_bytes(TEST_1S).expect("test-1s parses");
        let last_video_sync = test_1s
            .sample_index_at_time(0, Duration::MAX)
            .expect("no error")
            .expect("sync sample exists");
        assert!(
            test_1s
                .sample_at(0, last_video_sync)
                .expect("sample")
                .expect("exists")
                .info
                .is_sync
        );
        // Must match seeking to a far-future but non-overflowing timestamp.
        assert_eq!(
            test_1s.sample_index_at_time(0, Duration::from_secs(10_000)),
            Ok(Some(last_video_sync))
        );
    }

    #[test]
    fn try_parse_rejects_non_mp4_and_corrupt_box_headers_immediately() {
        // WebM EBML header (non-printable box type bytes 4..8).
        let mut webm = Mp4Demuxer::new();
        webm.push(&[0x1a, 0x45, 0xdf, 0xa3, 0x9f, 0x42, 0x86, 0x81, 0x01, 0x42]);
        assert!(matches!(
            webm.try_parse(),
            Err(DemuxError::Malformed("invalid top-level box type"))
        ));

        // Ogg capture pattern (bytes 4..8 contain NUL/version bytes).
        let mut ogg = Mp4Demuxer::new();
        ogg.push(b"OggS\x00\x02\x00\x00\x00\x00\x00\x00");
        assert!(matches!(
            ogg.try_parse(),
            Err(DemuxError::Malformed("invalid top-level box type"))
        ));

        // Invalid top-level box size smaller than 8-byte header.
        let mut tiny = Mp4Demuxer::new();
        tiny.push(&[0, 0, 0, 4, b'f', b't', b'y', b'p']);
        assert!(matches!(
            tiny.try_parse(),
            Err(DemuxError::Malformed("invalid top-level box size"))
        ));

        // 64-bit largesize box whose `offset + size` overflows u64.
        let mut overflow = Mp4Demuxer::new();
        overflow.push(&[0, 0, 0, 8, b'f', b'r', b'e', b'e']);
        let mut bad_box = Vec::new();
        bad_box.extend_from_slice(&1u32.to_be_bytes());
        bad_box.extend_from_slice(b"mdat");
        bad_box.extend_from_slice(&u64::MAX.to_be_bytes());
        overflow.push(&bad_box);
        assert!(matches!(
            overflow.try_parse(),
            Err(DemuxError::Malformed("top-level box size overflows"))
        ));
    }

    #[test]
    fn try_parse_rejects_fragmented_init_segment_with_mvex_before_moof() {
        let fragmented = include_bytes!("../../../tests/wpt/tests/media-source/mp4/test.mp4");
        let moof_pos = find_box(fragmented, b"moof") - 4;
        // Feed only the init segment (`ftyp` + `moov` containing `mvex`),
        // before any `moof` arrives: incremental `try_parse` must still reject
        // it instead of accepting it as progressive.
        let mut demuxer = Mp4Demuxer::new();
        demuxer.push(&fragmented[..moof_pos]);
        assert!(!demuxer.is_ready());
        assert!(matches!(
            demuxer.try_parse(),
            Err(DemuxError::Unsupported("fragmented MP4 (mvex present)"))
        ));
    }

    #[test]
    fn moov_at_end_with_zero_eof_box_size_parses_in_finish() {
        let mut eof_moov = TEST_1S.to_vec();
        // `TEST_1S` has `moov` at offset 11465..13932; set its 32-bit size to
        // 0 ("extends to end of file", ISO 14496-12 §4.2).
        let moov_size_at = 11_465;
        assert_eq!(&eof_moov[moov_size_at + 4..moov_size_at + 8], b"moov");
        patch_u32(&mut eof_moov, moov_size_at, 0);

        let mut demuxer = Mp4Demuxer::new();
        demuxer.push(&eof_moov);
        // Streaming cannot assume EOF before `finish()`.
        assert!(!demuxer.is_ready());
        assert_eq!(demuxer.try_parse(), Ok(false));

        demuxer
            .finish()
            .expect("zero-sized trailing moov parses at finish");
        let tracks = demuxer.tracks().expect("tracks");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].sample_count, 31);
        assert_eq!(tracks[1].sample_count, 45);
    }

    #[test]
    fn unsorted_stss_still_marks_all_sync_samples() {
        let mut patched = include_bytes!("../../../tests/wpt/tests/media/white.mp4").to_vec();
        let stss = find_box(&patched, b"stss");
        // stss body: version/flags (4) + entry_count (4) + u32 entries.
        let count = u32::from_be_bytes(patched[stss + 8..stss + 12].try_into().unwrap()) as usize;
        assert!(
            count >= 2,
            "white.mp4 stss should have multiple sync samples"
        );
        let entries_at = stss + 12;
        let first = u32::from_be_bytes(patched[entries_at..entries_at + 4].try_into().unwrap());
        let second =
            u32::from_be_bytes(patched[entries_at + 4..entries_at + 8].try_into().unwrap());
        assert!(first < second);
        // Swap the first two stss entries so the box is out of order.
        patch_u32(&mut patched, entries_at, second);
        patch_u32(&mut patched, entries_at + 4, first);

        let demuxer = Mp4Demuxer::from_bytes(&patched).expect("unsorted stss still parses");
        assert!(
            demuxer
                .sample_at(0, (first - 1) as usize)
                .expect("sample")
                .expect("exists")
                .info
                .is_sync
        );
        assert!(
            demuxer
                .sample_at(0, (second - 1) as usize)
                .expect("sample")
                .expect("exists")
                .info
                .is_sync
        );
    }

    #[test]
    fn validate_chunk_tables_handles_zero_samples_per_chunk_runs() {
        // Leading empty-chunk run followed by a valid run covering 2 samples.
        assert!(validate_chunk_tables(&[(1, 0), (2, 2)], 2, 2).is_ok());
        // All-zero runs cannot cover any samples.
        assert!(matches!(
            validate_chunk_tables(&[(1, 0)], 2, 1),
            Err(DemuxError::Malformed(
                "chunk tables do not cover every sample"
            ))
        ));
    }
}
