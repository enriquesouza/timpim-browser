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
use std::sync::{Arc, Condvar, Mutex};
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
/// Chunk size used to replay the already buffered bytes into the GStreamer
/// fallback.
const FALLBACK_REPLAY_CHUNK_SIZE: usize = 1024 * 1024;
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
    value.min(i128::MAX as u128) as i64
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
    let frames = planes.first().map_or(0, |plane| plane.len());
    if src_channels == 0 || frames == 0 {
        return;
    }
    let mut interleaved = Vec::with_capacity(frames * dst_channels);
    for frame in 0..frames {
        for channel in 0..dst_channels {
            let value = if src_channels == 1 {
                planes[0].get(frame).copied().unwrap_or(0.0)
            } else if channel < src_channels {
                planes[channel].get(frame).copied().unwrap_or(0.0)
            } else {
                0.0
            };
            interleaved.push(value);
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
                    let mut queue = callback_shared.queue.lock().unwrap();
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
        self.shared.queue.lock().unwrap().len() / self.channels.max(1)
    }

    fn push(&self, samples: &[f32]) {
        let cap = (self.channels.max(1) as f64 * self.sample_rate as f64 * AUDIO_QUEUE_CAP_SECONDS)
            as usize;
        let mut queue = self.shared.queue.lock().unwrap();
        if queue.len() < cap {
            queue.extend(samples.iter().copied());
        }
    }

    fn clear(&self) {
        self.shared.queue.lock().unwrap().clear();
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
        let (reply_tx, reply_rx) = mpsc::channel();
        let started = if self.control.send(AudioControl::Play(reply_tx)).is_ok() {
            match reply_rx.recv() {
                Ok(Ok(())) => true,
                Ok(Err(err)) => {
                    log::warn!("RustPlayer cpal play failed: {err}");
                    false
                },
                Err(_) => false,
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
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.control.send(AudioControl::Pause(reply_tx)).is_ok() {
            let _ = reply_rx.recv();
        }
        self.playing = false;
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        let _ = self.control.send(AudioControl::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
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
        let guard = self.inner.lock().unwrap();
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
    params: AudioCodecParameters,
    decoder: Box<dyn AudioDecoder>,
    eos: bool,
    resampler: Option<speexdsp_resampler::State>,
    /// `(in_rate, out_rate)` the current resampler was created for.
    resampler_rates: (usize, usize),
    /// Leading decoded audio before this timestamp (the edit-list start or a
    /// seek target) is trimmed.
    drop_before_us: i64,
}

struct WorkerInit {
    demuxer: Mp4Demuxer,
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
    last_position_emit: Instant,
    eos_emitted: bool,
}

impl RustEngine {
    fn emit(&self, event: PlayerEvent) {
        let _ = self.observer.lock().unwrap().send(event);
    }

    fn position_us(&mut self) -> i64 {
        // While paused the playback clock does not advance. Decoders running
        // for a preroll (or `emit_position` while paused) must see the paused
        // position, not a wall clock that keeps running.
        if !self.playing {
            return self.base_pos_us;
        }
        let audio_eos = self.audio.as_ref().map(|audio| audio.eos);
        let audio_clock = match &self.audio_out {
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
        self.base_pos_us + (elapsed_us * self.rate) as i64
    }

    fn emit_position(&mut self) {
        let mut pos_us = self.position_us().max(0);
        if let Some(duration) = self.shared.inner.lock().unwrap().duration {
            let max_us = (duration.as_secs_f64() * 1_000_000.0) as i64;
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
        let mut c = self.shared.inner.lock().unwrap();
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

    fn perform_seek(&mut self, time: f64) {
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
        if let Some(out) = &self.audio_out {
            out.clear();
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
        // pipeline prerolls before reporting seek-done).
        if self.playing {
            self.pending_seek_event = None;
            self.emit(PlayerEvent::SeekDone(time));
            self.emit_position();
        } else {
            self.pending_seek_event = Some(time);
        }
    }

    fn decode_audio(&mut self, eos: bool) -> bool {
        let mut did_work = false;
        let rate = self.rate.max(0.01);
        loop {
            let (out_rate, ahead_frames) = match self.audio_out.as_ref() {
                Some(out) => {
                    let device_rate = out.sample_rate as usize;
                    let out_rate = ((device_rate as f64) / rate).round().max(1.0) as usize;
                    let ahead = (device_rate as f64 * AUDIO_QUEUE_SECONDS).max(2048.0) as usize;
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
                            let src_rate = buffer.spec().rate();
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
                    }
                    break;
                },
                Ok(NextSample::End) => {
                    audio.eos = true;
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
                let trim = (audio.drop_before_us.saturating_sub(pts_us) as u128 * src_rate as u128 /
                    1_000_000) as usize;
                if trim > 0 {
                    for plane in planes.iter_mut() {
                        let count = trim.min(plane.len());
                        plane.drain(..count);
                    }
                }
            }
            audio.drop_before_us = 0;

            let src_channels = planes.len();
            if src_channels == 0 || planes[0].is_empty() {
                continue;
            }
            let in_rate = src_rate as usize;

            // Resample to the rate the device must consume at: device rate /
            // playback rate. (`rate != 1.0` therefore changes pitch; this
            // first slice has no time-stretch.)
            let resampled: Vec<Vec<f32>>;
            if in_rate == out_rate {
                if audio.resampler.is_some() {
                    audio.resampler = None;
                    audio.resampler_rates = (0, 0);
                }
                resampled = planes;
            } else {
                if audio.resampler.is_none() || audio.resampler_rates != (in_rate, out_rate) {
                    match speexdsp_resampler::State::new(
                        src_channels,
                        in_rate,
                        out_rate,
                        RESAMPLER_QUALITY,
                    ) {
                        Ok(state) => {
                            audio.resampler = Some(state);
                            audio.resampler_rates = (in_rate, out_rate);
                        },
                        Err(_) => {
                            log::warn!("rust player: resampler creation failed");
                            audio.resampler = None;
                            audio.resampler_rates = (0, 0);
                        },
                    }
                }
                if let Some(state) = audio.resampler.as_mut() {
                    let mut out_planes: Vec<Vec<f32>> = Vec::with_capacity(src_channels);
                    let mut scratch = vec![0.0f32; 8192];
                    let mut failed = false;
                    for (channel, plane) in planes.iter().enumerate() {
                        let capacity = plane.len() * out_rate / in_rate.max(1) + 512;
                        let mut out: Vec<f32> = Vec::with_capacity(capacity);
                        let mut offset = 0usize;
                        let mut dry_rounds = 0usize;
                        loop {
                            // `process_float` panics on an empty input slice
                            // ("Empty input slice is not allowed"), so stop as
                            // soon as the whole packet has been fed in. Any
                            // samples still held by the resampler's filter
                            // memory stay there for the next packet; nothing
                            // already produced is lost.
                            if offset >= plane.len() {
                                break;
                            }
                            match state.process_float(channel, &plane[offset..], &mut scratch) {
                                Ok((consumed, produced)) => {
                                    offset += consumed;
                                    out.extend_from_slice(&scratch[..produced]);
                                    if consumed == 0 && produced == 0 {
                                        // No input taken and no output written:
                                        // stop instead of spinning forever.
                                        break;
                                    }
                                    if consumed == 0 {
                                        // Output came out while the input was
                                        // left untouched (the resampler drained
                                        // its internal buffer or filled the
                                        // scratch space). Retry with the same
                                        // input, but bound the number of such
                                        // rounds.
                                        dry_rounds += 1;
                                        if dry_rounds > MAX_RESAMPLER_DRAINS {
                                            log::warn!(
                                                "rust player: resampler produced output without \
                                                 consuming input for {MAX_RESAMPLER_DRAINS} \
                                                 rounds; dropping the rest of the packet"
                                            );
                                            break;
                                        }
                                    } else {
                                        dry_rounds = 0;
                                    }
                                },
                                Err(_) => {
                                    failed = true;
                                    break;
                                },
                            }
                        }
                        if failed {
                            break;
                        }
                        out_planes.push(out);
                    }
                    if failed {
                        log::warn!("rust player: audio resampling failed for a packet");
                        continue;
                    }
                    resampled = out_planes;
                } else {
                    resampled = planes;
                }
            }

            push_audio_planes(self.audio_out.as_ref(), &resampled);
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
            if last_dts_us >= 0 && last_dts_us > pos_us + VIDEO_LOOKAHEAD_US {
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
            // than the late-frame tolerance (low frame rates).
            let covering = frame.pts_us < self.video.drop_before_us;
            if !covering && frame.pts_us < pos_us - LATE_FRAME_TOLERANCE_US {
                // Too late to be useful; drop it to keep A/V sync.
                continue;
            }
            let Some(renderer) = self.renderer.as_ref() else {
                continue;
            };
            let buffer = Arc::new(RawFrameBuffer(Arc::new(frame.data)));
            if let Some(video_frame) =
                VideoFrame::new(frame.width as i32, frame.height as i32, buffer)
            {
                renderer.lock().unwrap().render(video_frame);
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
        let ready = match first_pts {
            Some(pts_us) => {
                pts_us <= pos_us ||
                    self.video.queue.len() >= VIDEO_QUEUE_MAX_FRAMES ||
                    (self.video.eos && self.video.flushed)
            },
            None => self.video.eos && self.video.flushed,
        };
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
                let mut c = self.shared.inner.lock().unwrap();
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
                self.rate = rate;
                if self.playing || (self.audio.is_some() && self.audio_out.is_some()) {
                    // Re-anchor decoders and clock at the current position:
                    // audio already queued was resampled for the old rate and
                    // would desynchronise A/V if left playing. While paused
                    // the same re-anchor is needed when there is audio
                    // output, because resuming would otherwise play the
                    // queued audio at the old ratio first.
                    let pos_secs = pos_us.max(0) as f64 / 1_000_000.0;
                    self.perform_seek(pos_secs);
                } else {
                    self.rebase(pos_us);
                }
            }

            if let Some(time) = seek_request {
                self.perform_seek(time);
            }

            // Play / pause transition.
            let want_playing = !paused;
            if want_playing != self.playing {
                if want_playing {
                    let pos_us = self.base_pos_us;
                    self.rebase(pos_us);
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

            if self.last_position_emit.elapsed() >= POSITION_EVENT_INTERVAL {
                self.emit_position();
                self.last_position_emit = Instant::now();
            }

            if self.media_finished() {
                if !self.eos_emitted {
                    self.eos_emitted = true;
                    self.emit_position();
                    self.emit(PlayerEvent::EndOfStream);
                    // GstPlay also transitions to Stopped when it reaches the
                    // end of the stream.
                    self.emit(PlayerEvent::StateChanged(PlaybackState::Stopped));
                }
                self.shared.wait_timeout(WORKER_WAIT);
                continue;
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
        video,
        audio,
        audio_out,
        renderer,
        observer,
        shared,
    } = init;
    let (paused, rate) = {
        let c = shared.inner.lock().unwrap();
        (c.paused, c.playback_rate)
    };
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
        last_position_emit: Instant::now(),
        eos_emitted: false,
    };
    if !paused {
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
    let mut video_count = 0usize;
    let mut audio_count = 0usize;
    for info in &tracks {
        match info.kind {
            TrackKind::Video => {
                video_count += 1;
                if video_count > 1 {
                    return Err("more than one video track".to_owned());
                }
                if info.timescale == 0 || info.sample_count == 0 {
                    return Err("video track has no usable samples".to_owned());
                }
                let Some(TrackCodecConfig::Avc { avcc, width, height }) = &info.codec_config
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
                    *channels == 0 ||
                    *channels > 2
                {
                    return Err("unsupported AAC configuration".to_owned());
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
                params,
                decoder,
                eos: false,
                resampler: None,
                resampler_rates: (0, 0),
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
        let _ = observer.lock().unwrap().send(PlayerEvent::NeedData);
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
    /// leaving a placeholder behind. Returns `None` in any other state.
    fn take_undecided(state: &mut PlayerState) -> Option<(Mp4Demuxer, Vec<u8>)> {
        if !matches!(&*state, PlayerState::Undecided { .. }) {
            return None;
        }
        let previous = std::mem::replace(
            state,
            PlayerState::Undecided {
                demuxer: Mp4Demuxer::new(),
                bytes: Vec::new(),
            },
        );
        match previous {
            PlayerState::Undecided { demuxer, bytes } => Some((demuxer, bytes)),
            _ => unreachable!(),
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
            let mut c = self.shared.inner.lock().unwrap();
            c.duration = metadata.duration;
            // Publish the buffered range right away (the worker's
            // `update_buffered` keeps it current afterwards), so a paused
            // element that asks for `buffered()`/`seekable()` before the
            // worker runs does not see an empty range.
            c.buffered_end_secs = match (metadata.duration, c.input_size) {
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
        // The element goes HAVE_NOTHING -> HAVE_METADATA on `MetadataUpdated`
        // and only then HAVE_ENOUGH_DATA on the state change the worker
        // emits; send the metadata first so the events always arrive in that
        // order (the worker may emit its state change immediately on start).
        let _ = self
            .observer
            .lock()
            .unwrap()
            .send(PlayerEvent::MetadataUpdated(metadata.clone()));
        if let Some(duration) = metadata.duration {
            let _ = self
                .observer
                .lock()
                .unwrap()
                .send(PlayerEvent::DurationChanged(Some(duration)));
        }
        let init = WorkerInit {
            demuxer,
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
                let _ = self.gl_context.lock().unwrap().take();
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
        let Some(SendGlContext(gl_context)) = self.gl_context.lock().unwrap().take() else {
            log::error!("rust player: cannot fall back to GStreamer (no GL context left)");
            return;
        };
        let observer = self.observer.lock().unwrap().clone();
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
            let mut c = self.shared.inner.lock().unwrap();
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
            let gst_player = gst.lock().unwrap();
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
            if !buffered.is_empty() {
                for chunk in buffered.chunks(FALLBACK_REPLAY_CHUNK_SIZE) {
                    match gst_player.push_data(chunk.to_vec()) {
                        Ok(()) => {},
                        Err(PlayerError::EnoughData) => {
                            log::debug!(
                                "rust player fallback: GStreamer has enough data while replaying"
                            );
                            break;
                        },
                        Err(err) => {
                            log::warn!("rust player fallback: push_data failed: {err:?}");
                            break;
                        },
                    }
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
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().play();
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        let mut c = self.shared.inner.lock().unwrap();
        if c.paused {
            c.paused = false;
            c.can_resume = false;
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().pause();
        }
        let mut c = self.shared.inner.lock().unwrap();
        if !c.paused {
            c.paused = true;
            c.can_resume = true;
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn paused(&self) -> bool {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().paused();
        }
        self.shared.inner.lock().unwrap().paused
    }

    fn can_resume(&self) -> bool {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().can_resume();
        }
        self.shared.inner.lock().unwrap().can_resume
    }

    fn stop(&self) -> Result<(), PlayerError> {
        let mut state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().stop();
        }
        if matches!(&*state, PlayerState::Stopped) {
            // Already stopped: do not emit another Stopped state change.
            return Ok(());
        }
        {
            let mut c = self.shared.inner.lock().unwrap();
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
            let _ = self
                .observer
                .lock()
                .unwrap()
                .send(PlayerEvent::StateChanged(PlaybackState::Stopped));
        }
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().seek(time);
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        if let Some(duration) = self.shared.inner.lock().unwrap().duration {
            if time.is_finite() && time > duration.as_secs_f64() {
                return Err(PlayerError::SeekOutOfRange);
            }
        }
        let is_rust = matches!(&*state, PlayerState::Rust { .. });
        let mut c = self.shared.inner.lock().unwrap();
        if is_rust {
            c.seek_request = Some(time);
        } else {
            c.pending_seek = Some(time);
        }
        self.shared.cond.notify_all();
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().seekable();
        }
        let c = self.shared.inner.lock().unwrap();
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
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_mute(muted);
        }
        let mut c = self.shared.inner.lock().unwrap();
        c.muted = muted;
        self.shared.cond.notify_all();
        Ok(())
    }

    fn muted(&self) -> bool {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().muted();
        }
        self.shared.inner.lock().unwrap().muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_volume(volume);
        }
        let mut c = self.shared.inner.lock().unwrap();
        c.volume = if volume.is_finite() { volume } else { 1.0 };
        self.shared.cond.notify_all();
        Ok(())
    }

    fn volume(&self) -> f64 {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().volume();
        }
        self.shared.inner.lock().unwrap().volume
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        let mut state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_input_size(size);
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        let over_limit = {
            let mut c = self.shared.inner.lock().unwrap();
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
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_seekable(seekable);
        }
        self.shared.inner.lock().unwrap().seekable = seekable;
        Ok(())
    }

    fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_download_buffering_enabled(enabled);
        }
        self.shared.inner.lock().unwrap().download_buffering_enabled = enabled;
        Ok(())
    }

    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_playback_rate(playback_rate);
        }
        let rate = if playback_rate.is_finite() && playback_rate > 0.0 {
            playback_rate
        } else {
            1.0
        };
        let changed = {
            let mut c = self.shared.inner.lock().unwrap();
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
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().playback_rate();
        }
        self.shared.inner.lock().unwrap().playback_rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        let mut state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().push_data(data);
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Err(PlayerError::BufferPushFailed);
        }
        if matches!(&*state, PlayerState::Rust { .. }) {
            let mut c = self.shared.inner.lock().unwrap();
            c.pending_data.push_back(data);
            self.shared.cond.notify_all();
            return Ok(());
        }

        // Undecided: buffer and try to decide.
        let input_size = self.shared.inner.lock().unwrap().input_size;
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
        let after = {
            let PlayerState::Undecided { demuxer, bytes } = &mut *state else {
                unreachable!();
            };
            bytes.extend_from_slice(&data);
            demuxer.push(&data);
            if bytes.len() as u64 > MAX_DECISION_INPUT_SIZE {
                log::debug!(
                    "rust player: buffered more than {MAX_DECISION_INPUT_SIZE} bytes while \
                     deciding; falling back to GStreamer"
                );
                AfterPush::Fallback
            } else if demuxer.is_ready() {
                if known_size_fits {
                    AfterPush::Parsed
                } else {
                    AfterPush::KeepBuffering
                }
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
                        log::debug!("rust player: demux failed ({err}); falling back to GStreamer");
                        AfterPush::Fallback
                    },
                }
            }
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
        let mut state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().end_of_stream();
        }
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        {
            let mut c = self.shared.inner.lock().unwrap();
            c.eos = true;
            self.shared.cond.notify_all();
        }
        if matches!(&*state, PlayerState::Rust { .. }) {
            return Ok(());
        }
        // Undecided at EOS: a file that fits in memory may keep its `moov` at
        // the end (`finish` parses the whole buffered file). Larger files
        // already fell back when the size limit was crossed (or here, if the
        // complete file is still too big for the Rust path).
        let ready = match &mut *state {
            PlayerState::Undecided { demuxer, bytes } => {
                let fits = bytes.len() as u64 <= MAX_DECISION_INPUT_SIZE;
                let parsed = if demuxer.is_ready() {
                    true
                } else {
                    match demuxer.try_parse() {
                        Ok(true) => true,
                        _ => {
                            if let Err(err) = demuxer.finish() {
                                log::debug!(
                                    "rust player: could not parse the complete file ({err}); \
                                     falling back to GStreamer"
                                );
                                false
                            } else {
                                true
                            }
                        },
                    }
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
            if let Err(err) = gst.lock().unwrap().end_of_stream() {
                log::warn!("rust player fallback: end_of_stream failed: {err:?}");
            }
        }
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().buffered();
        }
        let c = self.shared.inner.lock().unwrap();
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
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_stream(stream, only_stream);
        }
        let _ = (stream, only_stream);
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().render_use_gl();
        }
        false
    }

    fn set_audio_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_audio_track(stream_index, enabled);
        }
        // Single audio track in this slice; enabling/disabling it is a no-op
        // (the track list still reflects the metadata's audio_tracks).
        let _ = (stream_index, enabled);
        Ok(())
    }

    fn set_video_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        let state = self.state.lock().unwrap();
        if let PlayerState::GStreamer(gst) = &*state {
            return gst.lock().unwrap().set_video_track(stream_index, enabled);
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
            let mut slot = self.state.lock().unwrap();
            std::mem::replace(
                &mut *slot,
                PlayerState::Undecided {
                    demuxer: Mp4Demuxer::new(),
                    bytes: Vec::new(),
                },
            )
        };
        match old {
            PlayerState::Rust { mut worker } => {
                {
                    let mut c = self.shared.inner.lock().unwrap();
                    c.stopped = true;
                    self.shared.cond.notify_all();
                }
                if let Some(handle) = worker.take() {
                    let _ = handle.join();
                }
            },
            PlayerState::GStreamer(gst) => {
                // Drops the GStreamerPlayer (its Drop stops the pipeline and
                // notifies the backend) unless something else still holds it.
                drop(gst);
            },
            PlayerState::Undecided { .. } | PlayerState::Stopped => {},
        }
        // Mirror GStreamerPlayer::drop: tell the backend this instance is
        // gone.
        let (tx_ack, rx_ack) = mpsc::channel();
        let _ = self
            .backend_chan
            .lock()
            .unwrap()
            .send(BackendMsg::Shutdown {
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
        cts_to_us, demux_seek_time, edit_time_us, insert_video_frame, media_time_offset_us,
        units_to_us,
    };
    use crate::video_toolbox::DecodedFrame;
    use servo_media_demux::{Mp4Demuxer, TrackKind};
    use std::time::Duration;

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
}
