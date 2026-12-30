/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): pure-Rust realtime audio output via `cpal`, behind the
//! existing `AudioSink` trait, with the current GStreamer sink kept intact
//! as the runtime fallback.
//!
//! `SelectedAudioSink` is what `AudioBackend::make_sink` now returns. It
//! starts out wrapping an (uninitialised) `GStreamerAudioSink`, exactly as
//! before. At `init()` time — the first moment the sample rate and the
//! render-thread channel are known — it tries the cpal path when the
//! `media_rust_audio_sink_enabled` pref is on, and falls back to the
//! GStreamer sink on *any* error, so behaviour without the pref (the
//! default) is byte-for-byte the old behaviour. `init_stream()` always
//! uses GStreamer: it needs the `GstreamerMediaSocket` proxy sink, which
//! has no cpal equivalent, and its caller `expect()`s success.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::Builder;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK_USIZE};
use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_streams::MediaSocket;

use crate::audio_sink::GStreamerAudioSink;

/// Device buffer target: two render quanta.
const BUFFER_FRAMES: u32 = 2 * FRAMES_PER_BLOCK_USIZE as u32;
/// Ring watermarks, in render quanta. `has_enough_data()` above the high
/// mark mirrors the appsrc `max_bytes` pacing; below the low mark the
/// device callback asks the render thread for more data.
const LOW_WATER_QUANTA: usize = 2;
const HIGH_WATER_QUANTA: usize = 6;
/// Hard cap so a stalled device cannot grow the ring without bound.
const RING_CAP_QUANTA: usize = 16;

struct Shared {
    queue: Mutex<VecDeque<f32>>,
    /// Device channel count chosen in `init` (0 until then).
    channels: AtomicUsize,
    /// Edge trigger so the realtime callback sends `SinkNeedData` once
    /// per low-water crossing instead of on every callback.
    need_data_pending: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            channels: AtomicUsize::new(0),
            need_data_pending: AtomicBool::new(false),
        }
    }

    fn queued_samples(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    fn low_water(&self) -> usize {
        LOW_WATER_QUANTA *
            FRAMES_PER_BLOCK_USIZE *
            self.channels.load(Ordering::Acquire).max(1)
    }

    fn high_water(&self) -> usize {
        HIGH_WATER_QUANTA *
            FRAMES_PER_BLOCK_USIZE *
            self.channels.load(Ordering::Acquire).max(1)
    }
}

enum Control {
    Play(Sender<Result<(), String>>),
    Stop(Sender<Result<(), String>>),
}

/// Remap interleaved samples between channel layouts. Mono is duplicated
/// (matching `Block::repeat` upmix semantics); channels beyond the source
/// count are silent; extra source channels are dropped.
fn adapt_channels(interleaved: &[f32], src_channels: usize, dst_channels: usize) -> Vec<f32> {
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
                0.
            };
            out.push(sample);
        }
    }
    out
}

/// Pick an F32 output config at exactly `sample_rate`. The v1 design is
/// deliberately conservative: anything else (non-F32 device, sample-rate
/// mismatch that would need resampling) returns `Err` here and the caller
/// falls back to GStreamer, which resamples/converts as it does today.
/// Runs on the stream-owner thread: `cpal::Device`/`Stream` are not
/// guaranteed `Send` on every host, so they never cross threads.
fn negotiate_config(
    device: &cpal::Device,
    sample_rate: f32,
) -> Result<cpal::StreamConfig, AudioSinkError> {
    let want = cpal::SampleRate(sample_rate as u32);
    let mut ranges: Vec<_> = device
        .supported_output_configs()
        .map_err(|e| AudioSinkError::Backend(format!("cpal output configs failed: {e}")))?
        .collect();
    // Prefer what the device itself considers its default config
    // (channel layout included) instead of whichever range the host
    // happens to enumerate first.
    ranges.sort_by(|a, b| a.cmp_default_heuristics(b));
    for range in ranges {
        if range.sample_format() != cpal::SampleFormat::F32 {
            continue;
        }
        if range.min_sample_rate() > want || range.max_sample_rate() < want {
            continue;
        }
        let mut config = range.with_sample_rate(want).config();
        // `buffer_size()` borrows; the enum is `Copy`, so deref to own
        // the range bounds before comparing against `u32`.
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

/// Stream-owner thread body: negotiate, build, report, then serve
/// play/stop until the control channel closes (sink dropped).
fn run_stream_owner(
    sample_rate: f32,
    shared: Arc<Shared>,
    need_data: Sender<AudioRenderThreadMsg>,
    init_result: Sender<Result<(), AudioSinkError>>,
    control_rx: mpsc::Receiver<Control>,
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
                    let mut queue = data_shared.queue.lock().unwrap();
                    for sample in data.iter_mut() {
                        *sample = queue.pop_front().unwrap_or(0.);
                    }
                    let remaining = queue.len();
                    drop(queue);
                    if remaining < data_shared.low_water()
                        && !data_shared.need_data_pending.swap(true, Ordering::AcqRel)
                    {
                        // Mirror of the appsrc `need_data` callback.
                        let _ = need_data.send(AudioRenderThreadMsg::SinkNeedData);
                    }
                },
                move |err| log::warn!("cpal output stream error: {err}"),
                None,
            )
            .map_err(|e| AudioSinkError::Backend(format!("cpal stream build failed: {e}")))?;
        Ok(stream)
    })();
    let stream = match stream {
        Ok(stream) => {
            let _ = init_result.send(Ok(()));
            stream
        },
        Err(e) => {
            let _ = init_result.send(Err(e));
            return;
        },
    };
    while let Ok(control) = control_rx.recv() {
        match control {
            Control::Play(reply) => {
                let _ = reply.send(stream.play().map_err(|e| e.to_string()));
            },
            Control::Stop(reply) => {
                let _ = reply.send(stream.pause().map_err(|e| e.to_string()));
            },
        }
    }
    // Control channel closed: dropping `stream` here stops the device.
}

pub struct CpalAudioSink {
    shared: Arc<Shared>,
    control: Mutex<Option<Sender<Control>>>,
}

impl Default for CpalAudioSink {
    fn default() -> Self {
        Self::new()
    }
}

impl CpalAudioSink {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared::new()),
            control: Mutex::new(None),
        }
    }

    fn send_control(
        &self,
        make: impl FnOnce(Sender<Result<(), String>>) -> Control,
    ) -> Result<(), AudioSinkError> {
        let sender = self.control.lock().unwrap().clone();
        let Some(sender) = sender else {
            return Err(AudioSinkError::StateChangeFailed);
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        sender
            .send(make(reply_tx))
            .map_err(|_| AudioSinkError::StateChangeFailed)?;
        match reply_rx.recv() {
            Ok(Ok(())) => Ok(()),
            _ => Err(AudioSinkError::StateChangeFailed),
        }
    }
}

impl AudioSink for CpalAudioSink {
    fn init(
        &self,
        sample_rate: f32,
        render_thread_channel: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        let (control_tx, control_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::channel();
        let shared = self.shared.clone();
        Builder::new()
            .name("CpalAudioSink".to_owned())
            .spawn(move || {
                run_stream_owner(
                    sample_rate,
                    shared,
                    render_thread_channel,
                    init_tx,
                    control_rx,
                )
            })
            .map_err(|e| AudioSinkError::Backend(format!("cpal thread spawn failed: {e}")))?;
        match init_rx.recv() {
            Ok(Ok(())) => {
                *self.control.lock().unwrap() = Some(control_tx);
                Ok(())
            },
            Ok(Err(e)) => Err(e),
            Err(_) => Err(AudioSinkError::Backend(
                "cpal stream owner exited during init".into(),
            )),
        }
    }

    fn init_stream(
        &self,
        _: u8,
        _: f32,
        _: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        // MediaStreamDestinationNode needs the GStreamer proxy sink;
        // `SelectedAudioSink` never routes this call here.
        Err(AudioSinkError::Backend(
            "cpal sink does not support init_stream".into(),
        ))
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.send_control(Control::Play)
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.send_control(Control::Stop)
    }

    fn has_enough_data(&self) -> bool {
        self.shared.channels.load(Ordering::Acquire) > 0
            && self.shared.queued_samples() >= self.shared.high_water()
    }

    fn push_data(&self, mut chunk: Chunk) -> Result<(), AudioSinkError> {
        let dst_channels = self.shared.channels.load(Ordering::Acquire);
        if dst_channels == 0 {
            return Err(AudioSinkError::BufferPushFailed);
        }
        // Mirror GStreamerAudioSink: an empty chunk is one quantum of
        // silence so the render-thread clock keeps the same pacing.
        if chunk.is_empty() {
            chunk.blocks.push(Default::default());
            chunk.blocks[0].repeat(dst_channels as u8);
        }
        debug_assert!(chunk.len() == 1);
        let src_channels = chunk.blocks[0].chan_count() as usize;
        let interleaved = chunk.blocks[0].interleave();
        let samples = if interleaved.is_empty() {
            vec![0.; FRAMES_PER_BLOCK_USIZE * dst_channels]
        } else {
            adapt_channels(&interleaved, src_channels, dst_channels)
        };
        let cap = RING_CAP_QUANTA * FRAMES_PER_BLOCK_USIZE * dst_channels;
        let mut queue = self.shared.queue.lock().unwrap();
        if queue.len() < cap {
            let room = cap - queue.len();
            queue.extend(samples.iter().take(room));
        }
        if queue.len() >= self.shared.low_water() {
            self.shared
                .need_data_pending
                .store(false, Ordering::Release);
        }
        Ok(())
    }

    fn set_eos_callback(&self, _: SinkEosCallback) {}
}

enum Inner {
    GStreamer(GStreamerAudioSink),
    Cpal(CpalAudioSink),
}

/// The concrete `AudioBackend::Sink` for the GStreamer backend. The
/// associated type cannot be `Box<dyn AudioSink>`, so this wrapper is
/// where the cpal-vs-GStreamer choice lives; see module docs.
pub struct SelectedAudioSink {
    inner: Mutex<Inner>,
}

impl SelectedAudioSink {
    pub fn new() -> Result<Self, AudioSinkError> {
        // Eagerly build the GStreamer sink, preserving the exact failure
        // behaviour `make_sink` had before this wrapper existed.
        Ok(Self {
            inner: Mutex::new(Inner::GStreamer(GStreamerAudioSink::new()?)),
        })
    }
}

impl AudioSink for SelectedAudioSink {
    fn init(
        &self,
        sample_rate: f32,
        render_thread_channel: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        if servo_config::pref!(media_rust_audio_sink_enabled) {
            let cpal_sink = CpalAudioSink::new();
            match cpal_sink.init(sample_rate, render_thread_channel.clone()) {
                Ok(()) => {
                    *self.inner.lock().unwrap() = Inner::Cpal(cpal_sink);
                    return Ok(());
                },
                Err(e) => {
                    log::warn!("cpal sink init failed ({e:?}); falling back to GStreamer");
                },
            }
        }
        match &*self.inner.lock().unwrap() {
            Inner::GStreamer(sink) => sink.init(sample_rate, render_thread_channel),
            Inner::Cpal(sink) => sink.init(sample_rate, render_thread_channel),
        }
    }

    fn init_stream(
        &self,
        channels: u8,
        sample_rate: f32,
        socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        // Always GStreamer (proxy sink); see module docs. A fresh sink
        // still holds the GStreamer variant, but rebuild it defensively
        // if `init` already swapped this instance to cpal.
        let mut inner = self.inner.lock().unwrap();
        if matches!(*inner, Inner::Cpal(_)) {
            *inner = Inner::GStreamer(GStreamerAudioSink::new()?);
        }
        match &*inner {
            Inner::GStreamer(sink) => sink.init_stream(channels, sample_rate, socket),
            Inner::Cpal(_) => unreachable!("replaced with GStreamer above"),
        }
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        match &*self.inner.lock().unwrap() {
            Inner::GStreamer(sink) => sink.play(),
            Inner::Cpal(sink) => sink.play(),
        }
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        match &*self.inner.lock().unwrap() {
            Inner::GStreamer(sink) => sink.stop(),
            Inner::Cpal(sink) => sink.stop(),
        }
    }

    fn has_enough_data(&self) -> bool {
        match &*self.inner.lock().unwrap() {
            Inner::GStreamer(sink) => sink.has_enough_data(),
            Inner::Cpal(sink) => sink.has_enough_data(),
        }
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        match &*self.inner.lock().unwrap() {
            Inner::GStreamer(sink) => sink.push_data(chunk),
            Inner::Cpal(sink) => sink.push_data(chunk),
        }
    }

    fn set_eos_callback(&self, callback: SinkEosCallback) {
        match &*self.inner.lock().unwrap() {
            Inner::GStreamer(sink) => sink.set_eos_callback(callback),
            Inner::Cpal(sink) => sink.set_eos_callback(callback),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn mono_is_duplicated_to_stereo() {
        assert_eq!(adapt_channels(&[1., 2.], 1, 2), vec![1., 1., 2., 2.]);
    }

    #[test]
    fn extra_channels_are_dropped_or_silenced() {
        assert_eq!(adapt_channels(&[1., 2., 3., 4.], 2, 1), vec![1., 3.]);
        assert_eq!(adapt_channels(&[1., 2.], 2, 4), vec![1., 2., 0., 0.]);
    }

    #[test]
    fn same_layout_is_copied_and_empty_stays_empty() {
        assert_eq!(adapt_channels(&[1., 2.], 2, 2), vec![1., 2.]);
        assert!(adapt_channels(&[], 2, 2).is_empty());
    }

    #[test]
    fn watermarks_scale_with_channels() {
        let shared = Shared::new();
        shared.channels.store(2, Ordering::Release);
        assert_eq!(shared.low_water(), 2 * FRAMES_PER_BLOCK_USIZE * 2);
        assert_eq!(shared.high_water(), 6 * FRAMES_PER_BLOCK_USIZE * 2);
    }
}
