/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust W3C Media Source Extensions (MSE) coded-frame timeline and
//! playback-buffer engine.
//!
//! This module implements keyframe-aligned coded frame group (GOP) storage,
//! the W3C MSE Coded Frame Processing and Coded Frame Removal algorithms,
//! playhead-aware quota eviction, container sniffing (fMP4 vs WebM),
//! frame-accurate A/V seek planning, and active audio/video buffered range
//! intersection without any GStreamer dependency.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use rustc_hash::FxHashMap;

/// Microseconds per second.
pub const MICROS_PER_SECOND: i64 = 1_000_000;

/// Default MSE `SourceBuffer` quota for video tracks (64 MiB).
pub const DEFAULT_VIDEO_QUOTA_BYTES: usize = 64 * 1024 * 1024;

/// Default MSE `SourceBuffer` quota for audio tracks (12 MiB).
pub const DEFAULT_AUDIO_QUOTA_BYTES: usize = 12 * 1024 * 1024;

/// Maximum presentation gap between adjacent coded frame groups that still
/// merges into a single continuous buffered range (50 ms, matching the W3C MSE
/// coded frame group fudge factor and Servo's DOM `CODED_FRAME_GROUP_FUDGE`).
pub const DEFAULT_CONTINUOUS_GAP_TOLERANCE_US: i64 = 50_000;

/// Minimum forward DTS jump treated as a coded-frame discontinuity when
/// `2 * last_frame_duration` is smaller (100 ms per W3C MSE §3.5.8).
pub const DISCONTINUITY_THRESHOLD_US: i64 = 100_000;

/// Upper bound on registered MSE byte streams per engine instance (matches
/// `servo_media_player::MAX_MEDIA_SOURCE_STREAMS`).
pub const DEFAULT_MAX_STREAMS: usize = 16;

/// One demuxed, compressed media sample stored in a [`TrackBuffer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodedFrame {
    pub track_id: u32,
    pub pts_us: i64,
    pub dts_us: i64,
    pub duration_us: i64,
    pub is_keyframe: bool,
    pub data: Arc<[u8]>,
}

impl CodedFrame {
    /// Presentation end timestamp (`pts_us + max(duration_us, 0)`), saturating
    /// on overflow.
    #[inline]
    pub fn end_pts_us(&self) -> i64 {
        self.pts_us.saturating_add(self.duration_us.max(0))
    }

    /// Compressed payload size in bytes.
    #[inline]
    pub fn byte_size(&self) -> usize {
        self.data.len()
    }
}

/// Container format detected for an MSE byte stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MseContainerFormat {
    FragmentedMp4,
    WebM,
    Unknown,
}

/// Media track kind coordinated by [`RustMseEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MseTrackKind {
    Video,
    Audio,
}

/// Lifecycle state of [`RustMseEngine`], mirroring W3C MSE `ReadyState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MseReadyState {
    Closed,
    Open,
    Ended,
}

/// Memory quota limits (in compressed coded-frame payload bytes) enforced by
/// [`RustMseEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MseQuotaConfig {
    pub video_max_bytes: usize,
    pub audio_max_bytes: usize,
}

impl Default for MseQuotaConfig {
    fn default() -> Self {
        Self {
            video_max_bytes: DEFAULT_VIDEO_QUOTA_BYTES,
            audio_max_bytes: DEFAULT_AUDIO_QUOTA_BYTES,
        }
    }
}

/// Errors returned by [`RustMseEngine`] operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MseError {
    StreamAlreadyExists(u64),
    UnknownStream(u64),
    TooManyStreams,
    QuotaExceeded {
        track_kind: MseTrackKind,
        required_bytes: usize,
        quota_bytes: usize,
    },
    InvalidRange {
        start_us: i64,
        end_us: i64,
    },
    InvalidSeekPosition,
    UnsupportedContainer,
}

impl fmt::Display for MseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MseError::StreamAlreadyExists(id) => {
                write!(f, "MSE stream {id} already exists")
            },
            MseError::UnknownStream(id) => {
                write!(f, "unknown MSE stream {id}")
            },
            MseError::TooManyStreams => {
                write!(f, "MSE stream limit ({DEFAULT_MAX_STREAMS}) exceeded")
            },
            MseError::QuotaExceeded {
                track_kind,
                required_bytes,
                quota_bytes,
            } => write!(
                f,
                "MSE {track_kind:?} quota exceeded: need {required_bytes} bytes, cap is {quota_bytes} bytes"
            ),
            MseError::InvalidRange { start_us, end_us } => {
                write!(f, "invalid MSE range [{start_us}, {end_us})")
            },
            MseError::InvalidSeekPosition => {
                write!(f, "invalid MSE seek position")
            },
            MseError::UnsupportedContainer => {
                write!(f, "unsupported MSE container format")
            },
        }
    }
}

impl std::error::Error for MseError {}

/// Summary of one `append_frames` pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppendOutcome {
    pub frames_added: usize,
    pub frames_dropped: usize,
    pub bytes_evicted: usize,
    pub discontinuity_detected: bool,
}

/// Sniff an MSE initialization or media segment's container format from its
/// leading bytes (fMP4 vs WebM/Matroska).
pub fn sniff_container_format(data: &[u8]) -> MseContainerFormat {
    if data.len() < 4 {
        return MseContainerFormat::Unknown;
    }

    // WebM / Matroska initialization segment starts with the EBML header ID
    // (`0x1A 0x45 0xDF 0xA3`). Standalone WebM media segments start with a
    // Cluster element ID (`0x1F 0x43 0xB6 0x75`).
    if data[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        // If a DocType element (`0x42 0x82`) is visible within the EBML header
        // prefix, confirm it is `webm` or `matroska`; reject unrelated EBML
        // documents while allowing short/truncated header prefixes.
        if let Some(doc_type) = extract_ebml_doc_type(data) {
            return if matches!(doc_type, b"webm" | b"matroska") {
                MseContainerFormat::WebM
            } else {
                MseContainerFormat::Unknown
            };
        }
        return MseContainerFormat::WebM;
    }
    if data[..4] == [0x1F, 0x43, 0xB6, 0x75] {
        return MseContainerFormat::WebM;
    }

    // ISO BMFF / fragmented MP4: 4-byte big-endian size followed by 4-byte
    // box type. MSE init segments begin with `ftyp`/`moov`, while media
    // segments begin with `styp`, `sidx`, `moof`, `emsg`, `free`, `skip`, or
    // `mdat`.
    if data.len() >= 8 {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let box_type = &data[4..8];
        let valid_size = size == 0 || size == 1 || size >= 8;
        if valid_size
            && matches!(
                box_type,
                b"ftyp"
                    | b"styp"
                    | b"moov"
                    | b"moof"
                    | b"sidx"
                    | b"emsg"
                    | b"free"
                    | b"skip"
                    | b"mdat"
            )
        {
            return MseContainerFormat::FragmentedMp4;
        }
    }

    MseContainerFormat::Unknown
}

/// Inspect a bounded EBML header prefix for the `DocType` element (`0x42 0x82`).
fn extract_ebml_doc_type(data: &[u8]) -> Option<&[u8]> {
    let header_end = if data.len() >= 5 && (data[4] & 0x80) != 0 {
        let header_len = usize::from(data[4] & 0x7F);
        5usize.saturating_add(header_len)
    } else {
        128
    };
    let limit = data.len().min(header_end).min(128);
    let prefix = &data[..limit];
    let mut i = 4;
    while i + 3 <= prefix.len() {
        if prefix[i] == 0x42 && prefix[i + 1] == 0x82 {
            let size_byte = prefix[i + 2];
            // Single-byte EBML VINT length (MSB set, 7-bit length < 127).
            if (size_byte & 0x80) != 0 {
                let len = usize::from(size_byte & 0x7F);
                let start = i + 3;
                let end = start.checked_add(len)?;
                if end <= prefix.len() {
                    // Trim trailing NUL padding occasionally written by muxers.
                    let mut slice = &prefix[start..end];
                    while slice.last() == Some(&0) {
                        slice = &slice[..slice.len() - 1];
                    }
                    return Some(slice);
                }
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Infer the MSE container format from a `SourceBuffer` MIME type string
/// (e.g. `video/mp4; codecs="avc1.640028"` or `audio/webm; codecs="opus"`).
pub fn sniff_container_from_mime(mime: &str) -> MseContainerFormat {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "video/mp4" | "audio/mp4" => MseContainerFormat::FragmentedMp4,
        "video/webm" | "audio/webm" | "video/x-matroska" | "audio/x-matroska" => {
            MseContainerFormat::WebM
        },
        _ => MseContainerFormat::Unknown,
    }
}

/// Infer the track kind from a `SourceBuffer` MIME type string.
pub fn track_kind_from_mime(mime: &str) -> Option<MseTrackKind> {
    let essence = mime.split(';').next()?.trim();
    if essence
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("video/"))
    {
        Some(MseTrackKind::Video)
    } else if essence
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("audio/"))
    {
        Some(MseTrackKind::Audio)
    } else {
        None
    }
}

/// One keyframe-aligned coded frame group (GOP / random access point unit).
///
/// Invariant: `frames` is always non-empty, `frames[0].is_keyframe == true`,
/// frames within a group are stored in decode order, and `start_pts_us`,
/// `max_pts_us`, `end_pts_us`, `start_dts_us`, `end_dts_us`, and `byte_size`
/// stay synchronized with `frames`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodedFrameGroup {
    id: u64,
    frames: Vec<CodedFrame>,
    start_pts_us: i64,
    max_pts_us: i64,
    end_pts_us: i64,
    start_dts_us: i64,
    end_dts_us: i64,
    byte_size: usize,
}

impl CodedFrameGroup {
    fn new(id: u64, keyframe: CodedFrame) -> Self {
        debug_assert!(keyframe.is_keyframe);
        let start_pts_us = keyframe.pts_us;
        let end_pts_us = keyframe.end_pts_us();
        let start_dts_us = keyframe.dts_us;
        let byte_size = keyframe.byte_size();
        Self {
            id,
            frames: vec![keyframe],
            start_pts_us,
            max_pts_us: start_pts_us,
            end_pts_us,
            start_dts_us,
            end_dts_us: start_dts_us,
            byte_size,
        }
    }

    fn push(&mut self, frame: CodedFrame) {
        self.start_pts_us = self.start_pts_us.min(frame.pts_us);
        self.max_pts_us = self.max_pts_us.max(frame.pts_us);
        self.end_pts_us = self.end_pts_us.max(frame.end_pts_us());
        self.start_dts_us = self.start_dts_us.min(frame.dts_us);
        self.end_dts_us = self.end_dts_us.max(frame.dts_us);
        self.byte_size = self.byte_size.saturating_add(frame.byte_size());
        self.frames.push(frame);
    }

    fn recompute_bounds(&mut self) {
        debug_assert!(!self.frames.is_empty());
        let first = &self.frames[0];
        let mut start_pts = first.pts_us;
        let mut max_pts = first.pts_us;
        let mut end_pts = first.end_pts_us();
        let mut start_dts = first.dts_us;
        let mut end_dts = first.dts_us;
        let mut bytes = 0usize;
        for frame in &self.frames {
            start_pts = start_pts.min(frame.pts_us);
            max_pts = max_pts.max(frame.pts_us);
            end_pts = end_pts.max(frame.end_pts_us());
            start_dts = start_dts.min(frame.dts_us);
            end_dts = end_dts.max(frame.dts_us);
            bytes = bytes.saturating_add(frame.byte_size());
        }
        self.start_pts_us = start_pts;
        self.max_pts_us = max_pts;
        self.end_pts_us = end_pts;
        self.start_dts_us = start_dts;
        self.end_dts_us = end_dts;
        self.byte_size = bytes;
    }

    /// Monotonic identifier uniquely naming this coded frame group within its
    /// [`TrackBuffer`].
    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// All coded frames in this GOP, in decode order.
    #[inline]
    pub fn frames(&self) -> &[CodedFrame] {
        &self.frames
    }

    /// Leading random access point (keyframe) of this GOP.
    #[inline]
    pub fn keyframe(&self) -> &CodedFrame {
        &self.frames[0]
    }

    #[inline]
    pub fn start_pts_us(&self) -> i64 {
        self.start_pts_us
    }

    #[inline]
    pub fn max_pts_us(&self) -> i64 {
        self.max_pts_us
    }

    #[inline]
    pub fn end_pts_us(&self) -> i64 {
        self.end_pts_us
    }

    #[inline]
    pub fn start_dts_us(&self) -> i64 {
        self.start_dts_us
    }

    #[inline]
    pub fn end_dts_us(&self) -> i64 {
        self.end_dts_us
    }

    #[inline]
    pub fn byte_size(&self) -> usize {
        self.byte_size
    }

    /// Whether `pos_us` falls inside this GOP's presentation interval
    /// `[start_pts_us, end_pts_us)`.
    #[inline]
    pub fn contains_time_us(&self, pos_us: i64) -> bool {
        self.start_pts_us <= pos_us && pos_us < self.end_pts_us
    }

    /// Temporal distance in microseconds from `pos_us` to this GOP's
    /// presentation interval, plus `is_past` (`true` when this GOP ended at or
    /// before `pos_us`). Active playhead GOPs have distance `0`.
    fn distance_from_playhead(&self, pos_us: i64) -> (u128, bool) {
        if pos_us < self.start_pts_us {
            let dist = (i128::from(self.start_pts_us) - i128::from(pos_us)) as u128;
            (dist, false)
        } else if pos_us >= self.end_pts_us {
            let dist = (i128::from(pos_us) - i128::from(self.end_pts_us)) as u128;
            (dist, true)
        } else {
            (0, false)
        }
    }
}

/// Keyframe-aligned MSE `TrackBuffer` storing compressed [`CodedFrame`]s in
/// random-access-point groups (`CodedFrameGroup`).
///
/// Implements W3C MSE Coded Frame Processing (§3.5.8), Coded Frame Removal
/// (§3.5.9), and playhead-preserving quota eviction (§3.5.12).
#[derive(Clone, Debug)]
pub struct TrackBuffer {
    groups: Vec<CodedFrameGroup>,
    next_group_id: u64,
    active_group_id: Option<u64>,
    active_group_idx: Option<usize>,
    last_decode_timestamp_us: Option<i64>,
    last_frame_duration_us: Option<i64>,
    highest_end_timestamp_us: Option<i64>,
    need_random_access_point: bool,
    continuous_gap_tolerance_us: i64,
    total_bytes: usize,
    total_frames: usize,
    has_open_gop: bool,
    monotonic_bounds: bool,
}

impl Default for TrackBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackBuffer {
    pub fn new() -> Self {
        Self::with_gap_tolerance(DEFAULT_CONTINUOUS_GAP_TOLERANCE_US)
    }

    pub fn with_gap_tolerance(continuous_gap_tolerance_us: i64) -> Self {
        Self {
            groups: Vec::new(),
            next_group_id: 1,
            active_group_id: None,
            active_group_idx: None,
            last_decode_timestamp_us: None,
            last_frame_duration_us: None,
            highest_end_timestamp_us: None,
            need_random_access_point: true,
            continuous_gap_tolerance_us: continuous_gap_tolerance_us.max(0),
            total_bytes: 0,
            total_frames: 0,
            has_open_gop: false,
            monotonic_bounds: true,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    #[inline]
    pub fn frame_count(&self) -> usize {
        self.total_frames
    }

    #[inline]
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    #[inline]
    pub fn byte_size(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    pub fn groups(&self) -> &[CodedFrameGroup] {
        &self.groups
    }

    #[inline]
    pub fn highest_end_timestamp_us(&self) -> Option<i64> {
        self.highest_end_timestamp_us
    }

    fn recompute_invariants(&mut self) {
        self.has_open_gop = self
            .groups
            .iter()
            .any(|g| g.start_pts_us < g.keyframe().pts_us);
        self.monotonic_bounds = self.groups.windows(2).all(|w| {
            w[0].start_pts_us <= w[1].start_pts_us
                && w[0].max_pts_us <= w[1].max_pts_us
                && w[0].end_pts_us <= w[1].end_pts_us
        });
    }

    fn maybe_shrink_groups(&mut self) {
        if self.groups.is_empty() {
            if self.groups.capacity() > 0 {
                self.groups.shrink_to_fit();
            }
        } else if self.groups.capacity() > 256 && self.groups.len() * 4 < self.groups.capacity() {
            self.groups.shrink_to_fit();
        }
    }

    #[inline]
    fn find_active_group_index(&mut self, active_id: u64) -> Option<usize> {
        if let Some(idx) = self.active_group_idx {
            if self.groups.get(idx).is_some_and(|g| g.id == active_id) {
                return Some(idx);
            }
        }
        let found = self.groups.iter().position(|g| g.id == active_id);
        self.active_group_idx = found;
        found
    }

    /// Reset W3C MSE parser continuity state (e.g. on `abort()`, discontinuity,
    /// or a new initialization segment) without dropping already buffered GOPs.
    pub fn reset_parser_state(&mut self) {
        self.active_group_id = None;
        self.active_group_idx = None;
        self.last_decode_timestamp_us = None;
        self.last_frame_duration_us = None;
        self.highest_end_timestamp_us = None;
        self.need_random_access_point = true;
    }

    /// Remove all buffered frames and reset parser state.
    pub fn clear(&mut self) {
        self.groups.clear();
        self.groups.shrink_to_fit();
        self.total_bytes = 0;
        self.total_frames = 0;
        self.has_open_gop = false;
        self.monotonic_bounds = true;
        self.reset_parser_state();
    }

    /// W3C MSE Coded Frame Processing Algorithm (§3.5.8).
    ///
    /// Applies `timestamp_offset_us`, enforces `append_window = (start_us, end_us)`,
    /// detects decode-timestamp discontinuities (requiring a new keyframe),
    /// evicts overlapping prior frames together with their decode-order
    /// dependents up to the next keyframe, and inserts frames into sorted,
    /// keyframe-aligned [`CodedFrameGroup`]s.
    pub fn append_frames(
        &mut self,
        frames: Vec<CodedFrame>,
        timestamp_offset_us: i64,
        append_window: (i64, i64),
    ) -> AppendOutcome {
        let (window_start_us, window_end_us) = append_window;
        let mut outcome = AppendOutcome::default();

        if window_start_us >= window_end_us {
            outcome.frames_dropped = frames.len();
            if !frames.is_empty() {
                self.need_random_access_point = true;
                self.active_group_id = None;
                self.active_group_idx = None;
            }
            return outcome;
        }

        for mut frame in frames {
            // Step 1.1–1.4: apply timestampOffset and clamp negative durations.
            frame.pts_us = frame.pts_us.saturating_add(timestamp_offset_us);
            frame.dts_us = frame.dts_us.saturating_add(timestamp_offset_us);
            frame.duration_us = frame.duration_us.max(0);
            let frame_end_pts = frame.end_pts_us();

            // Step 1.5: coded-frame discontinuity check.
            if let Some(last_dts) = self.last_decode_timestamp_us {
                let threshold = self
                    .last_frame_duration_us
                    .unwrap_or(0)
                    .saturating_mul(2)
                    .max(DISCONTINUITY_THRESHOLD_US);
                if frame.dts_us < last_dts || frame.dts_us.saturating_sub(last_dts) > threshold {
                    outcome.discontinuity_detected = true;
                    self.reset_parser_state();
                }
            }

            // Step 1.9–1.10: append window filter `[window_start_us, window_end_us)`.
            let outside_window = frame.pts_us < window_start_us
                || frame.pts_us >= window_end_us
                || (window_end_us < i64::MAX && frame_end_pts > window_end_us);
            if outside_window {
                self.need_random_access_point = true;
                self.active_group_id = None;
                self.active_group_idx = None;
                outcome.frames_dropped += 1;
                continue;
            }

            // Step 1.11: wait for a random access point after discontinuity,
            // append-window clipping, or fresh track buffer.
            if self.need_random_access_point {
                if !frame.is_keyframe {
                    outcome.frames_dropped += 1;
                    continue;
                }
                self.need_random_access_point = false;
            }

            // Determine target GOP: a keyframe always begins a fresh GOP; a
            // non-keyframe extends the active GOP from the current continuous
            // sequence.
            let target_group_id = if frame.is_keyframe {
                let id = self.next_group_id;
                self.next_group_id = self.next_group_id.wrapping_add(1).max(1);
                id
            } else if let Some(active_id) = self.active_group_id {
                if self.find_active_group_index(active_id).is_some() {
                    active_id
                } else {
                    self.need_random_access_point = true;
                    self.active_group_id = None;
                    self.active_group_idx = None;
                    outcome.frames_dropped += 1;
                    continue;
                }
            } else {
                self.need_random_access_point = true;
                outcome.frames_dropped += 1;
                continue;
            };

            // Step 1.13–1.14: remove existing overlapping frames (and all their
            // decode-order dependents up to the next random access point) from
            // every other group.
            let rem_start = match self.highest_end_timestamp_us {
                Some(highest_end) if highest_end <= frame.pts_us => highest_end,
                _ => frame.pts_us,
            };
            let rem_end = frame_end_pts;
            outcome.bytes_evicted =
                outcome
                    .bytes_evicted
                    .saturating_add(self.remove_overlapping_other_groups(
                        target_group_id,
                        rem_start,
                        rem_end,
                    ));

            // Step 1.15–1.17: insert coded frame into its GOP and maintain
            // presentation-sorted order across groups.
            let frame_bytes = frame.byte_size();
            let frame_dts = frame.dts_us;
            let frame_pts = frame.pts_us;
            let frame_dur = frame.duration_us;

            if frame.is_keyframe {
                let group = CodedFrameGroup::new(target_group_id, frame);
                let insert_at = if self.groups.last().is_none_or(|last| {
                    (last.start_pts_us, last.start_dts_us)
                        <= (group.start_pts_us, group.start_dts_us)
                }) {
                    self.groups.len()
                } else {
                    self.groups.partition_point(|g| {
                        (g.start_pts_us, g.start_dts_us) <= (group.start_pts_us, group.start_dts_us)
                    })
                };
                self.groups.insert(insert_at, group);
                self.active_group_id = Some(target_group_id);
                self.active_group_idx = Some(insert_at);
                if self.monotonic_bounds {
                    if let Some(prev_idx) = insert_at.checked_sub(1) {
                        let prev = &self.groups[prev_idx];
                        let cur = &self.groups[insert_at];
                        if prev.max_pts_us > cur.max_pts_us || prev.end_pts_us > cur.end_pts_us {
                            self.monotonic_bounds = false;
                        }
                    }
                    if let Some(next) = self.groups.get(insert_at + 1) {
                        let cur = &self.groups[insert_at];
                        if cur.max_pts_us > next.max_pts_us || cur.end_pts_us > next.end_pts_us {
                            self.monotonic_bounds = false;
                        }
                    }
                }
            } else if let Some(idx) = self.find_active_group_index(target_group_id) {
                let prev_key = (self.groups[idx].start_pts_us, self.groups[idx].start_dts_us);
                if frame_pts < self.groups[idx].keyframe().pts_us {
                    self.has_open_gop = true;
                }
                self.groups[idx].push(frame);
                let new_key = (self.groups[idx].start_pts_us, self.groups[idx].start_dts_us);
                if new_key != prev_key {
                    self.sort_groups();
                } else if self.monotonic_bounds {
                    if let Some(next) = self.groups.get(idx + 1) {
                        let cur = &self.groups[idx];
                        if cur.max_pts_us > next.max_pts_us || cur.end_pts_us > next.end_pts_us {
                            self.monotonic_bounds = false;
                        }
                    }
                }
            } else {
                // Unreachable because we verified `target_group_id` exists above.
                outcome.frames_dropped += 1;
                continue;
            }

            self.total_bytes = self.total_bytes.saturating_add(frame_bytes);
            self.total_frames = self.total_frames.saturating_add(1);
            outcome.frames_added += 1;

            // Step 1.18–1.20: advance continuity trackers.
            self.last_decode_timestamp_us = Some(frame_dts);
            self.last_frame_duration_us = Some(frame_dur);
            self.highest_end_timestamp_us = Some(match self.highest_end_timestamp_us {
                Some(prev) => prev.max(frame_end_pts),
                None => frame_end_pts,
            });
        }

        outcome
    }

    /// Estimate how many existing bytes would be evicted by overlap replacement
    /// if `frames` were appended with `(timestamp_offset_us, append_window)`,
    /// without mutating this buffer.
    fn estimate_overlap_eviction_bytes(
        &self,
        frames: &[CodedFrame],
        timestamp_offset_us: i64,
        append_window: (i64, i64),
    ) -> usize {
        let (window_start_us, window_end_us) = append_window;
        if window_start_us >= window_end_us || frames.is_empty() || self.groups.is_empty() {
            return 0;
        }
        let mut ranges: Vec<(i64, i64)> = Vec::with_capacity(frames.len());
        let mut min_start = i64::MAX;
        let mut max_end = i64::MIN;
        for frame in frames {
            let pts = frame.pts_us.saturating_add(timestamp_offset_us);
            let dur = frame.duration_us.max(0);
            let end = pts.saturating_add(dur);
            if pts < window_start_us
                || pts >= window_end_us
                || (window_end_us < i64::MAX && end > window_end_us)
            {
                continue;
            }
            min_start = min_start.min(pts);
            max_end = max_end.max(end);
            ranges.push((pts, end));
        }
        if ranges.is_empty() {
            return 0;
        }

        let start_group = if self.monotonic_bounds {
            self.groups.partition_point(|g| g.max_pts_us < min_start)
        } else {
            0
        };

        let mut evicted = 0usize;
        for group in &self.groups[start_group..] {
            if group.start_pts_us > max_end {
                break;
            }
            if group.max_pts_us < min_start {
                continue;
            }
            let mut cut_idx: Option<usize> = None;
            for (idx, existing) in group.frames.iter().enumerate() {
                if ranges
                    .iter()
                    .any(|&(s, e)| frame_pts_in_removal_interval(existing.pts_us, s, e))
                {
                    cut_idx = Some(idx);
                    break;
                }
            }
            if let Some(cut) = cut_idx {
                let removed: usize = group.frames[cut..].iter().map(CodedFrame::byte_size).sum();
                evicted = evicted.saturating_add(removed);
            }
        }
        evicted
    }

    /// Remove coded frames in `[start_us, end_us)` (and their decode-order
    /// dependents within each GOP) from all groups except `exclude_group_id`.
    fn remove_overlapping_other_groups(
        &mut self,
        exclude_group_id: u64,
        start_us: i64,
        end_us: i64,
    ) -> usize {
        if self.groups.is_empty() {
            return 0;
        }
        // Fast O(1) bailout when appending strictly past all existing frames.
        if self.monotonic_bounds {
            if let Some(last) = self.groups.last() {
                if last.max_pts_us < start_us {
                    return 0;
                }
            }
        }

        let mut bytes_removed = 0usize;
        let mut mutated = false;
        let mut order_changed = false;
        let mut idx = if self.monotonic_bounds {
            self.groups.partition_point(|g| g.max_pts_us < start_us)
        } else {
            0
        };
        while idx < self.groups.len() {
            if self.groups[idx].id == exclude_group_id {
                idx += 1;
                continue;
            }

            if (end_us > start_us && self.groups[idx].start_pts_us >= end_us)
                || (end_us == start_us && self.groups[idx].start_pts_us > start_us)
            {
                // Since `self.groups` is always sorted by `start_pts_us`, no
                // later group can overlap `[start_us, end_us)`.
                break;
            }
            if self.groups[idx].max_pts_us < start_us {
                idx += 1;
                continue;
            }

            let cut_idx = self.groups[idx]
                .frames
                .iter()
                .position(|f| frame_pts_in_removal_interval(f.pts_us, start_us, end_us));

            match cut_idx {
                None => {
                    idx += 1;
                },
                Some(0) => {
                    let removed = self.groups.remove(idx);
                    mutated = true;
                    self.active_group_idx = None;
                    bytes_removed = bytes_removed.saturating_add(removed.byte_size);
                    self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                    self.total_frames = self.total_frames.saturating_sub(removed.frames.len());
                    if self.active_group_id == Some(removed.id) {
                        self.active_group_id = None;
                    }
                },
                Some(cut) => {
                    let group = &mut self.groups[idx];
                    let old_key = (group.start_pts_us, group.start_dts_us);
                    let old_bytes = group.byte_size;
                    let old_frames = group.frames.len();
                    group.frames.truncate(cut);
                    if group.frames.capacity() > 64
                        && group.frames.len() * 4 < group.frames.capacity()
                    {
                        group.frames.shrink_to_fit();
                    }
                    group.recompute_bounds();
                    mutated = true;
                    if (group.start_pts_us, group.start_dts_us) != old_key {
                        order_changed = true;
                    }
                    let delta_bytes = old_bytes.saturating_sub(group.byte_size);
                    let delta_frames = old_frames.saturating_sub(group.frames.len());
                    bytes_removed = bytes_removed.saturating_add(delta_bytes);
                    self.total_bytes = self.total_bytes.saturating_sub(delta_bytes);
                    self.total_frames = self.total_frames.saturating_sub(delta_frames);
                    idx += 1;
                },
            }
        }
        if order_changed {
            self.sort_groups();
        } else if mutated {
            self.recompute_invariants();
            self.maybe_shrink_groups();
        }
        bytes_removed
    }

    fn sort_groups(&mut self) {
        self.groups
            .sort_by_key(|g| (g.start_pts_us, g.start_dts_us, g.id));
        self.active_group_idx = None;
        self.recompute_invariants();
    }

    /// Merged contiguous buffered presentation intervals in microseconds.
    pub fn buffered_ranges_us(&self) -> Vec<(i64, i64)> {
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for group in &self.groups {
            if group.end_pts_us <= group.start_pts_us {
                continue;
            }
            if let Some(last) = ranges.last_mut() {
                if group.start_pts_us <= last.1.saturating_add(self.continuous_gap_tolerance_us) {
                    last.1 = last.1.max(group.end_pts_us);
                    continue;
                }
            }
            ranges.push((group.start_pts_us, group.end_pts_us));
        }
        ranges
    }

    /// Merged contiguous buffered presentation intervals in seconds.
    pub fn buffered_ranges(&self) -> Vec<(f64, f64)> {
        self.buffered_ranges_us()
            .into_iter()
            .map(|(s, e)| (us_to_secs(s), us_to_secs(e)))
            .collect()
    }

    /// Merged contiguous buffered presentation intervals as `std::ops::Range<f64>`
    /// (matching `servo_media_player::Player::buffered`).
    pub fn buffered_time_ranges(&self) -> Vec<Range<f64>> {
        self.buffered_ranges_us()
            .into_iter()
            .map(|(s, e)| us_to_secs(s)..us_to_secs(e))
            .collect()
    }

    /// W3C MSE Coded Frame Removal Algorithm (§3.5.9).
    ///
    /// Removes all coded frames with presentation timestamps in
    /// `[start_us, end_us)` together with any subsequent non-keyframe
    /// dependents in the same GOP, strictly preserving keyframe-safe GOP
    /// integrity. Returns the number of compressed payload bytes freed.
    pub fn remove_range(&mut self, start_us: i64, end_us: i64) -> usize {
        if start_us >= end_us || self.groups.is_empty() {
            return 0;
        }

        let mut bytes_removed = 0usize;
        let mut active_touched = false;
        let mut order_changed = false;
        let mut mutated = false;
        let mut idx = if self.monotonic_bounds {
            self.groups.partition_point(|g| g.max_pts_us < start_us)
        } else {
            0
        };

        while idx < self.groups.len() {
            if self.groups[idx].start_pts_us >= end_us {
                break;
            }
            // Fast skip when the group's PTS span does not intersect `[start_us, end_us)`.
            if self.groups[idx].max_pts_us < start_us {
                idx += 1;
                continue;
            }

            let cut_idx = self.groups[idx]
                .frames
                .iter()
                .position(|f| f.pts_us >= start_us && f.pts_us < end_us);

            match cut_idx {
                None => {
                    idx += 1;
                },
                Some(0) => {
                    let removed = self.groups.remove(idx);
                    mutated = true;
                    self.active_group_idx = None;
                    if self.active_group_id == Some(removed.id) {
                        active_touched = true;
                    }
                    bytes_removed = bytes_removed.saturating_add(removed.byte_size);
                    self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                    self.total_frames = self.total_frames.saturating_sub(removed.frames.len());
                },
                Some(cut) => {
                    let group = &mut self.groups[idx];
                    if self.active_group_id == Some(group.id) {
                        active_touched = true;
                    }
                    let old_key = (group.start_pts_us, group.start_dts_us);
                    let old_bytes = group.byte_size;
                    let old_frames = group.frames.len();
                    group.frames.truncate(cut);
                    if group.frames.capacity() > 64
                        && group.frames.len() * 4 < group.frames.capacity()
                    {
                        group.frames.shrink_to_fit();
                    }
                    group.recompute_bounds();
                    mutated = true;
                    if (group.start_pts_us, group.start_dts_us) != old_key {
                        order_changed = true;
                    }
                    let delta_bytes = old_bytes.saturating_sub(group.byte_size);
                    let delta_frames = old_frames.saturating_sub(group.frames.len());
                    bytes_removed = bytes_removed.saturating_add(delta_bytes);
                    self.total_bytes = self.total_bytes.saturating_sub(delta_bytes);
                    self.total_frames = self.total_frames.saturating_sub(delta_frames);
                    idx += 1;
                },
            }
        }

        if order_changed {
            self.sort_groups();
        } else if mutated {
            self.recompute_invariants();
        }
        if mutated {
            self.maybe_shrink_groups();
        }
        if active_touched {
            self.reset_parser_state();
        }
        bytes_removed
    }

    /// Playhead-aware MSE quota eviction (W3C MSE §3.5.12).
    ///
    /// Evicts whole keyframe-aligned GOPs farthest from `current_time_us` first
    /// (breaking distance ties by evicting already-played past GOPs before
    /// upcoming future GOPs) until `byte_size() <= max_bytes` or only the
    /// active playhead GOP covering `current_time_us` remains. Never evicts the
    /// active playhead GOP. Returns the total compressed bytes freed.
    pub fn evict_for_quota(&mut self, max_bytes: usize, current_time_us: i64) -> usize {
        if self.total_bytes <= max_bytes || self.groups.is_empty() {
            return 0;
        }

        let mut bytes_evicted = 0usize;
        let mut active_evicted = false;

        if self.monotonic_bounds {
            // When `start_pts_us` and `end_pts_us` are monotonic across GOPs,
            // the non-playhead GOP farthest from `current_time_us` is always one
            // of the two endpoints (`front_drop` or `groups.len() - 1`).
            // Batch front removals into a single `drain(..front_drop)` so
            // evicting hundreds of audio groups executes one `memmove` instead
            // of O(K * G) shifts.
            let mut front_drop = 0usize;
            while self.total_bytes > max_bytes && front_drop < self.groups.len() {
                let back_idx = self.groups.len() - 1;
                let front_eligible = !self.groups[front_drop].contains_time_us(current_time_us);
                let back_eligible = !self.groups[back_idx].contains_time_us(current_time_us);

                let evict_front = match (front_eligible, back_eligible) {
                    (false, false) => break,
                    (true, false) => true,
                    (false, true) => false,
                    (true, true) if front_drop == back_idx => true,
                    (true, true) => {
                        let a = &self.groups[front_drop];
                        let b = &self.groups[back_idx];
                        let (dist_a, past_a) = a.distance_from_playhead(current_time_us);
                        let (dist_b, past_b) = b.distance_from_playhead(current_time_us);
                        let ord = dist_a
                            .cmp(&dist_b)
                            .then_with(|| past_a.cmp(&past_b))
                            .then_with(|| b.start_pts_us.cmp(&a.start_pts_us));
                        // Match `Iterator::max_by` (which returns the later
                        // element on `Ordering::Equal`).
                        ord == std::cmp::Ordering::Greater
                    },
                };

                if evict_front {
                    let g = &self.groups[front_drop];
                    if self.active_group_id == Some(g.id) {
                        active_evicted = true;
                    }
                    bytes_evicted = bytes_evicted.saturating_add(g.byte_size);
                    self.total_bytes = self.total_bytes.saturating_sub(g.byte_size);
                    self.total_frames = self.total_frames.saturating_sub(g.frames.len());
                    front_drop += 1;
                } else if let Some(removed) = self.groups.pop() {
                    if self.active_group_id == Some(removed.id) {
                        active_evicted = true;
                    }
                    bytes_evicted = bytes_evicted.saturating_add(removed.byte_size);
                    self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                    self.total_frames = self.total_frames.saturating_sub(removed.frames.len());
                }
            }
            if front_drop > 0 {
                self.groups.drain(..front_drop);
                self.active_group_idx = self
                    .active_group_idx
                    .and_then(|idx| idx.checked_sub(front_drop));
            }
            if let Some(idx) = self.active_group_idx {
                if idx >= self.groups.len() {
                    self.active_group_idx = None;
                }
            }
        } else {
            while self.total_bytes > max_bytes {
                let candidate = self
                    .groups
                    .iter()
                    .enumerate()
                    .filter(|(_, g)| !g.contains_time_us(current_time_us))
                    .max_by(|(_, a), (_, b)| {
                        let (dist_a, past_a) = a.distance_from_playhead(current_time_us);
                        let (dist_b, past_b) = b.distance_from_playhead(current_time_us);
                        dist_a
                            .cmp(&dist_b)
                            .then_with(|| past_a.cmp(&past_b))
                            .then_with(|| b.start_pts_us.cmp(&a.start_pts_us))
                    })
                    .map(|(idx, _)| idx);

                let Some(victim_idx) = candidate else {
                    break;
                };

                let removed = self.groups.remove(victim_idx);
                self.active_group_idx = None;
                if self.active_group_id == Some(removed.id) {
                    active_evicted = true;
                }
                bytes_evicted = bytes_evicted.saturating_add(removed.byte_size);
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                self.total_frames = self.total_frames.saturating_sub(removed.frames.len());
            }
            self.recompute_invariants();
        }

        if bytes_evicted > 0 {
            self.maybe_shrink_groups();
        }
        if active_evicted {
            self.reset_parser_state();
        }
        bytes_evicted
    }

    /// Return the frame with the earliest presentation timestamp `>= pos_us`,
    /// handling B-frame reordering within GOPs accurately.
    pub fn next_frame_at_or_after(&self, pos_us: i64) -> Option<&CodedFrame> {
        let start_idx = if self.monotonic_bounds {
            self.groups.partition_point(|g| g.max_pts_us < pos_us)
        } else {
            0
        };
        let mut best: Option<&CodedFrame> = None;
        for group in &self.groups[start_idx..] {
            if group.max_pts_us < pos_us {
                continue;
            }
            if let Some(current_best) = best {
                if group.start_pts_us > current_best.pts_us {
                    break;
                }
            }
            for frame in &group.frames {
                if frame.pts_us >= pos_us {
                    let replace = match best {
                        None => true,
                        Some(current) => {
                            (frame.pts_us, frame.dts_us) < (current.pts_us, current.dts_us)
                        },
                    };
                    if replace {
                        best = Some(frame);
                    }
                }
            }
        }
        best
    }

    /// Return the latest random access point (keyframe) with `pts_us <= pos_us`
    /// for instant seek preroll.
    pub fn keyframe_at_or_before(&self, pos_us: i64) -> Option<&CodedFrame> {
        let upper = self.groups.partition_point(|g| g.start_pts_us <= pos_us);
        if !self.has_open_gop {
            return self.groups[..upper].last().map(CodedFrameGroup::keyframe);
        }
        let mut best: Option<&CodedFrame> = None;
        for group in self.groups[..upper].iter().rev() {
            if let Some(current) = best {
                if self.monotonic_bounds && group.max_pts_us < current.pts_us {
                    break;
                }
            }
            let kf = group.keyframe();
            if kf.pts_us <= pos_us {
                let replace = match best {
                    None => true,
                    Some(current) => (kf.pts_us, kf.dts_us) > (current.pts_us, current.dts_us),
                };
                if replace {
                    best = Some(kf);
                }
            }
        }
        best
    }

    /// Return the GOP whose presentation interval covers `pos_us`, if any.
    pub fn group_containing(&self, pos_us: i64) -> Option<&CodedFrameGroup> {
        let upper = self.groups.partition_point(|g| g.start_pts_us <= pos_us);
        for group in self.groups[..upper].iter().rev() {
            if group.contains_time_us(pos_us) {
                return Some(group);
            }
        }
        None
    }

    /// Return the full keyframe-rooted decode sequence (`&[CodedFrame]` in
    /// decode order) needed to decode up to `pos_us` accurately.
    pub fn decode_frames_for_seek(&self, pos_us: i64) -> Option<&[CodedFrame]> {
        self.group_containing(pos_us).map(CodedFrameGroup::frames)
    }
}

/// Whether an existing frame with presentation timestamp `existing_pts` falls
/// inside the removal window `[start_us, end_us)` (treating a zero-length
/// window `[t, t)` as matching `existing_pts == t`).
#[inline]
fn frame_pts_in_removal_interval(existing_pts: i64, start_us: i64, end_us: i64) -> bool {
    if start_us < end_us {
        existing_pts >= start_us && existing_pts < end_us
    } else {
        existing_pts == start_us
    }
}

/// Intersect two sorted, merged microsecond interval lists (`a ∩ b`).
pub fn intersect_ranges_us(a: &[(i64, i64)], b: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            if let Some(last) = out.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                } else {
                    out.push((start, end));
                }
            } else {
                out.push((start, end));
            }
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Intersect two sorted, merged second-unit interval lists (`a ∩ b`).
pub fn intersect_ranges(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            if let Some(last) = out.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                } else {
                    out.push((start, end));
                }
            } else {
                out.push((start, end));
            }
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

#[inline]
fn us_to_secs(us: i64) -> f64 {
    us as f64 / MICROS_PER_SECOND as f64
}

fn secs_to_us(secs: f64) -> Option<i64> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    let scaled = (secs * MICROS_PER_SECOND as f64).round();
    // Largest f64 strictly representable below `i64::MAX` is ~9.223e18.
    if !scaled.is_finite() || scaled >= 9_223_372_036_854_774_784.0 {
        return None;
    }
    Some(scaled as i64)
}

/// Metadata tracked for each `SourceBuffer` stream registered with
/// [`RustMseEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MseStreamInfo {
    pub id: u64,
    pub mime: String,
    pub container: MseContainerFormat,
    pub kind: Option<MseTrackKind>,
    pub timestamp_offset_us: i64,
    pub append_window_us: (i64, i64),
    pub ended: bool,
}

/// Result of an A/V seek performed against [`RustMseEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MseSeekResult {
    pub target_us: i64,
    pub video_keyframe_us: Option<i64>,
    pub video_next_frame_us: Option<i64>,
    pub audio_keyframe_us: Option<i64>,
    pub audio_next_frame_us: Option<i64>,
    /// `true` when `target_us` lies inside the intersected active buffered
    /// timeline and playback can preroll locally without requesting more bytes.
    pub buffered: bool,
}

/// Pure-Rust MSE coordinator managing active video and audio [`TrackBuffer`]s,
/// `SourceBuffer` stream registration, container sniffing, strict per-track
/// RAM quota enforcement, A/V seek planning, and W3C MSE buffered range
/// intersection.
#[derive(Clone, Debug)]
pub struct RustMseEngine {
    streams: FxHashMap<u64, MseStreamInfo>,
    video: TrackBuffer,
    audio: TrackBuffer,
    video_active: bool,
    audio_active: bool,
    quota: MseQuotaConfig,
    current_time_us: i64,
    duration_us: Option<i64>,
    ready_state: MseReadyState,
}

impl Default for RustMseEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RustMseEngine {
    /// Create a new open MSE engine with default quotas (64 MiB video + 12 MiB audio).
    pub fn new() -> Self {
        Self::with_quota(MseQuotaConfig::default())
    }

    /// Create a new open MSE engine with explicit per-track quotas.
    pub fn with_quota(quota: MseQuotaConfig) -> Self {
        Self {
            streams: FxHashMap::default(),
            video: TrackBuffer::new(),
            audio: TrackBuffer::new(),
            video_active: false,
            audio_active: false,
            quota,
            current_time_us: 0,
            duration_us: None,
            ready_state: MseReadyState::Open,
        }
    }

    #[inline]
    pub fn quota(&self) -> MseQuotaConfig {
        self.quota
    }

    #[inline]
    pub fn set_quota(&mut self, quota: MseQuotaConfig) {
        self.quota = quota;
    }

    #[inline]
    pub fn ready_state(&self) -> MseReadyState {
        self.ready_state
    }

    #[inline]
    pub fn current_time_us(&self) -> i64 {
        self.current_time_us
    }

    #[inline]
    pub fn set_current_time_us(&mut self, pos_us: i64) {
        self.current_time_us = pos_us.max(0);
    }

    #[inline]
    pub fn duration_us(&self) -> Option<i64> {
        self.duration_us
    }

    #[inline]
    pub fn set_duration_us(&mut self, duration_us: Option<i64>) {
        self.duration_us = duration_us.map(|d| d.max(0));
    }

    #[inline]
    pub fn set_video_active(&mut self, active: bool) {
        self.video_active = active;
    }

    #[inline]
    pub fn is_video_active(&self) -> bool {
        self.video_active
    }

    #[inline]
    pub fn set_audio_active(&mut self, active: bool) {
        self.audio_active = active;
    }

    #[inline]
    pub fn is_audio_active(&self) -> bool {
        self.audio_active
    }

    #[inline]
    pub fn video_track(&self) -> &TrackBuffer {
        &self.video
    }

    #[inline]
    pub fn video_track_mut(&mut self) -> &mut TrackBuffer {
        &mut self.video
    }

    #[inline]
    pub fn audio_track(&self) -> &TrackBuffer {
        &self.audio
    }

    #[inline]
    pub fn audio_track_mut(&mut self) -> &mut TrackBuffer {
        &mut self.audio
    }

    #[inline]
    pub fn stream(&self, id: u64) -> Option<&MseStreamInfo> {
        self.streams.get(&id)
    }

    #[inline]
    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    /// Total compressed coded-frame bytes retained across video + audio tracks.
    #[inline]
    pub fn total_buffered_bytes(&self) -> usize {
        self.video
            .byte_size()
            .saturating_add(self.audio.byte_size())
    }

    /// Register a `SourceBuffer` byte stream (mirroring `Player::add_stream`),
    /// sniffing its container format and activating its track kind from `mime`.
    pub fn add_stream(&mut self, id: u64, mime: &str) -> Result<MseContainerFormat, MseError> {
        if self.streams.contains_key(&id) {
            return Err(MseError::StreamAlreadyExists(id));
        }
        if self.streams.len() >= DEFAULT_MAX_STREAMS {
            return Err(MseError::TooManyStreams);
        }
        let container = sniff_container_from_mime(mime);
        let kind = track_kind_from_mime(mime);
        match kind {
            Some(MseTrackKind::Video) => self.video_active = true,
            Some(MseTrackKind::Audio) => self.audio_active = true,
            None => {},
        }
        self.streams.insert(
            id,
            MseStreamInfo {
                id,
                mime: mime.to_owned(),
                container,
                kind,
                timestamp_offset_us: 0,
                append_window_us: (0, i64::MAX),
                ended: false,
            },
        );
        if self.ready_state == MseReadyState::Closed {
            self.ready_state = MseReadyState::Open;
        }
        Ok(container)
    }

    /// Unregister a `SourceBuffer` byte stream (mirroring `Player::remove_stream`).
    pub fn remove_stream(&mut self, id: u64) -> bool {
        let Some(removed) = self.streams.remove(&id) else {
            return false;
        };
        if let Some(kind) = removed.kind {
            let still_has_kind = self.streams.values().any(|s| s.kind == Some(kind));
            if !still_has_kind {
                match kind {
                    MseTrackKind::Video => {
                        self.video.clear();
                        self.video_active = false;
                    },
                    MseTrackKind::Audio => {
                        self.audio.clear();
                        self.audio_active = false;
                    },
                }
            }
        }
        if self.streams.is_empty() && self.streams.capacity() > 0 {
            self.streams.shrink_to_fit();
        }
        true
    }

    /// Sniff container bytes arriving on stream `id` (`fMP4` vs `WebM`) and
    /// record the detected format on the stream entry.
    pub fn sniff_stream_bytes(
        &mut self,
        id: u64,
        data: &[u8],
    ) -> Result<MseContainerFormat, MseError> {
        let stream = self
            .streams
            .get_mut(&id)
            .ok_or(MseError::UnknownStream(id))?;
        let detected = sniff_container_format(data);
        if detected == MseContainerFormat::Unknown {
            if stream.container != MseContainerFormat::Unknown {
                return Ok(stream.container);
            }
            return Err(MseError::UnsupportedContainer);
        }
        stream.container = detected;
        Ok(detected)
    }

    /// Reopen an `Ended` MediaSource back to `Open` (per W3C MSE §3.5.1 when
    /// new data is appended after `endOfStream()`).
    pub fn reopen(&mut self) {
        if self.ready_state == MseReadyState::Ended {
            self.ready_state = MseReadyState::Open;
            for stream in self.streams.values_mut() {
                stream.ended = false;
            }
        }
    }

    /// Mark the MediaSource as ended (W3C MSE `endOfStream()`).
    pub fn end_of_stream(&mut self) {
        self.ready_state = MseReadyState::Ended;
        for stream in self.streams.values_mut() {
            stream.ended = true;
        }
        let highest = self.highest_active_end_us();
        if let Some(end) = highest {
            self.duration_us = Some(self.duration_us.map_or(end, |d| d.max(end)));
        }
    }

    /// Append coded frames to either the video or audio [`TrackBuffer`],
    /// enforcing that track's quota (evicting farthest-from-playhead GOPs first
    /// while keeping the active playhead GOP intact).
    pub fn append_frames(
        &mut self,
        kind: MseTrackKind,
        frames: Vec<CodedFrame>,
        timestamp_offset_us: i64,
        append_window: (i64, i64),
    ) -> Result<AppendOutcome, MseError> {
        self.reopen();

        let (quota_bytes, current_time_us) = (
            match kind {
                MseTrackKind::Video => self.quota.video_max_bytes,
                MseTrackKind::Audio => self.quota.audio_max_bytes,
            },
            self.current_time_us,
        );

        let incoming_bytes: usize = frames
            .iter()
            .filter(|f| {
                let pts = f.pts_us.saturating_add(timestamp_offset_us);
                let end = pts.saturating_add(f.duration_us.max(0));
                append_window.0 < append_window.1
                    && pts >= append_window.0
                    && pts < append_window.1
                    && (append_window.1 == i64::MAX || end <= append_window.1)
            })
            .map(CodedFrame::byte_size)
            .sum();

        if incoming_bytes > quota_bytes {
            return Err(MseError::QuotaExceeded {
                track_kind: kind,
                required_bytes: incoming_bytes,
                quota_bytes,
            });
        }

        let track = match kind {
            MseTrackKind::Video => {
                self.video_active = true;
                &mut self.video
            },
            MseTrackKind::Audio => {
                self.audio_active = true;
                &mut self.audio
            },
        };

        let mut pre_evicted = 0usize;
        if track.byte_size().saturating_add(incoming_bytes) > quota_bytes {
            let target_before_append = quota_bytes.saturating_sub(incoming_bytes);
            pre_evicted = track.evict_for_quota(target_before_append, current_time_us);

            if track.byte_size().saturating_add(incoming_bytes) > quota_bytes {
                // Account for bytes that will be freed in-place by overlap
                // replacement (e.g. ABR switch replacing the playhead GOP).
                let overlap_freed = track.estimate_overlap_eviction_bytes(
                    &frames,
                    timestamp_offset_us,
                    append_window,
                );
                let projected = track
                    .byte_size()
                    .saturating_sub(overlap_freed)
                    .saturating_add(incoming_bytes);
                if projected > quota_bytes {
                    return Err(MseError::QuotaExceeded {
                        track_kind: kind,
                        required_bytes: projected,
                        quota_bytes,
                    });
                }
            }
        }

        let mut outcome = track.append_frames(frames, timestamp_offset_us, append_window);
        let post_evicted = track.evict_for_quota(quota_bytes, current_time_us);
        outcome.bytes_evicted = outcome
            .bytes_evicted
            .saturating_add(pre_evicted)
            .saturating_add(post_evicted);

        if let Some(end) = track.highest_end_timestamp_us() {
            self.duration_us = Some(self.duration_us.map_or(end, |d| d.max(end)));
        }
        Ok(outcome)
    }

    /// Convenience helper to append video frames with quota enforcement.
    pub fn append_video_frames(
        &mut self,
        frames: Vec<CodedFrame>,
        timestamp_offset_us: i64,
        append_window: (i64, i64),
    ) -> Result<AppendOutcome, MseError> {
        self.append_frames(
            MseTrackKind::Video,
            frames,
            timestamp_offset_us,
            append_window,
        )
    }

    /// Convenience helper to append audio frames with quota enforcement.
    pub fn append_audio_frames(
        &mut self,
        frames: Vec<CodedFrame>,
        timestamp_offset_us: i64,
        append_window: (i64, i64),
    ) -> Result<AppendOutcome, MseError> {
        self.append_frames(
            MseTrackKind::Audio,
            frames,
            timestamp_offset_us,
            append_window,
        )
    }

    /// Remove coded frames in `[start_us, end_us)` from a single track buffer,
    /// preserving keyframe-safe GOP integrity.
    pub fn remove_range(
        &mut self,
        kind: MseTrackKind,
        start_us: i64,
        end_us: i64,
    ) -> Result<usize, MseError> {
        if start_us < 0 || start_us >= end_us {
            return Err(MseError::InvalidRange { start_us, end_us });
        }
        let track = match kind {
            MseTrackKind::Video => &mut self.video,
            MseTrackKind::Audio => &mut self.audio,
        };
        Ok(track.remove_range(start_us, end_us))
    }

    /// Remove coded frames in `[start_us, end_us)` from both video and audio
    /// track buffers.
    pub fn remove_range_all(&mut self, start_us: i64, end_us: i64) -> Result<usize, MseError> {
        if start_us < 0 || start_us >= end_us {
            return Err(MseError::InvalidRange { start_us, end_us });
        }
        let video_freed = self.video.remove_range(start_us, end_us);
        let audio_freed = self.audio.remove_range(start_us, end_us);
        Ok(video_freed.saturating_add(audio_freed))
    }

    /// Run playhead-aware quota eviction across both video and audio tracks.
    /// Returns `(video_bytes_evicted, audio_bytes_evicted)`.
    pub fn evict_all_for_quota(&mut self) -> (usize, usize) {
        let video_evicted = self
            .video
            .evict_for_quota(self.quota.video_max_bytes, self.current_time_us);
        let audio_evicted = self
            .audio
            .evict_for_quota(self.quota.audio_max_bytes, self.current_time_us);
        (video_evicted, audio_evicted)
    }

    /// Plan an A/V seek to `target_us`, updating `current_time_us` and
    /// returning the video/audio keyframe preroll points and next frames.
    pub fn seek(&mut self, target_us: i64) -> Result<MseSeekResult, MseError> {
        if target_us < 0 {
            return Err(MseError::InvalidSeekPosition);
        }
        self.current_time_us = target_us;

        let video_keyframe_us = if self.video_active {
            self.video
                .keyframe_at_or_before(target_us)
                .map(|f| f.pts_us)
        } else {
            None
        };
        let video_next_frame_us = if self.video_active {
            self.video
                .next_frame_at_or_after(target_us)
                .map(|f| f.pts_us)
        } else {
            None
        };
        let audio_keyframe_us = if self.audio_active {
            self.audio
                .keyframe_at_or_before(target_us)
                .map(|f| f.pts_us)
        } else {
            None
        };
        let audio_next_frame_us = if self.audio_active {
            self.audio
                .next_frame_at_or_after(target_us)
                .map(|f| f.pts_us)
        } else {
            None
        };

        let buffered = self
            .buffered_us()
            .iter()
            .any(|&(s, e)| target_us >= s && target_us < e);

        Ok(MseSeekResult {
            target_us,
            video_keyframe_us,
            video_next_frame_us,
            audio_keyframe_us,
            audio_next_frame_us,
            buffered,
        })
    }

    /// Plan an A/V seek to `target_secs` (rejecting NaN, infinity, and negative
    /// timestamps).
    pub fn seek_seconds(&mut self, target_secs: f64) -> Result<MseSeekResult, MseError> {
        let target_us = secs_to_us(target_secs).ok_or(MseError::InvalidSeekPosition)?;
        self.seek(target_us)
    }

    fn highest_active_end_us(&self) -> Option<i64> {
        let mut highest: Option<i64> = None;
        if self.video_active {
            if let Some(&(_, end)) = self.video.buffered_ranges_us().last() {
                highest = Some(highest.map_or(end, |h| h.max(end)));
            }
        }
        if self.audio_active {
            if let Some(&(_, end)) = self.audio.buffered_ranges_us().last() {
                highest = Some(highest.map_or(end, |h| h.max(end)));
            }
        }
        highest
    }

    /// W3C MSE `HTMLMediaElement.buffered` intersection across all active
    /// tracks in microseconds.
    ///
    /// Per W3C MSE §2.3:
    /// - If no tracks are active, returns an empty list.
    /// - If only video or only audio is active, returns that track's merged
    ///   ranges.
    /// - If both video and audio are active, returns `video ∩ audio`.
    /// - When `ready_state == MseReadyState::Ended`, extends each non-empty
    ///   active track's final range end to the highest end time across active
    ///   tracks before intersecting (preventing A/V tail skew stalls).
    pub fn buffered_us(&self) -> Vec<(i64, i64)> {
        let mut active: Vec<Vec<(i64, i64)>> = Vec::with_capacity(2);
        if self.video_active {
            active.push(self.video.buffered_ranges_us());
        }
        if self.audio_active {
            active.push(self.audio.buffered_ranges_us());
        }
        if active.is_empty() {
            return Vec::new();
        }

        let Some(highest_end) = active
            .iter()
            .filter_map(|ranges| ranges.last().map(|&(_, end)| end))
            .max()
        else {
            return Vec::new();
        };

        if self.ready_state == MseReadyState::Ended {
            for ranges in &mut active {
                if let Some(last) = ranges.last_mut() {
                    last.1 = last.1.max(highest_end);
                }
            }
        }

        let mut iter = active.into_iter();
        let mut intersection = iter.next().unwrap_or_default();
        for ranges in iter {
            intersection = intersect_ranges_us(&intersection, &ranges);
        }
        intersection
    }

    /// W3C MSE `HTMLMediaElement.buffered` intersection in seconds.
    pub fn buffered(&self) -> Vec<(f64, f64)> {
        self.buffered_us()
            .into_iter()
            .map(|(s, e)| (us_to_secs(s), us_to_secs(e)))
            .collect()
    }

    /// W3C MSE `HTMLMediaElement.buffered` intersection as `Vec<Range<f64>>`
    /// matching `servo_media_player::Player::buffered`.
    pub fn buffered_time_ranges(&self) -> Vec<Range<f64>> {
        self.buffered_us()
            .into_iter()
            .map(|(s, e)| us_to_secs(s)..us_to_secs(e))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(
        track_id: u32,
        pts_us: i64,
        dts_us: i64,
        duration_us: i64,
        is_keyframe: bool,
        payload_len: usize,
        fill: u8,
    ) -> CodedFrame {
        CodedFrame {
            track_id,
            pts_us,
            dts_us,
            duration_us,
            is_keyframe,
            data: vec![fill; payload_len].into(),
        }
    }

    /// Build a 1-keyframe + `(frames_per_gop - 1)` P-frame GOP starting at
    /// `start_us`, each frame lasting `frame_dur_us` and holding `frame_bytes`.
    fn make_gop(
        track_id: u32,
        start_us: i64,
        frames_per_gop: usize,
        frame_dur_us: i64,
        frame_bytes: usize,
        fill: u8,
    ) -> Vec<CodedFrame> {
        (0..frames_per_gop)
            .map(|i| {
                let ts = start_us + (i as i64) * frame_dur_us;
                make_frame(track_id, ts, ts, frame_dur_us, i == 0, frame_bytes, fill)
            })
            .collect()
    }

    #[test]
    fn out_of_order_segment_appends_merge_contiguously() {
        let mut track = TrackBuffer::new();
        let window = (0, i64::MAX);

        // Append segment 2 ([4s, 8s)) first, then segment 0 ([0s, 2s)), then
        // segment 1 ([2s, 4s)) filling the middle gap.
        let seg2 = make_gop(1, 4_000_000, 4, 1_000_000, 256, 2);
        let out2 = track.append_frames(seg2, 0, window);
        assert_eq!(out2.frames_added, 4);
        assert!(!out2.discontinuity_detected);
        assert_eq!(track.buffered_ranges(), vec![(4.0, 8.0)]);

        let seg0 = make_gop(1, 0, 2, 1_000_000, 256, 0);
        let out0 = track.append_frames(seg0, 0, window);
        assert_eq!(out0.frames_added, 2);
        assert!(out0.discontinuity_detected);
        assert_eq!(track.buffered_ranges(), vec![(0.0, 2.0), (4.0, 8.0)]);

        let seg1 = make_gop(1, 2_000_000, 2, 1_000_000, 256, 1);
        let out1 = track.append_frames(seg1, 0, window);
        assert_eq!(out1.frames_added, 2);
        assert_eq!(track.buffered_ranges(), vec![(0.0, 8.0)]);
        assert_eq!(track.group_count(), 3);
        assert_eq!(track.frame_count(), 8);
        assert_eq!(track.byte_size(), 8 * 256);
    }

    #[test]
    fn append_window_and_timestamp_offset_clip_safely() {
        let mut track = TrackBuffer::new();
        // Raw frames at 0..4s with +2s offset -> 2..6s.
        // Append window [3s, 5s) clips the keyframe at 2s; non-keyframe at 3s
        // must ALSO be dropped until a keyframe arrives inside the window.
        let gop = make_gop(1, 0, 4, 1_000_000, 100, 0xAA);
        let out = track.append_frames(gop, 2_000_000, (3_000_000, 5_000_000));
        assert_eq!(out.frames_added, 0);
        assert_eq!(out.frames_dropped, 4);
        assert!(track.is_empty());

        // Now append a GOP whose keyframe lands at 3s (inside [3s, 5s)) and
        // extends to 6s: frames at 3s and 4s fit, frame at 5s is clipped.
        let gop2 = make_gop(1, 1_000_000, 3, 1_000_000, 100, 0xBB);
        let out2 = track.append_frames(gop2, 2_000_000, (3_000_000, 5_000_000));
        assert_eq!(out2.frames_added, 2);
        assert_eq!(out2.frames_dropped, 1);
        assert_eq!(track.buffered_ranges(), vec![(3.0, 5.0)]);
    }

    #[test]
    fn overlap_replacement_replaces_gop_and_evicts_stale_dependents() {
        let mut track = TrackBuffer::new();
        let window = (0, i64::MAX);

        // Low-quality 4s GOP [0s, 4s) filled with 0x11, followed by [4s, 8s)
        // filled with 0x22.
        track.append_frames(make_gop(1, 0, 4, 1_000_000, 500, 0x11), 0, window);
        track.append_frames(make_gop(1, 4_000_000, 4, 1_000_000, 500, 0x22), 0, window);
        assert_eq!(track.buffered_ranges(), vec![(0.0, 8.0)]);

        // ABR quality upgrade replaces [0s, 2s) with high-quality 0x99 frames.
        // Old GOP [0s, 4s) had its keyframe at 0s replaced, so its stale
        // dependent frames at 2s and 3s MUST also be evicted (no orphan P-frames).
        let hq = make_gop(1, 0, 2, 1_000_000, 1000, 0x99);
        let out = track.append_frames(hq, 0, window);
        assert_eq!(out.frames_added, 2);
        assert_eq!(out.bytes_evicted, 4 * 500);

        // [0s, 2s) is now HQ (0x99), [2s, 4s) is cleanly gone (dependents evicted),
        // and [4s, 8s) stays intact (0x22).
        assert_eq!(track.buffered_ranges(), vec![(0.0, 2.0), (4.0, 8.0)]);
        assert_eq!(track.keyframe_at_or_before(0).unwrap().data[0], 0x99);
        assert_eq!(
            track.keyframe_at_or_before(5_000_000).unwrap().data[0],
            0x22
        );
        assert_eq!(track.byte_size(), 2 * 1000 + 4 * 500);
    }

    #[test]
    fn mid_gop_overlap_preserves_leading_keyframe_prefix() {
        let mut track = TrackBuffer::new();
        let window = (0, i64::MAX);

        // GOP [0s, 4s): K(0), P(1), P(2), P(3)
        track.append_frames(make_gop(1, 0, 4, 1_000_000, 200, 0x10), 0, window);

        // New keyframe segment at [2s, 4s): truncates old GOP to [K(0), P(1)]
        // and inserts new GOP [K(2), P(3)].
        let out = track.append_frames(make_gop(1, 2_000_000, 2, 1_000_000, 300, 0x20), 0, window);
        assert_eq!(out.bytes_evicted, 2 * 200);
        assert_eq!(track.group_count(), 2);
        assert_eq!(track.buffered_ranges(), vec![(0.0, 4.0)]);
        assert_eq!(track.keyframe_at_or_before(1_500_000).unwrap().pts_us, 0);
        assert_eq!(
            track.keyframe_at_or_before(2_500_000).unwrap().pts_us,
            2_000_000
        );
        assert_eq!(
            track.keyframe_at_or_before(2_500_000).unwrap().data[0],
            0x20
        );
    }

    #[test]
    fn remove_range_preserves_keyframe_safe_gop_integrity() {
        let mut track = TrackBuffer::new();
        let window = (0, i64::MAX);

        // Two 4-frame GOPs: [0, 4s) and [4, 8s).
        track.append_frames(make_gop(1, 0, 4, 1_000_000, 100, 1), 0, window);
        track.append_frames(make_gop(1, 4_000_000, 4, 1_000_000, 100, 2), 0, window);

        // Removing [2s, 3s) punches into GOP 0: P(2s) is removed AND dependent
        // P(3s) is also dropped, leaving keyframe-safe [K(0s), P(1s)] + intact
        // GOP 1 [4s, 8s).
        let freed = track.remove_range(2_000_000, 3_000_000);
        assert_eq!(freed, 200);
        assert_eq!(track.buffered_ranges(), vec![(0.0, 2.0), (4.0, 8.0)]);
        assert!(track.groups().iter().all(|g| g.keyframe().is_keyframe));

        // Removing [4s, 5s) hits GOP 1's keyframe at 4s, so all of GOP 1
        // ([4s, 8s)) must be evicted — never leaving orphan P(5..7s).
        let freed2 = track.remove_range(4_000_000, 5_000_000);
        assert_eq!(freed2, 400);
        assert_eq!(track.buffered_ranges(), vec![(0.0, 2.0)]);
        assert_eq!(track.frame_count(), 2);
        assert_eq!(track.byte_size(), 200);
    }

    #[test]
    fn keyframe_preserving_seek_with_b_frames() {
        let mut track = TrackBuffer::new();
        // Classic I-P-B-B decode order:
        //   I: dts=0,     pts=0,     dur=33_333
        //   P: dts=33333, pts=100000, dur=33_333
        //   B: dts=66666, pts=33333, dur=33_333
        //   B: dts=99999, pts=66666, dur=33_333
        let gop0 = vec![
            make_frame(1, 0, 0, 33_333, true, 400, 0),
            make_frame(1, 100_000, 33_333, 33_333, false, 200, 1),
            make_frame(1, 33_333, 66_666, 33_333, false, 100, 2),
            make_frame(1, 66_666, 99_999, 33_333, false, 100, 3),
        ];
        let gop1 = vec![
            make_frame(1, 200_000, 200_000, 33_333, true, 400, 4),
            make_frame(1, 233_333, 233_333, 33_333, false, 200, 5),
        ];
        track.append_frames(gop0, 0, (0, i64::MAX));
        track.append_frames(gop1, 0, (0, i64::MAX));

        // Seeking to 50ms must start decoding from keyframe at 0us, and the
        // next presentation frame at-or-after 50ms is B(pts=66_666), not P(100_000)!
        assert_eq!(track.keyframe_at_or_before(50_000).unwrap().pts_us, 0);
        assert_eq!(track.next_frame_at_or_after(33_333).unwrap().pts_us, 33_333);
        assert_eq!(track.next_frame_at_or_after(50_000).unwrap().pts_us, 66_666);
        assert_eq!(
            track.next_frame_at_or_after(80_000).unwrap().pts_us,
            100_000
        );

        // Full decode sequence for 66_666us stays in decode order (I, P, B, B).
        let seq = track.decode_frames_for_seek(66_666).unwrap();
        let seq_pts: Vec<i64> = seq.iter().map(|f| f.pts_us).collect();
        assert_eq!(seq_pts, vec![0, 100_000, 33_333, 66_666]);

        // Seeking into GOP 1 lands on keyframe at 200_000us.
        assert_eq!(
            track.keyframe_at_or_before(220_000).unwrap().pts_us,
            200_000
        );
        assert_eq!(
            track.next_frame_at_or_after(220_000).unwrap().pts_us,
            233_333
        );
    }

    #[test]
    fn quota_eviction_evicts_farthest_first_and_keeps_active_playhead_gop_intact() {
        let mut track = TrackBuffer::new();
        let window = (0, i64::MAX);

        // Ten 2-second GOPs covering [0s, 20s), each 1_000 bytes (10_000 total).
        for i in 0..10 {
            let gop = make_gop(1, i * 2_000_000, 2, 1_000_000, 500, i as u8);
            track.append_frames(gop, 0, window);
        }
        assert_eq!(track.byte_size(), 10_000);
        assert_eq!(track.group_count(), 10);

        // Playhead is at 11.0s (inside GOP 5: [10s, 12s)).
        // Cap to 3_000 bytes (3 GOPs): must keep playhead GOP [10s, 12s) plus
        // its immediate neighbors [8s, 10s) and [12s, 14s).
        let freed = track.evict_for_quota(3_000, 11_000_000);
        assert_eq!(freed, 7_000);
        assert_eq!(track.byte_size(), 3_000);
        assert_eq!(track.buffered_ranges(), vec![(8.0, 14.0)]);
        assert!(track.group_containing(11_000_000).is_some());

        // Cap to 2_000 bytes: past GOP [8s, 10s) (distance 1s, past) must be
        // evicted before future GOP [12s, 14s) (distance 1s, future).
        let freed2 = track.evict_for_quota(2_000, 11_000_000);
        assert_eq!(freed2, 1_000);
        assert_eq!(track.buffered_ranges(), vec![(10.0, 14.0)]);

        // Even under extreme quota pressure (500 bytes < single 1_000-byte GOP),
        // the active playhead GOP [10s, 12s) stays intact.
        let freed3 = track.evict_for_quota(500, 11_000_000);
        assert_eq!(freed3, 1_000);
        assert_eq!(track.group_count(), 1);
        assert_eq!(track.buffered_ranges(), vec![(10.0, 12.0)]);
        assert_eq!(
            track.keyframe_at_or_before(11_000_000).unwrap().pts_us,
            10_000_000
        );
    }

    #[test]
    fn engine_audio_video_buffered_intersection_and_ended_tail_extension() {
        let mut engine = RustMseEngine::new();
        assert_eq!(
            engine
                .add_stream(1, r#"video/mp4; codecs="avc1.640028""#)
                .unwrap(),
            MseContainerFormat::FragmentedMp4
        );
        assert_eq!(
            engine
                .add_stream(2, r#"audio/webm; codecs="opus""#)
                .unwrap(),
            MseContainerFormat::WebM
        );

        // Video buffered [0, 10s) & [15, 25s); Audio buffered [2, 12s) & [14, 20s).
        engine
            .append_video_frames(make_gop(1, 0, 10, 1_000_000, 200, 1), 0, (0, i64::MAX))
            .unwrap();
        engine
            .append_video_frames(
                make_gop(1, 15_000_000, 10, 1_000_000, 200, 2),
                0,
                (0, i64::MAX),
            )
            .unwrap();
        // While audio is still empty, A ∩ V is empty per W3C MSE spec.
        assert!(engine.buffered().is_empty());

        engine
            .append_audio_frames(
                make_gop(2, 2_000_000, 10, 1_000_000, 100, 3),
                0,
                (0, i64::MAX),
            )
            .unwrap();
        engine
            .append_audio_frames(
                make_gop(2, 14_000_000, 6, 1_000_000, 100, 4),
                0,
                (0, i64::MAX),
            )
            .unwrap();

        // Intersection: [0,10) ∩ [2,12) = [2,10), [15,25) ∩ [14,20) = [15,20).
        assert_eq!(engine.buffered(), vec![(2.0, 10.0), (15.0, 20.0)]);
        assert_eq!(engine.buffered_time_ranges(), vec![2.0..10.0, 15.0..20.0]);

        // Seeking into buffered intersection vs gap.
        let hit = engine.seek(5_500_000).unwrap();
        assert!(hit.buffered);
        assert_eq!(hit.video_keyframe_us, Some(0));
        assert_eq!(hit.video_next_frame_us, Some(6_000_000));
        assert_eq!(hit.audio_keyframe_us, Some(2_000_000));
        assert_eq!(hit.audio_next_frame_us, Some(6_000_000));

        let miss = engine.seek(12_500_000).unwrap();
        assert!(!miss.buffered);

        // On endOfStream(), W3C MSE extends the last range of each active track
        // to the highest end time (25.0s), so [15, 20) becomes [15, 25).
        engine.end_of_stream();
        assert_eq!(engine.ready_state(), MseReadyState::Ended);
        assert_eq!(engine.buffered(), vec![(2.0, 10.0), (15.0, 25.0)]);
    }

    #[test]
    fn engine_enforces_strict_per_track_quota_during_long_session() {
        let mut engine = RustMseEngine::with_quota(MseQuotaConfig {
            video_max_bytes: 3_000,
            audio_max_bytes: 1_000,
        });

        // Simulate a streaming session advancing playhead every 2s over 12s.
        for seg in 0..6 {
            let start = seg * 2_000_000;
            engine.set_current_time_us(start + 500_000);
            engine
                .append_video_frames(
                    make_gop(1, start, 2, 1_000_000, 500, seg as u8),
                    0,
                    (0, i64::MAX),
                )
                .unwrap();
            engine
                .append_audio_frames(
                    make_gop(2, start, 2, 1_000_000, 200, seg as u8),
                    0,
                    (0, i64::MAX),
                )
                .unwrap();
            assert!(engine.video_track().byte_size() <= 3_000);
            assert!(engine.audio_track().byte_size() <= 1_000);
        }

        // Current playhead at 10.5s must still be buffered in both tracks.
        let seek = engine.seek(10_500_000).unwrap();
        assert!(seek.buffered);
        assert_eq!(seek.video_keyframe_us, Some(10_000_000));
        assert_eq!(seek.audio_keyframe_us, Some(10_000_000));

        // Attempting to append a single GOP larger than the entire video quota
        // must fail cleanly with QuotaExceeded without exceeding RAM.
        let err = engine
            .append_video_frames(
                make_gop(1, 20_000_000, 4, 1_000_000, 1_000, 0xFF),
                0,
                (0, i64::MAX),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            MseError::QuotaExceeded {
                track_kind: MseTrackKind::Video,
                required_bytes: 4_000,
                quota_bytes: 3_000,
            }
        ));
        assert!(engine.video_track().byte_size() <= 3_000);
    }

    #[test]
    fn container_sniffing_detects_fmp4_and_webm_init_and_media_segments() {
        // fMP4 init (`ftyp`) and media (`moof`, `styp`, `sidx`) boxes.
        assert_eq!(
            sniff_container_format(b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00"),
            MseContainerFormat::FragmentedMp4
        );
        assert_eq!(
            sniff_container_format(b"\x00\x00\x00\x20moof\x00\x00\x00\x10mfhd"),
            MseContainerFormat::FragmentedMp4
        );
        assert_eq!(
            sniff_container_format(b"\x00\x00\x00\x18stypmsdh\x00\x00\x00\x00"),
            MseContainerFormat::FragmentedMp4
        );

        // WebM EBML header with DocType "webm" and Matroska DocType "matroska".
        let webm_ebml = b"\x1A\x45\xDF\xA3\x93\x42\x82\x84webm\x42\x87\x81\x02";
        assert_eq!(sniff_container_format(webm_ebml), MseContainerFormat::WebM);
        let mkv_ebml = b"\x1A\x45\xDF\xA3\x97\x42\x82\x88matroska";
        assert_eq!(sniff_container_format(mkv_ebml), MseContainerFormat::WebM);
        // WebM media segment Cluster ID.
        assert_eq!(
            sniff_container_format(b"\x1F\x43\xB6\x75\x01\xFF\xFF\xFF"),
            MseContainerFormat::WebM
        );
        // Unrelated EBML DocType is rejected.
        let other_ebml = b"\x1A\x45\xDF\xA3\x93\x42\x82\x84xxxx";
        assert_eq!(
            sniff_container_format(other_ebml),
            MseContainerFormat::Unknown
        );
        assert_eq!(sniff_container_format(b"OggS"), MseContainerFormat::Unknown);
        assert_eq!(sniff_container_format(b""), MseContainerFormat::Unknown);
    }

    #[test]
    fn open_gop_truncation_keeps_groups_sorted() {
        let mut track = TrackBuffer::new();
        // Group A: open-GOP with keyframe at PTS=1_000_000 and a leading B-frame at PTS=500_000.
        // Its start_pts_us becomes 500_000.
        track.append_frames(
            vec![
                CodedFrame {
                    track_id: 1,
                    pts_us: 1_000_000,
                    dts_us: 1_000_000,
                    duration_us: 100_000,
                    is_keyframe: true,
                    data: vec![1; 32].into(),
                },
                CodedFrame {
                    track_id: 1,
                    pts_us: 500_000,
                    dts_us: 1_050_000,
                    duration_us: 100_000,
                    is_keyframe: false,
                    data: vec![2; 32].into(),
                },
            ],
            0,
            (0, i64::MAX),
        );
        // Group B: keyframe at PTS=700_000 (between 500_000 and 1_000_000).
        track.append_frames(
            vec![CodedFrame {
                track_id: 1,
                pts_us: 700_000,
                dts_us: 700_000,
                duration_us: 100_000,
                is_keyframe: true,
                data: vec![3; 32].into(),
            }],
            0,
            (0, i64::MAX),
        );
        assert_eq!(track.groups().len(), 2);
        assert_eq!(track.groups()[0].start_pts_us(), 500_000);
        assert_eq!(track.groups()[1].start_pts_us(), 700_000);

        // Removing [450_000, 600_000) truncates Group A's leading B-frame so its
        // start_pts_us rises to 1_000_000; groups must be re-sorted.
        track.remove_range(450_000, 600_000);
        assert_eq!(track.groups().len(), 2);
        assert_eq!(track.groups()[0].start_pts_us(), 700_000);
        assert_eq!(track.groups()[1].start_pts_us(), 1_000_000);
        assert!(track.group_containing(750_000).is_some());
        assert!(track.group_containing(1_050_000).is_some());
    }
}
