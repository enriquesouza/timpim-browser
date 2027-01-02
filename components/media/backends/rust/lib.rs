/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust media backend (`servo-media-rust`) with **zero** GStreamer or GLib
//! dependencies.
//!
//! Provides a clean, decoupled [`servo_media::Backend`] implementation for the
//! `media-rust` build target:
//! - Container/codec probing (`can_play_type`) for MP4 (H.264/HEVC/AV1/AAC),
//!   WebM (VP9/AV1/VP8/Opus/Vorbis), and audio formats (MP3/FLAC/WAV/OGG).
//! - Realtime WebAudio output via `cpal` plus an in-process PCM ring-buffer
//!   proxy sink for `MediaStreamDestinationNode` / `AudioStreamReader`.
//! - `decodeAudioData` decoding via `symphonia` (with AAC gapless
//!   priming/padding trimming) and per-channel `speexdsp-resampler` conversion.
//! - Media device enumeration via `cpal` (audio) and macOS `AVFoundation`
//!   through `objc2` (video, without triggering a TCC permission prompt).
//! - WebRTC via `servo-webrtc` (`str0m` sans-IO stack).
//! - Progressive MP4 demuxing hook via `servo-media-demux` plus an MSE
//!   `SourceBuffer` stream registry ready to receive `RustPlayer` and
//!   `RustMseEngine` directly without GStreamer fallback.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;

use log::{debug, warn};
use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, BackendDeInit, BackendInit, MediaInstanceError, SupportsMediaType};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::AudioDecoder;
use servo_media_audio::sink::AudioSinkError;
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_player::audio::AudioRenderer;
use servo_media_player::context::PlayerGLContext;
use servo_media_player::video::VideoFrameRenderer;
use servo_media_player::{Player, PlayerEvent, StreamType};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::MediaDeviceMonitor;
use servo_media_streams::registry::MediaStreamId;
use servo_media_streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media_traits::{BackendMsg, ClientContextId, MediaInstance};
use servo_media_webrtc::{WebRtcBackend, WebRtcController, WebRtcSignaller};

pub type WeakMediaInstance = Weak<Mutex<dyn MediaInstance>>;
pub type WeakMediaInstanceHashMap = HashMap<ClientContextId, Vec<(usize, WeakMediaInstance)>>;

fn lock_or_recover<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Pure-Rust implementation of [`servo_media::Backend`], [`AudioBackend`], and
/// [`WebRtcBackend`] with zero GStreamer or GLib dependencies.
pub struct RustMediaBackend {
    capture_mocking: AtomicBool,
    instances: Arc<Mutex<WeakMediaInstanceHashMap>>,
    next_instance_id: AtomicUsize,
    backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
}

impl RustMediaBackend {
    /// Construct a new pure-Rust media backend and start its lightweight
    /// instance-shutdown reaper thread.
    pub fn new() -> Self {
        let instances: Arc<Mutex<WeakMediaInstanceHashMap>> = Arc::new(Mutex::new(HashMap::new()));
        let instances_for_thread = instances.clone();
        let (backend_chan, receiver) = mpsc::channel();

        if let Err(err) = thread::Builder::new()
            .name("RustMediaBackend ShutdownThread".to_owned())
            .spawn(move || {
                while let Ok(msg) = receiver.recv() {
                    match msg {
                        BackendMsg::Shutdown {
                            context,
                            id,
                            tx_ack,
                        } => {
                            let mut map = lock_or_recover(&instances_for_thread);
                            if let Some(entries) = map.get_mut(&context) {
                                entries.retain(|(instance_id, _)| *instance_id != id);
                                if entries.is_empty() {
                                    map.remove(&context);
                                }
                            }
                            let _ = tx_ack.send(());
                        },
                    }
                }
            })
        {
            warn!("RustMediaBackend failed to spawn shutdown thread: {err}");
        }

        Self {
            capture_mocking: AtomicBool::new(false),
            instances,
            next_instance_id: AtomicUsize::new(0),
            backend_chan: Arc::new(Mutex::new(backend_chan)),
        }
    }

    fn media_instance_action(
        &self,
        id: &ClientContextId,
        cb: &dyn Fn(&dyn MediaInstance) -> Result<(), MediaInstanceError>,
    ) {
        let mut instances = lock_or_recover(&self.instances);
        match instances.get_mut(id) {
            Some(entries) => entries.retain(|(_, weak)| match weak.upgrade() {
                Some(instance) => {
                    if cb(&*lock_or_recover(&instance)).is_err() {
                        warn!("RustMediaBackend: error executing media instance action");
                    }
                    true
                },
                None => false,
            }),
            None => {
                debug!("RustMediaBackend: media action on unknown client context {id:?}");
            },
        }
    }
}

impl Default for RustMediaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendInit for RustMediaBackend {
    fn init() -> Box<dyn Backend> {
        Box::new(Self::new())
    }
}

impl BackendDeInit for RustMediaBackend {
    fn deinit(&self) {
        let to_shutdown: Vec<(ClientContextId, usize)> = {
            let map = lock_or_recover(&self.instances);
            map.iter()
                .flat_map(|(ctx, entries)| entries.iter().map(move |(id, _)| (*ctx, *id)))
                .collect()
        };

        for (context, id) in to_shutdown {
            let (tx_ack, rx_ack) = mpsc::channel();
            let sent = lock_or_recover(&self.backend_chan)
                .send(BackendMsg::Shutdown {
                    context,
                    id,
                    tx_ack,
                })
                .is_ok();
            if sent {
                let _ = rx_ack.recv();
            }
        }
    }
}

impl Backend for RustMediaBackend {
    fn create_player(
        &self,
        context_id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        _gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let concrete = Arc::new(Mutex::new(player::RustMediaPlayer::new(
            id,
            *context_id,
            self.backend_chan.clone(),
            stream_type,
            sender,
            video_renderer,
            audio_renderer,
        )));
        let instance: Arc<Mutex<dyn MediaInstance>> = concrete.clone();
        let weak = Arc::downgrade(&instance);
        let player: Arc<Mutex<dyn Player>> = concrete;

        let mut instances = lock_or_recover(&self.instances);
        instances.entry(*context_id).or_default().push((id, weak));
        player
    }

    fn create_audiostream(&self) -> MediaStreamId {
        streams::RustMediaStream::create(MediaStreamType::Audio)
    }

    fn create_videostream(&self) -> MediaStreamId {
        streams::RustMediaStream::create(MediaStreamType::Video)
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(streams::RustMediaOutput::default())
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let (socket, id) = streams::RustMediaStream::create_proxy(ty);
        (Box::new(socket), id)
    }

    fn create_audioinput_stream(&self, _set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            return Some(self.create_audiostream());
        }
        debug!(
            "RustMediaBackend: live audio input capture not yet wired into pure-Rust stream graph"
        );
        None
    }

    fn create_videoinput_stream(&self, _set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            return Some(self.create_videostream());
        }
        debug!(
            "RustMediaBackend: live video input capture not yet wired into pure-Rust stream graph"
        );
        None
    }

    fn create_audio_context(
        &self,
        client_context_id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let audio_context =
            AudioContext::new::<Self>(id, client_context_id, self.backend_chan.clone(), options)?;
        let audio_context = Arc::new(Mutex::new(audio_context));
        let instance: Arc<Mutex<dyn MediaInstance>> = audio_context.clone();

        let mut instances = lock_or_recover(&self.instances);
        instances
            .entry(*client_context_id)
            .or_default()
            .push((id, Arc::downgrade(&instance)));

        Ok(audio_context)
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<Self>(signaller)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        capabilities::can_play_type(media_type)
    }

    fn set_capture_mocking(&self, mock: bool) {
        self.capture_mocking.store(mock, Ordering::Release);
    }

    fn mute(&self, id: &ClientContextId, val: bool) {
        self.media_instance_action(
            id,
            &(move |instance: &dyn MediaInstance| instance.mute(val)),
        );
    }

    fn suspend(&self, id: &ClientContextId) {
        self.media_instance_action(id, &|instance: &dyn MediaInstance| instance.suspend());
    }

    fn resume(&self, id: &ClientContextId) {
        self.media_instance_action(id, &|instance: &dyn MediaInstance| instance.resume());
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        Box::new(device_monitor::RustDeviceMonitor::new())
    }
}

impl AudioBackend for RustMediaBackend {
    type Sink = audio_sink::RustAudioSink;

    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(audio_decoder::RustAudioDecoder::new())
    }

    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        Ok(audio_sink::RustAudioSink::new())
    }

    fn make_streamreader(
        id: MediaStreamId,
        sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        Ok(Box::new(streams::RustAudioStreamReader::new(
            id,
            sample_rate,
        )))
    }
}

impl WebRtcBackend for RustMediaBackend {
    type Controller = webrtc::GenericWebRtcController;

    fn construct_webrtc_controller(
        signaller: Box<dyn WebRtcSignaller>,
        controller: WebRtcController,
    ) -> Self::Controller {
        webrtc::construct(signaller, controller).expect("WebRTC creation failed")
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust container / codec capability table (`can_play_type`)
// ---------------------------------------------------------------------------

mod capabilities {
    use data_url::mime::Mime;
    use servo_media::SupportsMediaType;

    fn matches_codec_pattern(codec: &str, patterns: &[&str]) -> bool {
        patterns
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => codec.starts_with(prefix),
                None => codec == *pattern,
            })
    }

    const MP4_VIDEO_CODECS: &[&str] = &[
        "avc1*", "avc3*", "x-h264", "h264", "hvc1*", "hev1*", "dvh1*", "dvhe*", "x-h265", "h265",
        "av01*",
    ];

    const MP4_AUDIO_CODECS: &[&str] = &["mp4a*", "aac", "mpeg", "mp3", "flac", "opus", "alac"];

    const WEBM_VIDEO_CODECS: &[&str] = &[
        "vp9", "vp9.0", "vp09*", "x-vp9", "av01*", "vp8", "vp8.0", "x-vp8",
    ];

    const WEBM_AUDIO_CODECS: &[&str] = &["opus", "x-opus", "vorbis", "x-vorbis"];

    const MATROSKA_EXTRA_AUDIO_CODECS: &[&str] = &["mp4a*", "aac", "mp3", "flac"];

    const MPEG_AUDIO_CODECS: &[&str] = &[
        "mp3",
        "mp4a.40.34",
        "mp4a.6b",
        "mp4a.69",
        "mpeg",
        "audio/mp3",
    ];

    const FLAC_AUDIO_CODECS: &[&str] = &["flac"];

    const WAV_AUDIO_CODECS: &[&str] = &["1", "pcm", "0", "3", "6", "7"];

    const OGG_AUDIO_CODECS: &[&str] = &["vorbis", "x-vorbis", "opus", "x-opus", "flac"];

    const OPUS_AUDIO_CODECS: &[&str] = &["opus", "x-opus"];

    const VORBIS_AUDIO_CODECS: &[&str] = &["vorbis", "x-vorbis"];

    fn codec_supported_for_container(mime_type: &str, codec: &str) -> bool {
        match mime_type {
            "video/mp4" | "video/x-m4v" => {
                matches_codec_pattern(codec, MP4_VIDEO_CODECS)
                    || matches_codec_pattern(codec, MP4_AUDIO_CODECS)
            },
            "audio/mp4" | "audio/x-m4a" | "audio/aac" => {
                matches_codec_pattern(codec, MP4_AUDIO_CODECS)
            },
            "video/webm" => {
                matches_codec_pattern(codec, WEBM_VIDEO_CODECS)
                    || matches_codec_pattern(codec, WEBM_AUDIO_CODECS)
            },
            "audio/webm" => matches_codec_pattern(codec, WEBM_AUDIO_CODECS),
            "video/x-matroska" => {
                matches_codec_pattern(codec, WEBM_VIDEO_CODECS)
                    || matches_codec_pattern(codec, WEBM_AUDIO_CODECS)
                    || matches_codec_pattern(codec, MP4_VIDEO_CODECS)
                    || matches_codec_pattern(codec, MATROSKA_EXTRA_AUDIO_CODECS)
            },
            "audio/mpeg" | "audio/x-mpeg" | "audio/mp3" | "audio/x-mp3" | "audio/mp1"
            | "audio/mp2" => matches_codec_pattern(codec, MPEG_AUDIO_CODECS),
            "audio/flac" | "audio/x-flac" => matches_codec_pattern(codec, FLAC_AUDIO_CODECS),
            "audio/wav" | "audio/x-wav" | "audio/vnd.wav" | "audio/wave" => {
                matches_codec_pattern(codec, WAV_AUDIO_CODECS)
            },
            "audio/ogg" | "application/ogg" => matches_codec_pattern(codec, OGG_AUDIO_CODECS),
            "audio/x-vorbis+ogg" => matches_codec_pattern(codec, VORBIS_AUDIO_CODECS),
            "audio/opus" => matches_codec_pattern(codec, OPUS_AUDIO_CODECS),
            _ => false,
        }
    }

    fn is_supported_container(mime_type: &str) -> bool {
        matches!(
            mime_type,
            "video/mp4"
                | "video/x-m4v"
                | "audio/mp4"
                | "audio/x-m4a"
                | "audio/aac"
                | "video/webm"
                | "audio/webm"
                | "video/x-matroska"
                | "audio/mpeg"
                | "audio/x-mpeg"
                | "audio/mp3"
                | "audio/x-mp3"
                | "audio/mp1"
                | "audio/mp2"
                | "audio/flac"
                | "audio/x-flac"
                | "audio/wav"
                | "audio/x-wav"
                | "audio/vnd.wav"
                | "audio/wave"
                | "audio/ogg"
                | "application/ogg"
                | "audio/x-vorbis+ogg"
                | "audio/opus"
        )
    }

    pub(crate) fn can_play_type(media_type: &str) -> SupportsMediaType {
        let Ok(mime) = media_type.parse::<Mime>() else {
            return SupportsMediaType::No;
        };
        let mime_type = format!("{}/{}", mime.type_, mime.subtype);
        if !is_supported_container(&mime_type) {
            return SupportsMediaType::No;
        }

        let Some(raw_codecs) = mime.get_parameter("codecs") else {
            return SupportsMediaType::Maybe;
        };

        let trimmed = raw_codecs.trim();
        if trimmed.is_empty() {
            return SupportsMediaType::Maybe;
        }

        let mut saw_codec = false;
        for token in trimmed.split(',') {
            let codec = token.trim().to_ascii_lowercase();
            if codec.is_empty() {
                return SupportsMediaType::No;
            }
            saw_codec = true;
            if !codec_supported_for_container(&mime_type, &codec) {
                return SupportsMediaType::No;
            }
        }

        if saw_codec {
            SupportsMediaType::Probably
        } else {
            SupportsMediaType::Maybe
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust MediaStream / MediaSocket / AudioStreamReader primitives
// ---------------------------------------------------------------------------

mod streams {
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

    /// Bounded interleaved `f32` PCM buffer bridging `RustAudioSink::init_stream`
    /// and `RustAudioStreamReader`.
    pub(crate) struct AudioRingBuffer {
        pub(crate) channels: usize,
        pub(crate) sample_rate: f32,
        samples: VecDeque<f32>,
    }

    impl AudioRingBuffer {
        pub(crate) fn new(channels: usize, sample_rate: f32) -> Self {
            Self {
                channels: channels.max(1),
                sample_rate,
                samples: VecDeque::new(),
            }
        }

        pub(crate) fn configure(&mut self, channels: usize, sample_rate: f32) {
            self.channels = channels.max(1);
            self.sample_rate = sample_rate;
        }

        pub(crate) fn push_interleaved(&mut self, data: &[f32]) {
            if self.samples.len() >= MAX_RING_SAMPLES {
                return;
            }
            let room = MAX_RING_SAMPLES - self.samples.len();
            self.samples.extend(data.iter().copied().take(room));
        }

        pub(crate) fn pop_block(&mut self) -> Block {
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
    }

    impl RustMediaStream {
        pub(crate) fn create(ty: MediaStreamType) -> MediaStreamId {
            let audio_ring = match ty {
                MediaStreamType::Audio => {
                    Some(Arc::new(Mutex::new(AudioRingBuffer::new(2, 44_100.0))))
                },
                MediaStreamType::Video => None,
            };
            register_stream(Arc::new(Mutex::new(Self {
                id: MediaStreamId::new(),
                ty,
                audio_ring,
            })))
        }

        pub(crate) fn create_proxy(ty: MediaStreamType) -> (RustMediaSocket, MediaStreamId) {
            let audio_ring = Arc::new(Mutex::new(AudioRingBuffer::new(2, 44_100.0)));
            let socket = RustMediaSocket {
                stream_type: ty,
                audio_ring: audio_ring.clone(),
            };
            let id = register_stream(Arc::new(Mutex::new(Self {
                id: MediaStreamId::new(),
                ty,
                audio_ring: Some(audio_ring),
            })));
            (socket, id)
        }

        pub(crate) fn audio_ring(&self) -> Option<Arc<Mutex<AudioRingBuffer>>> {
            self.audio_ring.clone()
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
}

// ---------------------------------------------------------------------------
// Pure-Rust AudioSink (`cpal` realtime output + in-process stream proxy)
// ---------------------------------------------------------------------------

mod audio_sink {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::Builder;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK_USIZE};
    use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
    use servo_media_audio::sink::{AudioSink, AudioSinkError};
    use servo_media_streams::{MediaSocket, MediaStreamType};

    use crate::lock_or_recover;
    use crate::streams::{AudioRingBuffer, RustMediaSocket};

    const BUFFER_FRAMES: u32 = 2 * FRAMES_PER_BLOCK_USIZE as u32;
    const LOW_WATER_QUANTA: usize = 2;
    const HIGH_WATER_QUANTA: usize = 6;
    const RING_CAP_QUANTA: usize = 16;

    struct CpalShared {
        queue: Mutex<VecDeque<f32>>,
        channels: AtomicUsize,
        need_data_pending: AtomicBool,
    }

    impl CpalShared {
        fn new() -> Self {
            Self {
                queue: Mutex::new(VecDeque::new()),
                channels: AtomicUsize::new(0),
                need_data_pending: AtomicBool::new(false),
            }
        }

        fn queued_samples(&self) -> usize {
            lock_or_recover(&self.queue).len()
        }

        fn low_water(&self) -> usize {
            LOW_WATER_QUANTA * FRAMES_PER_BLOCK_USIZE * self.channels.load(Ordering::Acquire).max(1)
        }

        fn high_water(&self) -> usize {
            HIGH_WATER_QUANTA
                * FRAMES_PER_BLOCK_USIZE
                * self.channels.load(Ordering::Acquire).max(1)
        }
    }

    enum CpalControl {
        Play(Sender<Result<(), String>>),
        Stop(Sender<Result<(), String>>),
    }

    pub(crate) fn adapt_channels(
        interleaved: &[f32],
        src_channels: usize,
        dst_channels: usize,
    ) -> Vec<f32> {
        if src_channels == 0 || dst_channels == 0 || interleaved.is_empty() {
            return Vec::new();
        }
        if src_channels == dst_channels {
            return interleaved.to_vec();
        }
        let frames = interleaved.len() / src_channels;
        let mut out = Vec::with_capacity(frames * dst_channels);
        for frame in 0..frames {
            for dst in 0..dst_channels {
                let sample = if src_channels == 1 {
                    interleaved[frame]
                } else if dst < src_channels {
                    interleaved[frame * src_channels + dst]
                } else {
                    0.0
                };
                out.push(sample);
            }
        }
        out
    }

    fn negotiate_config(
        device: &cpal::Device,
        sample_rate: f32,
    ) -> Result<cpal::StreamConfig, AudioSinkError> {
        let want = cpal::SampleRate(sample_rate as u32);
        let mut ranges: Vec<_> = device
            .supported_output_configs()
            .map_err(|err| AudioSinkError::Backend(format!("cpal output configs failed: {err}")))?
            .collect();
        ranges.sort_by(|a, b| b.cmp_default_heuristics(a));
        for range in ranges {
            if range.sample_format() != cpal::SampleFormat::F32 {
                continue;
            }
            if range.min_sample_rate() > want || range.max_sample_rate() < want {
                continue;
            }
            let mut config = range.with_sample_rate(want).config();
            if let cpal::SupportedBufferSize::Range { min, max } = *range.buffer_size() {
                if min <= BUFFER_FRAMES && BUFFER_FRAMES <= max {
                    config.buffer_size = cpal::BufferSize::Fixed(BUFFER_FRAMES);
                }
            }
            return Ok(config);
        }
        Err(AudioSinkError::Backend(format!(
            "cpal: no F32 output config at {sample_rate} Hz"
        )))
    }

    fn run_stream_owner(
        sample_rate: f32,
        shared: Arc<CpalShared>,
        need_data: Sender<AudioRenderThreadMsg>,
        init_result: Sender<Result<(), AudioSinkError>>,
        control_rx: mpsc::Receiver<CpalControl>,
    ) {
        let stream = (|| -> Result<cpal::Stream, AudioSinkError> {
            let host = cpal::default_host();
            let device = host
                .default_output_device()
                .ok_or_else(|| AudioSinkError::Backend("cpal: no default output device".into()))?;
            let config = negotiate_config(&device, sample_rate)?;
            shared
                .channels
                .store(config.channels as usize, Ordering::Release);
            let data_shared = shared.clone();
            let stream = device
                .build_output_stream(
                    &config,
                    move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                        let remaining = {
                            let mut queue = lock_or_recover(&data_shared.queue);
                            for sample in data.iter_mut() {
                                *sample = queue.pop_front().unwrap_or(0.0);
                            }
                            queue.len()
                        };
                        if remaining < data_shared.low_water()
                            && !data_shared.need_data_pending.swap(true, Ordering::AcqRel)
                        {
                            let _ = need_data.send(AudioRenderThreadMsg::SinkNeedData);
                        }
                    },
                    move |err| log::warn!("RustAudioSink cpal output stream error: {err}"),
                    None,
                )
                .map_err(|err| {
                    AudioSinkError::Backend(format!("cpal stream build failed: {err}"))
                })?;
            Ok(stream)
        })();

        let stream = match stream {
            Ok(stream) => {
                let _ = init_result.send(Ok(()));
                stream
            },
            Err(err) => {
                let _ = init_result.send(Err(err));
                return;
            },
        };

        while let Ok(control) = control_rx.recv() {
            match control {
                CpalControl::Play(reply) => {
                    let _ = reply.send(stream.play().map_err(|err| err.to_string()));
                },
                CpalControl::Stop(reply) => {
                    let _ = reply.send(stream.pause().map_err(|err| err.to_string()));
                },
            }
        }
    }

    struct CpalSinkState {
        shared: Arc<CpalShared>,
        control: Sender<CpalControl>,
    }

    impl CpalSinkState {
        fn send_control(
            &self,
            make: impl FnOnce(Sender<Result<(), String>>) -> CpalControl,
        ) -> Result<(), AudioSinkError> {
            let (reply_tx, reply_rx) = mpsc::channel();
            self.control
                .send(make(reply_tx))
                .map_err(|_| AudioSinkError::StateChangeFailed)?;
            match reply_rx.recv() {
                Ok(Ok(())) => Ok(()),
                _ => Err(AudioSinkError::StateChangeFailed),
            }
        }
    }

    struct StreamProxyState {
        channels: usize,
        audio_ring: Arc<Mutex<AudioRingBuffer>>,
        playing: AtomicBool,
    }

    enum SinkMode {
        Uninitialized,
        Cpal(CpalSinkState),
        StreamProxy(StreamProxyState),
    }

    pub struct RustAudioSink {
        mode: Mutex<SinkMode>,
    }

    impl Default for RustAudioSink {
        fn default() -> Self {
            Self::new()
        }
    }

    impl RustAudioSink {
        pub fn new() -> Self {
            Self {
                mode: Mutex::new(SinkMode::Uninitialized),
            }
        }
    }

    fn extract_interleaved(mut chunk: Chunk, dst_channels: usize) -> Vec<f32> {
        if chunk.is_empty() {
            chunk.blocks.push(Default::default());
            chunk.blocks[0].repeat(dst_channels as u8);
        }
        let src_channels = chunk.blocks[0].chan_count() as usize;
        let interleaved = chunk.blocks[0].interleave();
        if interleaved.is_empty() {
            vec![0.0; FRAMES_PER_BLOCK_USIZE * dst_channels]
        } else {
            adapt_channels(&interleaved, src_channels, dst_channels)
        }
    }

    impl AudioSink for RustAudioSink {
        fn init(
            &self,
            sample_rate: f32,
            render_thread_channel: Sender<AudioRenderThreadMsg>,
        ) -> Result<(), AudioSinkError> {
            let (control_tx, control_rx) = mpsc::channel();
            let (init_tx, init_rx) = mpsc::channel();
            let shared = Arc::new(CpalShared::new());
            let shared_for_thread = shared.clone();

            Builder::new()
                .name("RustAudioSink".to_owned())
                .spawn(move || {
                    run_stream_owner(
                        sample_rate,
                        shared_for_thread,
                        render_thread_channel,
                        init_tx,
                        control_rx,
                    )
                })
                .map_err(|err| {
                    AudioSinkError::Backend(format!("cpal thread spawn failed: {err}"))
                })?;

            match init_rx.recv() {
                Ok(Ok(())) => {
                    *lock_or_recover(&self.mode) = SinkMode::Cpal(CpalSinkState {
                        shared,
                        control: control_tx,
                    });
                    Ok(())
                },
                Ok(Err(err)) => Err(err),
                Err(_) => Err(AudioSinkError::Backend(
                    "cpal stream owner exited during init".into(),
                )),
            }
        }

        fn init_stream(
            &self,
            channels: u8,
            sample_rate: f32,
            socket: Box<dyn MediaSocket>,
        ) -> Result<(), AudioSinkError> {
            let rust_socket = socket
                .as_any()
                .downcast_ref::<RustMediaSocket>()
                .ok_or_else(|| {
                    AudioSinkError::Backend(
                        "RustAudioSink::init_stream requires a RustMediaSocket".into(),
                    )
                })?;
            if rust_socket.stream_type() != MediaStreamType::Audio {
                return Err(AudioSinkError::Backend(
                    "RustAudioSink::init_stream requires an audio MediaSocket".into(),
                ));
            }
            let channels = (channels as usize).max(1);
            let audio_ring = rust_socket.audio_ring();
            lock_or_recover(&audio_ring).configure(channels, sample_rate);
            *lock_or_recover(&self.mode) = SinkMode::StreamProxy(StreamProxyState {
                channels,
                audio_ring,
                playing: AtomicBool::new(false),
            });
            Ok(())
        }

        fn play(&self) -> Result<(), AudioSinkError> {
            match &*lock_or_recover(&self.mode) {
                SinkMode::Uninitialized => Err(AudioSinkError::StateChangeFailed),
                SinkMode::Cpal(cpal_sink) => cpal_sink.send_control(CpalControl::Play),
                SinkMode::StreamProxy(proxy) => {
                    proxy.playing.store(true, Ordering::Release);
                    Ok(())
                },
            }
        }

        fn stop(&self) -> Result<(), AudioSinkError> {
            match &*lock_or_recover(&self.mode) {
                SinkMode::Uninitialized => Err(AudioSinkError::StateChangeFailed),
                SinkMode::Cpal(cpal_sink) => cpal_sink.send_control(CpalControl::Stop),
                SinkMode::StreamProxy(proxy) => {
                    proxy.playing.store(false, Ordering::Release);
                    Ok(())
                },
            }
        }

        fn has_enough_data(&self) -> bool {
            match &*lock_or_recover(&self.mode) {
                SinkMode::Uninitialized => false,
                SinkMode::Cpal(cpal_sink) => {
                    cpal_sink.shared.channels.load(Ordering::Acquire) > 0
                        && cpal_sink.shared.queued_samples() >= cpal_sink.shared.high_water()
                },
                SinkMode::StreamProxy(_) => false,
            }
        }

        fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
            match &*lock_or_recover(&self.mode) {
                SinkMode::Uninitialized => Err(AudioSinkError::BufferPushFailed),
                SinkMode::Cpal(cpal_sink) => {
                    let dst_channels = cpal_sink.shared.channels.load(Ordering::Acquire);
                    if dst_channels == 0 {
                        return Err(AudioSinkError::BufferPushFailed);
                    }
                    let samples = extract_interleaved(chunk, dst_channels);
                    let cap = RING_CAP_QUANTA * FRAMES_PER_BLOCK_USIZE * dst_channels;
                    let mut queue = lock_or_recover(&cpal_sink.shared.queue);
                    if queue.len() < cap {
                        let room = cap - queue.len();
                        queue.extend(samples.iter().copied().take(room));
                    }
                    if queue.len() >= cpal_sink.shared.low_water() {
                        cpal_sink
                            .shared
                            .need_data_pending
                            .store(false, Ordering::Release);
                    }
                    Ok(())
                },
                SinkMode::StreamProxy(proxy) => {
                    if proxy.playing.load(Ordering::Acquire) {
                        let samples = extract_interleaved(chunk, proxy.channels);
                        lock_or_recover(&proxy.audio_ring).push_interleaved(&samples);
                    }
                    Ok(())
                },
            }
        }

        fn set_eos_callback(&self, _callback: SinkEosCallback) {}
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust AudioDecoder (`symphonia` + per-channel `speexdsp-resampler`)
// ---------------------------------------------------------------------------

mod audio_decoder {
    use std::io::{Cursor, Read, Seek, SeekFrom};

    use servo_media_audio::decoder::{
        AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
    };
    use symphonia::core::audio::conv::IntoSample;
    use symphonia::core::audio::sample::Sample;
    use symphonia::core::audio::{Audio, AudioBuffer, GenericAudioBufferRef};
    use symphonia::core::codecs::audio::AudioDecoderOptions as SymphoniaDecoderOptions;
    use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
    use symphonia::core::errors::Error as SymphoniaError;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
    use symphonia::core::io::{MediaSource, MediaSourceStream};
    use symphonia::core::meta::{MetadataOptions, MetadataRevision, RawValue};

    const RESAMPLER_QUALITY: usize = 5;
    const MIN_RESAMPLE_RATE: usize = 1;
    const MAX_RESAMPLE_RATE: usize = 1_000_000;
    const MAX_RESAMPLE_RATIO: usize = 64;
    const MAX_RESAMPLE_CHANNELS: usize = 32;
    const MAX_RESAMPLER_INPUT_CHUNK: usize = 65_536;
    const MAX_RESAMPLER_DRAINS: usize = 32;

    #[derive(Default)]
    pub struct RustAudioDecoder;

    impl RustAudioDecoder {
        pub fn new() -> Self {
            Self
        }
    }

    struct CursorSource(Cursor<Vec<u8>>);

    impl Read for CursorSource {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Seek for CursorSource {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(pos)
        }
    }

    impl MediaSource for CursorSource {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.0.get_ref().len() as u64)
        }
    }

    fn append_planes<S: Sample + IntoSample<f32>>(buf: &AudioBuffer<S>, channels: &mut [Vec<f32>]) {
        for (index, channel) in channels.iter_mut().enumerate() {
            if let Some(plane) = buf.plane(index) {
                channel.extend(plane.iter().map(|sample| (*sample).into_sample()));
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct GaplessTrim {
        pub(crate) priming: u32,
        pub(crate) padding: u32,
        pub(crate) total_samples: u64,
    }

    pub(crate) fn parse_itunsmpb(value: &str) -> Option<GaplessTrim> {
        let mut fields = value.split_whitespace();
        let _version = fields.next()?;
        let priming = u32::from_str_radix(fields.next()?, 16).ok()?;
        let padding = u32::from_str_radix(fields.next()?, 16).ok()?;
        let total_samples = fields
            .next()
            .and_then(|field| u64::from_str_radix(field, 16).ok())
            .unwrap_or(0);
        Some(GaplessTrim {
            priming,
            padding,
            total_samples,
        })
    }

    fn itunsmpb_text(value: &RawValue) -> Option<std::borrow::Cow<'_, str>> {
        match value {
            RawValue::String(text) => Some(std::borrow::Cow::Borrowed(text.as_str())),
            RawValue::StringList(list) => list
                .first()
                .map(|text| std::borrow::Cow::Borrowed(text.as_str())),
            RawValue::Binary(bytes) => Some(String::from_utf8_lossy(bytes)),
            _ => None,
        }
    }

    fn itunsmpb_in_revision(revision: &MetadataRevision, track_id: u32) -> Option<GaplessTrim> {
        let tags = revision.media.tags.iter().chain(
            revision
                .per_track
                .iter()
                .filter(|track| track.track_id == u64::from(track_id))
                .flat_map(|track| track.metadata.tags.iter()),
        );
        for tag in tags {
            let key = tag.raw.key.to_ascii_lowercase();
            if key != "itunsmpb" && !key.ends_with(":itunsmpb") {
                continue;
            }
            if let Some(trim) = itunsmpb_text(&tag.raw.value)
                .as_deref()
                .and_then(parse_itunsmpb)
            {
                return Some(trim);
            }
        }
        None
    }

    fn itunsmpb_trim(
        format: &mut Box<dyn FormatReader + '_>,
        track_id: u32,
    ) -> Option<GaplessTrim> {
        let mut metadata = format.metadata();
        loop {
            if let Some(trim) = metadata
                .current()
                .and_then(|revision| itunsmpb_in_revision(revision, track_id))
            {
                return Some(trim);
            }
            if metadata.pop().is_none() {
                return None;
            }
        }
    }

    fn read_i16_be(data: &[u8], offset: usize) -> Option<i16> {
        data.get(offset..offset.checked_add(2)?)
            .map(|bytes| i16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
        data.get(offset..offset.checked_add(4)?)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn mp4_box(data: &[u8], offset: usize, limit: usize) -> Option<([u8; 4], usize, usize)> {
        let size32 = read_u32_be(data, offset)?;
        let kind: [u8; 4] = data
            .get(offset.checked_add(4)?..offset.checked_add(8)?)?
            .try_into()
            .ok()?;
        let (body_start, box_end) = match size32 {
            0 => (offset.checked_add(8)?, limit),
            1 => {
                let high = read_u32_be(data, offset.checked_add(8)?)? as u64;
                let low = read_u32_be(data, offset.checked_add(12)?)? as u64;
                let size = usize::try_from((high << 32) | low).ok()?;
                (offset.checked_add(16)?, offset.checked_add(size)?)
            },
            size => (offset.checked_add(8)?, offset.checked_add(size as usize)?),
        };
        if body_start > box_end || box_end > limit || box_end > data.len() {
            return None;
        }
        Some((kind, body_start, box_end))
    }

    fn mp4_find_box(
        data: &[u8],
        start: usize,
        end: usize,
        want: &[u8; 4],
    ) -> Option<(usize, usize)> {
        let mut offset = start;
        while offset < end {
            let (kind, body_start, box_end) = mp4_box(data, offset, end)?;
            if &kind == want {
                return Some((body_start, box_end));
            }
            offset = box_end;
        }
        None
    }

    fn mp4_mdhd_timescale(data: &[u8], mdia: (usize, usize)) -> Option<u32> {
        let (start, _) = mp4_find_box(data, mdia.0, mdia.1, b"mdhd")?;
        let timescale_offset = match data.get(start)? {
            1 => start.checked_add(20)?,
            _ => start.checked_add(12)?,
        };
        read_u32_be(data, timescale_offset).filter(|timescale| *timescale > 0)
    }

    fn mp4_is_audio_track(data: &[u8], mdia: (usize, usize)) -> bool {
        match mp4_find_box(data, mdia.0, mdia.1, b"hdlr") {
            Some((start, _)) => data.get(start + 8..start + 12) == Some(b"soun".as_slice()),
            None => true,
        }
    }

    fn mp4_trak_priming(data: &[u8], trak: (usize, usize), source_rate: u32) -> Option<u32> {
        let mdia = mp4_find_box(data, trak.0, trak.1, b"mdia")?;
        if !mp4_is_audio_track(data, mdia) {
            return None;
        }
        let timescale = mp4_mdhd_timescale(data, mdia)? as u64;
        let edts = mp4_find_box(data, trak.0, trak.1, b"edts")?;
        let (start, end) = mp4_find_box(data, edts.0, edts.1, b"elst")?;
        let version = *data.get(start)?;
        let entry_count = read_u32_be(data, start.checked_add(4)?)?.min(16) as usize;
        let (entry_size, media_time_offset, media_rate_offset) = if version == 1 {
            (20, 8, 16)
        } else {
            (12, 4, 8)
        };
        for index in 0..entry_count {
            let entry = start
                .checked_add(8)?
                .checked_add(index.checked_mul(entry_size)?)?;
            if entry.checked_add(entry_size)? > end {
                break;
            }
            let at = entry.checked_add(media_time_offset)?;
            let media_time = if version == 1 {
                let high = read_u32_be(data, at)? as u64;
                let low = read_u32_be(data, at.checked_add(4)?)? as u64;
                ((high << 32) | low) as i64
            } else {
                read_u32_be(data, at)? as i32 as i64
            };
            if media_time < 0 {
                continue;
            }
            if media_time == 0 {
                return None;
            }
            if read_i16_be(data, entry.checked_add(media_rate_offset)?) != Some(1) {
                return None;
            }
            let samples = (media_time as u64)
                .checked_mul(source_rate as u64)?
                .checked_add(timescale / 2)?
                / timescale;
            return u32::try_from(samples).ok();
        }
        None
    }

    fn mp4_tkhd_track_id(data: &[u8], trak: (usize, usize)) -> Option<u32> {
        let (start, _) = mp4_find_box(data, trak.0, trak.1, b"tkhd")?;
        let id_offset = match data.get(start)? {
            1 => start.checked_add(20)?,
            _ => start.checked_add(12)?,
        };
        read_u32_be(data, id_offset)
    }

    fn mp4_elst_priming(data: &[u8], source_rate: u32, track_id: u32) -> Option<u32> {
        if source_rate == 0 {
            return None;
        }
        let moov = mp4_find_box(data, 0, data.len(), b"moov")?;
        let mut audio_traks: Vec<(Option<u32>, (usize, usize))> = Vec::new();
        let mut offset = moov.0;
        while offset < moov.1 {
            let (kind, body_start, box_end) = mp4_box(data, offset, moov.1)?;
            if kind == *b"trak" {
                let trak = (body_start, box_end);
                if let Some(mdia) = mp4_find_box(data, trak.0, trak.1, b"mdia") {
                    if mp4_is_audio_track(data, mdia) {
                        audio_traks.push((mp4_tkhd_track_id(data, trak), trak));
                    }
                }
            }
            offset = box_end;
        }
        let chosen = if audio_traks.len() == 1 {
            audio_traks.first()
        } else {
            audio_traks.iter().find(|(id, _)| *id == Some(track_id))
        };
        chosen.and_then(|(_, trak)| mp4_trak_priming(data, *trak, source_rate))
    }

    fn aac_gapless_trim(
        format: &mut Box<dyn FormatReader + '_>,
        track_id: u32,
        track_delay: Option<u32>,
        track_padding: Option<u32>,
        data: &[u8],
        source_rate: u32,
    ) -> Option<GaplessTrim> {
        if let Some(trim) = itunsmpb_trim(format, track_id) {
            return Some(trim);
        }
        if track_delay.is_some() || track_padding.is_some() {
            return Some(GaplessTrim {
                priming: track_delay.unwrap_or(0),
                padding: track_padding.unwrap_or(0),
                total_samples: 0,
            });
        }
        mp4_elst_priming(data, source_rate, track_id).map(|priming| GaplessTrim {
            priming,
            padding: 0,
            total_samples: 0,
        })
    }

    pub(crate) fn apply_gapless_trim(
        channels: &mut [Vec<f32>],
        trim: GaplessTrim,
        source_rate: u32,
    ) {
        let priming = trim.priming as usize;
        let padding = trim.padding as usize;
        if priming == 0 && padding == 0 {
            return;
        }
        let len = channels.first().map_or(0, Vec::len);
        let max_sane = source_rate as usize;
        let stale_total = trim.total_samples > 0 && {
            let declared = trim.total_samples + priming as u64 + padding as u64;
            declared > len as u64 || len as u64 - declared >= 2048
        };
        if max_sane == 0
            || priming > max_sane
            || padding > max_sane
            || stale_total
            || channels
                .iter()
                .any(|channel| priming + padding >= channel.len())
        {
            return;
        }
        for channel in channels.iter_mut() {
            channel.drain(..priming);
            let keep = channel.len() - padding;
            channel.truncate(keep);
        }
    }

    /// Resample every channel independently using one mono `speexdsp_resampler`
    /// state per channel (avoids upstream `speexdsp-resampler 0.1.0`'s
    /// multi-channel channel-0 filter-memory aliasing bug).
    fn resample_planar(
        channels: &[Vec<f32>],
        in_rate: usize,
        out_rate: usize,
    ) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
        if channels.is_empty() || channels.len() > MAX_RESAMPLE_CHANNELS {
            return Err(AudioDecoderError::Backend(
                "unsupported channel count for resampler".to_owned(),
            ));
        }
        if !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&in_rate)
            || !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&out_rate)
        {
            return Err(AudioDecoderError::Backend(
                "sample rate out of safe resampler range".to_owned(),
            ));
        }
        let (lo, hi) = if in_rate <= out_rate {
            (in_rate, out_rate)
        } else {
            (out_rate, in_rate)
        };
        if hi.div_ceil(lo) > MAX_RESAMPLE_RATIO {
            return Err(AudioDecoderError::Backend(
                "resampling ratio exceeds safe bound".to_owned(),
            ));
        }

        let mut output = Vec::with_capacity(channels.len());
        let mut scratch = vec![0.0f32; 8192];
        for channel in channels {
            if channel.is_empty() {
                output.push(Vec::new());
                continue;
            }
            let mut state = speexdsp_resampler::State::new(1, in_rate, out_rate, RESAMPLER_QUALITY)
                .map_err(|_| AudioDecoderError::Backend("resampler creation failed".to_owned()))?;
            let expected = (channel.len() * out_rate).div_ceil(in_rate);
            let mut resampled = Vec::with_capacity(expected + 1024);
            let mut offset = 0usize;
            let mut dry_rounds = 0usize;
            while offset < channel.len() {
                let end = offset
                    .saturating_add(MAX_RESAMPLER_INPUT_CHUNK)
                    .min(channel.len());
                let slice = &channel[offset..end];
                if slice.is_empty() {
                    break;
                }
                let (consumed, produced) = state
                    .process_float(0, slice, &mut scratch)
                    .map_err(|_| AudioDecoderError::Backend("resampling failed".to_owned()))?;
                let produced = produced.min(scratch.len());
                resampled.extend_from_slice(&scratch[..produced]);
                offset = offset.saturating_add(consumed.min(slice.len()));
                if consumed == 0 && produced == 0 {
                    break;
                }
                if consumed == 0 {
                    dry_rounds += 1;
                    if dry_rounds > MAX_RESAMPLER_DRAINS {
                        break;
                    }
                } else {
                    dry_rounds = 0;
                }
            }
            let silence = [0.0f32; 1024];
            let mut guard = 0;
            while resampled.len() < expected && guard < 64 {
                let (_, produced) = state
                    .process_float(0, &silence, &mut scratch)
                    .map_err(|_| AudioDecoderError::Backend("resampling failed".to_owned()))?;
                let produced = produced.min(scratch.len());
                resampled.extend_from_slice(&scratch[..produced]);
                guard += 1;
                if produced == 0 {
                    break;
                }
            }
            resampled.truncate(expected);
            output.push(resampled);
        }
        Ok(output)
    }

    fn decode_with_symphonia(
        data: &[u8],
        target_rate: u32,
    ) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
        let mss = MediaSourceStream::new(
            Box::new(CursorSource(Cursor::new(data.to_vec()))),
            Default::default(),
        );
        let mut format = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|_| AudioDecoderError::InvalidMediaFormat)?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or(AudioDecoderError::InvalidMediaFormat)?;
        let codec_params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or(AudioDecoderError::InvalidMediaFormat)?;
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(codec_params, &SymphoniaDecoderOptions::default())
            .map_err(|_| AudioDecoderError::InvalidMediaFormat)?;

        let track_id = track.id;
        let is_aac = codec_params.codec == CODEC_ID_AAC;
        let track_delay = track.delay;
        let track_padding = track.padding;

        let mut channels: Vec<Vec<f32>> = Vec::new();
        let mut source_rate: u32 = 0;
        let mut skipped_packet = false;

        loop {
            let packet = match format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                Err(_) => return Err(AudioDecoderError::InvalidMediaFormat),
            };
            if packet.track_id != track_id {
                continue;
            }
            let decoded = match decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::IoError(_)) | Err(SymphoniaError::DecodeError(_)) => {
                    skipped_packet = true;
                    continue;
                },
                Err(_) => return Err(AudioDecoderError::InvalidMediaFormat),
            };
            if channels.is_empty() {
                let spec = decoded.spec();
                source_rate = spec.rate();
                let count = spec.channels().count();
                if count == 0 || count > MAX_RESAMPLE_CHANNELS {
                    return Err(AudioDecoderError::InvalidMediaFormat);
                }
                channels = vec![Vec::new(); count];
            }
            match decoded {
                GenericAudioBufferRef::U8(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::U16(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::U24(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::U32(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::S8(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::S16(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::S24(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::S32(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::F32(buf) => append_planes(buf, &mut channels),
                GenericAudioBufferRef::F64(buf) => append_planes(buf, &mut channels),
            }
        }

        if channels.is_empty() || channels.iter().all(Vec::is_empty) {
            return Err(AudioDecoderError::InvalidMediaFormat);
        }

        if is_aac && !skipped_packet {
            if let Some(trim) = aac_gapless_trim(
                &mut format,
                track_id,
                track_delay,
                track_padding,
                data,
                source_rate,
            ) {
                apply_gapless_trim(&mut channels, trim, source_rate);
            }
        }

        if source_rate != target_rate && target_rate > 0 {
            channels = resample_planar(&channels, source_rate as usize, target_rate as usize)?;
        }
        Ok(channels)
    }

    impl AudioDecoder for RustAudioDecoder {
        fn decode(
            &self,
            data: Vec<u8>,
            callbacks: AudioDecoderCallbacks,
            options: Option<AudioDecoderOptions>,
        ) {
            let target_rate = options
                .as_ref()
                .map_or(44_100, |options| options.sample_rate as u32);
            match decode_with_symphonia(&data, target_rate) {
                Ok(channels) => {
                    callbacks.ready(channels.len() as u32);
                    for (index, channel) in channels.into_iter().enumerate() {
                        callbacks.progress(Box::new(channel), 1u32 << index);
                    }
                    callbacks.eos();
                },
                Err(error) => {
                    callbacks.error(error);
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust MediaDeviceMonitor (`cpal` audio + macOS `AVFoundation` video)
// ---------------------------------------------------------------------------

mod device_monitor {
    use servo_media_streams::device_monitor::{
        MediaDeviceInfo, MediaDeviceKind, MediaDeviceMonitor,
    };

    #[derive(Default)]
    pub struct RustDeviceMonitor;

    impl RustDeviceMonitor {
        pub fn new() -> Self {
            Self
        }
    }

    fn info(name: String, kind: MediaDeviceKind) -> MediaDeviceInfo {
        MediaDeviceInfo {
            device_id: name.clone(),
            kind,
            label: name,
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android",
        target_os = "ios"
    ))]
    fn enumerate_audio() -> Vec<MediaDeviceInfo> {
        std::panic::catch_unwind(enumerate_audio_with_host).unwrap_or_else(|_| {
            log::debug!("RustDeviceMonitor: cpal host enumeration panicked");
            Vec::new()
        })
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android",
        target_os = "ios"
    ))]
    fn enumerate_audio_with_host() -> Vec<MediaDeviceInfo> {
        use cpal::traits::{DeviceTrait, HostTrait};

        let host = cpal::default_host();
        let mut devices = Vec::new();

        fn collect(
            iterated: Option<impl Iterator<Item = cpal::Device>>,
            kind: MediaDeviceKind,
            devices: &mut Vec<MediaDeviceInfo>,
        ) {
            if let Some(iterated) = iterated {
                for device in iterated {
                    if let Ok(name) = device.name() {
                        devices.push(info(name, kind));
                    }
                }
            }
        }

        collect(
            host.input_devices().ok(),
            MediaDeviceKind::AudioInput,
            &mut devices,
        );
        collect(
            host.output_devices().ok(),
            MediaDeviceKind::AudioOutput,
            &mut devices,
        );
        devices
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android",
        target_os = "ios"
    )))]
    fn enumerate_audio() -> Vec<MediaDeviceInfo> {
        Vec::new()
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn video_inputs_from_names(
        names: impl IntoIterator<Item = String>,
    ) -> Vec<MediaDeviceInfo> {
        names
            .into_iter()
            .filter(|name| !name.trim().is_empty())
            .map(|name| info(name, MediaDeviceKind::VideoInput))
            .collect()
    }

    #[cfg(target_os = "macos")]
    mod avfoundation {
        use objc2::rc::{Retained, autoreleasepool};
        use objc2::runtime::{AnyClass, AnyObject};
        use objc2::{msg_send, sel};
        use objc2_foundation::NSString;
        use servo_media_streams::device_monitor::MediaDeviceInfo;

        use super::video_inputs_from_names;

        const MEDIA_TYPE_VIDEO: &str = "vide";

        #[link(name = "AVFoundation", kind = "framework")]
        unsafe extern "C" {}

        pub(super) fn enumerate_video_devices() -> Vec<MediaDeviceInfo> {
            let Some(device_class) = AnyClass::get(c"AVCaptureDevice") else {
                return Vec::new();
            };
            if device_class
                .class_method(sel!(devicesWithMediaType:))
                .is_none()
            {
                return Vec::new();
            }
            let media_type = NSString::from_str(MEDIA_TYPE_VIDEO);
            let names = autoreleasepool(|_| {
                let devices: Option<Retained<AnyObject>> =
                    unsafe { msg_send![device_class, devicesWithMediaType: &*media_type] };
                let Some(devices) = devices else {
                    return Vec::new();
                };
                let count: usize = unsafe { msg_send![&*devices, count] };
                let mut names = Vec::with_capacity(count);
                for index in 0..count {
                    let device: Option<Retained<AnyObject>> =
                        unsafe { msg_send![&*devices, objectAtIndex: index] };
                    let Some(device) = device else {
                        continue;
                    };
                    let name: Option<Retained<NSString>> =
                        unsafe { msg_send![&*device, localizedName] };
                    if let Some(name) = name {
                        names.push(name.to_string());
                    }
                }
                names
            });
            video_inputs_from_names(names)
        }
    }

    #[cfg(target_os = "macos")]
    fn enumerate_video() -> Vec<MediaDeviceInfo> {
        avfoundation::enumerate_video_devices()
    }

    #[cfg(not(target_os = "macos"))]
    fn enumerate_video() -> Vec<MediaDeviceInfo> {
        Vec::new()
    }

    impl MediaDeviceMonitor for RustDeviceMonitor {
        fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
            let mut devices = enumerate_audio();
            devices.extend(enumerate_video());
            Some(devices)
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust Player (progressive MP4/WebM + MSE stream registry)
// ---------------------------------------------------------------------------

mod player {
    use std::collections::HashMap;
    use std::ops::Range;
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};

    use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
    use servo_base::generic_channel::GenericCallback;
    use servo_media::MediaInstanceError;
    use servo_media_demux::Mp4Demuxer;
    use servo_media_player::audio::AudioRenderer;
    use servo_media_player::video::VideoFrameRenderer;
    use servo_media_player::{
        MAX_MEDIA_SOURCE_STREAMS, PlaybackState, Player, PlayerError, PlayerEvent, StreamType,
    };
    use servo_media_streams::registry::MediaStreamId;
    use servo_media_traits::{BackendMsg, ClientContextId, MediaInstance};

    use crate::lock_or_recover;

    /// Per-`SourceBuffer` byte stream registered on a [`StreamType::MediaSource`]
    /// player, ready to feed `RustMseEngine` directly when migrated from
    /// `servo-media-gstreamer`.
    struct MseStreamState {
        #[expect(dead_code)]
        mime: String,
        buffered_bytes: Vec<u8>,
    }

    struct PlayerState {
        playback_state: PlaybackState,
        paused: bool,
        muted: bool,
        volume: f64,
        playback_rate: f64,
        seekable: bool,
        download_buffering: bool,
        input_size: Option<u64>,
        metadata_emitted: bool,
        eos: bool,
        duration_secs: Option<f64>,
        demuxer: Mp4Demuxer,
        mse_streams: HashMap<u64, MseStreamState>,
        attached_stream: Option<MediaStreamId>,
    }

    impl PlayerState {
        fn new(stream_type: StreamType) -> Self {
            Self {
                playback_state: PlaybackState::Stopped,
                paused: true,
                muted: false,
                volume: 1.0,
                playback_rate: 1.0,
                seekable: stream_type != StreamType::Stream,
                download_buffering: false,
                input_size: None,
                metadata_emitted: false,
                eos: false,
                duration_secs: None,
                demuxer: Mp4Demuxer::new(),
                mse_streams: HashMap::new(),
                attached_stream: None,
            }
        }
    }

    /// Pure-Rust [`Player`] implementation decoupling `servo-media-rust` from
    /// GStreamer. Handles progressive ISOBMFF demux probing via
    /// `servo-media-demux` and MSE stream registration (`add_stream` /
    /// `push_stream_data` / `remove_stream`), serving as the direct landing
    /// target for `RustPlayer` (VideoToolbox / rav1d / Symphonia / cpal) and
    /// `RustMseEngine`.
    pub struct RustMediaPlayer {
        id: usize,
        context_id: ClientContextId,
        backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
        stream_type: StreamType,
        event_sender: GenericCallback<PlayerEvent>,
        #[expect(dead_code)]
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        #[expect(dead_code)]
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        state: Mutex<PlayerState>,
    }

    impl RustMediaPlayer {
        pub(crate) fn new(
            id: usize,
            context_id: ClientContextId,
            backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
            stream_type: StreamType,
            event_sender: GenericCallback<PlayerEvent>,
            video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
            audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        ) -> Self {
            if stream_type == StreamType::Seekable {
                let _ = event_sender.send(PlayerEvent::NeedData);
            }
            Self {
                id,
                context_id,
                backend_chan,
                stream_type,
                event_sender,
                video_renderer,
                audio_renderer,
                state: Mutex::new(PlayerState::new(stream_type)),
            }
        }

        fn emit(&self, event: PlayerEvent) {
            let _ = self.event_sender.send(event);
        }

        fn try_emit_mp4_metadata(&self, state: &mut PlayerState) {
            if state.metadata_emitted || !state.demuxer.is_ready() {
                return;
            }
            if let Ok(metadata) = state.demuxer.metadata() {
                state.metadata_emitted = true;
                state.duration_secs = metadata.duration.map(|duration| duration.as_secs_f64());
                let duration = metadata.duration;
                self.emit(PlayerEvent::MetadataUpdated(metadata));
                self.emit(PlayerEvent::DurationChanged(duration));
            }
        }
    }

    impl Drop for RustMediaPlayer {
        fn drop(&mut self) {
            let (tx_ack, rx_ack) = mpsc::channel();
            let sent = lock_or_recover(&self.backend_chan)
                .send(BackendMsg::Shutdown {
                    context: self.context_id,
                    id: self.id,
                    tx_ack,
                })
                .is_ok();
            if sent {
                let _ = rx_ack.recv();
            }
        }
    }

    impl MallocSizeOf for RustMediaPlayer {
        fn size_of(&self, _ops: &mut MallocSizeOfOps) -> usize {
            let state = lock_or_recover(&self.state);
            let mse_bytes: usize = state
                .mse_streams
                .values()
                .map(|stream| stream.buffered_bytes.capacity())
                .sum();
            state.demuxer.buffered_len() + mse_bytes
        }
    }

    impl MediaInstance for RustMediaPlayer {
        fn get_id(&self) -> usize {
            self.id
        }

        fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
            lock_or_recover(&self.state).muted = val;
            Ok(())
        }

        fn suspend(&self) -> Result<(), MediaInstanceError> {
            let mut state = lock_or_recover(&self.state);
            state.paused = true;
            state.playback_state = PlaybackState::Paused;
            Ok(())
        }

        fn resume(&self) -> Result<(), MediaInstanceError> {
            let mut state = lock_or_recover(&self.state);
            state.paused = false;
            state.playback_state = PlaybackState::Playing;
            Ok(())
        }
    }

    impl Player for RustMediaPlayer {
        fn play(&self) -> Result<(), PlayerError> {
            let mut state = lock_or_recover(&self.state);
            state.paused = false;
            state.playback_state = PlaybackState::Playing;
            drop(state);
            self.emit(PlayerEvent::StateChanged(PlaybackState::Playing));
            Ok(())
        }

        fn pause(&self) -> Result<(), PlayerError> {
            let mut state = lock_or_recover(&self.state);
            state.paused = true;
            state.playback_state = PlaybackState::Paused;
            drop(state);
            self.emit(PlayerEvent::StateChanged(PlaybackState::Paused));
            Ok(())
        }

        fn paused(&self) -> bool {
            lock_or_recover(&self.state).paused
        }

        fn can_resume(&self) -> bool {
            true
        }

        fn stop(&self) -> Result<(), PlayerError> {
            let mut state = lock_or_recover(&self.state);
            state.paused = true;
            state.playback_state = PlaybackState::Stopped;
            drop(state);
            self.emit(PlayerEvent::StateChanged(PlaybackState::Stopped));
            Ok(())
        }

        fn seek(&self, time: f64) -> Result<(), PlayerError> {
            if !time.is_finite() || time < 0.0 {
                return Err(PlayerError::SeekOutOfRange);
            }
            let state = lock_or_recover(&self.state);
            if !state.seekable {
                return Err(PlayerError::NonSeekableStream);
            }
            if self.stream_type == StreamType::MediaSource {
                let ids: Vec<u64> = state.mse_streams.keys().copied().collect();
                drop(state);
                for id in ids {
                    self.emit(PlayerEvent::StreamSeekData(id, time));
                }
            } else {
                drop(state);
            }
            self.emit(PlayerEvent::SeekDone(time));
            Ok(())
        }

        fn seekable(&self) -> Vec<Range<f64>> {
            let state = lock_or_recover(&self.state);
            if !state.seekable {
                return Vec::new();
            }
            match state.duration_secs {
                Some(duration) if duration > 0.0 => vec![0.0..duration],
                _ => Vec::new(),
            }
        }

        fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
            lock_or_recover(&self.state).muted = muted;
            Ok(())
        }

        fn muted(&self) -> bool {
            lock_or_recover(&self.state).muted
        }

        fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
            if volume.is_finite() {
                lock_or_recover(&self.state).volume = volume.clamp(0.0, 1.0);
            }
            Ok(())
        }

        fn volume(&self) -> f64 {
            lock_or_recover(&self.state).volume
        }

        fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
            lock_or_recover(&self.state).input_size = Some(size);
            Ok(())
        }

        fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
            lock_or_recover(&self.state).seekable = seekable;
            Ok(())
        }

        fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError> {
            lock_or_recover(&self.state).download_buffering = enabled;
            Ok(())
        }

        fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
            if playback_rate.is_finite() {
                lock_or_recover(&self.state).playback_rate = playback_rate;
            }
            Ok(())
        }

        fn playback_rate(&self) -> f64 {
            lock_or_recover(&self.state).playback_rate
        }

        fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
            if self.stream_type == StreamType::MediaSource {
                return Err(PlayerError::BufferPushFailed);
            }
            let mut state = lock_or_recover(&self.state);
            state.demuxer.push(&data);
            self.try_emit_mp4_metadata(&mut state);
            Ok(())
        }

        fn end_of_stream(&self) -> Result<(), PlayerError> {
            let mut state = lock_or_recover(&self.state);
            state.eos = true;
            if self.stream_type == StreamType::Seekable && !state.metadata_emitted {
                let _ = state.demuxer.finish();
                self.try_emit_mp4_metadata(&mut state);
            }
            drop(state);
            self.emit(PlayerEvent::EndOfStream);
            Ok(())
        }

        fn add_stream(&self, id: u64, mime: &str) -> Result<(), PlayerError> {
            if self.stream_type != StreamType::MediaSource {
                return Err(PlayerError::Backend(
                    "add_stream requires StreamType::MediaSource".to_owned(),
                ));
            }
            let mut state = lock_or_recover(&self.state);
            if state.mse_streams.len() >= MAX_MEDIA_SOURCE_STREAMS
                && !state.mse_streams.contains_key(&id)
            {
                return Err(PlayerError::Backend(
                    "maximum MediaSource stream count reached".to_owned(),
                ));
            }
            state.mse_streams.insert(
                id,
                MseStreamState {
                    mime: mime.to_owned(),
                    buffered_bytes: Vec::new(),
                },
            );
            drop(state);
            self.emit(PlayerEvent::StreamNeedData(id));
            Ok(())
        }

        fn push_stream_data(&self, id: u64, data: &[u8]) -> Result<(), PlayerError> {
            if self.stream_type != StreamType::MediaSource {
                return Err(PlayerError::BufferPushFailed);
            }
            let mut state = lock_or_recover(&self.state);
            let Some(stream) = state.mse_streams.get_mut(&id) else {
                return Err(PlayerError::BufferPushFailed);
            };
            stream.buffered_bytes.extend_from_slice(data);
            Ok(())
        }

        fn remove_stream(&self, id: u64) -> Result<(), PlayerError> {
            if self.stream_type != StreamType::MediaSource {
                return Err(PlayerError::Backend(
                    "remove_stream requires StreamType::MediaSource".to_owned(),
                ));
            }
            lock_or_recover(&self.state).mse_streams.remove(&id);
            Ok(())
        }

        fn buffered(&self) -> Vec<Range<f64>> {
            let state = lock_or_recover(&self.state);
            match state.duration_secs {
                Some(duration) if duration > 0.0 => vec![0.0..duration],
                _ => Vec::new(),
            }
        }

        fn set_stream(
            &self,
            stream: &MediaStreamId,
            _only_stream: bool,
        ) -> Result<(), PlayerError> {
            if self.stream_type != StreamType::Stream {
                return Err(PlayerError::SetStreamFailed);
            }
            lock_or_recover(&self.state).attached_stream = Some(*stream);
            Ok(())
        }

        fn render_use_gl(&self) -> bool {
            false
        }

        fn set_audio_track(&self, _stream_index: i32, _enabled: bool) -> Result<(), PlayerError> {
            Ok(())
        }

        fn set_video_track(&self, _stream_index: i32, _enabled: bool) -> Result<(), PlayerError> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use servo_base::generic_channel::GenericCallback;
    use servo_media::{BackendInit, SupportsMediaType};
    use servo_media_audio::AudioBackend;
    use servo_media_audio::block::{Block, Chunk, FRAMES_PER_BLOCK_USIZE};
    use servo_media_audio::sink::AudioSink;
    use servo_media_player::context::{GlApi, GlContext, NativeDisplay, PlayerGLContext};
    use servo_media_player::{MAX_MEDIA_SOURCE_STREAMS, PlayerError, StreamType};
    use servo_media_streams::MediaStreamType;
    use servo_media_streams::capture::MediaTrackConstraintSet;
    use servo_media_traits::ClientContextId;

    use crate::RustMediaBackend;
    use crate::audio_decoder::{GaplessTrim, apply_gapless_trim, parse_itunsmpb};
    use crate::audio_sink::adapt_channels;
    use crate::device_monitor::video_inputs_from_names;

    struct DummyGLContext;

    impl PlayerGLContext for DummyGLContext {
        fn get_gl_context(&self) -> GlContext {
            GlContext::Unknown
        }

        fn get_native_display(&self) -> NativeDisplay {
            NativeDisplay::Unknown
        }

        fn get_gl_api(&self) -> GlApi {
            GlApi::None
        }
    }

    #[test]
    fn can_play_type_mp4_variants() {
        let backend = RustMediaBackend::init();
        assert_eq!(backend.can_play_type("video/mp4"), SupportsMediaType::Maybe);
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"hvc1.1.6.L93.B0\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"hev1.1.6.L93.B0\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"av01.0.04M.08, mp4a.40.2\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/mp4; codecs=\"mp4a.40.2\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/mp4; codecs=\"avc1.42E01E\""),
            SupportsMediaType::No
        );
    }

    #[test]
    fn can_play_type_webm_and_audio_formats() {
        let backend = RustMediaBackend::init();
        assert_eq!(
            backend.can_play_type("video/webm"),
            SupportsMediaType::Maybe
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"vp9, opus\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"av01.0.04M.08, vorbis\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/webm; codecs=\"opus\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/mpeg"),
            SupportsMediaType::Maybe
        );
        assert_eq!(
            backend.can_play_type("audio/mp3; codecs=\"mp3\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/flac"),
            SupportsMediaType::Maybe
        );
        assert_eq!(
            backend.can_play_type("audio/wav; codecs=\"1\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/ogg; codecs=\"vorbis\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/ogg; codecs=\"opus\""),
            SupportsMediaType::Probably
        );
    }

    #[test]
    fn can_play_type_rejects_unsupported_and_mismatched() {
        let backend = RustMediaBackend::init();
        assert_eq!(backend.can_play_type(""), SupportsMediaType::No);
        assert_eq!(backend.can_play_type("not-a-mime"), SupportsMediaType::No);
        assert_eq!(
            backend.can_play_type("video/x-ms-wmv"),
            SupportsMediaType::No
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"avc1.42E01E\""),
            SupportsMediaType::No
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"unknown-codec\""),
            SupportsMediaType::No
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"avc1.42E01E, \""),
            SupportsMediaType::No
        );
    }

    #[test]
    fn backend_init_streams_and_player_work_without_gstreamer() {
        let backend = RustMediaBackend::init();

        let _audio_id = backend.create_audiostream();
        let _video_id = backend.create_videostream();
        let mut output = backend.create_stream_output();
        output.add_stream(&_audio_id);

        backend.set_capture_mocking(true);
        assert!(
            backend
                .create_audioinput_stream(MediaTrackConstraintSet::default())
                .is_some()
        );
        assert!(
            backend
                .create_videoinput_stream(MediaTrackConstraintSet::default())
                .is_some()
        );

        let (socket, stream_id) = backend.create_stream_and_socket(MediaStreamType::Audio);
        let sink = RustMediaBackend::make_sink().expect("make_sink");
        sink.init_stream(2, 48_000.0, socket)
            .expect("init_stream should bind to RustMediaSocket");
        sink.play().expect("play stream proxy");
        let mut block = Block::for_channels_explicit(2);
        block.data_chan_mut(0).fill(0.25);
        block.data_chan_mut(1).fill(-0.5);
        sink.push_data(Chunk::new(block)).expect("push_data");

        let reader = RustMediaBackend::make_streamreader(stream_id, 48_000.0).expect("reader");
        reader.start();
        let pulled = reader.pull();
        assert_eq!(pulled.chan_count(), 2);
        assert_eq!(pulled.data_chan(0).len(), FRAMES_PER_BLOCK_USIZE);
        assert_eq!(pulled.data_chan(0)[0], 0.25);
        assert_eq!(pulled.data_chan(1)[0], -0.5);

        let callback = GenericCallback::new(|_| {}).expect("GenericCallback");
        let ctx = ClientContextId::build(1, 1);
        let player = backend.create_player(
            &ctx,
            StreamType::MediaSource,
            callback,
            None,
            None,
            Box::new(DummyGLContext),
        );
        {
            let guard = player.lock().unwrap();
            assert!(!guard.render_use_gl());
            assert!(guard.paused());
            guard
                .add_stream(1, "video/mp4; codecs=\"avc1.42E01E\"")
                .expect("add_stream");
            guard
                .push_stream_data(1, &[0, 1, 2, 3])
                .expect("push_stream_data");
            assert_eq!(
                guard.push_stream_data(999, &[0]),
                Err(PlayerError::BufferPushFailed)
            );
            for stream_idx in 2..=(MAX_MEDIA_SOURCE_STREAMS as u64) {
                guard
                    .add_stream(stream_idx, "audio/mp4; codecs=\"mp4a.40.2\"")
                    .expect("within stream cap");
            }
            assert!(
                guard
                    .add_stream(999, "audio/mp4; codecs=\"mp4a.40.2\"")
                    .is_err()
            );
            guard.remove_stream(1).expect("remove_stream");
            guard.set_volume(0.5).expect("set_volume");
            assert_eq!(guard.volume(), 0.5);
            guard.set_mute(true).expect("set_mute");
            assert!(guard.muted());
            guard.set_playback_rate(1.5).expect("set_playback_rate");
            assert_eq!(guard.playback_rate(), 1.5);
        }
    }

    #[test]
    fn helpers_channel_adaptation_and_gapless_trim() {
        assert_eq!(adapt_channels(&[1.0, 2.0], 1, 2), vec![1.0, 1.0, 2.0, 2.0]);
        assert_eq!(adapt_channels(&[1.0, 2.0, 3.0, 4.0], 2, 1), vec![1.0, 3.0]);

        assert_eq!(
            parse_itunsmpb(" 0 00000662 000002A4 000000000004B320"),
            Some(GaplessTrim {
                priming: 1634,
                padding: 676,
                total_samples: 308_000,
            })
        );
        let mut channels = vec![vec![0.0, 0.1, 0.2, 0.3, 0.4, 0.5]];
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 1,
                padding: 2,
                total_samples: 0,
            },
            48_000,
        );
        assert_eq!(channels[0], vec![0.1, 0.2, 0.3]);

        let cams = video_inputs_from_names(["FaceTime HD Camera".to_owned(), "  ".to_owned()]);
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0].label, "FaceTime HD Camera");
    }
}
