/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust media backend (`servo-media-rust`) with **zero** GStreamer or GLib
//! dependencies.
//!
//! Wires all 4 pure-Rust media subsystems directly into a single
//! [`servo_media::Backend`], [`AudioBackend`], and [`WebRtcBackend`] for macOS
//! and Linux:
//! 1. **Video decode**: [`video_toolbox`] (multi-codec macOS VideoToolbox
//!    H.264 / HEVC / VP9 / AV1 hardware decoder with cross-platform config
//!    types) + [`av1_decoder`] (pure-Rust `rav1d 1.1.0` AV1 software decoder on
//!    all platforms).
//! 2. **Demux**: workspace crate `servo-media-demux` (progressive `Mp4Demuxer`,
//!    streaming `webm::WebmDemuxer`, and streaming `fmp4::Fmp4Demuxer`).
//! 3. **MSE + Audio**: [`rust_mse`] (W3C MSE coded-frame engine) +
//!    [`audio_decoder`] (Symphonia multi-codec audio decoding with AAC gapless
//!    trimming and per-channel `speexdsp-resampler`) + [`audio_sink`] (`cpal`
//!    realtime output + in-process PCM ring-buffer stream proxy).
//! 4. **Player + Capture + Backend**: [`player::RustMediaPlayer`] (progressive
//!    MP4 / WebM / fMP4 / MSE / standalone audio / live stream playback with
//!    audio & wall-clock A/V sync), [`media_capture_avfoundation`] (native
//!    macOS camera/mic capture via `AVFoundation` without GStreamer),
//!    [`device_monitor`] (`cpal` + macOS `AVFoundation`), and WebRTC via
//!    `servo-webrtc` (`str0m` sans-IO stack).

pub mod audio_decoder;
pub mod audio_sink;
pub mod av1_decoder;
pub mod device_monitor;
#[cfg(target_os = "macos")]
pub mod media_capture_avfoundation;
pub mod player;
pub mod rust_mse;
pub mod streams;
pub mod video_toolbox;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};

use log::{debug, warn};
use rustc_hash::FxHashMap;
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
use servo_media_streams::registry::{
    MediaStreamId, unregister_streams, unregister_streams_for_context,
};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media_traits::{BackendMsg, ClientContextId, MediaInstance};
use servo_media_webrtc::{WebRtcBackend, WebRtcController, WebRtcSignaller};

pub type WeakMediaInstance = Weak<Mutex<dyn MediaInstance>>;
pub type WeakMediaInstanceHashMap = FxHashMap<ClientContextId, Vec<(usize, WeakMediaInstance)>>;
type WeakPlayerHashMap = FxHashMap<(ClientContextId, usize), Weak<Mutex<player::RustMediaPlayer>>>;

pub(crate) fn lock_or_recover<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Pure-Rust implementation of [`servo_media::Backend`], [`AudioBackend`], and
/// [`WebRtcBackend`] with zero GStreamer or GLib dependencies.
pub struct RustMediaBackend {
    capture_mocking: AtomicBool,
    instances: Arc<Mutex<WeakMediaInstanceHashMap>>,
    players: Arc<Mutex<WeakPlayerHashMap>>,
    owned_streams: Mutex<Vec<MediaStreamId>>,
    next_instance_id: AtomicUsize,
    backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
    shutdown_thread: Mutex<Option<JoinHandle<()>>>,
}

impl RustMediaBackend {
    /// Construct a new pure-Rust media backend and start its lightweight
    /// instance-shutdown reaper thread.
    pub fn new() -> Self {
        let instances: Arc<Mutex<WeakMediaInstanceHashMap>> =
            Arc::new(Mutex::new(FxHashMap::default()));
        let players: Arc<Mutex<WeakPlayerHashMap>> = Arc::new(Mutex::new(FxHashMap::default()));
        let instances_for_thread = instances.clone();
        let players_for_thread = players.clone();
        let (backend_chan, receiver) = mpsc::channel();

        let shutdown_thread = match thread::Builder::new()
            .name("RustMediaBackend ShutdownThread".to_owned())
            .spawn(move || {
                while let Ok(msg) = receiver.recv() {
                    match msg {
                        BackendMsg::Shutdown {
                            context,
                            id,
                            tx_ack,
                        } => {
                            {
                                let mut pmap = lock_or_recover(&players_for_thread);
                                pmap.remove(&(context, id));
                                if pmap.is_empty() && pmap.capacity() > 0 {
                                    pmap.shrink_to_fit();
                                }
                            }
                            let mut context_became_empty = false;
                            {
                                let mut map = lock_or_recover(&instances_for_thread);
                                if let Some(entries) = map.get_mut(&context) {
                                    entries.retain(|(instance_id, _)| *instance_id != id);
                                    if entries.is_empty() {
                                        map.remove(&context);
                                        context_became_empty = true;
                                    }
                                }
                                if map.is_empty() && map.capacity() > 0 {
                                    map.shrink_to_fit();
                                }
                            }
                            if context_became_empty {
                                unregister_streams_for_context(&context);
                            }
                            let _ = tx_ack.send(());
                        },
                    }
                }
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                warn!("RustMediaBackend failed to spawn shutdown thread: {err}");
                None
            },
        };

        Self {
            capture_mocking: AtomicBool::new(false),
            instances,
            players,
            owned_streams: Mutex::new(Vec::new()),
            next_instance_id: AtomicUsize::new(0),
            backend_chan: Arc::new(Mutex::new(backend_chan)),
            shutdown_thread: Mutex::new(shutdown_thread),
        }
    }

    fn track_stream(&self, id: MediaStreamId) -> MediaStreamId {
        lock_or_recover(&self.owned_streams).push(id);
        id
    }

    fn media_instance_action(
        &self,
        id: &ClientContextId,
        cb: &dyn Fn(&dyn MediaInstance) -> Result<(), MediaInstanceError>,
    ) {
        let active: Option<Vec<Arc<Mutex<dyn MediaInstance>>>> = {
            let mut instances = lock_or_recover(&self.instances);
            match instances.get_mut(id) {
                Some(entries) => {
                    let mut live = Vec::with_capacity(entries.len());
                    entries.retain(|(_, weak)| match weak.upgrade() {
                        Some(instance) => {
                            live.push(instance);
                            true
                        },
                        None => false,
                    });
                    if entries.is_empty() {
                        instances.remove(id);
                    }
                    Some(live)
                },
                None => None,
            }
        };
        match active {
            Some(live) => {
                for instance in live {
                    if cb(&*lock_or_recover(&instance)).is_err() {
                        warn!("RustMediaBackend: error executing media instance action");
                    }
                }
            },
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
        // 1. Stop all live players (joins decode/cpal threads and releases
        //    live capture rings) without holding `self.players` / `self.instances`.
        let live_players: Vec<Arc<Mutex<player::RustMediaPlayer>>> = {
            let mut pmap = lock_or_recover(&self.players);
            let collected = pmap
                .drain()
                .filter_map(|(_, weak)| weak.upgrade())
                .collect();
            pmap.shrink_to_fit();
            collected
        };
        for player_arc in live_players {
            let _ = player::Player::stop(&*lock_or_recover(&player_arc));
        }

        // 2. Mute & suspend any remaining live media instances (e.g. AudioContexts)
        //    and collect all tracked `ClientContextId`s.
        let (contexts, live_instances): (Vec<ClientContextId>, Vec<Arc<Mutex<dyn MediaInstance>>>) = {
            let mut map = lock_or_recover(&self.instances);
            let mut contexts = Vec::with_capacity(map.len());
            let mut live = Vec::new();
            for (ctx, entries) in map.drain() {
                contexts.push(ctx);
                for (_, weak) in entries {
                    if let Some(inst) = weak.upgrade() {
                        live.push(inst);
                    }
                }
            }
            map.shrink_to_fit();
            (contexts, live)
        };
        for instance in live_instances {
            let guard = lock_or_recover(&instance);
            let _ = guard.mute(true);
            let _ = guard.suspend();
        }

        // 3. Unregister all streams associated with tracked client contexts and
        //    all streams created by this backend (dropping `AvfCaptureSession`
        //    keepalives so camera LED and microphone turn off immediately).
        for ctx in &contexts {
            unregister_streams_for_context(ctx);
        }
        let owned_ids = {
            let mut owned = lock_or_recover(&self.owned_streams);
            let ids = std::mem::take(&mut *owned);
            owned.shrink_to_fit();
            ids
        };
        unregister_streams(&owned_ids);

        // 4. Disconnect `backend_chan` by swapping in a closed dummy `Sender`
        //    so `"RustMediaBackend ShutdownThread"` sees EOF on `receiver.recv()`
        //    and exits cleanly, while any late `Player`/`AudioContext` `Drop`
        //    returns immediately without blocking on `rx_ack.recv()`.
        {
            let (closed_tx, closed_rx) = mpsc::channel::<BackendMsg>();
            drop(closed_rx);
            *lock_or_recover(&self.backend_chan) = closed_tx;
        }
        if let Some(handle) = lock_or_recover(&self.shutdown_thread).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RustMediaBackend {
    fn drop(&mut self) {
        self.deinit();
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
        let concrete_weak = Arc::downgrade(&concrete);
        let instance: Arc<Mutex<dyn MediaInstance>> = concrete.clone();
        let weak = Arc::downgrade(&instance);
        let player: Arc<Mutex<dyn Player>> = concrete;

        lock_or_recover(&self.players).insert((*context_id, id), concrete_weak);
        let mut instances = lock_or_recover(&self.instances);
        instances.entry(*context_id).or_default().push((id, weak));
        player
    }

    fn create_audiostream(&self) -> MediaStreamId {
        self.track_stream(streams::RustMediaStream::create(MediaStreamType::Audio))
    }

    fn create_videostream(&self) -> MediaStreamId {
        self.track_stream(streams::RustMediaStream::create(MediaStreamType::Video))
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(streams::RustMediaOutput::default())
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let (socket, id) = streams::RustMediaStream::create_proxy(ty);
        (Box::new(socket), self.track_stream(id))
    }

    fn create_audioinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            return Some(self.create_audiostream());
        }
        #[cfg(target_os = "macos")]
        if servo_config::pref!(media_avfoundation_capture_enabled) {
            return media_capture_avfoundation::create_audioinput_stream(set)
                .map(|id| self.track_stream(id));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = set;
        debug!("RustMediaBackend: live audio input capture unavailable on this platform");
        None
    }

    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            return Some(self.create_videostream());
        }
        #[cfg(target_os = "macos")]
        if servo_config::pref!(media_avfoundation_capture_enabled) {
            return media_capture_avfoundation::create_videoinput_stream(set)
                .map(|id| self.track_stream(id));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = set;
        debug!("RustMediaBackend: live video input capture unavailable on this platform");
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
        match webrtc::construct(signaller, controller) {
            Ok(controller) => controller,
            Err(err) => unreachable!("servo-webrtc::construct is infallible: {err:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust container / codec capability table (`can_play_type`)
// ---------------------------------------------------------------------------

mod capabilities {
    use data_url::mime::Mime;
    use servo_media::SupportsMediaType;

    #[derive(Clone, Copy)]
    enum ContainerKind {
        VideoMp4,
        AudioMp4,
        VideoWebm,
        AudioWebm,
        VideoMatroska,
        AudioMpeg,
        AudioFlac,
        AudioWav,
        AudioOgg,
        AudioVorbisOgg,
    }

    #[inline]
    fn classify_container(type_: &str, subtype: &str) -> Option<ContainerKind> {
        match (type_, subtype) {
            ("video", "mp4" | "x-m4v") => Some(ContainerKind::VideoMp4),
            ("audio", "mp4" | "x-m4a" | "aac") => Some(ContainerKind::AudioMp4),
            ("video", "webm") => Some(ContainerKind::VideoWebm),
            ("audio", "webm") => Some(ContainerKind::AudioWebm),
            ("video", "x-matroska") => Some(ContainerKind::VideoMatroska),
            ("audio", "mpeg" | "x-mpeg" | "mp3" | "x-mp3" | "mp1" | "mp2") => {
                Some(ContainerKind::AudioMpeg)
            },
            ("audio", "flac" | "x-flac") => Some(ContainerKind::AudioFlac),
            ("audio", "wav" | "x-wav" | "vnd.wav" | "wave") => Some(ContainerKind::AudioWav),
            ("audio" | "application", "ogg") => Some(ContainerKind::AudioOgg),
            ("audio", "x-vorbis+ogg") => Some(ContainerKind::AudioVorbisOgg),
            _ => None,
        }
    }

    #[inline]
    fn matches_codec_pattern(codec: &str, patterns: &[&str]) -> bool {
        patterns
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => codec
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix)),
                None => codec.eq_ignore_ascii_case(pattern),
            })
    }

    #[cfg(target_os = "macos")]
    const MP4_VIDEO_CODECS: &[&str] = &[
        "avc1*", "avc3*", "x-h264", "h264", "hvc1*", "hev1*", "dvh1*", "dvhe*", "x-h265", "h265",
        "av01*",
    ];

    #[cfg(not(target_os = "macos"))]
    const MP4_VIDEO_CODECS: &[&str] = &["av01*"];

    const MP4_AUDIO_CODECS: &[&str] = &["mp4a*", "aac", "mpeg", "mp3", "flac", "alac"];

    #[cfg(target_os = "macos")]
    const WEBM_VIDEO_CODECS: &[&str] = &["vp9", "vp9.0", "vp09*", "x-vp9", "av01*"];

    #[cfg(not(target_os = "macos"))]
    const WEBM_VIDEO_CODECS: &[&str] = &["av01*"];

    const WEBM_AUDIO_CODECS: &[&str] = &["vorbis", "x-vorbis"];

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

    const OGG_AUDIO_CODECS: &[&str] = &["vorbis", "x-vorbis", "flac"];

    const VORBIS_AUDIO_CODECS: &[&str] = &["vorbis", "x-vorbis"];

    fn codec_supported_for_container(container: ContainerKind, codec: &str) -> bool {
        match container {
            ContainerKind::VideoMp4 => {
                matches_codec_pattern(codec, MP4_VIDEO_CODECS)
                    || matches_codec_pattern(codec, MP4_AUDIO_CODECS)
            },
            ContainerKind::AudioMp4 => matches_codec_pattern(codec, MP4_AUDIO_CODECS),
            ContainerKind::VideoWebm => {
                matches_codec_pattern(codec, WEBM_VIDEO_CODECS)
                    || matches_codec_pattern(codec, WEBM_AUDIO_CODECS)
            },
            ContainerKind::AudioWebm => matches_codec_pattern(codec, WEBM_AUDIO_CODECS),
            ContainerKind::VideoMatroska => {
                matches_codec_pattern(codec, WEBM_VIDEO_CODECS)
                    || matches_codec_pattern(codec, WEBM_AUDIO_CODECS)
                    || matches_codec_pattern(codec, MP4_VIDEO_CODECS)
                    || matches_codec_pattern(codec, MATROSKA_EXTRA_AUDIO_CODECS)
            },
            ContainerKind::AudioMpeg => matches_codec_pattern(codec, MPEG_AUDIO_CODECS),
            ContainerKind::AudioFlac => matches_codec_pattern(codec, FLAC_AUDIO_CODECS),
            ContainerKind::AudioWav => matches_codec_pattern(codec, WAV_AUDIO_CODECS),
            ContainerKind::AudioOgg => matches_codec_pattern(codec, OGG_AUDIO_CODECS),
            ContainerKind::AudioVorbisOgg => matches_codec_pattern(codec, VORBIS_AUDIO_CODECS),
        }
    }

    pub(crate) fn can_play_type(media_type: &str) -> SupportsMediaType {
        let Ok(mime) = media_type.parse::<Mime>() else {
            return SupportsMediaType::No;
        };
        let Some(container) = classify_container(mime.type_.as_str(), mime.subtype.as_str()) else {
            return SupportsMediaType::No;
        };

        let Some(raw_codecs) = mime.get_parameter("codecs") else {
            return SupportsMediaType::Maybe;
        };

        let trimmed = raw_codecs.trim();
        if trimmed.is_empty() {
            return SupportsMediaType::Maybe;
        }

        let mut saw_codec = false;
        for token in trimmed.split(',') {
            let codec = token.trim();
            if codec.is_empty() {
                return SupportsMediaType::No;
            }
            saw_codec = true;
            if !codec_supported_for_container(container, codec) {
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
        let expected_hw_video = if cfg!(target_os = "macos") {
            SupportsMediaType::Probably
        } else {
            SupportsMediaType::No
        };
        assert_eq!(backend.can_play_type("video/mp4"), SupportsMediaType::Maybe);
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""),
            expected_hw_video
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"hvc1.1.6.L93.B0\""),
            expected_hw_video
        );
        assert_eq!(
            backend.can_play_type("video/mp4; codecs=\"hev1.1.6.L93.B0\""),
            expected_hw_video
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
        assert_eq!(
            backend.can_play_type("audio/mp4; codecs=\"opus\""),
            SupportsMediaType::No
        );
    }

    #[test]
    fn can_play_type_webm_and_audio_formats() {
        let backend = RustMediaBackend::init();
        let expected_hw_video = if cfg!(target_os = "macos") {
            SupportsMediaType::Probably
        } else {
            SupportsMediaType::No
        };
        assert_eq!(
            backend.can_play_type("video/webm"),
            SupportsMediaType::Maybe
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"vp9, vorbis\""),
            expected_hw_video
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"vp9, opus\""),
            SupportsMediaType::No
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"vp8, vorbis\""),
            SupportsMediaType::No
        );
        assert_eq!(
            backend.can_play_type("video/webm; codecs=\"av01.0.04M.08, vorbis\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/webm; codecs=\"vorbis\""),
            SupportsMediaType::Probably
        );
        assert_eq!(
            backend.can_play_type("audio/webm; codecs=\"opus\""),
            SupportsMediaType::No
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
            SupportsMediaType::No
        );
        assert_eq!(backend.can_play_type("audio/opus"), SupportsMediaType::No);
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

        let audio_id = backend.create_audiostream();
        let _video_id = backend.create_videostream();
        let mut output = backend.create_stream_output();
        output.add_stream(&audio_id);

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
