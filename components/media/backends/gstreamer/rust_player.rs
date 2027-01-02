/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): pure-Rust progressive MP4 player, behind the
//! `media_rust_player_enabled` preference (default off).
//!
//! First slice (M3+M4 of the GStreamer retirement plan): a `Seekable`
//! `<video src="...mp4">` whose container is a progressive MP4 with the
//! `moov` box near the start ("faststart"), one H.264 (`avc1`) video track
//! with an `avcC` decoder configuration, and optionally one AAC-LC (`mp4a`)
//! audio track. Video is decoded by VideoToolbox (`video_toolbox`), audio by
//! Symphonia and played through `cpal`, and the container is demuxed by
//! `servo-media-demux`.
//!
//! Anything else — a non-MP4, a `moov` that does not show up in the first
//! [`MAX_MOOV_PREFIX`] bytes, HEVC/VP9/AV1, Opus/HE-AAC, fragmented MP4
//! (`moof`), encrypted files, no supported video track — falls back to the
//! existing [`GStreamerPlayer`]: the bytes already buffered are replayed
//! into it and every following call is proxied to it. With the preference
//! off (the default) `create_player` never builds this type and behaviour is
//! unchanged.
//!
//! Flow (see `HTMLMediaElement`): the element queues fetched chunks until the
//! player sends [`PlayerEvent::NeedData`], then calls [`Player::push_data`]
//! per chunk and [`Player::end_of_stream`] when the fetch is done. The media
//! element's data source never pushes again after [`PlayerError::EnoughData`]
//! (it cancels the fetch and waits for a new `NeedData`), so this player
//! never reports `EnoughData`: the whole file is buffered in the demuxer.
//!
//! Threads: one worker thread per player decodes and presents audio/video,
//! paced by the audio device clock (the number of frames consumed by the
//! `cpal` callback) or by a wall clock when there is no audio output. A
//! second, `cpal`-owned thread holds the output stream (the stream is not
//! `Send` on every host). Player methods only update shared control state
//! and wake the worker.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use servo_base::generic_channel::GenericCallback;
use servo_media::MediaInstanceError;
use servo_media_demux::{Mp4Demuxer, NextSample, TrackCodecConfig, TrackKind};
use servo_media_player::audio::AudioRenderer;
use servo_media_player::context::PlayerGLContext;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent, StreamType};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::{BackendMsg, ClientContextId, MediaInstance};
use symphonia::core::audio::{Channels, Position};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration as SymphoniaDuration, Timestamp};

use crate::player::GStreamerPlayer;
use crate::video_toolbox::{DecodedFrame, H264Decoder};

/// Largest file (when its size is known from `Content-Length`) the Rust path
/// accepts. The demuxer keeps the whole file in memory, so bigger files fall
/// back to GStreamer instead of being buffered here.
const MAX_DECISION_INPUT_SIZE: u64 = 32 * 1024 * 1024;
/// How many bytes may be buffered while waiting for a `moov` box near the
/// start of the file. A `moov` that has not appeared by then makes the player
/// fall back to GStreamer.
const MAX_MOOV_PREFIX: usize = 4 * 1024 * 1024;
/// How much decoded audio is kept queued ahead of the output device.
const AUDIO_QUEUE_SECONDS: f64 = 0.5;
/// Hard cap for the audio queue (seconds).
const AUDIO_QUEUE_CAP_SECONDS: f64 = 1.0;
/// Maximum number of decoded video frames waiting for their presentation
/// time.
const VIDEO_QUEUE_MAX_FRAMES: usize = 8;
/// How far ahead (in media time) video samples are decoded while playing.
const VIDEO_LOOKAHEAD_US: i64 = 1_500_000;
/// Frames later than this (relative to the presentation clock) are dropped
/// instead of being rendered.
const LATE_FRAME_TOLERANCE_US: i64 = 100_000;
/// Period of [`PlayerEvent::PositionChanged`] while playing (~4 Hz).
const POSITION_EVENT_INTERVAL: Duration = Duration::from_millis(250);
/// Worker wait while paused, finished or waiting for data.
const WORKER_WAIT: Duration = Duration::from_millis(20);
/// Shorter worker wait while playing when nothing could be done this round.
const WORKER_SHORT_WAIT: Duration = Duration::from_millis(5);
/// Speex resampler quality (0-10), matching the decoder's `decodeAudioData`.
const RESAMPLER_QUALITY: usize = 5;
/// How long `AudioOutput::new` waits for the cpal stream thread to build the
/// output stream. The caller is (usually) the script thread; a wedged
/// CoreAudio device must not freeze the page, so on timeout the player
/// continues without audio instead of waiting forever.
const AUDIO_INIT_TIMEOUT: Duration = Duration::from_secs(2);
/// How many consecutive resampler calls may produce output without consuming
/// any input before the remaining input of the packet is abandoned. Each call
/// drains the resampler's internal buffer into an 8192-sample scratch space,
/// so a handful of rounds is already far more than the buffer can hold; the
/// cap only exists so a resampler stuck producing output (or reporting the
/// same input consumed) cannot spin this worker forever.
const MAX_RESAMPLER_DRAINS: usize = 32;
/// Playback-rate range for which audio is resampled and played (matching
/// standard browser behaviour). Outside this range video continues on the
/// wall clock while audio is silenced rather than pushing extreme ratios into
/// `speexdsp_resampler`.
const MIN_AUDIO_PLAYBACK_RATE: f64 = 0.0625;
const MAX_AUDIO_PLAYBACK_RATE: f64 = 16.0;
/// Safe sample-rate and ratio bounds for `speexdsp_resampler` (whose
/// `State::new` panics on zero rates/channels and overflows `u32` filter/table
/// arithmetic on extreme ratios).
const MIN_RESAMPLE_RATE: usize = 1;
const MAX_RESAMPLE_RATE: usize = 1_000_000;
const MAX_RESAMPLE_RATIO: usize = 64;
const MAX_RESAMPLE_CHANNELS: usize = 8;
/// Maximum input slice fed to a single `process_float` call so
/// `input.len() as u32` inside `speexdsp_resampler` can never truncate.
const MAX_RESAMPLER_INPUT_CHUNK: usize = 65_536;

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn rate_supports_audio(rate: f64) -> bool {
    rate.is_finite() && (MIN_AUDIO_PLAYBACK_RATE..=MAX_AUDIO_PLAYBACK_RATE).contains(&rate)
}

fn effective_audio_out_rate(device_rate: u32, rate: f64) -> Option<usize> {
    if device_rate == 0 || !rate_supports_audio(rate) {
        return None;
    }
    let raw = (f64::from(device_rate) / rate).round();
    if !raw.is_finite() || raw < MIN_RESAMPLE_RATE as f64 || raw > MAX_RESAMPLE_RATE as f64 {
        return None;
    }
    Some(raw as usize)
}

fn audio_params_support_rate(
    channels: usize,
    src_sample_rate: u32,
    device_sample_rate: u32,
    rate: f64,
) -> bool {
    let Some(out_rate) = effective_audio_out_rate(device_sample_rate, rate) else {
        return false;
    };
    let in_rate = src_sample_rate as usize;
    if in_rate == 0 || channels == 0 || channels > MAX_RESAMPLE_CHANNELS {
        return false;
    }
    in_rate == out_rate || validate_resample_params(channels, in_rate, out_rate).is_ok()
}

fn validate_resample_params(
    channels: usize,
    in_rate: usize,
    out_rate: usize,
) -> Result<(), &'static str> {
    if channels == 0 || channels > MAX_RESAMPLE_CHANNELS {
        return Err("unsupported channel count for resampler");
    }
    if !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&in_rate)
        || !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&out_rate)
    {
        return Err("sample rate out of safe resampler range");
    }
    let (lo, hi) = if in_rate <= out_rate {
        (in_rate, out_rate)
    } else {
        (out_rate, in_rate)
    };
    if hi.div_ceil(lo) > MAX_RESAMPLE_RATIO {
        return Err("resampling ratio exceeds safe bound");
    }
    Ok(())
}

/// Panic-free wrapper over `speexdsp_resampler::State`.
///
/// Uses one mono resampler per channel (always passing channel index `0`):
/// - avoids an upstream `speexdsp-resampler 0.1.0` bug where multi-channel
///   `speex_resampler_process_native` reads channel 0's filter memory for
///   every channel;
/// - tracks `(channels, in_rate, out_rate)` together so mid-stream channel
///   count changes rebuild cleanly instead of panicking on an out-of-bounds
///   channel index;
/// - validates all parameters up front (since `State::new` panics on bad
///   arguments despite returning `Result`) and never passes an empty input
///   slice to `process_float`.
struct AudioResampler {
    states: Vec<speexdsp_resampler::State>,
    channels: usize,
    in_rate: usize,
    out_rate: usize,
    has_processed: bool,
}

impl AudioResampler {
    fn new(channels: usize, in_rate: usize, out_rate: usize) -> Result<Self, &'static str> {
        validate_resample_params(channels, in_rate, out_rate)?;
        let mut states = Vec::with_capacity(channels);
        for _ in 0..channels {
            let state = speexdsp_resampler::State::new(1, in_rate, out_rate, RESAMPLER_QUALITY)
                .map_err(|_| "speexdsp_resampler creation failed")?;
            states.push(state);
        }
        Ok(Self {
            states,
            channels,
            in_rate,
            out_rate,
            has_processed: false,
        })
    }

    fn matches(&self, channels: usize, in_rate: usize, out_rate: usize) -> bool {
        self.channels == channels && self.in_rate == in_rate && self.out_rate == out_rate
    }

    fn reset(&mut self) {
        for state in &mut self.states {
            state.reset();
        }
        self.has_processed = false;
    }

    fn process_channel(
        state: &mut speexdsp_resampler::State,
        input: &[f32],
        in_rate: usize,
        out_rate: usize,
        scratch: &mut [f32],
    ) -> Result<Vec<f32>, &'static str> {
        if input.is_empty() || scratch.is_empty() {
            return Ok(Vec::new());
        }
        let capacity = input
            .len()
            .saturating_mul(out_rate)
            .checked_div(in_rate)
            .unwrap_or(0)
            .saturating_add(512);
        let mut out = Vec::with_capacity(capacity.min(1_048_576));
        let mut offset = 0usize;
        let mut dry_rounds = 0usize;
        while offset < input.len() {
            let end = offset
                .saturating_add(MAX_RESAMPLER_INPUT_CHUNK)
                .min(input.len());
            let slice = &input[offset..end];
            // `process_float` panics on an empty input slice ("Empty input
            // slice is not allowed"); guard explicitly before calling it.
            if slice.is_empty() {
                break;
            }
            match state.process_float(0, slice, scratch) {
                Ok((consumed, produced)) => {
                    let produced = produced.min(scratch.len());
                    out.extend_from_slice(&scratch[..produced]);
                    offset = offset.saturating_add(consumed.min(slice.len()));
                    if consumed == 0 && produced == 0 {
                        // No input taken and no output written: stop instead
                        // of spinning forever.
                        break;
                    }
                    if consumed == 0 {
                        dry_rounds += 1;
                        if dry_rounds > MAX_RESAMPLER_DRAINS {
                            log::warn!(
                                "rust player: resampler produced output without consuming \
                                 input for {MAX_RESAMPLER_DRAINS} rounds; dropping the rest \
                                 of the packet"
                            );
                            break;
                        }
                    } else {
                        dry_rounds = 0;
                    }
                },
                Err(_) => return Err("speexdsp_resampler process_float failed"),
            }
        }
        Ok(out)
    }

    /// Resample planar audio. Empty planes produce empty output planes without
    /// ever passing an empty slice to `speexdsp_resampler::State::process_float`.
    fn process_planar(&mut self, planes: &[Vec<f32>]) -> Result<Vec<Vec<f32>>, &'static str> {
        if planes.len() != self.states.len() {
            return Err("resampler channel count mismatch");
        }
        let mut out_planes = Vec::with_capacity(planes.len());
        let mut scratch = vec![0.0f32; 8192];
        let mut any_non_empty = false;
        for (state, plane) in self.states.iter_mut().zip(planes.iter()) {
            if plane.is_empty() {
                out_planes.push(Vec::new());
                continue;
            }
            any_non_empty = true;
            let out =
                Self::process_channel(state, plane, self.in_rate, self.out_rate, &mut scratch)?;
            out_planes.push(out);
        }
        if any_non_empty {
            self.has_processed = true;
        }
        Ok(out_planes)
    }

    /// Drain samples held in the resampler's filter memory at EOS by feeding a
    /// non-empty silent tail matching the filter input latency, then reset so
    /// repeated flushes are safe no-ops.
    fn flush_eos(&mut self) -> Result<Vec<Vec<f32>>, &'static str> {
        if !self.has_processed || self.states.is_empty() {
            return Ok(Vec::new());
        }
        let latency = self.states[0].get_input_latency().clamp(1, 4096);
        let silence = vec![0.0f32; latency];
        let mut scratch = vec![0.0f32; 8192];
        let mut out_planes = Vec::with_capacity(self.states.len());
        for state in &mut self.states {
            let out =
                Self::process_channel(state, &silence, self.in_rate, self.out_rate, &mut scratch)?;
            out_planes.push(out);
        }
        self.reset();
        Ok(out_planes)
    }
}

/// Whether an AAC `ES_Descriptor` / `AudioSpecificConfig` describes plain
/// AAC-LC (the only AAC profile Symphonia decodes). Rejects HE-AAC/SBR,
/// HE-AACv2/PS and non-LC profiles so they fall back to GStreamer.
fn is_aac_lc_config(
    audio_object_type: Option<u16>,
    extended_audio_object_type: Option<u16>,
    asc: &[u8],
) -> bool {
    if extended_audio_object_type.is_some() {
        return false;
    }
    if audio_object_type != Some(2) {
        return false;
    }
    if asc.len() < 2 {
        return false;
    }
    // Check explicit backwards-compatible SBR signaling (ISO 14496-3 §1.6.2.1):
    // 2-byte AAC-LC GA config (`freq_idx != 0x0f`, `ch_cfg != 0`,
    // `dependsOnCoreCoder == 0`) followed by syncExtensionType `0x2b7` +
    // extensionAudioObjectType `5` (`0x56 0xe5`) and `sbrPresentFlag == 1`.
    let aot = asc[0] >> 3;
    let freq_idx = ((asc[0] & 0x07) << 1) | (asc[1] >> 7);
    let ch_cfg = (asc[1] >> 3) & 0x0f;
    let depends_on_core = (asc[1] >> 1) & 0x01;
    if aot == 2
        && freq_idx != 0x0f
        && ch_cfg != 0
        && depends_on_core == 0
        && asc.len() >= 5
        && asc[2] == 0x56
        && asc[3] == 0xe5
        && (asc[4] & 0x80) != 0
    {
        return false;
    }
    true
}

/// Scale a track timestamp (`cts`/`dts`, in media timescale units) to
/// microseconds, clamped to `>= 0` (edit lists are not applied).
fn cts_to_us(cts: i64, timescale: u64) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let value = i128::from(cts) * 1_000_000 / i128::from(timescale);
    value.clamp(0, i128::from(i64::MAX)) as i64
}

/// Scale a duration in media timescale units to microseconds.
fn units_to_us(units: u64, timescale: u64) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let value = u128::from(units) * 1_000_000 / u128::from(timescale);
    value.min(i64::MAX as u128) as i64
}

/// Edit-list offset in microseconds: the track's first edit entry starts at
/// `media_time` (in media timescale units), so presentation timestamps are
/// `cts - media_time`. `None` (no `elst`) means no offset.
fn media_time_offset_us(media_time: Option<u64>, timescale: u64) -> i64 {
    match media_time {
        Some(units) if timescale > 0 => {
            let units = i64::try_from(units).unwrap_or(i64::MAX);
            cts_to_us(units, timescale)
        },
        _ => 0,
    }
}

/// Presentation timestamp (microseconds) in the player's timeline, with the
/// track's edit-list `media_time` subtracted. May be negative for samples that
/// precede the start of the edit.
fn edit_time_us(raw_us: i64, media_time_us: i64) -> i64 {
    raw_us.saturating_sub(media_time_us)
}

/// Duration to pass to `Mp4Demuxer::sample_index_at_time` to seek to
/// presentation time `target`: the demuxer compares against raw `cts` values,
/// which are shifted by the edit-list offset.
fn demux_seek_time(target: Duration, media_time_us: i64) -> Duration {
    target.saturating_add(Duration::from_micros(media_time_us.max(0) as u64))
}

/// Insert a decoded frame into the presentation queue (kept sorted by PTS),
/// applying the edit-list start and seek-target trimming:
/// * frames before presentation time 0 are pre-roll and dropped;
/// * frames before `drop_before_us` are trimmed to at most one: the frame
///   closest to (at or before) the target, i.e. the frame whose presentation
///   interval covers the target;
/// * a frame exactly at the target replaces that pre-target cover frame.
fn insert_video_frame(queue: &mut Vec<DecodedFrame>, drop_before_us: i64, frame: DecodedFrame) {
    let pts_us = frame.pts_us;
    if pts_us < 0 {
        return;
    }
    if pts_us < drop_before_us {
        // A frame exactly at the target already covers it; ignore pre-target
        // frames even when they are decoded after it (B-frame reordering).
        if queue.iter().any(|queued| queued.pts_us == drop_before_us) {
            return;
        }
        let mut cover = None;
        for (index, queued) in queue.iter().enumerate() {
            if queued.pts_us >= 0 && queued.pts_us < drop_before_us {
                cover = Some(index);
                break;
            }
        }
        if let Some(index) = cover {
            if queue[index].pts_us >= pts_us {
                return;
            }
            queue.remove(index);
        }
        let index = queue.partition_point(|queued| queued.pts_us <= pts_us);
        queue.insert(index, frame);
        return;
    }
    if pts_us == drop_before_us && drop_before_us > 0 {
        if let Some(index) = queue.iter().position(|queued| {
            queued.pts_us >= 0 && queued.pts_us < drop_before_us
        }) {
            queue.remove(index);
        }
    }
    let index = queue.partition_point(|queued| queued.pts_us <= pts_us);
    queue.insert(index, frame);
}

/// A decoded video frame's backing store for `VideoFrame::new`.
struct RawFrameBuffer(Arc<Vec<u8>>);

impl Buffer for RawFrameBuffer {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

impl MallocSizeOf for RawFrameBuffer {
    fn size_of(&self, _ops: &mut MallocSizeOfOps) -> usize {
        0
    }
}

/// Interleave decoded (planar) audio for the output device channel count and
/// queue it. Mono is duplicated to every channel; channels beyond the source
/// count are silent; extra source channels are dropped.
fn push_audio_planes(out: Option<&AudioOutput>, planes: &[Vec<f32>]) {
    let Some(out) = out else {
        return;
    };
    let dst_channels = out.channels.max(1);
    let src_channels = planes.len();
    let frames = planes.iter().map(Vec::len).max().unwrap_or(0);
    if src_channels == 0 || frames == 0 {
        return;
    }
    let mut interleaved = Vec::with_capacity(frames.saturating_mul(dst_channels));
    for frame in 0..frames {
        for channel in 0..dst_channels {
            let value = if src_channels == 1 {
                planes[0].get(frame).copied().unwrap_or(0.0)
            } else if channel < src_channels {
                planes[channel].get(frame).copied().unwrap_or(0.0)
            } else {
                0.0
            };
            interleaved.push(if value.is_finite() { value } else { 0.0 });
        }
    }
    out.push(&interleaved);
}

// ---------------------------------------------------------------------------
// cpal audio output (stream owned by its own thread)
// ---------------------------------------------------------------------------

/// State shared between the player's worker thread and the `cpal` callback.
struct AudioOutputShared {
    /// Interleaved f32 samples at the device sample rate and channel count.
    queue: Mutex<VecDeque<f32>>,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    /// Frames actually consumed by the device callback since the last reset.
    /// Drives the playback clock.
    frames_played: AtomicU64,
}

enum AudioControl {
    Play(mpsc::Sender<Result<(), String>>),
    Pause(mpsc::Sender<Result<(), String>>),
    Shutdown,
}

/// Handle to the `cpal` output stream. The stream itself lives on a
/// dedicated thread because `cpal::Stream` is not `Send` on every host
/// (see `audio_sink_cpal.rs` for the same pattern).
struct AudioOutput {
    shared: Arc<AudioOutputShared>,
    channels: usize,
    sample_rate: u32,
    control: Sender<AudioControl>,
    thread: Option<JoinHandle<()>>,
    playing: bool,
    wedged: bool,
}

/// Pick an F32 output config, preferring the source sample rate and falling
/// back to 48 kHz / 44.1 kHz / the range minimum.
fn negotiate_output_config(
    device: &cpal::Device,
    preferred_rate: u32,
) -> Result<cpal::StreamConfig, String> {
    let mut ranges: Vec<_> = device
        .supported_output_configs()
        .map_err(|err| format!("cpal output configs failed: {err}"))?
        .collect();
    // `cmp_default_heuristics` orders from the least preferred to the most
    // preferred range, so sort in reverse to try the best one first.
    ranges.sort_by(|a, b| b.cmp_default_heuristics(a));
    let mut fallback: Option<cpal::StreamConfig> = None;
    for range in ranges {
        if range.sample_format() != cpal::SampleFormat::F32 {
            continue;
        }
        let min_rate = range.min_sample_rate().0;
        let max_rate = range.max_sample_rate().0;
        let rate = if preferred_rate >= min_rate && preferred_rate <= max_rate {
            preferred_rate
        } else if 48_000 >= min_rate && 48_000 <= max_rate {
            48_000
        } else if 44_100 >= min_rate && 44_100 <= max_rate {
            44_100
        } else {
            min_rate
        };
        let config = range.with_sample_rate(cpal::SampleRate(rate)).config();
        if rate == preferred_rate {
            return Ok(config);
        }
        if fallback.is_none() {
            fallback = Some(config);
        }
    }
    fallback.ok_or_else(|| "cpal: no F32 output config".to_owned())
}

/// Body of the stream-owner thread: negotiate and build the output stream,
/// report the result, then serve play/pause until the control channel
/// closes (output dropped).
fn run_audio_thread(
    preferred_rate: u32,
    shared: Arc<AudioOutputShared>,
    init_tx: mpsc::Sender<Result<(u32, usize), String>>,
    control_rx: mpsc::Receiver<AudioControl>,
) {
    let built = (|| -> Result<cpal::Stream, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "cpal: no default output device".to_owned())?;
        let config = negotiate_output_config(&device, preferred_rate)?;
        let channels = config.channels as usize;
        let sample_rate = config.sample_rate.0;
        if channels == 0 || sample_rate == 0 {
            return Err("cpal: invalid output config".to_owned());
        }
        let callback_shared = shared.clone();
        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let volume = f32::from_bits(callback_shared.volume_bits.load(Ordering::Relaxed));
                    let muted = callback_shared.muted.load(Ordering::Relaxed);
                    let mut queue = lock_or_recover(&callback_shared.queue);
                    let mut played_frames = 0u64;
                    for frame in data.chunks_mut(channels) {
                        let mut had_data = false;
                        for sample in frame.iter_mut() {
                            if let Some(value) = queue.pop_front() {
                                *sample = if muted { 0.0 } else { value * volume };
                                had_data = true;
                            } else {
                                *sample = 0.0;
                            }
                        }
                        if had_data {
                            played_frames += 1;
                        }
                    }
                    drop(queue);
                    if played_frames > 0 {
                        callback_shared
                            .frames_played
                            .fetch_add(played_frames, Ordering::Relaxed);
                    }
                },
                move |err| log::warn!("RustPlayer cpal output error: {err}"),
                None,
            )
            .map_err(|err| format!("cpal stream build failed: {err}"))?;
        let _ = init_tx.send(Ok((sample_rate, channels)));
        Ok(stream)
    })();
    let stream = match built {
        Ok(stream) => stream,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        },
    };
    while let Ok(control) = control_rx.recv() {
        match control {
            AudioControl::Play(reply) => {
                let _ = reply.send(stream.play().map_err(|err| err.to_string()));
            },
            AudioControl::Pause(reply) => {
                let _ = reply.send(stream.pause().map_err(|err| err.to_string()));
            },
            AudioControl::Shutdown => break,
        }
    }
    // Control channel closed or Shutdown received: dropping `stream` stops
    // the device.
}

impl AudioOutput {
    fn new(preferred_rate: u32) -> Result<Self, String> {
        let shared = Arc::new(AudioOutputShared {
            queue: Mutex::new(VecDeque::new()),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            frames_played: AtomicU64::new(0),
        });
        let (control_tx, control_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::channel::<Result<(u32, usize), String>>();
        let thread_shared = shared.clone();
        let handle = thread::Builder::new()
            .name("RustPlayerAudio".to_owned())
            .spawn(move || run_audio_thread(preferred_rate, thread_shared, init_tx, control_rx))
            .map_err(|err| format!("cpal thread spawn failed: {err}"))?;
        let (sample_rate, channels) = match init_rx.recv_timeout(AUDIO_INIT_TIMEOUT) {
            Ok(Ok(values)) => values,
            Ok(Err(err)) => {
                let _ = control_tx.send(AudioControl::Shutdown);
                let _ = handle.join();
                return Err(err);
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                return Err("cpal audio thread exited during init".to_owned());
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The stream build is stuck (for instance CoreAudio waiting
                // on a wedged device). Detach the helper thread and return
                // without audio: dropping `control_tx` makes the thread, if
                // it ever finishes building, see a closed control channel and
                // drop the stream immediately. Joining here would defeat the
                // timeout and block the caller (usually the script thread).
                drop(handle);
                return Err("cpal audio output initialization timed out".to_owned());
            },
        };
        Ok(Self {
            shared,
            channels,
            sample_rate,
            control: control_tx,
            thread: Some(handle),
            playing: false,
            wedged: false,
        })
    }

    fn is_playing(&self) -> bool {
        self.playing
    }

    fn frames_played(&self) -> u64 {
        self.shared.frames_played.load(Ordering::Relaxed)
    }

    fn reset_frames_played(&self) {
        self.shared.frames_played.store(0, Ordering::Relaxed);
    }

    fn queued_frames(&self) -> usize {
        lock_or_recover(&self.shared.queue).len() / self.channels.max(1)
    }

    fn push(&self, samples: &[f32]) {
        let cap = (self.channels.max(1) as f64 * self.sample_rate as f64 * AUDIO_QUEUE_CAP_SECONDS)
            as usize;
        let mut queue = lock_or_recover(&self.shared.queue);
        if queue.len() < cap {
            queue.extend(samples.iter().copied());
        }
    }

    fn clear(&self) {
        lock_or_recover(&self.shared.queue).clear();
        self.reset_frames_played();
    }

    fn set_volume(&self, volume: f64) {
        let value = if volume.is_finite() { volume as f32 } else { 1.0 };
        self.shared
            .volume_bits
            .store(value.to_bits(), Ordering::Relaxed);
    }

    fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    fn play(&mut self) -> bool {
        if self.playing {
            return true;
        }
        if self.wedged {
            return false;
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        let started = if self.control.send(AudioControl::Play(reply_tx)).is_ok() {
            match reply_rx.recv_timeout(AUDIO_INIT_TIMEOUT) {
                Ok(Ok(())) => true,
                Ok(Err(err)) => {
                    log::warn!("RustPlayer cpal play failed: {err}");
                    false
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    log::warn!("RustPlayer cpal play timed out");
                    self.wedged = true;
                    false
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => false,
            }
        } else {
            false
        };
        self.playing = started;
        started
    }

    fn pause(&mut self) {
        if !self.playing {
            return;
        }
        if !self.wedged {
            let (reply_tx, reply_rx) = mpsc::channel();
            if self.control.send(AudioControl::Pause(reply_tx)).is_ok() {
                if let Err(mpsc::RecvTimeoutError::Timeout) =
                    reply_rx.recv_timeout(AUDIO_INIT_TIMEOUT)
                {
                    log::warn!("RustPlayer cpal pause timed out");
                    self.wedged = true;
                }
            }
        }
        self.playing = false;
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        let _ = self.control.send(AudioControl::Shutdown);
        if let Some(handle) = self.thread.take() {
            if !self.wedged {
                let _ = handle.join();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Control state shared between the player and its worker thread
// ---------------------------------------------------------------------------

struct SharedInner {
    /// Player-visible transport state (mirrors `GStreamerPlayer` defaults).
    paused: bool,
    can_resume: bool,
    muted: bool,
    volume: f64,
    playback_rate: f64,
    input_size: Option<u64>,
    seekable: bool,
    download_buffering_enabled: bool,
    duration: Option<Duration>,
    buffered_end_secs: f64,
    /// Bytes pushed after the worker took over (drained by the worker into
    /// its demuxer).
    pending_data: VecDeque<Vec<u8>>,
    /// `end_of_stream()` was called.
    eos: bool,
    /// Seek requested while in the Rust state (seconds, exact value passed to
    /// `Player::seek`). The worker acknowledges with `SeekDone`.
    seek_request: Option<f64>,
    /// Seek requested while still deciding (applied once the Rust worker
    /// starts, or replayed to GStreamer on fallback).
    pending_seek: Option<f64>,
    /// The worker must exit.
    stopped: bool,
}

struct Shared {
    inner: Mutex<SharedInner>,
    cond: Condvar,
}

impl Shared {
    fn new() -> Self {
        Self {
            inner: Mutex::new(SharedInner {
                paused: true,
                can_resume: false,
                muted: false,
                volume: 1.0,
                playback_rate: 1.0,
                input_size: None,
                seekable: true,
                download_buffering_enabled: false,
                duration: None,
                buffered_end_secs: 0.0,
                pending_data: VecDeque::new(),
                eos: false,
                seek_request: None,
                pending_seek: None,
                stopped: false,
            }),
            cond: Condvar::new(),
        }
    }

    fn wait_timeout(&self, timeout: Duration) {
        let guard = lock_or_recover(&self.inner);
        let (_guard, _) = self
            .cond
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

// ---------------------------------------------------------------------------
// Decode / presentation state (owned by the worker thread)
// ---------------------------------------------------------------------------

struct VideoState {
    track: usize,
    timescale: u64,
    /// Edit-list start (`media_time`) in microseconds, subtracted from raw
    /// sample timestamps to get the presentation timeline.
    media_time_us: i64,
    avcc: Vec<u8>,
    width: u32,
    height: u32,
    decoder: H264Decoder,
    /// `next_sample_state` returned `End` (or the track was truncated at EOS).
    eos: bool,
    flushed: bool,
    /// Decoded frames ordered by presentation timestamp.
    queue: Vec<DecodedFrame>,
    /// `dts` (in microseconds, presentation timeline) of the last decoded
    /// sample; `-1` before any.
    last_dts_us: i64,
    /// Frames presenting before this timestamp are trimmed to at most the one
    /// whose presentation interval covers it (see [`insert_video_frame`]); set
    /// to the seek target and 0 at the start / for the edit-list start.
    drop_before_us: i64,
}

struct AudioState {
    track: usize,
    timescale: u64,
    /// Edit-list start (`media_time`) in microseconds, subtracted from raw
    /// sample timestamps to get the presentation timeline.
    media_time_us: i64,
    sample_rate: u32,
    channels: usize,
    params: AudioCodecParameters,
    decoder: Box<dyn AudioDecoder>,
    eos: bool,
    resampler: Option<AudioResampler>,
    /// Leading decoded audio before this timestamp (the edit-list start or a
    /// seek target) is trimmed.
    drop_before_us: i64,
}

struct WorkerInit {
    demuxer: Mp4Demuxer,
    metadata: Metadata,
    video: VideoState,
    audio: Option<AudioState>,
    audio_out: Option<AudioOutput>,
    renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    shared: Arc<Shared>,
}

struct RustEngine {
    demuxer: Mp4Demuxer,
    video: VideoState,
    audio: Option<AudioState>,
    audio_out: Option<AudioOutput>,
    renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    shared: Arc<Shared>,
    rate: f64,
    /// Media position (microseconds) the clock started from on the last
    /// rebase: the position at `wall_epoch` (wall clock) and the position at
    /// `frames_played == 0` (audio clock).
    base_pos_us: i64,
    wall_epoch: Instant,
    /// Anchors the wall-clock tail after the audio queue drains at audio EOS:
    /// `(media position when the queue drained, that instant)`. Anchoring here
    /// avoids a clock step when the audio clock hands over to the wall clock
    /// (device-vs-wall drift accumulated while playing is discarded).
    tail_anchor: Option<(i64, Instant)>,
    /// A frame must be decoded and presented even while paused (initial load
    /// and after every seek), mirroring GStreamer's preroll.
    needs_preroll: bool,
    /// `SeekDone` postponed while paused until the preroll frame has been
    /// rendered (the GStreamer pipeline prerolls before reporting seek-done).
    pending_seek_event: Option<f64>,
    playing: bool,
    /// Set when dynamic resampler creation fails at the current playback rate
    /// so playback stays on the wall clock until the next rate change or seek.
    audio_suppressed_for_rate: bool,
    last_position_emit: Instant,
    eos_emitted: bool,
}

impl RustEngine {
    fn emit(&self, event: PlayerEvent) {
        let _ = lock_or_recover(&self.observer).send(event);
    }

    fn can_play_audio_at(&self, rate: f64) -> bool {
        match (&self.audio, &self.audio_out) {
            (Some(audio), Some(out)) => {
                audio_params_support_rate(audio.channels, audio.sample_rate, out.sample_rate, rate)
            },
            _ => false,
        }
    }

    fn audio_active_for_current_rate(&self) -> bool {
        !self.audio_suppressed_for_rate && self.can_play_audio_at(self.rate)
    }

    /// Pause and clear `audio_out` and hand playback pacing over to the wall
    /// clock so a resampler failure can never freeze `position_us()` on a
    /// zero-progress audio clock.
    fn fallback_to_wall_clock(&mut self) {
        let pos_us = if self.playing {
            self.position_us()
        } else {
            self.base_pos_us
        };
        self.audio_suppressed_for_rate = true;
        if let Some(audio) = self.audio.as_mut() {
            audio.resampler = None;
        }
        if let Some(out) = self.audio_out.as_mut() {
            out.pause();
            out.clear();
        }
        self.rebase(pos_us);
    }

    fn position_us(&mut self) -> i64 {
        // While paused the playback clock does not advance. Decoders running
        // for a preroll (or `emit_position` while paused) must see the paused
        // position, not a wall clock that keeps running.
        if !self.playing {
            return self.base_pos_us;
        }
        let audio_eos = self.audio.as_ref().map(|audio| audio.eos);
        let audio_clock = if self.audio_active_for_current_rate() {
            match &self.audio_out {
                Some(audio_out) if audio_out.is_playing() => {
                    let played = audio_out.frames_played() as f64;
                    let audio_us = self.base_pos_us as f64 +
                        played * 1_000_000.0 * self.rate / audio_out.sample_rate as f64;
                    // The audio track can end before the last video frame's PTS.
                    // Once the device has drained the audio queue the audio clock
                    // would freeze and that frame would never become due; let the
                    // wall clock carry the tail so it is presented and EOS fires.
                    // The tail is anchored once, at the instant the queue drains,
                    // so the hand-over from the audio clock to the wall clock does
                    // not jump by drift accumulated while the audio was playing.
                    let drained = audio_eos == Some(true) && audio_out.queued_frames() == 0;
                    Some((audio_us, drained))
                },
                _ => None,
            }
        } else {
            None
        };
        if let Some((audio_us, drained)) = audio_clock {
            if drained {
                let (tail_base, tail_start) = match self.tail_anchor {
                    Some(anchor) => anchor,
                    None => {
                        let anchor = (audio_us as i64, Instant::now());
                        self.tail_anchor = Some(anchor);
                        anchor
                    },
                };
                let elapsed_us = tail_start.elapsed().as_micros() as f64;
                let wall_us = tail_base as f64 + elapsed_us * self.rate;
                return wall_us.max(audio_us) as i64;
            }
            return audio_us as i64;
        }
        let elapsed_us = self.wall_epoch.elapsed().as_micros() as f64;
        self.base_pos_us.saturating_add((elapsed_us * self.rate) as i64)
    }

    fn emit_position(&mut self) {
        let mut pos_us = self.position_us().max(0);
        if let Some(duration) = lock_or_recover(&self.shared.inner).duration {
            let max_us = i64::try_from(duration.as_micros()).unwrap_or(i64::MAX);
            if pos_us > max_us {
                pos_us = max_us;
            }
        }
        self.emit(PlayerEvent::PositionChanged(pos_us as f64 / 1_000_000.0));
    }

    /// Start a new clock epoch at `pos_us` (used on pause, seek, rate change
    /// and resume).
    fn rebase(&mut self, pos_us: i64) {
        self.base_pos_us = pos_us;
        self.wall_epoch = Instant::now();
        self.tail_anchor = None;
        if let Some(out) = &self.audio_out {
            out.reset_frames_played();
        }
    }

    fn update_buffered(&mut self, eos: bool) {
        let buffered_len = self.demuxer.buffered_len();
        let mut c = lock_or_recover(&self.shared.inner);
        let stored_duration = c.duration;
        let Some(duration) = stored_duration else {
            c.buffered_end_secs = 0.0;
            return;
        };
        let duration_secs = duration.as_secs_f64();
        let end = match c.input_size {
            Some(size) if size > 0 => {
                if eos {
                    duration_secs
                } else {
                    duration_secs * (buffered_len as f64 / size as f64).clamp(0.0, 1.0)
                }
            },
            _ => {
                if eos {
                    duration_secs
                } else {
                    c.buffered_end_secs
                }
            },
        };
        c.buffered_end_secs = end;
    }

    fn perform_seek(&mut self, time: f64, emit_seek_done: bool) {
        let time = if time.is_finite() { time.max(0.0) } else { 0.0 };
        let target_us = (time * 1_000_000.0).round() as i64;
        // `Duration::from_secs_f64` panics on overflow (e.g. a huge finite
        // time passed directly to `Player::seek` while still undecided);
        // saturate instead.
        let target = Duration::try_from_secs_f64(time).unwrap_or(Duration::MAX);
        // The demuxer's sample tables are in raw media time, which starts at
        // the track's edit-list `media_time`; look up the sync sample that
        // covers the requested presentation time by adding that offset back.
        let video_target = demux_seek_time(target, self.video.media_time_us);

        match self.demuxer.sample_index_at_time(self.video.track, video_target) {
            Ok(Some(index)) => {
                if let Err(err) = self.demuxer.seek_to_sample(self.video.track, index) {
                    log::warn!("rust player: video seek failed: {err}");
                }
            },
            Ok(None) => {},
            Err(err) => log::warn!("rust player: video seek index failed: {err}"),
        }
        if let Some(audio) = &self.audio {
            let audio_target = demux_seek_time(target, audio.media_time_us);
            match self.demuxer.sample_index_at_time(audio.track, audio_target) {
                Ok(Some(index)) => {
                    if let Err(err) = self.demuxer.seek_to_sample(audio.track, index) {
                        log::warn!("rust player: audio seek failed: {err}");
                    }
                },
                Ok(None) => {},
                Err(err) => log::warn!("rust player: audio seek index failed: {err}"),
            }
        }

        // Video: new decoder (VideoToolbox sessions cannot be rewound) and a
        // clean reorder queue; frames before the target are trimmed to the one
        // covering it (see `insert_video_frame`).
        self.video.eos = false;
        self.video.flushed = false;
        self.video.queue.clear();
        self.video.last_dts_us = -1;
        self.video.drop_before_us = target_us;
        match H264Decoder::new(&self.video.avcc, self.video.width, self.video.height) {
            Ok(decoder) => self.video.decoder = decoder,
            Err(err) => {
                log::warn!("rust player: H264 decoder re-creation on seek failed: {err}");
                self.video.eos = true;
                self.video.flushed = true;
                self.emit(PlayerEvent::Error(format!("H264 decoder: {err}")));
            },
        }

        // Audio: reset decoder and resampler, clear anything queued for the
        // device and trim leading samples up to the target.
        if let Some(audio) = &mut self.audio {
            audio.eos = false;
            audio.drop_before_us = target_us;
            let options = AudioDecoderOptions::default().gapless(false);
            match symphonia::default::get_codecs().make_audio_decoder(&audio.params, &options) {
                Ok(decoder) => audio.decoder = decoder,
                Err(err) => {
                    log::warn!("rust player: AAC decoder reset failed ({err}); reusing decoder");
                    audio.decoder.reset();
                },
            }
            if let Some(resampler) = audio.resampler.as_mut() {
                resampler.reset();
            }
        }
        self.audio_suppressed_for_rate = false;
        let can_play_audio = self.audio_active_for_current_rate();
        let mut drop_audio_out = false;
        if let Some(out) = &mut self.audio_out {
            out.clear();
            // If playback was active and audio output was paused at EOS (or
            // during an unsupported playback rate), resume it now.
            if self.playing && can_play_audio && !out.play() {
                log::warn!(
                    "rust player: audio output failed to restart on seek; continuing without sound"
                );
                drop_audio_out = true;
            } else if !can_play_audio {
                out.pause();
            }
        }
        if drop_audio_out {
            self.audio_out = None;
        }

        self.base_pos_us = target_us;
        self.wall_epoch = Instant::now();
        self.tail_anchor = None;
        self.eos_emitted = false;
        self.last_position_emit = Instant::now();
        self.needs_preroll = true;
        // `SeekDone` carries the exact value the element asked for (it
        // compares it against its own `currentSeekPosition`). While paused
        // defer it until the preroll frame has been rendered, so a `seeked`
        // handler that reads the video sees the new frame (GStreamer's
        // pipeline prerolls before reporting seek-done). Internal re-anchors
        // (such as playback-rate changes) pass `emit_seek_done = false` so
        // they never emit a spurious `SeekDone`.
        if emit_seek_done {
            if self.playing {
                self.pending_seek_event = None;
                self.emit(PlayerEvent::SeekDone(time));
                self.emit_position();
            } else {
                self.pending_seek_event = Some(time);
            }
        }
    }

    fn decode_audio(&mut self, eos: bool) -> bool {
        if !self.audio_active_for_current_rate() {
            return false;
        }
        let mut did_work = false;
        let mut resampler_failed = false;
        let rate = self.rate;
        loop {
            let (out_rate, ahead_frames) = match self.audio_out.as_ref() {
                Some(out) => {
                    let Some(out_rate) = effective_audio_out_rate(out.sample_rate, rate) else {
                        resampler_failed = true;
                        break;
                    };
                    let ahead = (out.sample_rate as f64 * AUDIO_QUEUE_SECONDS).max(2048.0) as usize;
                    (out_rate, ahead)
                },
                None => return did_work,
            };
            match self.audio_out.as_ref() {
                Some(out) if out.queued_frames() < ahead_frames => {},
                _ => break,
            }
            let Some(audio) = self.audio.as_mut() else {
                break;
            };
            if audio.eos {
                break;
            }

            // Pull the next sample from the demuxer and decode it. The
            // sample bytes are copied into the Symphonia packet so the
            // borrow of the demuxer ends before the decoder is touched.
            let track = audio.track;
            let timescale = audio.timescale;
            let decoded = match self.demuxer.next_sample_state(track) {
                Ok(NextSample::Sample(sample)) => {
                    let pts_us = edit_time_us(
                        cts_to_us(sample.info.cts, timescale),
                        audio.media_time_us,
                    );
                    let dur_us = units_to_us(u64::from(sample.info.duration), timescale);
                    let packet = Packet::new(
                        0,
                        Timestamp::new(0),
                        SymphoniaDuration::new(0),
                        sample.data.to_vec(),
                    );
                    match audio.decoder.decode(&packet) {
                        Ok(buffer) => {
                            let spec_rate = buffer.spec().rate();
                            let src_rate = if spec_rate > 0 {
                                spec_rate
                            } else {
                                audio.sample_rate
                            };
                            let mut planes: Vec<Vec<f32>> = Vec::new();
                            buffer.copy_to_vecs_planar(&mut planes);
                            Some((src_rate, planes, pts_us, dur_us))
                        },
                        Err(SymphoniaError::ResetRequired) => {
                            audio.decoder.reset();
                            log::debug!("rust player: AAC decoder reset required; packet skipped");
                            None
                        },
                        Err(err) => {
                            log::debug!("rust player: AAC decode failed: {err}");
                            None
                        },
                    }
                },
                Ok(NextSample::WaitingForData) => {
                    if eos {
                        audio.eos = true;
                        log::warn!("rust player: audio track truncated at end of stream");
                        if let Some(resampler) = audio.resampler.as_mut() {
                            match resampler.flush_eos() {
                                Ok(tail) if !tail.is_empty() => {
                                    push_audio_planes(self.audio_out.as_ref(), &tail);
                                    did_work = true;
                                },
                                Ok(_) => {},
                                Err(err) => {
                                    log::warn!("rust player: audio resampler EOS drain failed: {err}");
                                },
                            }
                        }
                    }
                    break;
                },
                Ok(NextSample::End) => {
                    audio.eos = true;
                    if let Some(resampler) = audio.resampler.as_mut() {
                        match resampler.flush_eos() {
                            Ok(tail) if !tail.is_empty() => {
                                push_audio_planes(self.audio_out.as_ref(), &tail);
                                did_work = true;
                            },
                            Ok(_) => {},
                            Err(err) => {
                                log::warn!("rust player: audio resampler EOS drain failed: {err}");
                            },
                        }
                    }
                    break;
                },
                Err(err) => {
                    log::warn!("rust player: audio demux failed: {err}");
                    audio.eos = true;
                    break;
                },
            };
            let Some((src_rate, mut planes, pts_us, dur_us)) = decoded else {
                continue;
            };
            did_work = true;

            // Trim leading audio before the edit-list start / seek target.
            // On the initial load `drop_before_us` is 0 and the first packet(s)
            // can have negative presentation times (AAC priming before the
            // edit-list `media_time`); those are dropped here too.
            if pts_us < audio.drop_before_us &&
                pts_us.saturating_add(dur_us) <= audio.drop_before_us
            {
                continue;
            }
            if pts_us < audio.drop_before_us {
                let trim_u128 = audio.drop_before_us.saturating_sub(pts_us) as u128 *
                    u128::from(src_rate) /
                    1_000_000;
                let trim = usize::try_from(trim_u128).unwrap_or(usize::MAX);
                if trim > 0 {
                    for plane in planes.iter_mut() {
                        let count = trim.min(plane.len());
                        plane.drain(..count);
                    }
                }
            }

            let src_channels = planes.len();
            if src_channels == 0 || planes.iter().all(Vec::is_empty) {
                continue;
            }
            // Clear the trim target only once we actually produce non-empty
            // audio past it, so a completely drained packet cannot let a
            // following pre-target packet through untrimmed.
            audio.drop_before_us = 0;

            let in_rate = src_rate as usize;
            if in_rate == 0 {
                continue;
            }

            // Resample to the rate the device must consume at: device rate /
            // playback rate. (`rate != 1.0` therefore changes pitch; this
            // first slice has no time-stretch.)
            let resampled = if in_rate == out_rate {
                audio.resampler = None;
                planes
            } else {
                let needs_new = !audio
                    .resampler
                    .as_ref()
                    .is_some_and(|r| r.matches(src_channels, in_rate, out_rate));
                if needs_new {
                    match AudioResampler::new(src_channels, in_rate, out_rate) {
                        Ok(resampler) => audio.resampler = Some(resampler),
                        Err(err) => {
                            log::warn!(
                                "rust player: resampler creation failed \
                                 (channels={src_channels}, {in_rate}->{out_rate}): {err}; \
                                 handing over to wall clock"
                            );
                            audio.resampler = None;
                            resampler_failed = true;
                            break;
                        },
                    }
                }
                let Some(resampler) = audio.resampler.as_mut() else {
                    continue;
                };
                match resampler.process_planar(&planes) {
                    Ok(out_planes) => out_planes,
                    Err(err) => {
                        log::warn!("rust player: audio resampling failed for a packet: {err}");
                        continue;
                    },
                }
            };

            push_audio_planes(self.audio_out.as_ref(), &resampled);
        }
        if resampler_failed {
            self.fallback_to_wall_clock();
        }
        did_work
    }

    fn decode_video(&mut self, eos: bool) -> bool {
        let mut did_work = false;
        loop {
            if self.video.eos {
                break;
            }
            if self.video.queue.len() >= VIDEO_QUEUE_MAX_FRAMES {
                break;
            }
            let last_dts_us = self.video.last_dts_us;
            let pos_us = self.position_us();
            if last_dts_us >= 0 && last_dts_us > pos_us.saturating_add(VIDEO_LOOKAHEAD_US) {
                break;
            }
            let track = self.video.track;
            let timescale = self.video.timescale;
            let media_time_us = self.video.media_time_us;
            let decoded = match self.demuxer.next_sample_state(track) {
                Ok(NextSample::Sample(sample)) => {
                    // Feed the decoder the raw (non-negative) timestamp and
                    // subtract the edit-list offset when the frame comes back:
                    // VideoToolbox timestamp handling stays in its usual
                    // non-negative range while presentation is aligned.
                    let pts_us = cts_to_us(sample.info.cts, timescale);
                    let dts_us =
                        edit_time_us(units_to_us(sample.info.dts, timescale), media_time_us);
                    let result = self.video.decoder.decode(sample.data, pts_us);
                    Some((result, dts_us, media_time_us))
                },
                Ok(NextSample::WaitingForData) => {
                    if eos {
                        self.video.eos = true;
                        log::warn!("rust player: video track truncated at end of stream");
                    }
                    break;
                },
                Ok(NextSample::End) => {
                    self.video.eos = true;
                    break;
                },
                Err(err) => {
                    log::warn!("rust player: video demux failed: {err}");
                    self.video.eos = true;
                    break;
                },
            };
            let Some((result, dts_us, media_time_us)) = decoded else {
                continue;
            };
            did_work = true;
            self.video.last_dts_us = dts_us;
            match result {
                Ok(Some(mut frame)) => {
                    frame.pts_us = edit_time_us(frame.pts_us, media_time_us);
                    let drop_before_us = self.video.drop_before_us;
                    insert_video_frame(&mut self.video.queue, drop_before_us, frame);
                },
                Ok(None) => {},
                Err(err) => log::warn!("rust player: H264 decode failed: {err}"),
            }
        }
        if self.video.eos && !self.video.flushed {
            self.video.flushed = true;
            let media_time_us = self.video.media_time_us;
            match self.video.decoder.flush() {
                Ok(frames) => {
                    let drop_before_us = self.video.drop_before_us;
                    for mut frame in frames {
                        frame.pts_us = edit_time_us(frame.pts_us, media_time_us);
                        insert_video_frame(&mut self.video.queue, drop_before_us, frame);
                    }
                },
                Err(err) => log::warn!("rust player: H264 flush failed: {err}"),
            }
        }
        did_work
    }

    fn present_video(&mut self, pos_us: i64) -> bool {
        let mut did_work = false;
        loop {
            let Some(front) = self.video.queue.first() else {
                break;
            };
            if front.pts_us > pos_us {
                break;
            }
            let frame = self.video.queue.remove(0);
            did_work = true;
            // The frame just before a seek target covers that target until the
            // next frame starts; keep it even if the target is farther ahead
            // than the late-frame tolerance (low frame rates). Also keep the
            // final frame of the stream so a slow decode never drops the end.
            let covering = frame.pts_us < self.video.drop_before_us;
            let is_last = self.video.eos && self.video.flushed && self.video.queue.is_empty();
            if !covering && !is_last && frame.pts_us < pos_us.saturating_sub(LATE_FRAME_TOLERANCE_US)
            {
                // Too late to be useful; drop it to keep A/V sync.
                continue;
            }
            let Some(renderer) = self.renderer.as_ref() else {
                continue;
            };
            let (Ok(width), Ok(height)) = (i32::try_from(frame.width), i32::try_from(frame.height))
            else {
                continue;
            };
            if width <= 0 || height <= 0 {
                continue;
            }
            let buffer = Arc::new(RawFrameBuffer(Arc::new(frame.data)));
            if let Some(video_frame) = VideoFrame::new(width, height, buffer) {
                lock_or_recover(renderer).render(video_frame);
                self.emit(PlayerEvent::VideoFrameUpdated);
            }
        }
        did_work
    }

    /// Decode and render one frame while paused (initial load and after every
    /// seek), mirroring GStreamer's preroll. Returns true when decoding or
    /// presenting made progress (the caller yields instead of sleeping).
    fn preroll(&mut self, eos: bool) -> bool {
        let pos_us = self.base_pos_us;
        let mut did_work = false;
        if self.decode_audio(eos) {
            did_work = true;
        }
        if self.decode_video(eos) {
            did_work = true;
        }
        let first_pts = self.video.queue.first().map(|frame| frame.pts_us);
        // Only consider the seek target covered once we have decoded a frame at
        // or past `pos_us`, filled the reorder queue, or flushed through EOS.
        // Checking only `first_pts <= pos_us` would fire `SeekDone` early with
        // an intermediate cover frame while still waiting for network bytes.
        let reached_target = self.video.queue.iter().any(|frame| frame.pts_us >= pos_us);
        let ready = reached_target ||
            self.video.queue.len() >= VIDEO_QUEUE_MAX_FRAMES ||
            (self.video.eos && self.video.flushed);
        if ready {
            if let Some(pts_us) = first_pts {
                // Present the frame covering `pos_us`. If decoding starts
                // after `pos_us` (or only ahead frames are buffered), show the
                // earliest decoded frame anyway, as the GStreamer preroll does.
                let present_pos = if pts_us <= pos_us { pos_us } else { pts_us };
                if self.present_video(present_pos) {
                    did_work = true;
                }
            }
            self.needs_preroll = false;
            if let Some(time) = self.pending_seek_event.take() {
                self.emit(PlayerEvent::SeekDone(time));
                self.emit_position();
            }
        }
        did_work
    }

    fn media_finished(&self) -> bool {
        if !self.video.eos || !self.video.flushed || !self.video.queue.is_empty() {
            return false;
        }
        if !self.audio_active_for_current_rate() {
            return true;
        }
        match (&self.audio, &self.audio_out) {
            (Some(audio), Some(out)) => audio.eos && out.queued_frames() == 0,
            // No audio track, or no audio device to play it through: only
            // video matters.
            _ => true,
        }
    }

    fn run_loop(&mut self) {
        loop {
            // Snapshot controls and take pending work.
            let (stopped, paused, rate, muted, volume, eos, seek_request, chunks) = {
                let mut c = lock_or_recover(&self.shared.inner);
                let chunks = std::mem::take(&mut c.pending_data);
                let seek_request = c.seek_request.take();
                (
                    c.stopped,
                    c.paused,
                    c.playback_rate,
                    c.muted,
                    c.volume,
                    c.eos,
                    seek_request,
                    chunks,
                )
            };
            if stopped {
                break;
            }
            let had_chunks = !chunks.is_empty();
            for chunk in chunks {
                self.demuxer.push(&chunk);
            }
            if let Some(out) = &self.audio_out {
                out.set_volume(volume);
                out.set_muted(muted);
            }

            if rate.is_finite() && rate > 0.0 && (rate - self.rate).abs() > 1e-9 {
                let pos_us = if self.playing {
                    self.position_us()
                } else {
                    self.base_pos_us
                };
                let had_audio_rate = self.audio_active_for_current_rate();
                self.audio_suppressed_for_rate = false;
                let has_audio_rate = self.can_play_audio_at(rate);
                self.rate = rate;
                if !has_audio_rate {
                    if let Some(out) = &mut self.audio_out {
                        out.pause();
                        out.clear();
                    }
                    self.rebase(pos_us);
                } else if self.playing ||
                    (self.audio.is_some() && self.audio_out.is_some()) ||
                    !had_audio_rate
                {
                    // Re-anchor decoders and clock at the current position:
                    // audio already queued was resampled for the old rate and
                    // would desynchronise A/V if left playing. While paused
                    // the same re-anchor is needed when there is audio
                    // output, because resuming would otherwise play the
                    // queued audio at the old ratio first.
                    let pos_secs = pos_us.max(0) as f64 / 1_000_000.0;
                    self.perform_seek(pos_secs, false);
                } else {
                    self.rebase(pos_us);
                }
            }

            if let Some(time) = seek_request {
                self.perform_seek(time, true);
            }

            // Play / pause transition.
            let want_playing = !paused;
            if want_playing != self.playing {
                if want_playing {
                    let pos_us = self.base_pos_us;
                    self.rebase(pos_us);
                    if self.audio_active_for_current_rate() {
                        let audio_started = match &mut self.audio_out {
                            Some(out) => out.play(),
                            None => true,
                        };
                        if !audio_started {
                            // Without a running device the audio clock never
                            // advances and the queue never drains, so the tail of
                            // the video would never be presented and EOS would
                            // never fire: drop the output and continue on the
                            // wall clock.
                            log::warn!(
                                "rust player: audio output failed to start; continuing without sound"
                            );
                            self.audio_out = None;
                        }
                    }
                    self.emit(PlayerEvent::StateChanged(PlaybackState::Playing));
                } else {
                    let pos_us = self.position_us();
                    if let Some(out) = &mut self.audio_out {
                        out.pause();
                    }
                    self.rebase(pos_us);
                    self.emit_position();
                    self.emit(PlayerEvent::StateChanged(PlaybackState::Paused));
                }
                self.playing = want_playing;
            }
            self.update_buffered(eos);

            if !self.playing {
                if self.needs_preroll {
                    if self.preroll(eos) {
                        thread::yield_now();
                    } else {
                        self.shared.wait_timeout(WORKER_SHORT_WAIT);
                    }
                } else {
                    self.shared.wait_timeout(WORKER_WAIT);
                }
                continue;
            }

            if self.eos_emitted {
                self.shared.wait_timeout(WORKER_WAIT);
                continue;
            }

            let mut did_work = had_chunks;
            if self.decode_audio(eos) {
                did_work = true;
            }
            if self.decode_video(eos) {
                did_work = true;
            }
            let pos_us = self.position_us();
            if self.present_video(pos_us) {
                self.needs_preroll = false;
                did_work = true;
            }
            if let Some(time) = self.pending_seek_event.take() {
                self.emit(PlayerEvent::SeekDone(time));
                self.emit_position();
            }

            if self.media_finished() {
                if let Some(out) = &mut self.audio_out {
                    out.pause();
                }
                self.eos_emitted = true;
                self.emit_position();
                self.emit(PlayerEvent::EndOfStream);
                // GstPlay also transitions to Stopped when it reaches the
                // end of the stream.
                self.emit(PlayerEvent::StateChanged(PlaybackState::Stopped));
                self.shared.wait_timeout(WORKER_WAIT);
                continue;
            }

            if self.last_position_emit.elapsed() >= POSITION_EVENT_INTERVAL {
                self.emit_position();
                self.last_position_emit = Instant::now();
            }

            if did_work {
                thread::yield_now();
            } else {
                self.shared.wait_timeout(WORKER_SHORT_WAIT);
            }
        }
    }
}

fn run_worker(init: WorkerInit) {
    let WorkerInit {
        demuxer,
        metadata,
        video,
        audio,
        audio_out,
        renderer,
        observer,
        shared,
    } = init;
    let (stopped, paused, rate) = {
        let c = lock_or_recover(&shared.inner);
        (c.stopped, c.paused, c.playback_rate)
    };
    if stopped {
        return;
    }
    let mut engine = RustEngine {
        demuxer,
        video,
        audio,
        audio_out,
        renderer,
        observer,
        shared,
        rate: if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            1.0
        },
        base_pos_us: 0,
        wall_epoch: Instant::now(),
        tail_anchor: None,
        needs_preroll: true,
        pending_seek_event: None,
        playing: !paused,
        audio_suppressed_for_rate: false,
        last_position_emit: Instant::now(),
        eos_emitted: false,
    };
    // The element goes HAVE_NOTHING -> HAVE_METADATA on `MetadataUpdated` and
    // only then HAVE_ENOUGH_DATA on the state change; emitting all three from
    // the worker guarantees exact order and avoids premature metadata events
    // if worker thread spawning had failed.
    let duration = metadata.duration;
    engine.emit(PlayerEvent::MetadataUpdated(metadata));
    if let Some(duration) = duration {
        engine.emit(PlayerEvent::DurationChanged(Some(duration)));
    }
    if !paused && engine.audio_active_for_current_rate() {
        let audio_started = match &mut engine.audio_out {
            Some(out) => out.play(),
            None => true,
        };
        if !audio_started {
            log::warn!("rust player: audio output failed to start; continuing without sound");
            engine.audio_out = None;
        }
    }
    engine.emit(PlayerEvent::StateChanged(if paused {
        PlaybackState::Paused
    } else {
        PlaybackState::Playing
    }));
    engine.run_loop();
}

// ---------------------------------------------------------------------------
// Validation / preparation of the Rust path
// ---------------------------------------------------------------------------

struct PreparedRust {
    demuxer: Mp4Demuxer,
    metadata: Metadata,
    video: VideoState,
    audio: Option<AudioState>,
}

/// Validate that the demuxed file is inside this slice's scope and build the
/// decoders. Consumes the demuxer (dropped on error; the caller still has the
/// raw bytes for the GStreamer fallback).
fn prepare_rust(demuxer: Mp4Demuxer) -> Result<PreparedRust, String> {
    let tracks = demuxer.tracks().map_err(|err| err.to_string())?.to_vec();
    let metadata = demuxer.metadata().map_err(|err| err.to_string())?;

    let mut video_info: Option<(usize, u64, i64, Vec<u8>, u32, u32)> = None;
    let mut audio_info: Option<(usize, u64, i64, Vec<u8>, u32, u16)> = None;
    {
        let context = demuxer
            .context()
            .ok_or_else(|| "missing mp4parse context".to_owned())?;
        let mut video_count = 0usize;
        let mut audio_count = 0usize;
        for info in &tracks {
            let raw_track = context
                .tracks
                .get(info.index)
                .ok_or_else(|| "track index missing from mp4parse context".to_owned())?;
            match info.kind {
                TrackKind::Video => {
                    video_count += 1;
                    if video_count > 1 {
                        return Err("more than one video track".to_owned());
                    }
                    if info.timescale == 0 || info.sample_count == 0 {
                        return Err("video track has no usable samples".to_owned());
                    }
                    let stsd = raw_track
                        .stsd
                        .as_ref()
                        .ok_or_else(|| "video track has no stsd".to_owned())?;
                    if stsd.descriptions.len() != 1 {
                        return Err("multiple video sample descriptions not supported".to_owned());
                    }
                    let Some(TrackCodecConfig::Avc {
                        avcc,
                        width,
                        height,
                    }) = &info.codec_config
                    else {
                        return Err(format!("unsupported video codec {}", info.codec));
                    };
                    if avcc.is_empty() || *width == 0 || *height == 0 {
                        return Err("invalid AVC decoder configuration".to_owned());
                    }
                    let media_time_us = media_time_offset_us(info.media_time, info.timescale);
                    video_info = Some((
                        info.index,
                        info.timescale,
                        media_time_us,
                        avcc.clone(),
                        *width,
                        *height,
                    ));
                },
                TrackKind::Audio => {
                    audio_count += 1;
                    if audio_count > 1 {
                        return Err("more than one audio track".to_owned());
                    }
                    if info.timescale == 0 || info.sample_count == 0 {
                        return Err("audio track has no usable samples".to_owned());
                    }
                    let stsd = raw_track
                        .stsd
                        .as_ref()
                        .ok_or_else(|| "audio track has no stsd".to_owned())?;
                    if stsd.descriptions.len() != 1 {
                        return Err("multiple audio sample descriptions not supported".to_owned());
                    }
                    let Some(TrackCodecConfig::Aac {
                        decoder_specific_config,
                        sample_rate,
                        channels,
                    }) = &info.codec_config
                    else {
                        return Err(format!("unsupported audio codec {}", info.codec));
                    };
                    if decoder_specific_config.is_empty() ||
                        *sample_rate == 0 ||
                        *sample_rate as usize > MAX_RESAMPLE_RATE ||
                        *channels == 0 ||
                        *channels > 2
                    {
                        return Err("unsupported AAC configuration".to_owned());
                    }
                    let is_aac_lc = match stsd.descriptions.iter().next() {
                        Some(mp4parse::SampleEntry::Audio(audio_entry)) => {
                            match &audio_entry.codec_specific {
                                mp4parse::AudioCodecSpecific::ES_Descriptor(esds) => {
                                    is_aac_lc_config(
                                        esds.audio_object_type,
                                        esds.extended_audio_object_type,
                                        decoder_specific_config,
                                    )
                                },
                                _ => false,
                            }
                        },
                        _ => false,
                    };
                    if !is_aac_lc {
                        return Err(
                            "unsupported non-AAC-LC audio profile (e.g. HE-AAC)".to_owned(),
                        );
                    }
                    let media_time_us = media_time_offset_us(info.media_time, info.timescale);
                    audio_info = Some((
                        info.index,
                        info.timescale,
                        media_time_us,
                        decoder_specific_config.clone(),
                        *sample_rate,
                        *channels,
                    ));
                },
                TrackKind::Other => return Err("unsupported non audio/video track".to_owned()),
            }
        }
    }

    let Some((video_track, video_timescale, video_media_time_us, avcc, width, height)) =
        video_info
    else {
        return Err("no video track".to_owned());
    };
    let decoder =
        H264Decoder::new(&avcc, width, height).map_err(|err| format!("H264 decoder: {err}"))?;
    let video = VideoState {
        track: video_track,
        timescale: video_timescale,
        media_time_us: video_media_time_us,
        avcc,
        width,
        height,
        decoder,
        eos: false,
        flushed: false,
        queue: Vec::new(),
        last_dts_us: -1,
        drop_before_us: 0,
    };

    let audio = match audio_info {
        None => None,
        Some((track, timescale, media_time_us, asc, sample_rate, channels)) => {
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_AAC);
            params.with_sample_rate(sample_rate);
            let layout = if channels == 1 {
                Channels::Positioned(Position::FRONT_CENTER)
            } else {
                Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT)
            };
            params.with_channels(layout);
            params.with_extra_data(asc.into_boxed_slice());
            let options = AudioDecoderOptions::default().gapless(false);
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(&params, &options)
                .map_err(|err| format!("AAC decoder: {err}"))?;
            Some(AudioState {
                track,
                timescale,
                media_time_us,
                sample_rate,
                channels: usize::from(channels),
                params,
                decoder,
                eos: false,
                resampler: None,
                drop_before_us: 0,
            })
        },
    };

    Ok(PreparedRust {
        demuxer,
        metadata,
        video,
        audio,
    })
}

// ---------------------------------------------------------------------------
// RustPlayer
// ---------------------------------------------------------------------------

/// Wrapper that lets the player keep the `PlayerGLContext` (used only when
/// the GStreamer fallback is built) inside the `Send` `RustPlayer`.
struct SendGlContext(Box<dyn PlayerGLContext>);

// SAFETY: `PlayerGLContext` only exposes plain integer handles (`GlContext`,
// `NativeDisplay`, `GlApi`) and the GStreamer renderer reads them once when
// it is built; the box itself is never dereferenced on another thread while
// in use.
unsafe impl Send for SendGlContext {}

enum PlayerState {
    /// Deciding: bytes are buffered while trying to parse the `moov` box.
    Undecided {
        demuxer: Mp4Demuxer,
        /// Copy of every byte pushed so far, kept so a fallback to GStreamer
        /// can replay them (`Mp4Demuxer` does not expose its buffer).
        bytes: Vec<u8>,
    },
    /// The Rust worker owns demuxing, decoding and playback.
    Rust { worker: Option<JoinHandle<()>> },
    /// Fallback: everything is proxied to the GStreamer player.
    GStreamer(Arc<Mutex<GStreamerPlayer>>),
    /// `stop()` was called: the player is inert until dropped (like
    /// `GStreamerPlayer::stop`, which drops its source and metadata).
    Stopped,
}

/// Fork (timpim): `Player` for progressive MP4 (H.264 + AAC-LC) in Rust,
/// with a transparent GStreamer fallback. See the module docs.
pub struct RustPlayer {
    id: usize,
    context_id: ClientContextId,
    backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
    stream_type: StreamType,
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    gl_context: Mutex<Option<SendGlContext>>,
    shared: Arc<Shared>,
    state: Mutex<PlayerState>,
}

impl RustPlayer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: usize,
        context_id: &ClientContextId,
        backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
        stream_type: StreamType,
        observer: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        gl_context: Box<dyn PlayerGLContext>,
    ) -> RustPlayer {
        let observer = Arc::new(Mutex::new(observer));
        // The media element's data source starts locked and only hands chunks
        // to the player after a `NeedData` event; emit the first one right
        // away, mirroring what `GStreamerPlayer::setup` does through appsrc.
        let _ = lock_or_recover(&observer).send(PlayerEvent::NeedData);
        Self {
            id,
            context_id: *context_id,
            backend_chan,
            stream_type,
            observer,
            video_renderer,
            audio_renderer,
            gl_context: Mutex::new(Some(SendGlContext(gl_context))),
            shared: Arc::new(Shared::new()),
            state: Mutex::new(PlayerState::Undecided {
                demuxer: Mp4Demuxer::new(),
                bytes: Vec::new(),
            }),
        }
    }

    /// Take the demuxer and buffered bytes out of the `Undecided` state,
    /// leaving `Stopped` behind until the caller installs the next state.
    /// Returns `None` in any other state.
    fn take_undecided(state: &mut PlayerState) -> Option<(Mp4Demuxer, Vec<u8>)> {
        if !matches!(&*state, PlayerState::Undecided { .. }) {
            return None;
        }
        match std::mem::replace(state, PlayerState::Stopped) {
            PlayerState::Undecided { demuxer, bytes } => Some((demuxer, bytes)),
            _ => None,
        }
    }

    /// Try to enter the Rust path with a parsed demuxer. Any validation
    /// failure (or inability to build the decoders) switches to the
    /// GStreamer fallback with the buffered bytes.
    fn try_start_rust(&self, slot: &mut PlayerState, demuxer: Mp4Demuxer, bytes: Vec<u8>) {
        let prepared = match prepare_rust(demuxer) {
            Ok(prepared) => prepared,
            Err(reason) => {
                log::debug!("rust player: falling back to GStreamer: {reason}");
                self.switch_to_gstreamer(slot, bytes);
                return;
            },
        };
        let PreparedRust {
            demuxer,
            metadata,
            video,
            audio,
        } = prepared;
        let audio_out = match &audio {
            Some(audio) => match AudioOutput::new(audio.sample_rate) {
                Ok(output) => Some(output),
                Err(err) => {
                    log::warn!(
                        "rust player: audio output unavailable ({err}); continuing without sound"
                    );
                    None
                },
            },
            None => None,
        };
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.duration = metadata.duration;
            // Publish the buffered range right away (the worker's
            // `update_buffered` keeps it current afterwards), so a paused
            // element that asks for `buffered()`/`seekable()` before the
            // worker runs does not see an empty range — including when
            // `end_of_stream()` starts the worker on a chunked `moov`-at-end
            // file whose `input_size` was never known.
            c.buffered_end_secs = match (metadata.duration, c.input_size) {
                (Some(duration), _) if c.eos => duration.as_secs_f64(),
                (Some(duration), Some(size)) if size > 0 => {
                    let ratio = (bytes.len() as f64 / size as f64).clamp(0.0, 1.0);
                    duration.as_secs_f64() * ratio
                },
                _ => 0.0,
            };
            c.pending_data.clear();
            c.stopped = false;
            let pending = c.pending_seek.take();
            if c.seek_request.is_none() {
                c.seek_request = pending;
            }
        }
        let init = WorkerInit {
            demuxer,
            metadata,
            video,
            audio,
            audio_out,
            renderer: self.video_renderer.clone(),
            observer: self.observer.clone(),
            shared: self.shared.clone(),
        };
        match thread::Builder::new()
            .name("RustPlayer".to_owned())
            .spawn(move || run_worker(init))
        {
            Ok(handle) => {
                // The GL context is only needed by the GStreamer fallback.
                // Drop it once the Rust worker is running: keeping it until
                // now lets `switch_to_gstreamer` still build the fallback if
                // the spawn fails.
                let _ = lock_or_recover(&self.gl_context).take();
                *slot = PlayerState::Rust {
                    worker: Some(handle),
                };
            },
            Err(err) => {
                log::warn!("rust player: worker spawn failed ({err}); falling back to GStreamer");
                self.switch_to_gstreamer(slot, bytes);
            },
        }
    }

    /// Build the GStreamer player, replay the recorded control state and all
    /// buffered bytes into it, and switch `slot` to `PlayerState::GStreamer`.
    /// From then on every call is proxied to it.
    fn switch_to_gstreamer(&self, slot: &mut PlayerState, buffered: Vec<u8>) {
        let Some(SendGlContext(gl_context)) = lock_or_recover(&self.gl_context).take() else {
            log::error!("rust player: cannot fall back to GStreamer (no GL context left)");
            *slot = PlayerState::Stopped;
            let _ = lock_or_recover(&self.observer).send(PlayerEvent::Error(
                "rust player fallback unavailable (missing GL context)".to_owned(),
            ));
            return;
        };
        let observer = lock_or_recover(&self.observer).clone();
        let gst = Arc::new(Mutex::new(GStreamerPlayer::new(
            self.id,
            &self.context_id,
            self.backend_chan.clone(),
            self.stream_type,
            observer,
            self.video_renderer.clone(),
            self.audio_renderer.clone(),
            gl_context,
        )));
        let (
            input_size,
            seekable,
            muted,
            volume,
            playback_rate,
            download_buffering_enabled,
            paused,
            pending_seek,
        ) = {
            let mut c = lock_or_recover(&self.shared.inner);
            // A seek requested while still deciding lives in `pending_seek`;
            // if `try_start_rust` already moved it to `seek_request` before
            // the worker failed to spawn, replay that one instead.
            let pending_seek = match c.pending_seek.take() {
                Some(time) => Some(time),
                None => c.seek_request.take(),
            };
            (
                c.input_size,
                c.seekable,
                c.muted,
                c.volume,
                c.playback_rate,
                c.download_buffering_enabled,
                c.paused,
                pending_seek,
            )
        };
        {
            let gst_player = lock_or_recover(&gst);
            // `set_download_buffering_enabled` runs `GStreamerPlayer::setup`
            // (which registers the source and emits its first NeedData), so
            // it must be the first call, as in the GStreamer path.
            if let Err(err) = gst_player.set_download_buffering_enabled(download_buffering_enabled) {
                log::warn!("rust player fallback: set_download_buffering_enabled failed: {err:?}");
            }
            let _ = gst_player.set_seekable(seekable);
            if let Some(size) = input_size {
                if size > 0 {
                    let _ = gst_player.set_input_size(size);
                }
            }
            let _ = gst_player.set_mute(muted);
            if (volume - 1.0).abs() > f64::EPSILON {
                let _ = gst_player.set_volume(volume);
            }
            if (playback_rate - 1.0).abs() > f64::EPSILON {
                let _ = gst_player.set_playback_rate(playback_rate);
            }
            // Replay all buffered bytes in one `push_data` call: `ServoSrc`
            // has a 50 MiB queue (> `MAX_DECISION_INPUT_SIZE`) and splits the
            // buffer into 4 KiB blocks internally while honoring `seeking`.
            // Pushing chunk-by-chunk risked hitting `PlayerError::EnoughData`
            // mid-replay and silently dropping the tail of `buffered`.
            if !buffered.is_empty() {
                if let Err(err) = gst_player.push_data(buffered) {
                    log::warn!("rust player fallback: push_data replay failed: {err:?}");
                }
            }
            if let Some(time) = pending_seek {
                if let Err(err) = gst_player.seek(time) {
                    log::warn!("rust player fallback: pending seek failed: {err:?}");
                }
            }
            if !paused {
                if let Err(err) = gst_player.play() {
                    log::warn!("rust player fallback: play failed: {err:?}");
                }
            }
        }
        *slot = PlayerState::GStreamer(gst);
    }
}

impl Player for RustPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).play();
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        let mut c = lock_or_recover(&self.shared.inner);
        if c.paused {
            c.paused = false;
            c.can_resume = false;
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).pause();
        }
        let mut c = lock_or_recover(&self.shared.inner);
        if !c.paused {
            c.paused = true;
            c.can_resume = true;
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn paused(&self) -> bool {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).paused();
        }
        lock_or_recover(&self.shared.inner).paused
    }

    fn can_resume(&self) -> bool {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).can_resume();
        }
        lock_or_recover(&self.shared.inner).can_resume
    }

    fn stop(&self) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).stop();
        }
        if matches!(&*state, PlayerState::Stopped) {
            // Already stopped: do not emit another Stopped state change.
            return Ok(());
        }
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.paused = true;
            c.can_resume = false;
            c.pending_data.clear();
            c.seek_request = None;
            c.pending_seek = None;
            c.eos = false;
            c.duration = None;
            c.buffered_end_secs = 0.0;
            c.stopped = true;
            self.shared.cond.notify_all();
        }
        let was_rust = matches!(&*state, PlayerState::Rust { .. });
        if let PlayerState::Rust { worker } = &mut *state {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
        // Both a live worker and an undecided player become inert; the latter
        // can no longer start Rust or fall back after stop().
        *state = PlayerState::Stopped;
        if was_rust {
            let _ = lock_or_recover(&self.observer)
                .send(PlayerEvent::StateChanged(PlaybackState::Stopped));
        }
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).seek(time);
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        if !time.is_finite() {
            return Err(PlayerError::SeekOutOfRange);
        }
        let is_rust = matches!(&*state, PlayerState::Rust { .. });
        let mut c = lock_or_recover(&self.shared.inner);
        if let Some(duration) = c.duration {
            if time > duration.as_secs_f64() {
                return Err(PlayerError::SeekOutOfRange);
            }
        }
        if is_rust {
            c.seek_request = Some(time);
        } else {
            c.pending_seek = Some(time);
        }
        self.shared.cond.notify_all();
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).seekable();
        }
        let c = lock_or_recover(&self.shared.inner);
        let Some(duration) = c.duration else {
            return Vec::new();
        };
        if !c.seekable {
            // The response was not seekable (e.g. HTTP 200 without Range).
            // Mirror `GStreamerPlayer::seekable`, which falls back to the
            // buffered range in that case: `[0, duration]` is only exposed
            // for a seekable source, and without a buffered range the list
            // is empty (HTMLMediaElement then refuses to seek).
            let end = c.buffered_end_secs.min(duration.as_secs_f64());
            return if end > 0.0 {
                vec![Range { start: 0.0, end }]
            } else {
                Vec::new()
            };
        }
        vec![Range {
            start: 0.0,
            end: duration.as_secs_f64(),
        }]
    }

    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_mute(muted);
        }
        let mut c = lock_or_recover(&self.shared.inner);
        c.muted = muted;
        self.shared.cond.notify_all();
        Ok(())
    }

    fn muted(&self) -> bool {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).muted();
        }
        lock_or_recover(&self.shared.inner).muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_volume(volume);
        }
        let mut c = lock_or_recover(&self.shared.inner);
        c.volume = if volume.is_finite() { volume } else { 1.0 };
        self.shared.cond.notify_all();
        Ok(())
    }

    fn volume(&self) -> f64 {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).volume();
        }
        lock_or_recover(&self.shared.inner).volume
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_input_size(size);
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        let over_limit = {
            let mut c = lock_or_recover(&self.shared.inner);
            c.input_size = Some(size);
            size > MAX_DECISION_INPUT_SIZE
        };
        if over_limit {
            if let Some((_demuxer, bytes)) = Self::take_undecided(&mut state) {
                self.switch_to_gstreamer(&mut state, bytes);
            }
            return Ok(());
        }
        // If the moov was already parsed while the size was unknown (a chunked
        // response), a size that fits now lets the Rust path start.
        let ready = size > 0 &&
            matches!(&*state, PlayerState::Undecided { demuxer, .. } if demuxer.is_ready());
        if ready {
            if let Some((demuxer, bytes)) = Self::take_undecided(&mut state) {
                self.try_start_rust(&mut state, demuxer, bytes);
            }
        }
        self.shared.cond.notify_all();
        Ok(())
    }

    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_seekable(seekable);
        }
        lock_or_recover(&self.shared.inner).seekable = seekable;
        Ok(())
    }

    fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_download_buffering_enabled(enabled);
        }
        lock_or_recover(&self.shared.inner).download_buffering_enabled = enabled;
        Ok(())
    }

    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_playback_rate(playback_rate);
        }
        let rate = if playback_rate.is_finite() && playback_rate > 0.0 {
            playback_rate
        } else {
            1.0
        };
        let changed = {
            let mut c = lock_or_recover(&self.shared.inner);
            if c.playback_rate == rate {
                false
            } else {
                c.playback_rate = rate;
                true
            }
        };
        if changed {
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).playback_rate();
        }
        lock_or_recover(&self.shared.inner).playback_rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).push_data(data);
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Err(PlayerError::BufferPushFailed);
        }
        if matches!(&*state, PlayerState::Rust { .. }) {
            if !data.is_empty() {
                let mut c = lock_or_recover(&self.shared.inner);
                c.pending_data.push_back(data);
                self.shared.cond.notify_all();
            }
            return Ok(());
        }

        // Undecided: buffer and try to decide.
        let input_size = lock_or_recover(&self.shared.inner).input_size;
        if input_size.is_some_and(|size| size > MAX_DECISION_INPUT_SIZE) {
            if let Some((_demuxer, mut bytes)) = Self::take_undecided(&mut state) {
                bytes.extend_from_slice(&data);
                self.switch_to_gstreamer(&mut state, bytes);
            }
            return Ok(());
        }
        // The Rust path keeps the whole file in memory, so only start it when
        // the size is known (Content-Length <= MAX_DECISION_INPUT_SIZE), or at
        // end_of_stream if the buffered file fits. Without a known size, keep
        // buffering only up to the same limit and fall back to GStreamer once
        // that is crossed.
        let known_size_fits = input_size.is_some_and(|size| {
            size > 0 && size <= MAX_DECISION_INPUT_SIZE
        });

        enum AfterPush {
            KeepBuffering,
            Parsed,
            Fallback,
        }
        let after = match &mut *state {
            PlayerState::Undecided { demuxer, bytes } => {
                bytes.extend_from_slice(&data);
                demuxer.push(&data);
                if bytes.len() as u64 > MAX_DECISION_INPUT_SIZE {
                    log::debug!(
                        "rust player: buffered more than {MAX_DECISION_INPUT_SIZE} bytes while \
                         deciding; falling back to GStreamer"
                    );
                    AfterPush::Fallback
                } else {
                    match demuxer.try_parse() {
                        Ok(true) => {
                            if known_size_fits {
                                AfterPush::Parsed
                            } else {
                                AfterPush::KeepBuffering
                            }
                        },
                        Ok(false) => {
                            if bytes.len() > MAX_MOOV_PREFIX {
                                log::debug!(
                                    "rust player: no moov in the first {MAX_MOOV_PREFIX} bytes; \
                                     falling back to GStreamer"
                                );
                                AfterPush::Fallback
                            } else {
                                AfterPush::KeepBuffering
                            }
                        },
                        Err(err) => {
                            log::debug!(
                                "rust player: demux failed ({err}); falling back to GStreamer"
                            );
                            AfterPush::Fallback
                        },
                    }
                }
            },
            _ => return Ok(()),
        };
        match after {
            AfterPush::KeepBuffering => Ok(()),
            AfterPush::Fallback => {
                if let Some((_demuxer, bytes)) = Self::take_undecided(&mut state) {
                    self.switch_to_gstreamer(&mut state, bytes);
                }
                Ok(())
            },
            AfterPush::Parsed => {
                if let Some((demuxer, bytes)) = Self::take_undecided(&mut state) {
                    self.try_start_rust(&mut state, demuxer, bytes);
                }
                Ok(())
            },
        }
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).end_of_stream();
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.eos = true;
            self.shared.cond.notify_all();
        }
        if matches!(&*state, PlayerState::Rust { .. }) {
            return Ok(());
        }
        // Undecided at EOS: a file that fits in memory may keep its `moov` at
        // the end (`finish` parses the whole buffered file and also checks for
        // late `moof` boxes even if `moov` was already parsed). Larger files
        // already fell back when the size limit was crossed (or here, if the
        // complete file is still too big for the Rust path).
        let ready = match &mut *state {
            PlayerState::Undecided { demuxer, bytes } => {
                let fits = bytes.len() as u64 <= MAX_DECISION_INPUT_SIZE;
                let parsed = match demuxer.finish() {
                    Ok(()) => true,
                    Err(err) => {
                        log::debug!(
                            "rust player: could not parse the complete file ({err}); \
                             falling back to GStreamer"
                        );
                        false
                    },
                };
                parsed && fits
            },
            _ => false,
        };
        let Some((demuxer, bytes)) = Self::take_undecided(&mut state) else {
            return Ok(());
        };
        if ready {
            self.try_start_rust(&mut state, demuxer, bytes);
        } else {
            self.switch_to_gstreamer(&mut state, bytes);
        }
        // If the Rust path could not start and the player fell back to
        // GStreamer, forward the end of stream to it as well.
        if let PlayerState::GStreamer(gst) = &*state {
            if let Err(err) = lock_or_recover(gst).end_of_stream() {
                log::warn!("rust player fallback: end_of_stream failed: {err:?}");
            }
        }
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).buffered();
        }
        let c = lock_or_recover(&self.shared.inner);
        let stored_duration = c.duration;
        let Some(duration) = stored_duration else {
            return Vec::new();
        };
        let end = c.buffered_end_secs.min(duration.as_secs_f64());
        if end > 0.0 {
            vec![Range { start: 0.0, end }]
        } else {
            Vec::new()
        }
    }

    fn set_stream(&self, stream: &MediaStreamId, only_stream: bool) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_stream(stream, only_stream);
        }
        let _ = (stream, only_stream);
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).render_use_gl();
        }
        false
    }

    fn set_audio_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_audio_track(stream_index, enabled);
        }
        // Single audio track in this slice; enabling/disabling it is a no-op
        // (the track list still reflects the metadata's audio_tracks).
        let _ = (stream_index, enabled);
        Ok(())
    }

    fn set_video_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if let PlayerState::GStreamer(gst) = &*state {
            return lock_or_recover(gst).set_video_track(stream_index, enabled);
        }
        let _ = (stream_index, enabled);
        Ok(())
    }
}

impl MediaInstance for RustPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        self.set_mute(val).map_err(|_| MediaInstanceError)
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.pause().map_err(|_| MediaInstanceError)
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        if !self.can_resume() {
            return Ok(());
        }
        self.play().map_err(|_| MediaInstanceError)
    }
}

impl MallocSizeOf for RustPlayer {
    fn size_of(&self, _ops: &mut MallocSizeOfOps) -> usize {
        // All heap memory is either shared with the backend or external
        // (GStreamer, VideoToolbox, cpal, the demuxer); reporting 0 matches
        // the derive-based GStreamerPlayer's treatment of those fields.
        0
    }
}

impl Drop for RustPlayer {
    fn drop(&mut self) {
        let old = {
            let mut slot = lock_or_recover(&self.state);
            std::mem::replace(&mut *slot, PlayerState::Stopped)
        };
        match old {
            PlayerState::Rust { mut worker } => {
                {
                    let mut c = lock_or_recover(&self.shared.inner);
                    c.stopped = true;
                    self.shared.cond.notify_all();
                }
                if let Some(handle) = worker.take() {
                    let _ = handle.join();
                }
            },
            PlayerState::GStreamer(gst) => {
                // Dropping `GStreamerPlayer` stops its pipeline and already
                // sends `BackendMsg::Shutdown` for `(self.context_id, self.id)`;
                // do not send a duplicate shutdown message below.
                drop(gst);
                return;
            },
            PlayerState::Undecided { .. } | PlayerState::Stopped => {},
        }
        // Mirror GStreamerPlayer::drop: tell the backend this instance is
        // gone.
        let (tx_ack, rx_ack) = mpsc::channel();
        let _ = lock_or_recover(&self.backend_chan).send(BackendMsg::Shutdown {
            context: self.context_id,
            id: self.id,
            tx_ack,
        });
        let _ = rx_ack.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AudioResampler, audio_params_support_rate, cts_to_us, demux_seek_time, edit_time_us,
        insert_video_frame, is_aac_lc_config, media_time_offset_us, rate_supports_audio,
        units_to_us,
    };
    use crate::video_toolbox::DecodedFrame;
    use servo_media_demux::{Mp4Demuxer, NextSample, TrackCodecConfig, TrackKind};
    use std::time::Duration;
    use symphonia::core::audio::{Channels, Position};
    use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
    use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoderOptions};
    use symphonia::core::packet::Packet;
    use symphonia::core::units::{Duration as SymphoniaDuration, Timestamp};

    #[test]
    fn test_fixture_edit_lists_produce_expected_offsets() {
        // test-1s.mp4: video elst media_time=664@10000 (66.4 ms), audio
        // media_time=1024@44100 (23.2 ms); both offsets must reach the player.
        let bytes = include_bytes!("../../../../tests/wpt/tests/media/test-1s.mp4");
        let demuxer = Mp4Demuxer::from_bytes(bytes).expect("fixture parses");
        let tracks = demuxer.tracks().expect("tracks");
        let video = tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .expect("video track");
        let audio = tracks
            .iter()
            .find(|track| track.kind == TrackKind::Audio)
            .expect("audio track");
        assert_eq!(
            media_time_offset_us(video.media_time, video.timescale),
            66_400
        );
        assert_eq!(
            media_time_offset_us(audio.media_time, audio.timescale),
            23_219
        );
        // The first AAC packet starts at raw cts 0 -> presentation -23.2 ms,
        // so the edit-list trim drops it; the second packet starts at 0.
        let audio_samples = demuxer.sample_at(audio.index, 0).expect("sample 0");
        let first = audio_samples.expect("first audio sample");
        assert!(edit_time_us(cts_to_us(first.info.cts, audio.timescale), 23_219) < 0);
    }

    #[test]
    fn cts_scales_to_microseconds_and_clamps_negative() {
        assert_eq!(cts_to_us(0, 24_000), 0);
        assert_eq!(cts_to_us(24_000, 24_000), 1_000_000);
        assert_eq!(cts_to_us(1024, 44_100), 23_219);
        assert_eq!(cts_to_us(-5, 24_000), 0);
        assert_eq!(cts_to_us(1, 0), 0);
    }

    #[test]
    fn units_scale_to_microseconds() {
        assert_eq!(units_to_us(1024, 44_100), 23_219);
        assert_eq!(units_to_us(0, 24_000), 0);
        assert_eq!(units_to_us(1, 0), 0);
    }

    #[test]
    fn media_time_produces_edit_list_offsets() {
        // test-1s.mp4: video media_time 664@10000, audio 1024@44100.
        assert_eq!(media_time_offset_us(Some(664), 10_000), 66_400);
        assert_eq!(media_time_offset_us(Some(1024), 44_100), 23_219);
        assert_eq!(media_time_offset_us(None, 44_100), 0);
        assert_eq!(media_time_offset_us(Some(1024), 0), 0);
    }

    #[test]
    fn edit_time_subtracts_media_time_and_keeps_preroll_negative() {
        assert_eq!(edit_time_us(0, 66_400), -66_400);
        assert_eq!(edit_time_us(66_400, 66_400), 0);
        assert_eq!(edit_time_us(99_600, 66_400), 33_200);
        // No edit offset: raw timestamps are kept.
        assert_eq!(edit_time_us(23_219, 0), 23_219);
    }

    #[test]
    fn demux_seek_time_adds_media_time_offset() {
        assert_eq!(
            demux_seek_time(Duration::from_micros(500_000), 66_400),
            Duration::from_micros(566_400)
        );
        assert_eq!(demux_seek_time(Duration::ZERO, 23_219), Duration::from_micros(23_219));
        assert_eq!(
            demux_seek_time(Duration::MAX, 66_400),
            Duration::MAX
        );
    }

    fn test_frame(pts_us: i64) -> DecodedFrame {
        DecodedFrame {
            data: Vec::new(),
            width: 2,
            height: 2,
            pts_us,
        }
    }

    fn pts(queue: &[DecodedFrame]) -> Vec<i64> {
        queue.iter().map(|frame| frame.pts_us).collect()
    }

    #[test]
    fn frame_insertion_trims_preroll_negative_and_keeps_the_cover_frame() {
        let mut queue = Vec::new();
        // Edit-list start: frames before presentation time 0 are pre-roll.
        insert_video_frame(&mut queue, 0, test_frame(-66_400));
        insert_video_frame(&mut queue, 0, test_frame(-33_200));
        insert_video_frame(&mut queue, 0, test_frame(0));
        insert_video_frame(&mut queue, 0, test_frame(33_000));
        assert_eq!(pts(&queue), vec![0, 33_000]);
    }

    #[test]
    fn frame_insertion_keeps_the_frame_covering_the_seek_target() {
        let mut queue = Vec::new();
        // Decoding from the keyframe: only the frame closest to (at or before)
        // the target is kept from the trimmed prefix.
        insert_video_frame(&mut queue, 50_000, test_frame(0));
        insert_video_frame(&mut queue, 50_000, test_frame(33_000));
        insert_video_frame(&mut queue, 50_000, test_frame(66_000));
        assert_eq!(pts(&queue), vec![33_000, 66_000]);
        // A reordered B-frame with a timestamp closer to the target replaces
        // the earlier cover frame.
        insert_video_frame(&mut queue, 50_000, test_frame(40_000));
        assert_eq!(pts(&queue), vec![40_000, 66_000]);
        // A frame exactly at the target supersedes the pre-target cover.
        insert_video_frame(&mut queue, 50_000, test_frame(50_000));
        assert_eq!(pts(&queue), vec![50_000, 66_000]);
        // The same holds when the exact frame is decoded before a reordered
        // B-frame that lies before the target.
        let mut queue = Vec::new();
        insert_video_frame(&mut queue, 66_000, test_frame(66_000));
        insert_video_frame(&mut queue, 66_000, test_frame(33_000));
        assert_eq!(pts(&queue), vec![66_000]);
    }

    #[test]
    fn units_to_us_saturates_instead_of_wrapping_negative() {
        assert_eq!(units_to_us(u64::MAX, 1), i64::MAX);
        assert_eq!(units_to_us(u64::MAX, 1000), i64::MAX);
    }

    #[test]
    fn resampler_handles_empty_input_reset_and_eos_drain_without_panicking() {
        // Exact `movie_5.mp4` mono 22050 Hz -> 48000 Hz device rate.
        let mut resampler =
            AudioResampler::new(1, 22_050, 48_000).expect("valid mono resampler");

        // Empty input planes must never reach `speexdsp_resampler::process_float`.
        let empty_out = resampler
            .process_planar(&[Vec::new()])
            .expect("empty plane is a safe no-op");
        assert_eq!(empty_out.len(), 1);
        assert!(empty_out[0].is_empty());

        // Flushing before any non-empty samples were processed is a no-op.
        assert!(resampler.flush_eos().expect("idle flush").is_empty());

        // Feed real samples, then an empty packet, then drain at EOS.
        let packet: Vec<f32> = (0..1024).map(|i| ((i as f32) * 0.05).sin()).collect();
        let out = resampler
            .process_planar(&[packet.clone()])
            .expect("real packet resamples");
        assert_eq!(out.len(), 1);
        assert!(out[0].len() > 2000);
        assert!(out[0].iter().all(|s| s.is_finite()));

        let after_empty = resampler
            .process_planar(&[Vec::new()])
            .expect("mid-stream empty plane is safe");
        assert!(after_empty[0].is_empty());

        let tail = resampler.flush_eos().expect("eos drain succeeds");
        assert_eq!(tail.len(), 1);
        assert!(!tail[0].is_empty());
        assert!(tail[0].iter().all(|s| s.is_finite()));

        // Second EOS flush is an idempotent no-op.
        assert!(resampler.flush_eos().expect("second flush").is_empty());

        // Seek reset keeps the resampler usable for fresh packets.
        resampler.reset();
        let post_seek = resampler
            .process_planar(&[packet])
            .expect("post-reset packet resamples");
        assert!(!post_seek[0].is_empty());
    }

    #[test]
    fn resampler_handles_channel_count_change_and_keeps_stereo_channels_independent() {
        let mut mono = AudioResampler::new(1, 22_050, 48_000).expect("mono resampler");
        assert!(mono.matches(1, 22_050, 48_000));
        assert!(!mono.matches(2, 22_050, 48_000));

        // Calling a 1-channel resampler with 2 planes must return Err, never
        // panic with an out-of-bounds channel index.
        assert!(mono.process_planar(&[vec![0.25; 64], vec![-0.25; 64]]).is_err());

        // Rebuilding for stereo must keep left and right channels completely
        // independent (guarding against the upstream `speexdsp-resampler 0.1.0`
        // bug where multi-channel `State` reads channel 0's filter memory for
        // channel 1).
        let mut stereo = AudioResampler::new(2, 44_100, 48_000).expect("stereo resampler");
        assert!(stereo.matches(2, 44_100, 48_000));
        let left = vec![0.5f32; 1024];
        let right = vec![-0.5f32; 1024];
        let out = stereo
            .process_planar(&[left, right])
            .expect("stereo packet resamples");
        assert_eq!(out.len(), 2);
        assert!(out[0].len() > 500 && out[1].len() > 500);
        // Past the initial filter ramp-up, left stays positive and right stays
        // negative.
        assert!(
            out[0].iter().skip(128).all(|&v| v > 0.2),
            "left channel should track +0.5"
        );
        assert!(
            out[1].iter().skip(128).all(|&v| v < -0.2),
            "right channel should track -0.5 independently of left"
        );
    }

    #[test]
    fn resampler_rejects_zero_and_extreme_rates_without_panicking() {
        assert!(AudioResampler::new(0, 44_100, 48_000).is_err());
        assert!(AudioResampler::new(1, 0, 48_000).is_err());
        assert!(AudioResampler::new(1, 44_100, 0).is_err());
        assert!(AudioResampler::new(1, 44_100, 1).is_err());
        assert!(AudioResampler::new(1, 44_100, 2_000_000).is_err());
        assert!(AudioResampler::new(16, 44_100, 48_000).is_err());
        assert!(rate_supports_audio(1.0));
        assert!(rate_supports_audio(0.25));
        assert!(rate_supports_audio(4.0));
        assert!(!rate_supports_audio(0.001));
        assert!(!rate_supports_audio(100.0));
        assert!(!rate_supports_audio(f64::NAN));

        // High-rate macOS DACs (96/192 kHz) at slow playback rates exceed
        // `MAX_RESAMPLE_RATE`, and 8 kHz AAC on a 48 kHz device at 0.0625x
        // exceeds `MAX_RESAMPLE_RATIO`; audio must fall back to wall clock.
        assert!(!audio_params_support_rate(2, 48_000, 96_000, 0.0625));
        assert!(!audio_params_support_rate(2, 48_000, 192_000, 0.125));
        assert!(!audio_params_support_rate(1, 8_000, 48_000, 0.0625));
        assert!(audio_params_support_rate(2, 48_000, 96_000, 1.0));
        assert!(audio_params_support_rate(2, 44_100, 48_000, 0.5));
        assert!(audio_params_support_rate(2, 44_100, 48_000, 2.0));
        assert!(!audio_params_support_rate(0, 48_000, 48_000, 1.0));
        assert!(!audio_params_support_rate(2, 0, 48_000, 1.0));
        assert!(!audio_params_support_rate(2, 48_000, 0, 1.0));
    }

    #[test]
    fn is_aac_lc_config_accepts_fixtures_and_rejects_he_aac() {
        // `movie_5.mp4` and `test-1s.mp4` carry trailing `56 e5 00`
        // (`sbrPresentFlag == 0`), which is plain AAC-LC.
        assert!(is_aac_lc_config(Some(2), None, &[0x13, 0x88, 0x56, 0xe5, 0x00]));
        assert!(is_aac_lc_config(Some(2), None, &[0x12, 0x10, 0x56, 0xe5, 0x00]));
        assert!(is_aac_lc_config(Some(2), None, &[0x12, 0x10]));
        // Explicit HE-AAC / SBR (`extended_audio_object_type == Some(5)`).
        assert!(!is_aac_lc_config(Some(2), Some(5), &[0x13, 0x88, 0x56, 0xe5, 0x00]));
        // Non-LC AAC profile (e.g. AAC-Main = 1).
        assert!(!is_aac_lc_config(Some(1), None, &[0x0a, 0x10]));
        // Backwards-compatible explicit SBR (`sbrPresentFlag == 1` -> `0x80`).
        assert!(!is_aac_lc_config(Some(2), None, &[0x13, 0x88, 0x56, 0xe5, 0x80]));
        // Truncated ASC.
        assert!(!is_aac_lc_config(Some(2), None, &[0x12]));
    }

    #[test]
    fn moov_at_end_and_faststart_audio_decode_and_resample_cleanly_to_eos() {
        let test_1s = include_bytes!("../../../../tests/wpt/tests/media/test-1s.mp4");
        let movie_5 = include_bytes!("../../../../tests/wpt/tests/media/movie_5.mp4");

        for (name, bytes) in [("test-1s.mp4", &test_1s[..]), ("movie_5.mp4", &movie_5[..])] {
            let mut demuxer = Mp4Demuxer::new();
            for chunk in bytes.chunks(2048) {
                demuxer.push(chunk);
            }
            demuxer.finish().expect("fixture finishes demuxing");
            let tracks = demuxer.tracks().expect("tracks").to_vec();
            let audio = tracks
                .iter()
                .find(|t| t.kind == TrackKind::Audio)
                .expect("audio track");
            let Some(TrackCodecConfig::Aac {
                decoder_specific_config,
                sample_rate,
                channels,
            }) = &audio.codec_config
            else {
                panic!("{name}: expected AAC config");
            };
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_AAC);
            params.with_sample_rate(*sample_rate);
            let layout = if *channels == 1 {
                Channels::Positioned(Position::FRONT_CENTER)
            } else {
                Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT)
            };
            params.with_channels(layout);
            params.with_extra_data(decoder_specific_config.clone().into_boxed_slice());
            let mut decoder = symphonia::default::get_codecs()
                .make_audio_decoder(&params, &AudioDecoderOptions::default().gapless(false))
                .expect("AAC decoder");

            let mut resampler: Option<AudioResampler> = None;
            let mut total_out_frames = 0usize;
            let mut packets = 0usize;
            let media_time_us = media_time_offset_us(audio.media_time, audio.timescale);
            let mut drop_before_us = 0i64;
            loop {
                match demuxer.next_sample_state(audio.index).expect("demux") {
                    NextSample::Sample(sample) => {
                        packets += 1;
                        let pts_us = edit_time_us(
                            cts_to_us(sample.info.cts, audio.timescale),
                            media_time_us,
                        );
                        let dur_us = units_to_us(u64::from(sample.info.duration), audio.timescale);
                        let pkt = Packet::new(
                            0,
                            Timestamp::new(0),
                            SymphoniaDuration::new(0),
                            sample.data.to_vec(),
                        );
                        let buffer = decoder.decode(&pkt).expect("AAC packet decodes");
                        let src_rate = if buffer.spec().rate() > 0 {
                            buffer.spec().rate()
                        } else {
                            *sample_rate
                        };
                        let mut planes = Vec::new();
                        buffer.copy_to_vecs_planar(&mut planes);
                        if pts_us < drop_before_us &&
                            pts_us.saturating_add(dur_us) <= drop_before_us
                        {
                            continue;
                        }
                        if pts_us < drop_before_us {
                            let trim = (drop_before_us.saturating_sub(pts_us) as u128 *
                                u128::from(src_rate) /
                                1_000_000) as usize;
                            for plane in &mut planes {
                                let count = trim.min(plane.len());
                                plane.drain(..count);
                            }
                        }
                        if planes.is_empty() || planes.iter().all(Vec::is_empty) {
                            continue;
                        }
                        drop_before_us = 0;
                        let r = resampler.get_or_insert_with(|| {
                            AudioResampler::new(planes.len(), src_rate as usize, 48_000)
                                .expect("resampler builds")
                        });
                        let resampled = r.process_planar(&planes).expect("packet resamples");
                        total_out_frames += resampled.iter().map(Vec::len).max().unwrap_or(0);
                    },
                    NextSample::End => {
                        if let Some(r) = resampler.as_mut() {
                            let tail = r.flush_eos().expect("eos flush succeeds");
                            total_out_frames += tail.iter().map(Vec::len).max().unwrap_or(0);
                        }
                        break;
                    },
                    NextSample::WaitingForData => panic!("{name}: full file already buffered"),
                }
            }
            assert_eq!(packets, audio.sample_count, "{name}: all audio packets read");
            assert!(
                total_out_frames > 24_000,
                "{name}: expected >0.5s of resampled 48 kHz audio, got {total_out_frames}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn moov_at_end_prepare_rust_decodes_video_from_start_to_eos_and_seeks() {
        let bytes = include_bytes!("../../../../tests/wpt/tests/media/test-1s.mp4");
        let mut demuxer = Mp4Demuxer::new();
        for chunk in bytes.chunks(2048) {
            demuxer.push(chunk);
        }
        demuxer.finish().expect("moov-at-end fixture parses");
        let mut prepared = super::prepare_rust(demuxer).expect("test-1s enters Rust path");
        let mut queue = Vec::new();
        loop {
            match prepared
                .demuxer
                .next_sample_state(prepared.video.track)
                .expect("video demux")
            {
                NextSample::Sample(sample) => {
                    let pts_us = cts_to_us(sample.info.cts, prepared.video.timescale);
                    if let Some(mut frame) = prepared
                        .video
                        .decoder
                        .decode(sample.data, pts_us)
                        .expect("video decode")
                    {
                        frame.pts_us = edit_time_us(frame.pts_us, prepared.video.media_time_us);
                        insert_video_frame(&mut queue, 0, frame);
                    }
                },
                NextSample::End => {
                    for mut frame in prepared.video.decoder.flush().expect("video flush") {
                        frame.pts_us = edit_time_us(frame.pts_us, prepared.video.media_time_us);
                        insert_video_frame(&mut queue, 0, frame);
                    }
                    break;
                },
                NextSample::WaitingForData => panic!("full file is buffered"),
            }
        }
        assert!(!queue.is_empty(), "moov-at-end clip must decode video frames");
        assert!(
            queue.windows(2).all(|pair| pair[0].pts_us <= pair[1].pts_us),
            "presentation queue must stay sorted"
        );
        // Verify seek lookup into the moov-at-end demuxer covers mid-clip.
        let seek_target = demux_seek_time(Duration::from_millis(500), prepared.video.media_time_us);
        assert!(
            prepared
                .demuxer
                .sample_index_at_time(prepared.video.track, seek_target)
                .expect("seek index")
                .is_some()
        );
    }
}
