/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

pub mod audio_decoder;
pub mod audio_decoder_symphonia;
pub mod audio_sink;
pub mod audio_sink_cpal;
pub mod audio_stream_reader;
pub mod av1_decoder;
mod device_monitor;
mod device_monitor_rust;
pub mod media_capture;
#[cfg(target_os = "macos")]
pub mod media_capture_avfoundation;
pub mod media_stream;
mod media_stream_source;
mod mse;
pub mod player;
mod registry_scanner;
mod render;
pub mod rust_mse;
mod rust_player;
mod source;
mod video_toolbox;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::thread;
use std::vec::Vec;

use data_url::mime::Mime;
use device_monitor::GStreamerDeviceMonitor;
use gstreamer::prelude::*;
use log::warn;
use media_stream::GStreamerMediaStream;
use registry_scanner::GSTREAMER_REGISTRY_SCANNER;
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

static BACKEND_BASE_TIME: LazyLock<gstreamer::ClockTime> =
    LazyLock::new(|| gstreamer::SystemClock::obtain().time());

static BACKEND_THREAD: OnceLock<bool> = OnceLock::new();

pub type WeakMediaInstance = Weak<Mutex<dyn MediaInstance>>;
pub type WeakMediaInstanceHashMap = HashMap<ClientContextId, Vec<(usize, WeakMediaInstance)>>;

pub struct GStreamerBackend {
    capture_mocking: AtomicBool,
    instances: Arc<Mutex<WeakMediaInstanceHashMap>>,
    next_instance_id: AtomicUsize,
    /// Channel to communicate media instances with its owner Backend.
    backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct ErrorLoadingPlugins<'a>(Vec<&'a str>);

impl GStreamerBackend {
    pub fn init_with_plugins<'a, T: AsRef<str>>(
        plugin_dir: PathBuf,
        plugins: &'a [T],
    ) -> Result<Box<dyn Backend>, ErrorLoadingPlugins<'a>> {
        gstreamer::init().unwrap();

        // GStreamer between 1.19.1 and 1.22.7 will not send messages like "end of stream"
        // to GstPlayer unless there is a GLib main loop running somewhere. We should remove
        // this workaround when we raise of required version of GStreamer.
        // See https://github.com/servo/media/pull/393.
        let needs_background_glib_main_loop = {
            let (major, minor, micro, _) = gstreamer::version();
            (major, minor, micro) >= (1, 19, 1) && (major, minor, micro) <= (1, 22, 7)
        };

        if needs_background_glib_main_loop {
            BACKEND_THREAD.get_or_init(|| {
                thread::spawn(|| glib::MainLoop::new(None, false).run());
                true
            });
        }

        #[cfg(target_os = "linux")]
        {
            // Remove the va plugins that have some issues on certain platforms.
            // When the driver is fixed we will remove this.
            let registry = gstreamer::Registry::get();
            if let Some(plugin) = registry.find_plugin("va") {
                registry.remove_plugin(&plugin);
            }
            if let Some(plugin) = registry.find_plugin("vaapi") {
                registry.remove_plugin(&plugin);
            }
        }

        // This is a workaround for a race condition in GStreamer. Real fix is
        // in
        // https://gitlab.freedesktop.org/gstreamer/gstreamer/-/merge_requests/12194
        // . This will hold a connection to the server but it won't create
        // streams. This happens during READY -> PAUSED.
        #[cfg(target_os = "linux")]
        {
            static PULSESINK_KEEPALIVE: std::sync::OnceLock<Option<gstreamer::Element>> =
                std::sync::OnceLock::new();
            PULSESINK_KEEPALIVE.get_or_init(|| {
                let sink = gstreamer::ElementFactory::make("pulsesink").build().ok()?;
                sink.set_state(gstreamer::State::Ready).ok()?;
                Some(sink)
            });
        }

        let mut errors = vec![];
        for plugin in plugins {
            let mut path = plugin_dir.clone();
            path.push(plugin.as_ref());
            let registry = gstreamer::Registry::get();
            if gstreamer::Plugin::load_file(&path)
                .is_ok_and(|plugin| registry.add_plugin(&plugin).is_ok())
            {
                continue;
            }
            errors.push(plugin.as_ref());
        }

        if !errors.is_empty() {
            return Err(ErrorLoadingPlugins(errors));
        }

        #[cfg(target_os = "macos")]
        configure_videotoolbox_decoder_ranks();

        type MediaInstancesVec = Vec<(usize, Weak<Mutex<dyn MediaInstance>>)>;
        let instances: HashMap<ClientContextId, MediaInstancesVec> = Default::default();
        let instances = Arc::new(Mutex::new(instances));

        let instances_ = instances.clone();
        let (backend_chan, recvr) = mpsc::channel();
        thread::Builder::new()
            .name("GStreamerBackend ShutdownThread".to_owned())
            .spawn(move || {
                match recvr.recv().unwrap() {
                    BackendMsg::Shutdown {
                        context,
                        id,
                        tx_ack,
                    } => {
                        let mut instances_ = instances_.lock().unwrap();
                        if let Some(vec) = instances_.get_mut(&context) {
                            vec.retain(|m| m.0 != id);
                            if vec.is_empty() {
                                instances_.remove(&context);
                            }
                        }
                        // tell caller we are done removing this instance
                        let _ = tx_ack.send(());
                    },
                };
            })
            .unwrap();

        Ok(Box::new(GStreamerBackend {
            capture_mocking: AtomicBool::new(false),
            instances,
            next_instance_id: AtomicUsize::new(0),
            backend_chan: Arc::new(Mutex::new(backend_chan)),
        }))
    }

    fn media_instance_action(
        &self,
        id: &ClientContextId,
        cb: &dyn Fn(&dyn MediaInstance) -> Result<(), MediaInstanceError>,
    ) {
        let mut instances = self.instances.lock().unwrap();
        match instances.get_mut(id) {
            Some(vec) => vec.retain(|(_, weak)| match weak.upgrade() {
                Some(instance) => {
                    if cb(&*(instance.lock().unwrap())).is_err() {
                        warn!("Error executing media instance action");
                    }
                    true
                },
                _ => false,
            }),
            None => {
                warn!("Trying to exec media action on an unknown client context");
            },
        }
    }
}

impl Backend for GStreamerBackend {
    fn create_player(
        &self,
        context_id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        // Fork (timpim): progressive MP4 (H.264 + AAC-LC) player in Rust,
        // behind `media_rust_player_enabled` (default off). It falls back to
        // the GStreamer player at runtime for anything outside its scope,
        // and with the pref off `GStreamerPlayer` is built exactly as before.
        // A player created with an `AudioRenderer` (WebAudio
        // `MediaElementAudioSourceNode`) needs the backend to feed that
        // renderer; the Rust path plays through cpal directly, so keep those
        // on GStreamer.
        let (player, weak): (Arc<Mutex<dyn Player>>, Weak<Mutex<dyn MediaInstance>>) =
            if servo_config::pref!(media_rust_player_enabled) &&
                stream_type == StreamType::Seekable &&
                audio_renderer.is_none()
            {
                let concrete = Arc::new(Mutex::new(rust_player::RustPlayer::new(
                    id,
                    context_id,
                    self.backend_chan.clone(),
                    stream_type,
                    sender,
                    renderer,
                    audio_renderer,
                    gl_context,
                )));
                let instance: Arc<Mutex<dyn MediaInstance>> = concrete.clone();
                let weak = Arc::downgrade(&instance);
                let player: Arc<Mutex<dyn Player>> = concrete;
                (player, weak)
            } else {
                let concrete = Arc::new(Mutex::new(player::GStreamerPlayer::new(
                    id,
                    context_id,
                    self.backend_chan.clone(),
                    stream_type,
                    sender,
                    renderer,
                    audio_renderer,
                    gl_context,
                )));
                let instance: Arc<Mutex<dyn MediaInstance>> = concrete.clone();
                let weak = Arc::downgrade(&instance);
                let player: Arc<Mutex<dyn Player>> = concrete;
                (player, weak)
            };
        let mut instances = self.instances.lock().unwrap();
        let entry = instances.entry(*context_id).or_default();
        entry.push((id, weak));
        player
    }

    #[expect(clippy::redundant_clone, reason = "False positive")]
    fn create_audio_context(
        &self,
        client_context_id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let audio_context =
            AudioContext::new::<Self>(id, client_context_id, self.backend_chan.clone(), options)?;

        let audio_context = Arc::new(Mutex::new(audio_context));

        let mut instances = self.instances.lock().unwrap();
        let entry = instances.entry(*client_context_id).or_default();
        entry.push((id, Arc::downgrade(&audio_context).clone()));

        Ok(audio_context)
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<Self>(signaller)
    }

    fn create_audiostream(&self) -> MediaStreamId {
        GStreamerMediaStream::create_audio()
    }

    fn create_videostream(&self) -> MediaStreamId {
        GStreamerMediaStream::create_video()
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(media_stream::MediaSink::default())
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let (id, socket) = GStreamerMediaStream::create_proxy(ty);
        (Box::new(socket), id)
    }

    fn create_audioinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            // XXXManishearth we should caps filter this
            return Some(self.create_audiostream());
        }
        // Fork (timpim): try AVFoundation first on macOS; it ignores
        // constraints in v1 and returns `None` on any failure, in
        // which case the GStreamer path below runs with `set` intact
        // and capture behaves exactly as before.
        #[cfg(target_os = "macos")]
        if servo_config::pref!(media_avfoundation_capture_enabled) {
            if let Some(id) = media_capture_avfoundation::create_audioinput_stream_unconstrained() {
                return Some(id);
            }
        }
        media_capture::create_audioinput_stream(set)
    }

    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if self.capture_mocking.load(Ordering::Acquire) {
            // XXXManishearth we should caps filter this
            return Some(self.create_videostream());
        }
        // Fork (timpim): AVFoundation first on macOS, GStreamer
        // fallback with `set` intact; see `create_audioinput_stream`.
        #[cfg(target_os = "macos")]
        if servo_config::pref!(media_avfoundation_capture_enabled) {
            if let Some(id) = media_capture_avfoundation::create_videoinput_stream_unconstrained() {
                return Some(id);
            }
        }
        media_capture::create_videoinput_stream(set)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        if let Ok(mime) = media_type.parse::<Mime>() {
            let mime_type = format!("{}/{}", mime.type_, mime.subtype);
            let codecs = match mime.get_parameter("codecs") {
                Some(codecs) => codecs.split(',').map(|codec| codec.trim()).collect(),
                None => vec![],
            };

            if GSTREAMER_REGISTRY_SCANNER.is_container_type_supported(&mime_type) {
                if codecs.is_empty() {
                    return SupportsMediaType::Maybe;
                } else if GSTREAMER_REGISTRY_SCANNER.are_all_codecs_supported(&codecs) {
                    return SupportsMediaType::Probably;
                } else {
                    return SupportsMediaType::No;
                }
            }
        }
        SupportsMediaType::No
    }

    fn set_capture_mocking(&self, mock: bool) {
        self.capture_mocking.store(mock, Ordering::Release)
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
        // Fork (timpim): the Rust-first device monitor (cpal audio,
        // OS video), with runtime fallback to the GStreamer monitor
        // inside it for whatever the Rust path cannot enumerate.
        if servo_config::pref!(media_rust_device_monitor_enabled) {
            Box::new(device_monitor_rust::RustDeviceMonitor::new())
        } else {
            Box::new(GStreamerDeviceMonitor::new())
        }
    }
}

impl AudioBackend for GStreamerBackend {
    // Fork (timpim): cpal realtime output behind this wrapper, with the
    // GStreamer sink as runtime fallback (see audio_sink_cpal.rs).
    type Sink = audio_sink_cpal::SelectedAudioSink;
    fn make_decoder() -> Box<dyn AudioDecoder> {
        // Fork (timpim): piece 1 of the GStreamer retirement — the
        // pure-Rust Symphonia decoder, with runtime fallback to
        // GStreamer inside it for formats Symphonia cannot handle.
        if servo_config::pref!(media_rust_audio_decoder_enabled) {
            Box::new(audio_decoder_symphonia::SymphoniaAudioDecoder::new())
        } else {
            Box::new(audio_decoder::GStreamerAudioDecoder::new())
        }
    }
    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        audio_sink_cpal::SelectedAudioSink::new()
    }

    fn make_streamreader(
        id: MediaStreamId,
        sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        let reader = audio_stream_reader::GStreamerAudioStreamReader::new(id, sample_rate)
            .map_err(AudioSinkError::Backend)?;
        Ok(Box::new(reader))
    }
}

impl WebRtcBackend for GStreamerBackend {
    type Controller = ::webrtc::GenericWebRtcController;

    fn construct_webrtc_controller(
        signaller: Box<dyn WebRtcSignaller>,
        controller: WebRtcController,
    ) -> Self::Controller {
        ::webrtc::construct(signaller, controller).expect("WebRTC creation failed")
    }
}

/// Rank Apple's VideoToolbox decoders above the software decoders so that
/// `decodebin3` prefers hardware decoding on macOS, or remove them from
/// auto-plugging entirely when hardware decoding is disabled by pref.
/// Either way the software decoders stay registered, so a stream that
/// VideoToolbox cannot handle still falls back to software decoding.
#[cfg(target_os = "macos")]
fn configure_videotoolbox_decoder_ranks() {
    let registry = gstreamer::Registry::get();
    let factory_type = gstreamer::ElementFactory::static_type();
    let hardware_enabled = servo_config::pref!(media_hardware_video_decoding_enabled);
    for (name, enabled_rank) in [
        ("vtdec_hw", gstreamer::Rank::PRIMARY + 2),
        ("vtdec", gstreamer::Rank::PRIMARY + 1),
    ] {
        let Some(feature) = registry.find_feature(name, factory_type) else {
            continue;
        };
        feature.set_rank(if hardware_enabled {
            enabled_rank
        } else {
            gstreamer::Rank::NONE
        });
    }
}

impl BackendInit for GStreamerBackend {
    fn init() -> Box<dyn Backend> {
        Self::init_with_plugins::<&str>(PathBuf::new(), &[]).unwrap()
    }
}

impl BackendDeInit for GStreamerBackend {
    fn deinit(&self) {
        let to_shutdown: Vec<(ClientContextId, usize)> = {
            let map = self.instances.lock().unwrap();
            map.iter()
                .flat_map(|(ctx, v)| v.iter().map(move |(id, _)| (*ctx, *id)))
                .collect()
        };

        for (ctx, id) in to_shutdown {
            let (tx_ack, rx_ack) = mpsc::channel();
            let _ = self
                .backend_chan
                .lock()
                .unwrap()
                .send(BackendMsg::Shutdown {
                    context: ctx,
                    id,
                    tx_ack,
                });
            let _ = rx_ack.recv();
        }
    }
}
