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
use servo_media_streams::registry::{
    MediaStreamId, get_stream, register_stream, unregister_stream,
};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};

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
}

impl VideoFrameRing {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(MAX_VIDEO_RING_FRAMES),
        }
    }

    pub fn push_frame(&mut self, frame: CapturedVideoFrame) {
        if self.frames.len() >= MAX_VIDEO_RING_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    pub fn pop_frame(&mut self) -> Option<CapturedVideoFrame> {
        self.frames.pop_front()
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
        self.channels = channels.max(1);
        self.sample_rate = sample_rate;
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn push_interleaved(&mut self, data: &[f32]) {
        if self.samples.len() >= MAX_RING_SAMPLES {
            return;
        }
        let room = MAX_RING_SAMPLES - self.samples.len();
        self.samples.extend(data.iter().copied().take(room));
    }

    pub fn pop_samples(&mut self, max_samples: usize) -> Vec<f32> {
        let ch = self.channels.max(1);
        let count = (self.samples.len().min(max_samples) / ch) * ch;
        self.samples.drain(..count).collect()
    }

    pub fn pop_block(&mut self) -> Block {
        let channels = self.channels.max(1);
        let needed = FRAMES_PER_BLOCK_USIZE * channels;
        if self.samples.len() < needed {
            return Block::default();
        }

        let mut planar = vec![vec![0.0f32; FRAMES_PER_BLOCK_USIZE]; channels];
        for frame in 0..FRAMES_PER_BLOCK_USIZE {
            for channel in planar.iter_mut() {
                channel[frame] = self.samples.pop_front().unwrap_or(0.0);
            }
        }

        let mut block = Block::empty();
        for channel in &planar {
            block.push_chan(channel);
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

impl Drop for RustMediaStream {
    fn drop(&mut self) {
        unregister_stream(&self.id);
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

pub struct RustAudioStreamReader {
    audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    started: AtomicBool,
}

impl RustAudioStreamReader {
    pub(crate) fn new(id: MediaStreamId, _sample_rate: f32) -> Self {
        let audio_ring = get_stream(&id).and_then(|stream| {
            let guard = lock_or_recover(&stream);
            guard
                .as_any()
                .downcast_ref::<RustMediaStream>()
                .and_then(RustMediaStream::audio_ring)
        });
        Self {
            audio_ring,
            started: AtomicBool::new(false),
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
        lock_or_recover(ring).pop_block()
    }

    fn start(&self) {
        self.started.store(true, Ordering::Release);
    }

    fn stop(&self) {
        self.started.store(false, Ordering::Release);
    }
}
