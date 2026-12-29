/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Player pipeline for `MediaSource`: one `appsrc ! queue ! decodebin3` branch
//! per `SourceBuffer`, all in a single pipeline. Sharing the pipeline clock is
//! what keeps audio and video in sync when they arrive as separate byte streams
//! (the usual DASH layout); the decoded pads of every branch are funnelled into
//! one video sink and one audio sink.
//!
//! The appsrc of every branch is a regular (non-live) push source that seeks in
//! time, so appended data is consumed during the PAUSED preroll and `need-data`
//! flows without the pipeline having to be PLAYING. A seek is an ordinary
//! flushing seek on the pipeline: the demuxers hand it to their appsrc (this is
//! the `upstream_format_is_time` case of the GStreamer demuxers), which asks
//! script for the data of the new position through `StreamSeekData`; the sinks
//! drop whatever precedes it and the seek completes once they preroll again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glib::prelude::*;
use gstreamer::prelude::*;
use servo_base::generic_channel::GenericCallback;
use servo_media_player::audio::AudioRenderer;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::VideoFrameRenderer;
use servo_media_player::{PlaybackState, PlayerError, PlayerEvent};

use super::player::{FirstBufferHook, make_audio_sink, set_video_sink_callbacks};
use super::render::GStreamerRender;

/// How much appended data may sit in one stream's appsrc before `EnoughData`
/// is signaled to script. The pipeline keeps draining it in the meantime.
const STREAM_MAX_QUEUE_SIZE: u64 = 8 * 1024 * 1024; // 8 MB.
/// Ask script for more data (`NeedData`) once the appsrc queue has drained
/// below this share of [`STREAM_MAX_QUEUE_SIZE`].
const STREAM_MIN_QUEUE_PERCENT: u32 = 25;
/// How much appended data may wait between the appsrc of a stream and its decoder.
/// Without a limit a stream that decodes faster than it plays holds all of it.
const STREAM_DECODE_QUEUE_BYTES: u32 = 4 * 1024 * 1024; // 4 MB.
/// How many decoded frames a sink may hold. The video renderer is handed each
/// frame as it arrives; the rest would only pile up when it falls behind.
const SINK_MAX_BUFFERS: u32 = 2;
/// How often the playback position is reported while playing.
const POSITION_UPDATE_INTERVAL: Duration = Duration::from_millis(250);
/// How long a seek may wait for its completion before it is reported done all
/// the same: a position without a frame of its own, such as the very end of the
/// media, never lets the sinks preroll again.
const SEEK_COMPLETION_TIMEOUT: Duration = Duration::from_secs(3);
/// How far behind its target the sinks may be when a seek completes. Script
/// feeds the segment holding the target, which starts earlier, and the decoders
/// drop what comes before the target.
const SEEK_POSITION_TOLERANCE: gstreamer::ClockTime = gstreamer::ClockTime::from_seconds(1);

fn servoplayer_category() -> gstreamer::DebugCategory {
    gstreamer::DebugCategory::get("servoplayer").unwrap()
}

fn state_change_error(error: gstreamer::StateChangeError) -> PlayerError {
    PlayerError::Backend(format!("pipeline state change failed: {error:?}"))
}

fn glib_error(error: glib::BoolError) -> PlayerError {
    PlayerError::Backend(error.to_string())
}

/// A seek in flight.
struct Seek {
    target: f64,
    started: Instant,
}

/// State that the GStreamer threads of this player share with the owner.
struct Shared {
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    /// Raised once the first decoded buffer reached a sink, so that the media
    /// element is only told that the pipeline is paused once it can actually
    /// show something, like the `Play` based player does after its media info.
    prerolled: AtomicBool,
    /// The seek in flight, if any.
    seek: Mutex<Option<Seek>>,
}

impl Shared {
    fn notify(&self, event: PlayerEvent) {
        let _ = self.observer.lock().unwrap().send(event);
    }

    /// Reports the seek in flight, if any, as done.
    fn finish_seek(&self) {
        let Some(seek) = self.seek.lock().unwrap().take() else {
            return;
        };
        log::info!("MediaSource: seek to {:.3}s done", seek.target);
        self.notify(PlayerEvent::SeekDone(seek.target));
    }

    /// Reports the seek in flight as done if the sinks hold `position`, which
    /// is what the sinks tell once they prerolled again. A seek is done then
    /// and only then; the completion of any other state change of the pipeline
    /// arrives on the bus the same way, with the sinks still where they were.
    fn finish_seek_at(&self, position: Option<gstreamer::ClockTime>) {
        let mut current = self.seek.lock().unwrap();
        let Some(seek) = current.as_ref() else {
            return;
        };
        let Some(position) = position else {
            return;
        };
        let target = gstreamer::ClockTime::from_nseconds((seek.target * 1_000_000_000.) as u64);
        if position + SEEK_POSITION_TOLERANCE < target {
            return;
        }
        let Some(seek) = current.take() else {
            return;
        };
        drop(current);
        log::info!("MediaSource: seek to {:.3}s done", seek.target);
        self.notify(PlayerEvent::SeekDone(seek.target));
    }
}

/// One `SourceBuffer`: an independent byte stream with its own decoder branch.
struct Stream {
    appsrc: gstreamer_app::AppSrc,
    /// Every element of the branch that is not the appsrc (queue, decodebin
    /// and the format converters), so that the whole branch can be torn down.
    /// The pad-added callback of the decodebin appends to it.
    elements: Arc<Mutex<Vec<gstreamer::Element>>>,
    /// The request pads the branch got from the funnels, to give them back when
    /// the branch is torn down.
    funnel_pads: Arc<Mutex<Vec<gstreamer::Pad>>>,
    /// Written by the appsrc callbacks on GStreamer threads.
    enough_data: Arc<AtomicBool>,
    ended: bool,
}

pub(crate) struct MsePipeline {
    pipeline: gstreamer::Pipeline,
    streams: HashMap<u64, Stream>,
    video_funnel: gstreamer::Element,
    audio_funnel: gstreamer::Element,
    volume: gstreamer::Element,
    /// The sinks that exist (there is none for a kind without a renderer).
    sinks: Vec<gstreamer_app::AppSink>,
    shared: Arc<Shared>,
    /// Raised on teardown so that the position reporter thread lets go.
    stop_flag: Arc<AtomicBool>,
    main_loop: Arc<glib::MainLoop>,
    thread: Option<JoinHandle<()>>,
    position_thread: Option<JoinHandle<()>>,
}

fn make_element(name: &str) -> Result<gstreamer::Element, PlayerError> {
    gstreamer::ElementFactory::make(name)
        .build()
        .map_err(|error| PlayerError::Backend(format!("{name} creation failed: {error:?}")))
}

fn make_appsink() -> Result<gstreamer_app::AppSink, PlayerError> {
    let sink = make_element("appsink")?
        .dynamic_cast::<gstreamer_app::AppSink>()
        .expect("appsink factory produced a non-appsink element");
    sink.set_max_buffers(SINK_MAX_BUFFERS);
    Ok(sink)
}

/// The audio output of the system, for the usual case of a media element that
/// the page did not route through Web Audio: the sound goes to the speakers
/// as it does with playbin. Sharing the pipeline with the video sink is also
/// what synchronizes the two, since the audio sink provides the pipeline
/// clock. Without a usable audio output the media stays silent rather than
/// failing to play.
fn make_system_audio_sink() -> Result<gstreamer::Element, PlayerError> {
    match gstreamer::ElementFactory::make("autoaudiosink").build() {
        Ok(sink) => Ok(sink),
        Err(error) => {
            log::warn!("No system audio output available, media will be silent: {error}");
            make_element("fakesink")
        },
    }
}

/// Adds a sink branch `funnel ! elements... ! sink` to the pipeline. Every
/// decoded pad of the matching kind is later linked to a request pad of the
/// funnel.
fn add_sink_branch(
    pipeline: &gstreamer::Pipeline,
    funnel: &gstreamer::Element,
    elements: &[&gstreamer::Element],
) -> Result<(), PlayerError> {
    pipeline
        .add_many(std::iter::once(funnel).chain(elements.iter().copied()))
        .map_err(glib_error)?;
    let mut upstream = funnel.clone().upcast::<gstreamer::Element>();
    for element in elements {
        upstream.link(*element).map_err(glib_error)?;
        upstream = (**element).clone();
    }
    Ok(())
}

/// Video pads of every branch are converted to BGRA before the funnel, which is
/// the layout the software frame reader expects.
fn bgra_caps() -> gstreamer::Caps {
    gstreamer::Caps::builder("video/x-raw")
        .field("format", gstreamer_video::VideoFormat::Bgra.to_str())
        .field("pixel-aspect-ratio", gstreamer::Fraction::from((1, 1)))
        .build()
}

/// Audio pads of every branch are converted to interleaved f32, which is what
/// the audio renderer consumes.
fn f32_caps() -> gstreamer::Caps {
    gstreamer::Caps::builder("audio/x-raw")
        .field("format", gstreamer_audio::AudioFormat::F32le.to_str())
        .field("layout", "interleaved")
        .build()
}

/// Reports the pipeline as paused the first time decoded data reaches a sink.
fn preroll_hook(pipeline: &gstreamer::Pipeline, shared: &Arc<Shared>) -> FirstBufferHook {
    let weak_pipeline = pipeline.downgrade();
    let shared = shared.clone();
    Arc::new(move || {
        if shared.prerolled.swap(true, Ordering::Relaxed) {
            return;
        }
        // While the preroll completes the pipeline still reports READY; the
        // point is that it is not playing, which `play` reports by itself.
        let playing = weak_pipeline
            .upgrade()
            .is_some_and(|pipeline| pipeline.current_state() == gstreamer::State::Playing);
        if !playing {
            shared.notify(PlayerEvent::StateChanged(PlaybackState::Paused));
        }
    })
}

impl MsePipeline {
    pub(crate) fn new(
        render: Arc<Mutex<GStreamerRender>>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    ) -> Result<MsePipeline, PlayerError> {
        for element in [
            "queue",
            "decodebin3",
            "funnel",
            "gldownload",
            "videoconvert",
            "audioconvert",
        ] {
            let is_loadable = gstreamer::ElementFactory::find(element)
                .is_some_and(|factory| factory.load().is_ok());
            if !is_loadable {
                return Err(PlayerError::Backend(format!(
                    "Missing dependency: {element}"
                )));
            }
        }

        let pipeline = gstreamer::Pipeline::new();
        let shared = Arc::new(Shared {
            observer,
            prerolled: AtomicBool::new(false),
            seek: Mutex::new(None),
        });

        let video_funnel = make_element("funnel")?;
        let video_appsink = video_renderer
            .map(|video_renderer| -> Result<_, PlayerError> {
                let sink = make_appsink()?;
                sink.set_caps(Some(&bgra_caps()));
                set_video_sink_callbacks(
                    &sink,
                    render,
                    video_renderer,
                    shared.observer.clone(),
                    Some(preroll_hook(&pipeline, &shared)),
                );
                Ok(sink)
            })
            .transpose()?;
        // Audio-only media elements have no video renderer; keep the video
        // pads draining so that their branches do not stall on a not-linked
        // flow return.
        let video_sink = match &video_appsink {
            Some(sink) => sink.upcast_ref::<gstreamer::Element>().clone(),
            None => make_element("fakesink")?,
        };
        add_sink_branch(&pipeline, &video_funnel, &[&video_sink])?;

        let audio_funnel = make_element("funnel")?;
        let volume = make_element("volume")?;
        let audio_appsink = audio_renderer
            .map(|audio_renderer| -> Result<_, PlayerError> {
                let sink = make_audio_sink(audio_renderer, Some(preroll_hook(&pipeline, &shared)))?;
                sink.set_caps(Some(&f32_caps()));
                Ok(sink)
            })
            .transpose()?;
        let audio_sink = match &audio_appsink {
            Some(sink) => sink.upcast_ref::<gstreamer::Element>().clone(),
            None => make_system_audio_sink()?,
        };
        add_sink_branch(&pipeline, &audio_funnel, &[&volume, &audio_sink])?;

        pipeline
            .set_state(gstreamer::State::Paused)
            .map_err(state_change_error)?;

        let main_context = glib::MainContext::new();
        let main_loop = Arc::new(glib::MainLoop::new(Some(&main_context), false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sinks: Vec<gstreamer_app::AppSink> =
            video_appsink.into_iter().chain(audio_appsink).collect();
        let thread = spawn_main_loop(
            &main_context,
            main_loop.clone(),
            pipeline.clone(),
            sinks.clone(),
            shared.clone(),
        )?;
        let position_thread = spawn_position_reporter(
            pipeline.clone(),
            sinks.clone(),
            shared.clone(),
            stop_flag.clone(),
        )?;

        Ok(MsePipeline {
            pipeline,
            streams: HashMap::new(),
            video_funnel,
            audio_funnel,
            volume,
            sinks,
            shared,
            stop_flag,
            main_loop,
            thread: Some(thread),
            position_thread: Some(position_thread),
        })
    }

    /// The video sink of the pipeline, for the owner to keep a handle on.
    pub(crate) fn video_sink(&self) -> Option<gstreamer_app::AppSink> {
        self.video_funnel
            .static_pad("src")
            .and_then(|pad| pad.peer())
            .and_then(|pad| pad.parent())
            .and_then(|element| element.downcast::<gstreamer_app::AppSink>().ok())
    }

    pub(crate) fn play(&mut self) -> Result<(), PlayerError> {
        self.pipeline
            .set_state(gstreamer::State::Playing)
            .map_err(state_change_error)?;
        self.shared
            .notify(PlayerEvent::StateChanged(PlaybackState::Playing));
        Ok(())
    }

    pub(crate) fn pause(&mut self) -> Result<(), PlayerError> {
        self.pipeline
            .set_state(gstreamer::State::Paused)
            .map_err(state_change_error)?;
        self.shared
            .notify(PlayerEvent::StateChanged(PlaybackState::Paused));
        Ok(())
    }

    pub(crate) fn stop(&mut self) -> Result<(), PlayerError> {
        self.pipeline
            .set_state(gstreamer::State::Null)
            .map_err(state_change_error)?;
        self.shared
            .notify(PlayerEvent::StateChanged(PlaybackState::Stopped));
        Ok(())
    }

    /// A regular flushing seek. It empties every branch, reaches the appsrc of
    /// each one (which asks script for the data of the new position through
    /// `StreamSeekData`) and resets the decoders and the sinks, which then drop
    /// every frame earlier than `time`. The seek is reported as done once the
    /// sinks preroll again, see the `AsyncDone` handling of the bus, or after
    /// [`SEEK_COMPLETION_TIMEOUT`].
    pub(crate) fn seek(&mut self, time: f64) -> Result<(), PlayerError> {
        let time = time.max(0.);
        // Set before the appsrcs seek: their callback makes script feed the new
        // position right away, and the sinks may preroll again before this returns.
        *self.shared.seek.lock().unwrap() = Some(Seek {
            target: time,
            started: Instant::now(),
        });

        // The seek goes straight to the appsrcs instead of through the pipeline.
        // A flushing seek of a base source flushes everything downstream itself,
        // asks for the data of the new position and pushes the new segment, which
        // the demuxers pass on as long as their upstream works in time. Sending
        // it through the sinks would also need every demuxer to handle a seek
        // event in push mode, which only works with an index (WebM has none).
        let flags = gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::ACCURATE;
        let target = gstreamer::ClockTime::from_nseconds((time * 1_000_000_000.) as u64);
        let mut accepted = true;
        for stream in self.streams.values() {
            accepted &= stream
                .appsrc
                .seek(
                    1.0,
                    flags,
                    gstreamer::SeekType::Set,
                    target,
                    gstreamer::SeekType::None,
                    gstreamer::ClockTime::NONE,
                )
                .is_ok();
        }
        if !accepted {
            *self.shared.seek.lock().unwrap() = None;
            return Err(PlayerError::Backend("media source seek failed".to_owned()));
        }
        // The flush cleared the end of stream of every appsrc; script may feed
        // each stream again and signal the end of stream again after that.
        for stream in self.streams.values_mut() {
            stream.ended = false;
        }
        Ok(())
    }

    pub(crate) fn set_volume(&self, volume: f64) {
        self.volume.set_property("volume", volume);
    }

    pub(crate) fn set_mute(&self, muted: bool) {
        self.volume.set_property("mute", muted);
    }

    /// A flushing seek to where playback already is, at the new rate. It cannot
    /// be a seek without a flush: `GstBaseSrc` then pauses the task of the source
    /// before unblocking it, and the task of an appsrc only ends once script fed
    /// it, which it cannot while this call waits. The flush makes script feed the
    /// stream again from the current position, as for any other seek.
    pub(crate) fn set_playback_rate(&self, playback_rate: f64) {
        let Some(position) = self.current_position() else {
            return;
        };
        let flags = gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::ACCURATE;
        for stream in self.streams.values() {
            let _ = stream.appsrc.seek(
                playback_rate,
                flags,
                gstreamer::SeekType::Set,
                position,
                gstreamer::SeekType::None,
                gstreamer::ClockTime::NONE,
            );
        }
    }

    /// The playback position as the sinks see it, which is the only reliable
    /// source for it: the pipeline itself does not answer position queries.
    fn current_position(&self) -> Option<gstreamer::ClockTime> {
        sinks_position(&self.sinks)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    pub(crate) fn add_stream(&mut self, id: u64, mime: &str) -> Result<(), PlayerError> {
        if self.streams.contains_key(&id) {
            return Err(PlayerError::Backend(format!(
                "media source stream {id} already exists"
            )));
        }

        // The elements of a stream live directly in the pipeline, at the same
        // level as the funnels: GStreamer refuses to link pads of elements
        // nested at different depths.
        let appsrc = make_element("appsrc")?
            .dynamic_cast::<gstreamer_app::AppSrc>()
            .expect("appsrc factory produced a non-appsrc element");
        let queue = make_element("queue")?;
        let decodebin = make_element("decodebin3")?;

        appsrc.set_is_live(false);
        // Seeking in time is what carries a seek through the demuxer to script:
        // with a time format upstream, the GStreamer demuxers of fragmented
        // streams leave the seek to the source instead of looking for an index.
        appsrc.set_format(gstreamer::Format::Time);
        appsrc.set_stream_type(gstreamer_app::AppStreamType::Seekable);
        appsrc.set_do_timestamp(false);
        appsrc.set_max_bytes(STREAM_MAX_QUEUE_SIZE);
        appsrc.set_min_percent(STREAM_MIN_QUEUE_PERCENT);
        queue.set_property("max-size-bytes", STREAM_DECODE_QUEUE_BYTES);

        self.pipeline
            .add_many([
                appsrc.upcast_ref::<gstreamer::Element>(),
                &queue,
                &decodebin,
            ])
            .map_err(glib_error)?;
        appsrc.link(&queue).map_err(glib_error)?;
        queue.link(&decodebin).map_err(glib_error)?;

        let enough_data = Arc::new(AtomicBool::new(false));
        appsrc.set_callbacks(
            gstreamer_app::AppSrcCallbacks::builder()
                .need_data({
                    let enough_data = enough_data.clone();
                    let shared = self.shared.clone();
                    move |_, _| {
                        enough_data.store(false, Ordering::Relaxed);
                        shared.notify(PlayerEvent::StreamNeedData(id));
                    }
                })
                .enough_data({
                    let enough_data = enough_data.clone();
                    let shared = self.shared.clone();
                    move |_| {
                        enough_data.store(true, Ordering::Relaxed);
                        shared.notify(PlayerEvent::StreamEnoughData(id));
                    }
                })
                .seek_data({
                    let shared = self.shared.clone();
                    // The queue of the appsrc was dropped by the seek; script
                    // feeds the stream again from the requested time. Answering
                    // true only means the request was taken, the player waits
                    // for the data either way.
                    move |_, position| {
                        let position = gstreamer::ClockTime::from_nseconds(position).seconds_f64();
                        shared.notify(PlayerEvent::StreamSeekData(id, position));
                        true
                    }
                })
                .build(),
        );

        let elements = Arc::new(Mutex::new(vec![queue.clone(), decodebin.clone()]));
        let funnel_pads: Arc<Mutex<Vec<gstreamer::Pad>>> = Arc::new(Mutex::new(Vec::new()));
        let funnels: Vec<(glib::WeakRef<gstreamer::Element>, DecodedKind)> = vec![
            (self.video_funnel.downgrade(), DecodedKind::Video),
            (self.audio_funnel.downgrade(), DecodedKind::Audio),
        ];
        decodebin.connect_pad_added({
            let shared = self.shared.clone();
            let weak_pipeline = self.pipeline.downgrade();
            let elements = elements.clone();
            let funnel_pads = funnel_pads.clone();
            let mime = mime.to_owned();
            move |_, pad| {
                link_decoded_pad(
                    pad,
                    &shared,
                    &weak_pipeline,
                    &elements,
                    &funnel_pads,
                    &funnels,
                    &mime,
                );
            }
        });

        // Brings the new branch to the state of the pipeline, which starts the
        // appsrc streaming thread and its first `need-data`.
        for element in [&appsrc.upcast_ref(), &queue, &decodebin] {
            element.sync_state_with_parent().map_err(glib_error)?;
        }

        self.streams.insert(
            id,
            Stream {
                appsrc,
                elements,
                funnel_pads,
                enough_data,
                ended: false,
            },
        );
        Ok(())
    }

    pub(crate) fn push_stream_data(&mut self, id: u64, data: &[u8]) -> Result<(), PlayerError> {
        let Some(stream) = self.streams.get_mut(&id) else {
            return Err(PlayerError::Backend(format!(
                "unknown media source stream {id}"
            )));
        };
        if stream.enough_data.load(Ordering::Relaxed) {
            return Err(PlayerError::EnoughData);
        }

        match stream
            .appsrc
            .push_buffer(gstreamer::Buffer::from_slice(data.to_vec()))
        {
            Ok(_) => Ok(()),
            // The pipeline is gone or is flushing; the append is over, nothing
            // more to do about this chunk.
            Err(gstreamer::FlowError::Eos) | Err(gstreamer::FlowError::Flushing) => Ok(()),
            Err(_) => Err(PlayerError::BufferPushFailed),
        }
    }

    pub(crate) fn end_of_stream(&mut self) -> Result<(), PlayerError> {
        for stream in self.streams.values_mut() {
            if stream.ended {
                continue;
            }
            stream.ended = true;
            stream
                .appsrc
                .end_of_stream()
                .map_err(|_| PlayerError::EOSFailed)?;
        }
        Ok(())
    }

    pub(crate) fn remove_stream(&mut self, id: u64) -> Result<(), PlayerError> {
        let Some(stream) = self.streams.remove(&id) else {
            return Ok(());
        };
        let appsrc = stream.appsrc.upcast::<gstreamer::Element>();
        let elements = stream.elements.lock().unwrap().clone();
        for element in std::iter::once(&appsrc).chain(elements.iter()) {
            element
                .set_state(gstreamer::State::Null)
                .map_err(state_change_error)?;
            self.pipeline.remove(element).map_err(glib_error)?;
        }
        // The funnels keep a pad for as long as it is not given back.
        for pad in stream.funnel_pads.lock().unwrap().drain(..) {
            let _ = pad.set_active(false);
            if let Some(funnel) = pad
                .parent()
                .and_then(|parent| parent.downcast::<gstreamer::Element>().ok())
            {
                funnel.release_request_pad(&pad);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodedKind {
    Video,
    Audio,
}

/// The kind of raw stream a decoded pad carries, from its caps.
fn kind_from_caps(caps: &gstreamer::Caps) -> Option<DecodedKind> {
    let media = caps.structure(0)?.name();
    if media.starts_with("video/x-raw") {
        Some(DecodedKind::Video)
    } else if media.starts_with("audio/x-raw") {
        Some(DecodedKind::Audio)
    } else {
        None
    }
}

/// The kind of stream a `SourceBuffer` content type announces, when it says
/// so unambiguously (audio and video usually come in separate buffers).
fn kind_from_mime(mime: &str) -> Option<DecodedKind> {
    match mime.split(';').next()?.trim() {
        "audio" => Some(DecodedKind::Audio),
        "video" => Some(DecodedKind::Video),
        _ => None,
    }
}

fn link_warning(pad: &gstreamer::Pad, what: &str, error: impl std::fmt::Display) {
    gstreamer::warning!(
        servoplayer_category(),
        obj = pad,
        "MediaSource: could not link decoded pad, {what}: {error}"
    );
}

/// Connects a decoded pad of a stream's decodebin to the sink branch of its
/// kind, converting the raw format on the way so that every branch agrees on
/// the caps the funnel has to carry.
///
/// This has to happen as early as possible: a decoder whose output pad has no
/// peer stops with a not-linked flow return. So the kind of the pad is taken
/// from its caps when it already has them, and from the content type of the
/// source buffer otherwise; only a buffer that could carry both kinds waits
/// for its caps.
fn link_decoded_pad(
    pad: &gstreamer::Pad,
    shared: &Arc<Shared>,
    weak_pipeline: &glib::WeakRef<gstreamer::Pipeline>,
    elements: &Arc<Mutex<Vec<gstreamer::Element>>>,
    funnel_pads: &Arc<Mutex<Vec<gstreamer::Pad>>>,
    funnels: &[(glib::WeakRef<gstreamer::Element>, DecodedKind)],
    mime: &str,
) {
    if pad.direction() != gstreamer::PadDirection::Src || pad.is_linked() {
        return;
    }

    let caps = pad
        .current_caps()
        .filter(|caps| !caps.is_any() && !caps.is_empty());
    let kind = caps
        .as_ref()
        .and_then(|caps| kind_from_caps(caps))
        .or_else(|| kind_from_mime(mime));
    let Some(kind) = kind else {
        // The caps say which kind this is once negotiated.
        pad.connect_notify(Some("caps"), {
            let shared = shared.clone();
            let weak_pipeline = weak_pipeline.clone();
            let elements = elements.clone();
            let funnel_pads = funnel_pads.clone();
            let funnels = funnels.to_vec();
            let mime = mime.to_owned();
            move |pad, _| {
                link_decoded_pad(
                    pad,
                    &shared,
                    &weak_pipeline,
                    &elements,
                    &funnel_pads,
                    &funnels,
                    &mime,
                )
            }
        });
        return;
    };
    log::debug!("MediaSource: linking decoded pad {kind:?} ({mime})");

    let Some((weak_funnel, _)) = funnels.iter().find(|(_, k)| *k == kind) else {
        return;
    };
    let Some(pipeline) = weak_pipeline.upgrade() else {
        return;
    };
    let Some(funnel) = weak_funnel.upgrade() else {
        return;
    };

    // The sink at the end of the branch constrains the caps (BGRA for video,
    // f32 for audio); the converters of each branch are what let every branch
    // agree on them. Hardware decoders may hand out GL textures (VideoToolbox
    // does), which `videoconvert` cannot read, so video goes through
    // `gldownload` first; it passes system memory through untouched.
    let converter_names: &[&str] = match kind {
        DecodedKind::Video => &["gldownload", "videoconvert"],
        DecodedKind::Audio => &["audioconvert", "audioresample"],
    };
    let converters: Vec<gstreamer::Element> = converter_names
        .iter()
        .filter_map(|name| {
            gstreamer::ElementFactory::make(name)
                .build()
                .map_err(|error| {
                    link_warning(pad, name, &error);
                    error
                })
                .ok()
        })
        .collect();
    if converters.is_empty() {
        return;
    }

    if let Err(error) = pipeline.add_many(converters.iter()) {
        link_warning(pad, "adding converters", error);
        return;
    }
    elements.lock().unwrap().extend(converters.iter().cloned());

    let mut upstream = pad.to_owned();
    for element in &converters {
        let Some(sink) = element.static_pad("sink") else {
            return;
        };
        if let Err(error) = upstream.link(&sink) {
            link_warning(pad, element.name().as_str(), error);
            return;
        }
        upstream = match element.static_pad("src") {
            Some(src) => src,
            None => return,
        };
    }

    let Some(funnel_sink) = funnel.request_pad_simple("sink_%u") else {
        link_warning(pad, "funnel request pad", "none available");
        return;
    };
    funnel_pads.lock().unwrap().push(funnel_sink.clone());
    if let Err(error) = upstream.link(&funnel_sink) {
        link_warning(pad, "funnel", error);
        return;
    }

    for element in &converters {
        let _ = element.sync_state_with_parent();
    }

    // Report the video size once it is known; the media element builds its
    // tracks from this.
    if let DecodedKind::Video = kind {
        match caps {
            Some(caps) => report_caps(shared, &caps, mime),
            None => {
                pad.connect_notify(Some("caps"), {
                    let shared = shared.clone();
                    let mime = mime.to_owned();
                    move |pad, _| {
                        if let Some(caps) = pad.current_caps() {
                            report_caps(&shared, &caps, &mime);
                        }
                    }
                });
            },
        }
    }
}

fn report_caps(shared: &Shared, caps: &gstreamer::Caps, mime: &str) {
    if let Ok(info) = gstreamer_video::VideoInfo::from_caps(caps) {
        shared.notify(PlayerEvent::MetadataUpdated(Metadata {
            duration: None,
            width: info.width(),
            height: info.height(),
            format: String::new(),
            is_seekable: false,
            video_tracks: vec![mime.to_owned()],
            audio_tracks: Vec::new(),
            is_live: false,
            title: None,
        }));
    }
}

impl Drop for MsePipeline {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.main_loop.quit();
        let _ = self.pipeline.set_state(gstreamer::State::Null);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.position_thread.take() {
            let _ = thread.join();
        }
    }
}

fn spawn_main_loop(
    main_context: &glib::MainContext,
    main_loop: Arc<glib::MainLoop>,
    pipeline: gstreamer::Pipeline,
    sinks: Vec<gstreamer_app::AppSink>,
    shared: Arc<Shared>,
) -> Result<JoinHandle<()>, PlayerError> {
    let weak_pipeline = pipeline.downgrade();
    let bus = pipeline
        .bus()
        .ok_or_else(|| PlayerError::Backend("pipeline without a bus".to_owned()))?;
    let context = main_context.clone();

    thread::Builder::new()
        .name("MsePipeline".to_owned())
        .spawn(move || {
            // The bus watch attaches to the thread default main context, which
            // is this one only while it is pushed.
            let _ = context.with_thread_default(|| {
                let _watch = bus.add_watch_local({
                    let weak_pipeline = weak_pipeline.clone();
                    let shared = shared.clone();
                    let sinks = sinks.clone();
                    move |_, message| {
                        if let Some(pipeline) = weak_pipeline.upgrade() {
                            handle_bus_message(&pipeline, &sinks, message, &shared);
                        }
                        glib::ControlFlow::Continue
                    }
                });
                main_loop.run();
            });
        })
        .map_err(|error| PlayerError::Backend(format!("main loop thread: {error}")))
}

/// The playback position as the sinks see it, which is the only reliable
/// source for it: the pipeline itself does not answer position queries.
fn sinks_position(sinks: &[gstreamer_app::AppSink]) -> Option<gstreamer::ClockTime> {
    sinks
        .iter()
        .filter_map(|sink| sink.query_position::<gstreamer::ClockTime>())
        .max()
}

/// Reports the playback position while the pipeline is playing. This runs on
/// its own thread rather than on a GLib timer: a timer attached to the private
/// main context of the bus watch was never dispatched.
fn spawn_position_reporter(
    pipeline: gstreamer::Pipeline,
    sinks: Vec<gstreamer_app::AppSink>,
    shared: Arc<Shared>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, PlayerError> {
    thread::Builder::new()
        .name("MsePosition".to_owned())
        .spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                thread::sleep(POSITION_UPDATE_INTERVAL);
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                // A seek whose position has no frame of its own never completes
                // through the pipeline; the media element cannot wait forever.
                if shared
                    .seek
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|seek| seek.started.elapsed() >= SEEK_COMPLETION_TIMEOUT)
                {
                    shared.finish_seek();
                }
                if pipeline.current_state() != gstreamer::State::Playing {
                    continue;
                }
                // The sinks know where playback is relative to the clock; the
                // pipeline itself does not answer position queries.
                if let Some(position) = sinks_position(&sinks) {
                    shared.notify(PlayerEvent::PositionChanged(position.seconds_f64()));
                }
            }
        })
        .map_err(|error| PlayerError::Backend(format!("position thread: {error}")))
}

fn handle_bus_message(
    pipeline: &gstreamer::Pipeline,
    sinks: &[gstreamer_app::AppSink],
    message: &gstreamer::Message,
    shared: &Shared,
) {
    use gstreamer::MessageView;

    match message.view() {
        MessageView::Eos(_) => shared.notify(PlayerEvent::EndOfStream),
        // A flushing seek makes the sinks go through a state change again; its
        // completion means the sinks hold data at the new position.
        MessageView::AsyncDone(_) => shared.finish_seek_at(sinks_position(sinks)),
        MessageView::Error(error) => {
            gstreamer::error!(
                servoplayer_category(),
                obj = pipeline,
                "MediaSource pipeline error: {} ({:?})",
                error.error(),
                error.debug()
            );
            shared.notify(PlayerEvent::Error(error.error().to_string()));
            // From this thread the state change has to stay asynchronous, as
            // streaming threads may be waiting on the main context.
            pipeline.call_async(|pipeline| {
                let _ = pipeline.set_state(gstreamer::State::Null);
            });
        },
        MessageView::Warning(warning) => {
            gstreamer::warning!(
                servoplayer_category(),
                obj = pipeline,
                "MediaSource pipeline warning: {} ({:?})",
                warning.error(),
                warning.debug()
            );
        },
        _ => {},
    }
}
