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
//!   outside the `stbl` tables, so such tracks simply report zero
//!   samples here and stay on the existing GStreamer path.
//! * The whole input is buffered before parsing. `mp4parse` takes a
//!   `Read` over the stream and a progressive file may carry `moov`
//!   at the very end (our own example file does), so incremental
//!   parsing is impossible in the general case. The intended feed is
//!   "accumulate `Player::push_data` chunks, parse at end of stream",
//!   mirroring how `decodeAudioData` uses Symphonia.
//! * Sample bytes are returned as stored (e.g. length-prefixed
//!   AVCC/HVCC). Annex-B conversion and codec config records are the
//!   future decoder consumer's job; the parsed [`mp4parse::Track`]
//!   tables stay reachable through [`Mp4Demuxer::context`] for that.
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

/// Upper bound on samples per track. Real files stay far below this;
/// the bound exists so a hostile `stts` table cannot make us
/// pre-allocate unbounded sample vectors.
const MAX_SAMPLES_PER_TRACK: usize = 10_000_000;

#[derive(Clone, Debug, PartialEq)]
pub enum DemuxError {
    /// `mp4parse` rejected the input (not ISOBMFF, truncated, ...).
    Parse(String),
    /// A sample/metadata accessor was called before [`Mp4Demuxer::finish`].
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

/// Static per-track facts, derived once at parse time.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackInfo {
    /// Index of the track within the file (matches `MediaContext` order).
    pub index: usize,
    /// The `tkhd` track id, when present.
    pub track_id: Option<u32>,
    pub kind: TrackKind,
    /// Codec as reported by `mp4parse` for the first sample entry
    /// (its `CodecType` debug name), or `"unknown"`.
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

/// Whether `data` starts with an ISOBMFF `ftyp` box.
pub fn is_mp4(data: &[u8]) -> bool {
    data.len() >= 8 && &data[4..8] == b"ftyp"
}

/// Whether `data` contains a top-level box of the given type, by
/// walking box headers (so type bytes inside `mdat` never match).
/// Malformed sizes stop the walk; `mp4parse` reports those.
fn has_top_level_box(data: &[u8], kind: &[u8; 4]) -> bool {
    let mut offset = 0usize;
    while data.len() - offset >= 8 {
        let size32 = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap());
        if &data[offset + 4..offset + 8] == kind {
            return true;
        }
        let (size, header) = match size32 {
            1 if data.len() - offset >= 16 => (
                u64::from_be_bytes(data[offset + 8..offset + 16].try_into().unwrap()),
                16usize,
            ),
            1 => break,
            0 => ((data.len() - offset) as u64, 8usize),
            size => (u64::from(size), 8usize),
        };
        if size < header as u64 || size > (data.len() - offset) as u64 {
            break;
        }
        offset += size as usize;
    }
    false
}

struct Parsed {
    context: mp4parse::MediaContext,
    infos: Vec<TrackInfo>,
    samples: Vec<Vec<SampleInfo>>,
    cursors: Vec<usize>,
}

/// An accumulating MP4 demuxer: push bytes as they arrive (the shape
/// of `servo_media_player::Player::push_data`), then [`finish`] to
/// parse and start pulling samples.
///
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

    /// Demux a complete in-memory file in one shot.
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let mut demuxer = Self::new();
        demuxer.push(data);
        demuxer.finish()?;
        Ok(demuxer)
    }

    /// Append the next chunk of the file. Pushing after [`finish`]
    /// discards the parse; call `finish` again before reading samples.
    ///
    /// [`finish`]: Mp4Demuxer::finish
    pub fn push(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
        self.parsed = None;
    }

    /// How many bytes have been pushed so far.
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Parse everything pushed so far. Because `moov` may sit at the
    /// end of a progressive file, this is only expected to succeed
    /// once the caller has the whole file (end of stream).
    pub fn finish(&mut self) -> Result<()> {
        // Fragmented files carry their samples in `moof` segments,
        // not in the `stbl` tables this demuxer expands; mp4parse
        // does not surface the `mvex`/`trex` boxes, so sniff the
        // top-level box sequence directly.
        if has_top_level_box(&self.buffer, b"moof") {
            return Err(DemuxError::Unsupported(
                "fragmented MP4 (moof present)",
            ));
        }
        let mut cursor = Cursor::new(self.buffer.as_slice());
        let context =
            mp4parse::read_mp4(&mut cursor).map_err(|e| DemuxError::Parse(format!("{e:?}")))?;
        if !context.psshs.is_empty() {
            return Err(DemuxError::Unsupported("encrypted content (pssh present)"));
        }
        if context.tracks.is_empty() {
            return Err(DemuxError::Malformed("no tracks found"));
        }
        let mut infos = Vec::with_capacity(context.tracks.len());
        let mut samples = Vec::with_capacity(context.tracks.len());
        let mut total_samples: usize = 0;
        for (index, track) in context.tracks.iter().enumerate() {
            let track_samples = build_samples(track)?;
            total_samples += track_samples.len();
            if total_samples > MAX_SAMPLES_PER_TRACK {
                return Err(DemuxError::Unsupported(
                    "file has too many samples across all tracks",
                ));
            }
            infos.push(build_track_info(index, track, track_samples.len()));
            samples.push(track_samples);
        }
        if total_samples == 0 {
            return Err(DemuxError::Unsupported(
                "no samples in any track (fragmented or empty file)",
            ));
        }
        let cursors = vec![0; infos.len()];
        self.parsed = Some(Parsed {
            context,
            infos,
            samples,
            cursors,
        });
        Ok(())
    }

    /// The raw `mp4parse` result, for consumers that need codec
    /// config records out of the sample descriptions.
    pub fn context(&self) -> Option<&mp4parse::MediaContext> {
        self.parsed.as_ref().map(|parsed| &parsed.context)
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
        let end = start
            .checked_add(info.size as usize)
            .ok_or(DemuxError::Malformed("sample range overflows"))?;
        let data = self.buffer.get(start..end).ok_or(DemuxError::Malformed(
            "sample lies outside the buffered data",
        ))?;
        Ok(Sample { info, data })
    }

    /// The `index`-th sample of a track, without moving its cursor.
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

    /// The next sample of a track in decode order, advancing its
    /// cursor. `Ok(None)` means the track is exhausted.
    pub fn next_sample(&mut self, track: usize) -> Result<Option<Sample<'_>>> {
        let info = {
            let parsed = self.parsed.as_mut().ok_or(DemuxError::NotParsed)?;
            let cursor = parsed
                .cursors
                .get_mut(track)
                .ok_or(DemuxError::InvalidTrack(track))?;
            let samples = &parsed.samples[track];
            match samples.get(*cursor) {
                Some(info) => {
                    *cursor += 1;
                    *info
                },
                None => return Ok(None),
            }
        };
        Ok(Some(self.sample_data(info)?))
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
        // Target in media timescale units, computed in u128 so long
        // files at fine timescales cannot overflow.
        let target = (time.as_nanos() * u128::from(info.timescale) / 1_000_000_000) as i64;
        let first_sync = samples.iter().position(|s| s.is_sync);
        let mut candidate = first_sync;
        for (index, sample) in samples.iter().enumerate() {
            if sample.is_sync && sample.cts <= target {
                candidate = Some(index);
            }
        }
        Ok(candidate)
    }
}

fn scaled_duration(units: u64, timescale: u64) -> Option<Duration> {
    if timescale == 0 {
        return None;
    }
    let nanos = u128::from(units) * 1_000_000_000 / u128::from(timescale);
    Some(Duration::from_nanos(nanos as u64))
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
        .and_then(|duration| scaled_duration(duration.0, timescale))
        .or_else(|| {
            track.stts.as_ref().and_then(|stts| {
                let units: u64 = stts
                    .samples
                    .iter()
                    .map(|s| u64::from(s.sample_count) * u64::from(s.sample_delta))
                    .sum();
                scaled_duration(units, timescale)
            })
        });
    let (mut codec, mut width, mut height) = ("unknown".to_owned(), 0, 0);
    if let Some(entry) = track
        .stsd
        .as_ref()
        .and_then(|stsd| stsd.descriptions.iter().next())
    {
        match entry {
            mp4parse::SampleEntry::Audio(audio) => {
                codec = format!("{:?}", audio.codec_type);
            },
            mp4parse::SampleEntry::Video(video) => {
                codec = format!("{:?}", video.codec_type);
                width = u32::from(video.width);
                height = u32::from(video.height);
            },
            mp4parse::SampleEntry::Unknown => {},
        }
    }
    if width == 0 {
        if let Some(tkhd) = &track.tkhd {
            // mp4parse surfaces `tkhd` dimensions as raw 16.16 fixed
            // point; the sample entry above is preferred when present.
            width = tkhd.width >> 16;
            height = tkhd.height >> 16;
        }
    }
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
    }
}

/// Expand a track's `stbl` tables into per-sample locations/times.
///
/// Tracks whose samples live outside `stbl` (fragmented files) or
/// that are missing a table are `Unsupported`, not empty: an empty
/// success would be indistinguishable from a legitimately empty
/// track, and the caller must fall back to another demuxer for the
/// file instead of treating it as fully demuxed.
fn build_samples(track: &mp4parse::Track) -> Result<Vec<SampleInfo>> {
    let (Some(stts), Some(stsc), Some(stsz), Some(stco)) =
        (&track.stts, &track.stsc, &track.stsz, &track.stco)
    else {
        return Err(DemuxError::Unsupported(
            "track has no sample tables (fragmented file?)",
        ));
    };

    // Decode timestamps and durations from the `stts` runs.
    let total: u64 = stts.samples.iter().map(|s| u64::from(s.sample_count)).sum();
    if total > MAX_SAMPLES_PER_TRACK as u64 {
        return Err(DemuxError::Unsupported("track has too many samples"));
    }
    let total = total as usize;
    if total == 0 {
        return Ok(Vec::new());
    }
    let mut times: Vec<(u64, u32)> = Vec::with_capacity(total);
    let mut dts: u64 = 0;
    for run in stts.samples.iter() {
        for _ in 0..run.sample_count {
            times.push((dts, run.sample_delta));
            dts = dts
                .checked_add(u64::from(run.sample_delta))
                .ok_or(DemuxError::Malformed("decode timestamp overflows"))?;
        }
    }

    // Sizes: either one uniform size or a per-sample table.
    let sizes: Vec<u32> = if stsz.sample_size != 0 {
        vec![stsz.sample_size; total]
    } else {
        stsz.sample_sizes.iter().copied().collect()
    };
    if sizes.len() != total {
        return Err(DemuxError::Malformed(
            "sample size table does not match time-to-sample table",
        ));
    }

    // Byte offsets by walking chunks (`stco`) with the samples-per-
    // chunk runs (`stsc`, first_chunk is 1-based). Tables are first
    // copied into plain Vecs so this does not depend on how
    // mp4parse's fallible Vec type exposes indexing.
    let chunk_offsets: Vec<u64> = stco.offsets.iter().copied().collect();
    let runs: Vec<(u32, u32)> = stsc
        .samples
        .iter()
        .map(|s| (s.first_chunk, s.samples_per_chunk))
        .collect();
    if runs.first().is_some_and(|run| run.0 != 1) {
        return Err(DemuxError::Malformed(
            "first sample-to-chunk run does not start at chunk 1",
        ));
    }
    let mut offsets: Vec<u64> = Vec::with_capacity(total);
    for (run_index, &(first_chunk, per_chunk)) in runs.iter().enumerate() {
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
        let next_first = runs
            .get(run_index + 1)
            .map(|run| run.0)
            .unwrap_or(chunk_offsets.len() as u32 + 1);
        for chunk in first_chunk..next_first {
            if offsets.len() >= total {
                break;
            }
            let mut offset = *chunk_offsets
                .get((chunk - 1) as usize)
                .ok_or(DemuxError::Malformed("chunk offset out of range"))?;
            for _ in 0..per_chunk {
                if offsets.len() >= total {
                    break;
                }
                offsets.push(offset);
                offset = offset
                    .checked_add(u64::from(sizes[offsets.len() - 1]))
                    .ok_or(DemuxError::Malformed("sample offset overflows"))?;
            }
        }
    }
    if offsets.len() != total {
        return Err(DemuxError::Malformed(
            "chunk tables do not cover every sample",
        ));
    }

    // Composition offsets (`ctts`) turn DTS into presentation time.
    let mut composition: Vec<i64> = vec![0; total];
    if let Some(ctts) = &track.ctts {
        let ctts_total: u64 = ctts.samples.iter().map(|s| u64::from(s.sample_count)).sum();
        if ctts_total != total as u64 {
            return Err(DemuxError::Malformed(
                "composition offset table does not cover every sample",
            ));
        }
        let mut index = 0;
        for run in ctts.samples.iter() {
            let offset = match run.time_offset {
                mp4parse::TimeOffsetVersion::Version0(value) => i64::from(value),
                mp4parse::TimeOffsetVersion::Version1(value) => i64::from(value),
            };
            for _ in 0..run.sample_count {
                match composition.get_mut(index) {
                    Some(slot) => *slot = offset,
                    None => {
                        return Err(DemuxError::Malformed(
                            "composition offset table is longer than the sample table",
                        ));
                    },
                }
                index += 1;
            }
        }
    }

    // Sync samples (`stss`, 1-based and sorted); absent box = all sync.
    let sync_samples: Option<Vec<u32>> = track
        .stss
        .as_ref()
        .map(|stss| stss.samples.iter().copied().collect());

    let mut samples = Vec::with_capacity(total);
    for (index, ((dts, duration), (&offset, &size))) in times
        .iter()
        .zip(offsets.iter().zip(sizes.iter()))
        .enumerate()
    {
        let is_sync = match &sync_samples {
            None => true,
            Some(sync) => sync.binary_search(&(index as u32 + 1)).is_ok(),
        };
        samples.push(SampleInfo {
            offset,
            size,
            dts: *dts,
            cts: *dts as i64 + composition[index],
            duration: *duration,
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
        patched[width_at + 4..width_at + 8]
            .copy_from_slice(&(240u32 << 16).to_be_bytes());
        let demuxer = Mp4Demuxer::from_bytes(&patched).expect("patched fixture parses");
        let track = &demuxer.tracks().expect("tracks")[0];
        assert_eq!(track.width, 0);
        assert_eq!(track.height, 240);
    }
}
