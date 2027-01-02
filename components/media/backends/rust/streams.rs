/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `MediaStream`, `MediaSocket`, `MediaOutput`, and
//! `AudioStreamReader` primitives for `servo-media-rust` (zero GStreamer / GLib).
//!
//! Provides bounded in-process audio PCM (`AudioRingBuffer`) and video BGRA
//! (`VideoFrameRing`) buffers bridging WebAudio stream destinations, native
//! macOS `AVFoundation` camera/microphone capture, and `RustMediaPlayer`
//! `StreamType::Stream` playback.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use servo_media_audio::AudioStreamReader;
use servo_media_audio::block::{Block, FRAMES_PER_BLOCK_USIZE};
use servo_media_streams::registry::{MediaStreamId, get_stream, register_stream};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};

use crate::audio_decoder::AudioResampler;
use crate::lock_or_recover;

/// Hard cap on buffered interleaved PCM samples per in-process stream
/// (~1 second of stereo 48 kHz audio).
const MAX_RING_SAMPLES: usize = 96_000;

/// Hard cap on buffered captured video frames per in-process stream.
const MAX_VIDEO_RING_FRAMES: usize = 4;

/// One captured packed BGRA video frame carried through a live
/// [`RustMediaStream`].
#[derive(Clone, Debug)]
pub struct CapturedVideoFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed top-down 32-bit BGRA (`width * height * 4` bytes).
    pub data: Vec<u8>,
    /// Rebased presentation timestamp in nanoseconds.
    pub pts_ns: u64,
}

/// Bounded queue of captured BGRA video frames; drops the oldest frame when
/// full so live camera streams maintain low latency and bounded RAM.
#[derive(Default)]
pub struct VideoFrameRing {
    frames: VecDeque<CapturedVideoFrame>,
    recycle_pool: Vec<Vec<u8>>,
}

impl VideoFrameRing {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(MAX_VIDEO_RING_FRAMES),
            recycle_pool: Vec::with_capacity(MAX_VIDEO_RING_FRAMES),
        }
    }

    /// Obtain a recycled BGRA byte buffer sized for `capacity` bytes (or
    /// allocate a fresh one when the pool is empty).
    pub fn take_reusable_buffer(&mut self, capacity: usize) -> Vec<u8> {
        if let Some(idx) = self
            .recycle_pool
            .iter()
            .position(|buf| buf.capacity() >= capacity)
        {
            let mut buf = self.recycle_pool.swap_remove(idx);
            buf.clear();
            return buf;
        }
        if let Some(mut buf) = self.recycle_pool.pop() {
            buf.clear();
            buf.reserve(capacity);
            return buf;
        }
        Vec::with_capacity(capacity)
    }

    /// Return a consumed frame buffer to the bounded pool so camera capture
    /// avoids 8–33 MB page-fault churn on every frame.
    pub fn recycle_buffer(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() > 0 && self.recycle_pool.len() < MAX_VIDEO_RING_FRAMES {
            buf.clear();
            self.recycle_pool.push(buf);
        }
    }

    pub fn push_frame(&mut self, frame: CapturedVideoFrame) {
        if self.frames.len() >= MAX_VIDEO_RING_FRAMES {
            if let Some(dropped) = self.frames.pop_front() {
                self.recycle_buffer(dropped.data);
            }
        }
        self.frames.push_back(frame);
    }

    pub fn pop_frame(&mut self) -> Option<CapturedVideoFrame> {
        self.frames.pop_front()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.frames.shrink_to_fit();
        self.recycle_pool.clear();
        self.recycle_pool.shrink_to_fit();
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// Bounded interleaved `f32` PCM buffer bridging `RustAudioSink::init_stream`,
/// native audio capture, `RustMediaPlayer` live streams, and
/// `RustAudioStreamReader`.
pub struct AudioRingBuffer {
    channels: usize,
    sample_rate: f32,
    samples: VecDeque<f32>,
}

impl AudioRingBuffer {
    pub fn new(channels: usize, sample_rate: f32) -> Self {
        Self {
            channels: channels.max(1),
            sample_rate,
            samples: VecDeque::new(),
        }
    }

    pub fn configure(&mut self, channels: usize, sample_rate: f32) {
        let channels = channels.max(1);
        if self.channels != channels {
            self.samples.clear();
            if self.samples.capacity() > 4096 {
                self.samples.shrink_to_fit();
            }
            self.channels = channels;
        }
        self.sample_rate = sample_rate;
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        if self.samples.capacity() > 4096 {
            self.samples.shrink_to_fit();
        }
    }

    #[inline]
    pub fn channels(&self) -> usize {
        self.channels
    }

    #[inline]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn push_interleaved(&mut self, data: &[f32]) {
        let ch = self.channels.max(1);
        let max_aligned = (MAX_RING_SAMPLES / ch) * ch;
        if self.samples.len() >= max_aligned {
            return;
        }
        let room = ((max_aligned - self.samples.len()) / ch) * ch;
        let aligned_data_len = (data.len() / ch) * ch;
        let to_push = room.min(aligned_data_len);
        self.samples.extend(data[..to_push].iter().copied());
    }

    pub fn pop_samples_into(&mut self, max_samples: usize, out: &mut Vec<f32>) {
        out.clear();
        let ch = self.channels.max(1);
        let count = (self.samples.len().min(max_samples) / ch) * ch;
        if count == 0 {
            if self.samples.is_empty() && self.samples.capacity() > 8192 {
                self.samples.shrink_to(4096);
            }
            return;
        }
        if out.capacity() < count {
            out.reserve(count - out.len());
        }
        let (front, back) = self.samples.as_slices();
        let from_front = front.len().min(count);
        out.extend_from_slice(&front[..from_front]);
        let rem = count - from_front;
        if rem > 0 {
            out.extend_from_slice(&back[..rem]);
        }
        self.samples.drain(..count);
        if self.samples.is_empty() && self.samples.capacity() > 16_384 {
            self.samples.shrink_to(4096);
        }
    }

    pub fn pop_samples(&mut self, max_samples: usize) -> Vec<f32> {
        let mut out = Vec::new();
        self.pop_samples_into(max_samples, &mut out);
        out
    }

    pub fn pop_block(&mut self) -> Block {
        let channels = self.channels.max(1);
        let needed = FRAMES_PER_BLOCK_USIZE * channels;
        if self.samples.len() < needed {
            return Block::default();
        }

        let mut block = Block::empty();
        let mut chan_buf = [0.0f32; FRAMES_PER_BLOCK_USIZE];
        for ch in 0..channels {
            for (frame, slot) in chan_buf.iter_mut().enumerate() {
                *slot = self.samples[frame * channels + ch];
            }
            block.push_chan(&chan_buf);
        }
        self.samples.drain(..needed);
        if self.samples.is_empty() && self.samples.capacity() > 16_384 {
            self.samples.shrink_to(4096);
        }
        block
    }
}

pub struct RustMediaSocket {
    stream_type: MediaStreamType,
    audio_ring: Arc<Mutex<AudioRingBuffer>>,
}

impl RustMediaSocket {
    pub(crate) fn audio_ring(&self) -> Arc<Mutex<AudioRingBuffer>> {
        self.audio_ring.clone()
    }

    pub(crate) fn stream_type(&self) -> MediaStreamType {
        self.stream_type
    }
}

impl MediaSocket for RustMediaSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl MallocSizeOf for RustMediaSocket {
    fn size_of(&self, _ops: &mut MallocSizeOfOps) -> usize {
        0
    }
}

pub struct RustMediaStream {
    id: MediaStreamId,
    ty: MediaStreamType,
    audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    video_ring: Option<Arc<Mutex<VideoFrameRing>>>,
    /// Optional RAII keepalive (for example an `AVCaptureSession` on macOS)
    /// that stops the hardware capture source when the stream is dropped.
    _keepalive: Option<Box<dyn Any + Send>>,
}

impl RustMediaStream {
    pub(crate) fn create(ty: MediaStreamType) -> MediaStreamId {
        let (audio_ring, video_ring) = match ty {
            MediaStreamType::Audio => (
                Some(Arc::new(Mutex::new(AudioRingBuffer::new(2, 44_100.0)))),
                None,
            ),
            MediaStreamType::Video => (None, Some(Arc::new(Mutex::new(VideoFrameRing::new())))),
        };
        register_stream(Arc::new(Mutex::new(Self {
            id: MediaStreamId::new(),
            ty,
            audio_ring,
            video_ring,
            _keepalive: None,
        })))
    }

    pub(crate) fn create_proxy(ty: MediaStreamType) -> (RustMediaSocket, MediaStreamId) {
        let audio_ring = Arc::new(Mutex::new(AudioRingBuffer::new(2, 44_100.0)));
        let socket = RustMediaSocket {
            stream_type: ty,
            audio_ring: audio_ring.clone(),
        };
        let video_ring = if ty == MediaStreamType::Video {
            Some(Arc::new(Mutex::new(VideoFrameRing::new())))
        } else {
            None
        };
        let id = register_stream(Arc::new(Mutex::new(Self {
            id: MediaStreamId::new(),
            ty,
            audio_ring: Some(audio_ring),
            video_ring,
            _keepalive: None,
        })));
        (socket, id)
    }

    /// Register a live audio stream backed by `audio_ring` and kept alive by
    /// `keepalive` until the stream is dropped.
    pub fn create_audio_with_keepalive(
        audio_ring: Arc<Mutex<AudioRingBuffer>>,
        keepalive: Box<dyn Any + Send>,
    ) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(Self {
            id: MediaStreamId::new(),
            ty: MediaStreamType::Audio,
            audio_ring: Some(audio_ring),
            video_ring: None,
            _keepalive: Some(keepalive),
        })))
    }

    /// Register a live video stream backed by `video_ring` and kept alive by
    /// `keepalive` until the stream is dropped.
    pub fn create_video_with_keepalive(
        video_ring: Arc<Mutex<VideoFrameRing>>,
        keepalive: Box<dyn Any + Send>,
    ) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(Self {
            id: MediaStreamId::new(),
            ty: MediaStreamType::Video,
            audio_ring: None,
            video_ring: Some(video_ring),
            _keepalive: Some(keepalive),
        })))
    }

    pub fn id(&self) -> MediaStreamId {
        self.id
    }

    pub fn audio_ring(&self) -> Option<Arc<Mutex<AudioRingBuffer>>> {
        self.audio_ring.clone()
    }

    pub fn video_ring(&self) -> Option<Arc<Mutex<VideoFrameRing>>> {
        self.video_ring.clone()
    }
}

impl MediaStream for RustMediaStream {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }

    fn set_id(&mut self, id: MediaStreamId) {
        self.id = id;
    }

    fn ty(&self) -> MediaStreamType {
        self.ty
    }
}

#[derive(Default)]
pub struct RustMediaOutput {
    streams: Vec<MediaStreamId>,
}

impl MediaOutput for RustMediaOutput {
    fn add_stream(&mut self, stream: &MediaStreamId) {
        if !self.streams.contains(stream) {
            self.streams.push(*stream);
        }
    }
}

#[derive(Default)]
struct ReaderResampleState {
    resampler: Option<AudioResampler>,
    out_planes: Vec<VecDeque<f32>>,
    raw_samples: Vec<f32>,
    in_planes: Vec<Vec<f32>>,
    resampled_planes: Vec<Vec<f32>>,
    channels: usize,
}

impl ReaderResampleState {
    fn clear(&mut self) {
        self.resampler = None;
        self.out_planes.clear();
        self.out_planes.shrink_to_fit();
        self.raw_samples.clear();
        self.raw_samples.shrink_to_fit();
        self.in_planes.clear();
        self.in_planes.shrink_to_fit();
        self.resampled_planes.clear();
        self.resampled_planes.shrink_to_fit();
        self.channels = 0;
    }
}

pub struct RustAudioStreamReader {
    audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    target_sample_rate: usize,
    started: AtomicBool,
    resample_state: Mutex<ReaderResampleState>,
}

impl RustAudioStreamReader {
    pub(crate) fn new(id: MediaStreamId, sample_rate: f32) -> Self {
        let audio_ring = get_stream(&id).and_then(|stream| {
            let guard = lock_or_recover(&stream);
            guard
                .as_any()
                .downcast_ref::<RustMediaStream>()
                .and_then(RustMediaStream::audio_ring)
        });
        let target_sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate.round().min(usize::MAX as f32) as usize
        } else {
            0
        };
        Self {
            audio_ring,
            target_sample_rate,
            started: AtomicBool::new(false),
            resample_state: Mutex::new(ReaderResampleState::default()),
        }
    }
}

impl AudioStreamReader for RustAudioStreamReader {
    fn pull(&self) -> Block {
        if !self.started.load(Ordering::Acquire) {
            return Block::default();
        }
        let Some(ring) = &self.audio_ring else {
            return Block::default();
        };
        let (src_channels, src_rate, direct_block) = {
            let mut guard = lock_or_recover(ring);
            let sr = guard.sample_rate();
            let src_rate = if sr.is_finite() && sr > 0.0 {
                sr.round().min(usize::MAX as f32) as usize
            } else {
                0
            };
            let src_channels = guard.channels().max(1);
            if self.target_sample_rate == 0 || src_rate == 0 || src_rate == self.target_sample_rate
            {
                (src_channels, src_rate, Some(guard.pop_block()))
            } else {
                (src_channels, src_rate, None)
            }
        };
        if let Some(block) = direct_block {
            let mut rs = lock_or_recover(&self.resample_state);
            if rs.resampler.is_some() || !rs.out_planes.is_empty() {
                rs.clear();
            }
            return block;
        }

        let mut rs = lock_or_recover(&self.resample_state);
        let needs_new = rs.channels != src_channels
            || !rs
                .resampler
                .as_ref()
                .is_some_and(|r| r.matches(src_channels, src_rate, self.target_sample_rate));
        if needs_new {
            match AudioResampler::new(src_channels, src_rate, self.target_sample_rate) {
                Ok(resampler) => {
                    rs.resampler = Some(resampler);
                    rs.channels = src_channels;
                    rs.out_planes = vec![VecDeque::with_capacity(512); src_channels];
                    rs.in_planes = vec![Vec::new(); src_channels];
                    rs.resampled_planes = vec![Vec::new(); src_channels];
                },
                Err(_) => {
                    rs.clear();
                    drop(rs);
                    return lock_or_recover(ring).pop_block();
                },
            }
        }

        while rs
            .out_planes
            .first()
            .is_some_and(|plane| plane.len() < FRAMES_PER_BLOCK_USIZE)
        {
            let in_frames = ((FRAMES_PER_BLOCK_USIZE as u128 * src_rate as u128)
                .div_ceil(self.target_sample_rate as u128)
                .min(4096) as usize)
                .max(32);
            let ReaderResampleState {
                resampler,
                out_planes,
                raw_samples,
                in_planes,
                resampled_planes,
                ..
            } = &mut *rs;
            lock_or_recover(ring).pop_samples_into(in_frames * src_channels, raw_samples);
            if raw_samples.is_empty() {
                break;
            }
            let frames = raw_samples.len() / src_channels;
            in_planes.resize_with(src_channels, Vec::new);
            for plane in in_planes.iter_mut() {
                plane.clear();
                if plane.capacity() < frames {
                    plane.reserve(frames - plane.len());
                }
            }
            for frame in 0..frames {
                let base = frame * src_channels;
                for (ch, plane) in in_planes.iter_mut().enumerate() {
                    plane.push(raw_samples[base + ch]);
                }
            }
            let Some(resampler) = resampler.as_mut() else {
                break;
            };
            if resampler
                .process_planar_into(in_planes, resampled_planes)
                .is_err()
            {
                break;
            }
            for (dst, src) in out_planes.iter_mut().zip(resampled_planes.iter()) {
                dst.extend(src.iter().copied());
            }
        }

        if rs.out_planes.is_empty()
            || !rs
                .out_planes
                .iter()
                .all(|plane| plane.len() >= FRAMES_PER_BLOCK_USIZE)
        {
            return Block::default();
        }

        let mut block = Block::empty();
        let mut frame_buf = [0.0f32; FRAMES_PER_BLOCK_USIZE];
        for plane in &mut rs.out_planes {
            let (front, back) = plane.as_slices();
            let from_front = front.len().min(FRAMES_PER_BLOCK_USIZE);
            frame_buf[..from_front].copy_from_slice(&front[..from_front]);
            let rem = FRAMES_PER_BLOCK_USIZE - from_front;
            if rem > 0 {
                frame_buf[from_front..].copy_from_slice(&back[..rem]);
            }
            plane.drain(..FRAMES_PER_BLOCK_USIZE);
            if plane.is_empty() && plane.capacity() > 4096 {
                plane.shrink_to(512);
            }
            block.push_chan(&frame_buf);
        }
        block
    }

    fn start(&self) {
        self.started.store(true, Ordering::Release);
    }

    fn stop(&self) {
        self.started.store(false, Ordering::Release);
        lock_or_recover(&self.resample_state).clear();
    }
}

#[cfg(test)]
mod tests {
    use servo_media_streams::registry::unregister_stream;

    use super::*;

    #[test]
    fn audio_ring_buffer_aligns_frames_and_clears_on_channel_change() {
        let mut ring = AudioRingBuffer::new(7, 48_000.0);
        // Push non-multiple-of-7 slice -> truncated to whole frames.
        ring.push_interleaved(&[1.0; 10]);
        assert_eq!(ring.samples.len(), 7);

        // Fill near capacity with 7 channels (96_000 % 7 != 0) -> must stay frame-aligned.
        let chunk = vec![0.5; 7 * 5000];
        for _ in 0..4 {
            ring.push_interleaved(&chunk);
        }
        assert_eq!(ring.samples.len() % 7, 0);
        assert!(ring.samples.len() <= MAX_RING_SAMPLES);

        // Changing channel count clears mismatched buffered samples.
        ring.configure(2, 48_000.0);
        assert!(ring.samples.is_empty());
        assert_eq!(ring.channels(), 2);
    }

    #[test]
    fn unregister_stream_does_not_deadlock() {
        let id = RustMediaStream::create(MediaStreamType::Audio);
        assert!(get_stream(&id).is_some());
        unregister_stream(&id);
        assert!(get_stream(&id).is_none());
    }
}
