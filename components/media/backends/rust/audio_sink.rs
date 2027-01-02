/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust WebAudio [`AudioSink`] backed by `cpal` realtime output plus an
//! in-process [`AudioRingBuffer`] stream proxy for `MediaStreamDestinationNode`
//! (zero GStreamer / GLib).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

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
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);

struct CpalQueueState {
    queue: VecDeque<f32>,
    need_data_pending: bool,
}

struct CpalShared {
    state: Mutex<CpalQueueState>,
    channels: AtomicUsize,
}

impl CpalShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(CpalQueueState {
                queue: VecDeque::new(),
                need_data_pending: false,
            }),
            channels: AtomicUsize::new(0),
        }
    }

    fn low_water(&self) -> usize {
        LOW_WATER_QUANTA * FRAMES_PER_BLOCK_USIZE * self.channels.load(Ordering::Acquire).max(1)
    }

    fn high_water(&self) -> usize {
        HIGH_WATER_QUANTA * FRAMES_PER_BLOCK_USIZE * self.channels.load(Ordering::Acquire).max(1)
    }
}

enum CpalControl {
    Play(Sender<Result<(), String>>),
    Stop(Sender<Result<(), String>>),
    Shutdown,
}

fn adapt_channels_mismatch(
    interleaved: &[f32],
    src_channels: usize,
    dst_channels: usize,
) -> Vec<f32> {
    let frames = interleaved.len() / src_channels;
    let mut out = Vec::with_capacity(frames * dst_channels);
    if src_channels == 1 {
        for &sample in &interleaved[..frames] {
            for _ in 0..dst_channels {
                out.push(sample);
            }
        }
        return out;
    }
    for frame in 0..frames {
        let base = frame * src_channels;
        for dst in 0..dst_channels {
            let sample = if dst < src_channels {
                interleaved[base + dst]
            } else {
                0.0
            };
            out.push(sample);
        }
    }
    out
}

#[cfg(test)]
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
    adapt_channels_mismatch(interleaved, src_channels, dst_channels)
}

/// Zero-copy channel adaptation when `interleaved` is already owned (`src_channels == dst_channels`
/// returns `interleaved` directly without allocating or copying).
#[inline]
fn adapt_channels_owned(
    interleaved: Vec<f32>,
    src_channels: usize,
    dst_channels: usize,
) -> Vec<f32> {
    if src_channels == 0 || dst_channels == 0 || interleaved.is_empty() {
        return Vec::new();
    }
    if src_channels == dst_channels {
        return interleaved;
    }
    adapt_channels_mismatch(&interleaved, src_channels, dst_channels)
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
    control_rx: Receiver<CpalControl>,
    done_tx: SyncSender<()>,
) {
    struct DoneGuard(SyncSender<()>);
    impl Drop for DoneGuard {
        fn drop(&mut self) {
            let _ = self.0.try_send(());
        }
    }
    let _done_guard = DoneGuard(done_tx);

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
                    let low_water = data_shared.low_water();
                    let should_request = {
                        let mut state = lock_or_recover(&data_shared.state);
                        let (front, back) = state.queue.as_slices();
                        let from_front = front.len().min(data.len());
                        data[..from_front].copy_from_slice(&front[..from_front]);
                        let rem = data.len() - from_front;
                        let from_back = back.len().min(rem);
                        if from_back > 0 {
                            data[from_front..from_front + from_back]
                                .copy_from_slice(&back[..from_back]);
                        }
                        let copied = from_front + from_back;
                        if copied > 0 {
                            state.queue.drain(..copied);
                        }
                        if copied < data.len() {
                            data[copied..].fill(0.0);
                        }
                        if state.queue.len() < low_water && !state.need_data_pending {
                            state.need_data_pending = true;
                            true
                        } else {
                            false
                        }
                    };
                    if should_request {
                        let _ = need_data.send(AudioRenderThreadMsg::SinkNeedData);
                    }
                },
                move |err| log::warn!("RustAudioSink cpal output stream error: {err}"),
                None,
            )
            .map_err(|err| AudioSinkError::Backend(format!("cpal stream build failed: {err}")))?;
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
            CpalControl::Shutdown => break,
        }
    }
}

struct CpalSinkState {
    shared: Arc<CpalShared>,
    control: Sender<CpalControl>,
    done_rx: Mutex<Receiver<()>>,
    thread: Option<JoinHandle<()>>,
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
        match reply_rx.recv_timeout(CONTROL_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            _ => Err(AudioSinkError::StateChangeFailed),
        }
    }
}

impl Drop for CpalSinkState {
    fn drop(&mut self) {
        let _ = self.control.send(CpalControl::Shutdown);
        let exited = !matches!(
            lock_or_recover(&self.done_rx).recv_timeout(CONTROL_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        if let Some(handle) = self.thread.take() {
            if exited {
                let _ = handle.join();
            } else {
                log::warn!("RustAudioSink: cpal stream owner did not exit within timeout");
            }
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
        chunk.blocks[0].repeat(dst_channels.min(u8::MAX as usize) as u8);
    }
    let src_channels = chunk.blocks[0].chan_count() as usize;
    let interleaved = chunk.blocks[0].interleave();
    if interleaved.is_empty() {
        vec![0.0; FRAMES_PER_BLOCK_USIZE * dst_channels]
    } else {
        adapt_channels_owned(interleaved, src_channels, dst_channels)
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
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let shared = Arc::new(CpalShared::new());
        let shared_for_thread = shared.clone();

        let handle = Builder::new()
            .name("RustAudioSink".to_owned())
            .spawn(move || {
                run_stream_owner(
                    sample_rate,
                    shared_for_thread,
                    render_thread_channel,
                    init_tx,
                    control_rx,
                    done_tx,
                )
            })
            .map_err(|err| AudioSinkError::Backend(format!("cpal thread spawn failed: {err}")))?;

        match init_rx.recv_timeout(CONTROL_TIMEOUT) {
            Ok(Ok(())) => {
                *lock_or_recover(&self.mode) = SinkMode::Cpal(CpalSinkState {
                    shared,
                    control: control_tx,
                    done_rx: Mutex::new(done_rx),
                    thread: Some(handle),
                });
                Ok(())
            },
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                Err(AudioSinkError::Backend(
                    "cpal stream owner exited during init".into(),
                ))
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = control_tx.send(CpalControl::Shutdown);
                Err(AudioSinkError::Backend(
                    "cpal stream owner timed out during init".into(),
                ))
            },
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
            SinkMode::Cpal(cpal_sink) => {
                let res = cpal_sink.send_control(CpalControl::Stop);
                let mut state = lock_or_recover(&cpal_sink.shared.state);
                state.queue.clear();
                if state.queue.capacity() > 4096 {
                    state.queue.shrink_to_fit();
                }
                state.need_data_pending = false;
                res
            },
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
                if cpal_sink.shared.channels.load(Ordering::Acquire) == 0 {
                    return false;
                }
                let high_water = cpal_sink.shared.high_water();
                let mut state = lock_or_recover(&cpal_sink.shared.state);
                let enough = state.queue.len() >= high_water;
                if enough {
                    state.need_data_pending = false;
                }
                enough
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
                let low_water = cpal_sink.shared.low_water();
                let mut state = lock_or_recover(&cpal_sink.shared.state);
                if state.queue.len() < cap {
                    let room = ((cap - state.queue.len()) / dst_channels) * dst_channels;
                    state.queue.extend(samples.iter().copied().take(room));
                }
                if state.queue.len() >= low_water {
                    state.need_data_pending = false;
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
