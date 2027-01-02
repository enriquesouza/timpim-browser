/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust [`Player`] implementation for `servo-media-rust` with **zero**
//! GStreamer or GLib dependencies.
//!
//! Supported playback paths:
//! - **Progressive MP4** (`servo_media_demux::Mp4Demuxer`): H.264 / HEVC / VP9
//!   / AV1 video via [`HardwareVideoDecoder`] (macOS VideoToolbox) and
//!   [`Av1SoftwareDecoder`] (`rav1d 1.1.0` on all platforms), plus multi-codec
//!   Symphonia audio (AAC-LC / MP3 / FLAC / ALAC) with per-channel
//!   `speexdsp-resampler` conversion and `cpal` / [`AudioRenderer`] output.
//! - **WebM / Matroska** (`servo_media_demux::webm::WebmDemuxer`): VP9 / AV1 /
//!   H.264 / HEVC video + Symphonia audio (Vorbis / AAC / FLAC / MP3) backed by
//!   [`RustMseEngine`] coded-frame buffers for keyframe-accurate seeking.
//! - **Fragmented MP4 & W3C MSE** (`servo_media_demux::fmp4::Fmp4Demuxer` +
//!   [`RustMseEngine`]): both fragmented MP4 delivered through
//!   `StreamType::Seekable` (`push_data` / `end_of_stream`) and multi-stream
//!   `StreamType::MediaSource` (`add_stream` / `push_stream_data` /
//!   `remove_stream` / `seek` / `buffered`).
//! - **Standalone audio containers** (MP3 / WAV / FLAC / Ogg Vorbis / AIFF /
//!   CAF / ADTS) via Symphonia's format probe and decoders.
//! - **Live `MediaStream` playback** (`StreamType::Stream`, `set_stream`):
//!   consumes live frames from [`RustMediaStream`] (`AudioRingBuffer` /
//!   `VideoFrameRing`, e.g. from macOS `AVFoundation` capture).
//!
//! Unsupported codecs (such as Opus until a pure-Rust Opus decoder is wired, or
//! non-AV1 video on platforms without VideoToolbox) report an explicit, honest
//! [`PlayerEvent::Error`] without panicking or falling back to GStreamer.

use std::collections::VecDeque;
use std::io::Cursor;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::generic_channel::GenericCallback;
use servo_media::MediaInstanceError;
use servo_media_demux::fmp4::{
    Fmp4Demuxer, Fmp4Track, is_fmp4_init_segment, is_fmp4_media_segment,
};
use servo_media_demux::webm::{WebmCodec, WebmDemuxer, WebmTrack, is_webm};
use servo_media_demux::{
    DemuxError, DemuxSample, Mp4Demuxer, NextSample, TrackCodecConfig, TrackKind, is_mp4,
};
use servo_media_player::audio::AudioRenderer;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{
    MAX_MEDIA_SOURCE_STREAMS, PlaybackState, Player, PlayerError, PlayerEvent, StreamType,
};
use servo_media_streams::MediaStreamType;
use servo_media_streams::registry::{MediaStreamId, associate_stream_context, get_stream};
use servo_media_traits::{BackendMsg, ClientContextId, MediaInstance};
use symphonia::core::audio::conv::IntoSample;
use symphonia::core::audio::sample::Sample as SymphoniaSample;
use symphonia::core::audio::{Audio, AudioBuffer, Channels, GenericAudioBufferRef, Position};
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS, CODEC_ID_VORBIS,
};
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder as SymphoniaAudioDecoderTrait,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::{Packet, PacketRef};
use symphonia::core::units::{Duration as SymphoniaDuration, Time, TimeBase, Timestamp};

use crate::audio_decoder::{
    AudioResampler, CursorSource, MAX_RESAMPLE_CHANNELS, MAX_RESAMPLE_RATE, MIN_RESAMPLE_RATE,
    build_probe_hint, make_packet_audio_decoder, validate_resample_params,
};
use crate::av1_decoder::Av1SoftwareDecoder;
use crate::lock_or_recover;
use crate::rust_mse::{
    CodedFrame, DEFAULT_CONTINUOUS_GAP_TOLERANCE_US, DISCONTINUITY_THRESHOLD_US,
    MseContainerFormat, MseReadyState, RustMseEngine, TrackBuffer, sniff_container_format,
    sniff_container_from_mime,
};
use crate::streams::{AudioRingBuffer, RustMediaStream, VideoFrameRing};
use crate::video_toolbox::{DecodedFrame, HardwareVideoDecoder, VideoCodecConfig};

/// Maximum progressive media payload buffered in RAM while probing or playing a
/// `StreamType::Seekable` source (64 MiB).
const MAX_PROGRESSIVE_BUFFER_BYTES: u64 = 64 * 1024 * 1024;
/// Hard cap on un-sniffed bytes buffered inside `MseStreamDemuxer::Pending`
/// when an MSE `SourceBuffer` has an unknown MIME and unknown magic (64 KiB).
const MAX_MSE_PENDING_SNIFF_BYTES: usize = 64 * 1024;
/// Maximum video frames decoded per playing worker tick so heavy software 4K
/// frames cannot starve audio refills or presentation deadlines.
const MAX_VIDEO_DECODES_PER_TICK: usize = 2;
/// Number of consecutive audio packets coalesced into a single MSE
/// `CodedFrameGroup` (~500 ms at 48 kHz AAC/Vorbis), cutting audio GOP metadata
/// count by ~24× while keeping fast MDCT preroll on seek.
const MSE_AUDIO_GROUP_COALESCE_FRAMES: usize = 24;
/// Soft cap on queued `push_data` chunks awaiting the worker thread before
/// returning [`PlayerError::EnoughData`] backpressure (16 MiB).
const MAX_PENDING_DATA_BYTES: usize = 16 * 1024 * 1024;
/// Soft cap on queued MSE `push_stream_data` payloads awaiting the worker
/// thread before returning [`PlayerError::EnoughData`] backpressure (32 MiB).
const MAX_PENDING_MSE_BYTES: usize = 32 * 1024 * 1024;
/// Fallback nominal duration for 0-duration audio packets when no adjacent
/// timestamp delta or container `DefaultDuration` is available (20 ms).
const DEFAULT_AUDIO_FRAME_DURATION_US: i64 = 20_000;
/// Fallback nominal duration for 0-duration video packets when no adjacent
/// timestamp delta or container `DefaultDuration` is available (~30 fps).
const DEFAULT_VIDEO_FRAME_DURATION_US: i64 = 33_333;
/// How much decoded audio is kept queued ahead of the output device (seconds).
const AUDIO_QUEUE_SECONDS: f64 = 0.5;
/// Hard cap for the audio output queue (seconds).
const AUDIO_QUEUE_CAP_SECONDS: f64 = 1.0;
/// Maximum number of decoded video frames waiting for their presentation time.
const VIDEO_QUEUE_MAX_FRAMES: usize = 8;
/// How far ahead (in media time) video samples are decoded while playing.
const VIDEO_LOOKAHEAD_US: i64 = 1_500_000;
/// Frames later than this relative to the presentation clock are dropped to
/// maintain A/V sync.
const LATE_FRAME_TOLERANCE_US: i64 = 100_000;
/// Period of [`PlayerEvent::PositionChanged`] while playing (~4 Hz).
const POSITION_EVENT_INTERVAL: Duration = Duration::from_millis(250);
/// Shorter worker wait while playing when waiting on presentation timing.
const WORKER_SHORT_WAIT: Duration = Duration::from_millis(5);
/// Timeout when opening or controlling the `cpal` audio device.
const AUDIO_INIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Playback-rate range for which audio is resampled and played.
const MIN_AUDIO_PLAYBACK_RATE: f64 = 0.0625;
const MAX_AUDIO_PLAYBACK_RATE: f64 = 16.0;

// ---------------------------------------------------------------------------
// Time / rate helpers
// ---------------------------------------------------------------------------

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

#[inline]
fn cts_to_us(cts: i64, timescale: u64) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let value = i128::from(cts) * 1_000_000 / i128::from(timescale);
    value.clamp(0, i128::from(i64::MAX)) as i64
}

#[inline]
fn units_to_us(units: u64, timescale: u64) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let value = u128::from(units) * 1_000_000 / u128::from(timescale);
    value.min(i64::MAX as u128) as i64
}

#[inline]
fn media_time_offset_us(media_time: Option<u64>, timescale: u64) -> i64 {
    match media_time {
        Some(units) if timescale > 0 => {
            let units = i64::try_from(units).unwrap_or(i64::MAX);
            cts_to_us(units, timescale)
        },
        _ => 0,
    }
}

#[inline]
fn edit_time_us(raw_us: i64, media_time_us: i64) -> i64 {
    raw_us.saturating_sub(media_time_us)
}

#[inline]
fn demux_seek_time(target: Duration, media_time_us: i64) -> Duration {
    target.saturating_add(Duration::from_micros(media_time_us.max(0) as u64))
}

fn insert_video_frame(queue: &mut Vec<DecodedFrame>, drop_before_us: i64, frame: DecodedFrame) {
    let pts_us = frame.pts_us;
    if pts_us < 0 {
        return;
    }
    if pts_us < drop_before_us {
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
        if let Some(index) = queue
            .iter()
            .position(|queued| queued.pts_us >= 0 && queued.pts_us < drop_before_us)
        {
            queue.remove(index);
        }
    }
    let index = queue.partition_point(|queued| queued.pts_us <= pts_us);
    queue.insert(index, frame);
}

// ---------------------------------------------------------------------------
// Video & audio codec configuration helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VideoStreamConfig {
    H264 {
        avcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    Hevc {
        hvcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    Vp9 {
        vpcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    Av1 {
        av1c: Vec<u8>,
        width: u32,
        height: u32,
    },
}

impl VideoStreamConfig {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::H264 { width, height, .. }
            | Self::Hevc { width, height, .. }
            | Self::Vp9 { width, height, .. }
            | Self::Av1 { width, height, .. } => (*width, *height),
        }
    }

    fn codec_label(&self) -> &'static str {
        match self {
            Self::H264 { .. } => "H264",
            Self::Hevc { .. } => "HEVC",
            Self::Vp9 { .. } => "VP9",
            Self::Av1 { .. } => "AV1",
        }
    }
}

/// Normalize a VP9 codec configuration blob into a valid ISO BMFF `vpcC`
/// FullBox payload (accepting either an existing `vpcC` FullBox from MP4/fMP4
/// or WebM `V_VP9` TLV `CodecPrivate` features / empty private data).
pub(crate) fn normalize_vp9_vpcc(raw: &[u8]) -> Vec<u8> {
    if raw.len() >= 10 && raw[0] <= 1 && raw[1..4] == [0, 0, 0] {
        return raw.to_vec();
    }
    let mut profile: u8 = 0;
    let mut level: u8 = 10;
    let mut bit_depth: u8 = 8;
    let mut chroma: u8 = 0;
    let mut idx = 0;
    while idx + 2 <= raw.len() {
        let feature_id = raw[idx];
        let feature_len = usize::from(raw[idx + 1]);
        idx += 2;
        if idx + feature_len > raw.len() {
            break;
        }
        if feature_len == 1 {
            let val = raw[idx];
            match feature_id {
                1 => profile = val,
                2 => level = val,
                3 => bit_depth = val,
                4 => chroma = val.min(3),
                _ => {},
            }
        }
        idx += feature_len;
    }
    let packed = ((bit_depth & 0x0f) << 4) | ((chroma & 0x07) << 1);
    vec![1, 0, 0, 0, profile, level, packed, 1, 1, 1, 0, 0]
}

/// Unified pure-Rust / macOS VideoToolbox video decoder.
enum RustVideoDecoder {
    Hardware(HardwareVideoDecoder),
    Av1Software(Av1SoftwareDecoder),
}

impl RustVideoDecoder {
    fn new(config: &VideoStreamConfig) -> Result<Self, String> {
        match config {
            VideoStreamConfig::H264 {
                avcc,
                width,
                height,
            } => HardwareVideoDecoder::new(&VideoCodecConfig::H264 {
                avcc: avcc.clone(),
                width: *width,
                height: *height,
            })
            .map(Self::Hardware),
            VideoStreamConfig::Hevc {
                hvcc,
                width,
                height,
            } => HardwareVideoDecoder::new(&VideoCodecConfig::Hevc {
                hvcc: hvcc.clone(),
                width: *width,
                height: *height,
            })
            .map(Self::Hardware),
            VideoStreamConfig::Vp9 {
                vpcc,
                width,
                height,
            } => HardwareVideoDecoder::new(&VideoCodecConfig::Vp9 {
                vpcc: normalize_vp9_vpcc(vpcc),
                width: *width,
                height: *height,
            })
            .map(Self::Hardware),
            VideoStreamConfig::Av1 {
                av1c,
                width,
                height,
            } => {
                #[cfg(target_os = "macos")]
                {
                    use crate::video_toolbox::{CODEC_TYPE_AV1, is_hardware_codec_supported};

                    if servo_config::pref!(media_hardware_video_decoding_enabled)
                        && av1c.len() >= 4
                        && av1c[0] == 0x81
                        && *width > 0
                        && *height > 0
                        && is_hardware_codec_supported(CODEC_TYPE_AV1)
                    {
                        if let Ok(hw) = HardwareVideoDecoder::new(&VideoCodecConfig::Av1 {
                            av1c: av1c.clone(),
                            width: *width,
                            height: *height,
                        }) {
                            return Ok(Self::Hardware(hw));
                        }
                    }
                }
                #[cfg(not(target_os = "macos"))]
                let _ = (width, height);

                if av1c.len() >= 4 && av1c[0] == 0x81 {
                    Av1SoftwareDecoder::with_av1c(av1c).map(Self::Av1Software)
                } else {
                    Av1SoftwareDecoder::new().map(Self::Av1Software)
                }
            },
        }
    }

    fn decode(
        &mut self,
        data: &[u8],
        pts_us: i64,
        is_keyframe: bool,
    ) -> Result<Vec<DecodedFrame>, String> {
        match self {
            Self::Hardware(hw) => hw.decode(data, pts_us, is_keyframe),
            Self::Av1Software(sw) => sw.decode(data, pts_us),
        }
    }

    fn flush(&mut self) -> Result<Vec<DecodedFrame>, String> {
        match self {
            Self::Hardware(hw) => hw.flush(),
            Self::Av1Software(sw) => sw.flush(),
        }
    }

    fn reset(&mut self, config: &VideoStreamConfig) -> Result<(), String> {
        match self {
            Self::Av1Software(sw) => {
                sw.reset();
                Ok(())
            },
            Self::Hardware(hw) => {
                if hw.reset().is_err() {
                    *self = Self::new(config)?;
                }
                Ok(())
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AudioStreamConfig {
    Aac {
        asc: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
    Vorbis {
        codec_private: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
    Flac {
        extra_data: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
    Alac {
        extra_data: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
    Mp3 {
        sample_rate: u32,
        channels: u16,
    },
    Opus {
        extra_data: Vec<u8>,
        sample_rate: u32,
        channels: u16,
    },
}

fn channels_layout(channels: u16) -> Channels {
    match channels {
        1 => Channels::Positioned(Position::FRONT_CENTER),
        2 => Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT),
        3 => Channels::Positioned(
            Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER,
        ),
        4 => Channels::Positioned(
            Position::FRONT_LEFT
                | Position::FRONT_RIGHT
                | Position::REAR_LEFT
                | Position::REAR_RIGHT,
        ),
        5 => Channels::Positioned(
            Position::FRONT_LEFT
                | Position::FRONT_RIGHT
                | Position::FRONT_CENTER
                | Position::REAR_LEFT
                | Position::REAR_RIGHT,
        ),
        6 => Channels::Positioned(
            Position::FRONT_LEFT
                | Position::FRONT_RIGHT
                | Position::FRONT_CENTER
                | Position::LFE1
                | Position::REAR_LEFT
                | Position::REAR_RIGHT,
        ),
        n => Channels::Discrete(n.max(1)),
    }
}

impl AudioStreamConfig {
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Aac { sample_rate, .. }
            | Self::Vorbis { sample_rate, .. }
            | Self::Flac { sample_rate, .. }
            | Self::Alac { sample_rate, .. }
            | Self::Mp3 { sample_rate, .. }
            | Self::Opus { sample_rate, .. } => *sample_rate,
        }
    }

    fn channels(&self) -> u16 {
        match self {
            Self::Aac { channels, .. }
            | Self::Vorbis { channels, .. }
            | Self::Flac { channels, .. }
            | Self::Alac { channels, .. }
            | Self::Mp3 { channels, .. }
            | Self::Opus { channels, .. } => *channels,
        }
    }

    fn to_codec_parameters(&self) -> AudioCodecParameters {
        let mut params = AudioCodecParameters::new();
        let (codec_id, rate, channels, extra) = match self {
            Self::Aac {
                asc,
                sample_rate,
                channels,
            } => (CODEC_ID_AAC, *sample_rate, *channels, Some(asc.as_slice())),
            Self::Vorbis {
                codec_private,
                sample_rate,
                channels,
            } => (
                CODEC_ID_VORBIS,
                *sample_rate,
                *channels,
                Some(codec_private.as_slice()),
            ),
            Self::Flac {
                extra_data,
                sample_rate,
                channels,
            } => (
                CODEC_ID_FLAC,
                *sample_rate,
                *channels,
                Some(extra_data.as_slice()),
            ),
            Self::Alac {
                extra_data,
                sample_rate,
                channels,
            } => (
                CODEC_ID_ALAC,
                *sample_rate,
                *channels,
                Some(extra_data.as_slice()),
            ),
            Self::Mp3 {
                sample_rate,
                channels,
            } => (CODEC_ID_MP3, *sample_rate, *channels, None),
            Self::Opus {
                extra_data,
                sample_rate,
                channels,
            } => (
                CODEC_ID_OPUS,
                *sample_rate,
                *channels,
                Some(extra_data.as_slice()),
            ),
        };
        params.for_codec(codec_id);
        if rate > 0 {
            params.with_sample_rate(rate);
        }
        if channels > 0 {
            params.with_channels(channels_layout(channels));
        }
        if let Some(extra) = extra {
            if !extra.is_empty() {
                params.with_extra_data(extra.to_vec().into_boxed_slice());
            }
        }
        params
    }
}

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

// ---------------------------------------------------------------------------
// Safe ISO BMFF `stsd` extractor for HEVC / VP9 / AV1 / FLAC / ALAC in MP4
// ---------------------------------------------------------------------------

fn find_mp4_child<'a>(mut data: &'a [u8], target: [u8; 4]) -> Option<&'a [u8]> {
    while data.len() >= 8 {
        let raw_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let kind = [data[4], data[5], data[6], data[7]];
        let (header_len, box_size) = if raw_size == 0 {
            (8, data.len())
        } else if raw_size == 1 {
            if data.len() < 16 {
                return None;
            }
            let ext = u64::from_be_bytes([
                data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
            ]);
            (16, usize::try_from(ext).ok()?)
        } else {
            (8, raw_size)
        };
        if box_size < header_len || box_size > data.len() {
            return None;
        }
        if kind == target {
            return Some(&data[header_len..box_size]);
        }
        data = &data[box_size..];
    }
    None
}

fn next_mp4_box(data: &[u8]) -> Option<([u8; 4], &[u8], &[u8])> {
    if data.len() < 8 {
        return None;
    }
    let raw_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let kind = [data[4], data[5], data[6], data[7]];
    let (header_len, box_size) = if raw_size == 0 {
        (8, data.len())
    } else if raw_size == 1 {
        if data.len() < 16 {
            return None;
        }
        let ext = u64::from_be_bytes([
            data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
        ]);
        (16, usize::try_from(ext).ok()?)
    } else {
        (8, raw_size)
    };
    if box_size < header_len || box_size > data.len() {
        return None;
    }
    Some((kind, &data[header_len..box_size], &data[box_size..]))
}

fn parse_tkhd_id(trak: &[u8]) -> Option<u32> {
    let tkhd = find_mp4_child(trak, *b"tkhd")?;
    let id_offset = match *tkhd.first()? {
        1 => 20,
        _ => 12,
    };
    let slice = tkhd.get(id_offset..id_offset + 4)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn extract_mp4_video_config(mp4: &[u8], track_id: Option<u32>) -> Option<VideoStreamConfig> {
    let moov = find_mp4_child(mp4, *b"moov")?;
    let mut rest = moov;
    while let Some((kind, body, next)) = next_mp4_box(rest) {
        rest = next;
        if kind != *b"trak" {
            continue;
        }
        if let Some(want_id) = track_id {
            if parse_tkhd_id(body) != Some(want_id) {
                continue;
            }
        }
        let Some(mdia) = find_mp4_child(body, *b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_mp4_child(mdia, *b"hdlr") else {
            continue;
        };
        if hdlr.get(8..12) != Some(b"vide".as_slice()) {
            continue;
        }
        let minf = find_mp4_child(mdia, *b"minf")?;
        let stbl = find_mp4_child(minf, *b"stbl")?;
        let stsd = find_mp4_child(stbl, *b"stsd")?;
        let entries = stsd.get(8..)?;
        let (entry_kind, entry_body, _) = next_mp4_box(entries)?;
        if entry_body.len() < 78 {
            return None;
        }
        let width = u32::from(u16::from_be_bytes([entry_body[24], entry_body[25]]));
        let height = u32::from(u16::from_be_bytes([entry_body[26], entry_body[27]]));
        let children = &entry_body[78..];
        match &entry_kind {
            b"avc1" | b"avc3" => {
                let avcc = find_mp4_child(children, *b"avcC")?;
                return Some(VideoStreamConfig::H264 {
                    avcc: avcc.to_vec(),
                    width,
                    height,
                });
            },
            b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => {
                let hvcc = find_mp4_child(children, *b"hvcC")?;
                return Some(VideoStreamConfig::Hevc {
                    hvcc: hvcc.to_vec(),
                    width,
                    height,
                });
            },
            b"vp09" => {
                let vpcc = find_mp4_child(children, *b"vpcC")?;
                return Some(VideoStreamConfig::Vp9 {
                    vpcc: vpcc.to_vec(),
                    width,
                    height,
                });
            },
            b"av01" => {
                let av1c = find_mp4_child(children, *b"av1C")?;
                return Some(VideoStreamConfig::Av1 {
                    av1c: av1c.to_vec(),
                    width,
                    height,
                });
            },
            _ => return None,
        }
    }
    None
}

fn extract_mp4_audio_atom(mp4: &[u8], track_id: Option<u32>, tag: [u8; 4]) -> Option<Vec<u8>> {
    let moov = find_mp4_child(mp4, *b"moov")?;
    let mut rest = moov;
    while let Some((kind, body, next)) = next_mp4_box(rest) {
        rest = next;
        if kind != *b"trak" {
            continue;
        }
        if let Some(want_id) = track_id {
            if parse_tkhd_id(body) != Some(want_id) {
                continue;
            }
        }
        let Some(mdia) = find_mp4_child(body, *b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_mp4_child(mdia, *b"hdlr") else {
            continue;
        };
        if hdlr.get(8..12) != Some(b"soun".as_slice()) {
            continue;
        }
        let minf = find_mp4_child(mdia, *b"minf")?;
        let stbl = find_mp4_child(minf, *b"stbl")?;
        let stsd = find_mp4_child(stbl, *b"stsd")?;
        let entries = stsd.get(8..)?;
        let (_entry_kind, entry_body, _) = next_mp4_box(entries)?;
        // AudioSampleEntry v0 fixed header is 28 bytes before child boxes.
        if entry_body.len() < 28 {
            return None;
        }
        let version = u16::from_be_bytes([entry_body[8], entry_body[9]]);
        let child_offset = match version {
            1 => 44,
            2 => 64,
            _ => 28,
        };
        let children = entry_body.get(child_offset..)?;
        return find_mp4_child(children, tag).map(|slice| slice.to_vec());
    }
    None
}

// ---------------------------------------------------------------------------
// VideoFrame Buffer + cpal AudioOutput
// ---------------------------------------------------------------------------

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

#[inline]
fn sanitize_audio_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

fn copy_typed_audio_planes<S: SymphoniaSample + IntoSample<f32>>(
    buf: &AudioBuffer<S>,
    planes: &mut Vec<Vec<f32>>,
) {
    let ch = buf.spec().channels().count();
    let frames = buf.frames();
    planes.resize_with(ch, Vec::new);
    for (idx, dst) in planes.iter_mut().enumerate() {
        dst.clear();
        if let Some(src) = buf.plane(idx) {
            if dst.capacity() < frames {
                dst.reserve(frames - dst.len());
            }
            dst.extend(src.iter().map(|s| (*s).into_sample()));
        }
    }
}

fn copy_decoded_to_planar(decoded: GenericAudioBufferRef<'_>, planes: &mut Vec<Vec<f32>>) {
    match decoded {
        GenericAudioBufferRef::F32(buf) => {
            let ch = buf.spec().channels().count();
            let frames = buf.frames();
            planes.resize_with(ch, Vec::new);
            for (idx, dst) in planes.iter_mut().enumerate() {
                dst.clear();
                if let Some(src) = buf.plane(idx) {
                    if dst.capacity() < frames {
                        dst.reserve(frames - dst.len());
                    }
                    dst.extend_from_slice(src);
                }
            }
        },
        GenericAudioBufferRef::U8(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::U16(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::U24(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::U32(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::S8(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::S16(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::S24(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::S32(buf) => copy_typed_audio_planes(buf, planes),
        GenericAudioBufferRef::F64(buf) => copy_typed_audio_planes(buf, planes),
    }
}

fn push_audio_planes_with_scratch(
    out: Option<&AudioOutput>,
    audio_renderer: Option<&Arc<Mutex<dyn AudioRenderer>>>,
    planes: &[Vec<f32>],
    interleaved: &mut Vec<f32>,
) {
    let src_channels = planes.len();
    let frames = planes.iter().map(Vec::len).max().unwrap_or(0);
    if src_channels == 0 || frames == 0 {
        return;
    }
    if let Some(renderer) = audio_renderer {
        let mut guard = lock_or_recover(renderer);
        for (channel_idx, plane) in planes.iter().enumerate() {
            let clean: Vec<f32> = plane.iter().map(|&s| sanitize_audio_sample(s)).collect();
            guard.render(Box::new(clean), channel_idx as u32);
        }
        return;
    }
    let Some(out) = out else {
        return;
    };
    let dst_channels = out.channels.max(1);
    let total = frames.saturating_mul(dst_channels);
    interleaved.clear();
    if interleaved.capacity() < total {
        interleaved.reserve(total - interleaved.len());
    }

    if src_channels == 1 {
        let mono = &planes[0];
        if dst_channels == 1 {
            interleaved.extend(mono.iter().map(|&s| sanitize_audio_sample(s)));
        } else if dst_channels == 2 {
            for &s in mono {
                let clean = sanitize_audio_sample(s);
                interleaved.push(clean);
                interleaved.push(clean);
            }
        } else {
            for &s in mono {
                let clean = sanitize_audio_sample(s);
                for _ in 0..dst_channels {
                    interleaved.push(clean);
                }
            }
        }
    } else if src_channels == 2 && dst_channels == 2 {
        let left = &planes[0];
        let right = &planes[1];
        let min_len = left.len().min(right.len());
        for (&l, &r) in left[..min_len].iter().zip(right[..min_len].iter()) {
            interleaved.push(sanitize_audio_sample(l));
            interleaved.push(sanitize_audio_sample(r));
        }
        for frame in min_len..frames {
            let l = left.get(frame).copied().map_or(0.0, sanitize_audio_sample);
            let r = right.get(frame).copied().map_or(0.0, sanitize_audio_sample);
            interleaved.push(l);
            interleaved.push(r);
        }
    } else {
        let common_ch = src_channels.min(dst_channels);
        let min_len = planes[..common_ch].iter().map(Vec::len).min().unwrap_or(0);
        for frame in 0..min_len {
            for plane in &planes[..common_ch] {
                interleaved.push(sanitize_audio_sample(plane[frame]));
            }
            for _ in common_ch..dst_channels {
                interleaved.push(0.0);
            }
        }
        for frame in min_len..frames {
            for channel in 0..dst_channels {
                let value = if channel < src_channels {
                    planes[channel]
                        .get(frame)
                        .copied()
                        .map_or(0.0, sanitize_audio_sample)
                } else {
                    0.0
                };
                interleaved.push(value);
            }
        }
    }
    out.push(interleaved);
}

struct AudioOutputShared {
    queue: Mutex<VecDeque<f32>>,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    frames_played: AtomicU64,
}

enum AudioControl {
    Play(mpsc::Sender<Result<(), String>>),
    Pause(mpsc::Sender<Result<(), String>>),
    Shutdown,
}

struct AudioOutput {
    shared: Arc<AudioOutputShared>,
    channels: usize,
    sample_rate: u32,
    control: Sender<AudioControl>,
    done_rx: Mutex<mpsc::Receiver<()>>,
    thread: Option<JoinHandle<()>>,
    playing: bool,
    wedged: bool,
}

fn negotiate_output_config(
    device: &cpal::Device,
    preferred_rate: u32,
) -> Result<cpal::StreamConfig, String> {
    let mut ranges: Vec<_> = device
        .supported_output_configs()
        .map_err(|err| format!("cpal output configs failed: {err}"))?
        .collect();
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

fn run_audio_thread(
    preferred_rate: u32,
    shared: Arc<AudioOutputShared>,
    init_tx: mpsc::Sender<Result<(u32, usize), String>>,
    control_rx: mpsc::Receiver<AudioControl>,
    done_tx: mpsc::SyncSender<()>,
) {
    struct DoneGuard(mpsc::SyncSender<()>);
    impl Drop for DoneGuard {
        fn drop(&mut self) {
            let _ = self.0.try_send(());
        }
    }
    let _done_guard = DoneGuard(done_tx);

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
                    let volume =
                        f32::from_bits(callback_shared.volume_bits.load(Ordering::Relaxed));
                    let muted = callback_shared.muted.load(Ordering::Relaxed);
                    let scale = if muted { 0.0 } else { volume };
                    let played_samples = {
                        let mut queue = lock_or_recover(&callback_shared.queue);
                        let (front, back) = queue.as_slices();
                        let from_front = front.len().min(data.len());
                        for (dst, &src) in data[..from_front].iter_mut().zip(&front[..from_front]) {
                            *dst = src * scale;
                        }
                        let rem = data.len() - from_front;
                        let from_back = back.len().min(rem);
                        if from_back > 0 {
                            for (dst, &src) in data[from_front..from_front + from_back]
                                .iter_mut()
                                .zip(&back[..from_back])
                            {
                                *dst = src * scale;
                            }
                        }
                        let copied = from_front + from_back;
                        if copied > 0 {
                            queue.drain(..copied);
                        }
                        if copied < data.len() {
                            data[copied..].fill(0.0);
                        }
                        copied
                    };
                    if played_samples > 0 {
                        let played_frames = played_samples.div_ceil(channels) as u64;
                        callback_shared
                            .frames_played
                            .fetch_add(played_frames, Ordering::Relaxed);
                    }
                },
                move |err| log::warn!("RustMediaPlayer cpal output error: {err}"),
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
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let thread_shared = shared.clone();
        let handle = thread::Builder::new()
            .name("RustPlayerAudio".to_owned())
            .spawn(move || {
                run_audio_thread(preferred_rate, thread_shared, init_tx, control_rx, done_tx)
            })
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
                let _ = control_tx.send(AudioControl::Shutdown);
                drop(handle);
                return Err("cpal audio output initialization timed out".to_owned());
            },
        };
        Ok(Self {
            shared,
            channels,
            sample_rate,
            control: control_tx,
            done_rx: Mutex::new(done_rx),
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

    fn heap_size_bytes(&self) -> usize {
        lock_or_recover(&self.shared.queue)
            .capacity()
            .saturating_mul(std::mem::size_of::<f32>())
    }

    fn push(&self, samples: &[f32]) {
        let cap = (self.channels.max(1) as f64 * self.sample_rate as f64 * AUDIO_QUEUE_CAP_SECONDS)
            as usize;
        let mut queue = lock_or_recover(&self.shared.queue);
        if queue.len() < cap {
            let room = cap - queue.len();
            queue.extend(samples[..samples.len().min(room)].iter().copied());
        }
    }

    fn clear(&self) {
        {
            let mut queue = lock_or_recover(&self.shared.queue);
            queue.clear();
            if queue.capacity() > 16_384 {
                queue.shrink_to(4096);
            }
        }
        self.reset_frames_played();
    }

    fn set_volume(&self, volume: f64) {
        let value = if volume.is_finite() {
            volume.clamp(0.0, 1.0) as f32
        } else {
            1.0
        };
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
                    log::warn!("RustMediaPlayer cpal play failed: {err}");
                    false
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    log::warn!("RustMediaPlayer cpal play timed out");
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
                    log::warn!("RustMediaPlayer cpal pause timed out");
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
            let exited = if self.wedged {
                !matches!(
                    lock_or_recover(&self.done_rx).recv_timeout(Duration::from_millis(200)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                )
            } else {
                !matches!(
                    lock_or_recover(&self.done_rx).recv_timeout(AUDIO_INIT_TIMEOUT),
                    Err(mpsc::RecvTimeoutError::Timeout)
                )
            };
            if exited {
                let _ = handle.join();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Keyframe-aware cursor over a `RustMseEngine` `TrackBuffer`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct TrackCursor {
    active_group_id: Option<u64>,
    active_group_idx: usize,
    active_frame_idx: usize,
    last_dts_us: Option<i64>,
    min_start_pts: i64,
}

impl TrackCursor {
    pub(crate) fn seek_to(&mut self, target_us: i64) {
        self.active_group_id = None;
        self.active_group_idx = 0;
        self.active_frame_idx = 0;
        self.last_dts_us = None;
        self.min_start_pts = target_us.max(0);
    }

    pub(crate) fn next_frame(&mut self, track: &TrackBuffer, ended: bool) -> Option<CodedFrame> {
        let groups = track.groups();
        if groups.is_empty() {
            return None;
        }
        if let Some(gid) = self.active_group_id {
            let found_idx = if groups
                .get(self.active_group_idx)
                .is_some_and(|g| g.id() == gid)
            {
                Some(self.active_group_idx)
            } else {
                groups.iter().position(|g| g.id() == gid)
            };
            if let Some(idx) = found_idx {
                self.active_group_idx = idx;
                let group = &groups[idx];
                if self.active_frame_idx < group.frames().len() {
                    let frame = group.frames()[self.active_frame_idx].clone();
                    self.active_frame_idx += 1;
                    self.last_dts_us = Some(frame.dts_us);
                    return Some(frame);
                }
                if let Some(next_group) = groups.get(idx + 1) {
                    let continuous = ended
                        || next_group.start_pts_us()
                            <= group
                                .end_pts_us()
                                .saturating_add(DEFAULT_CONTINUOUS_GAP_TOLERANCE_US);
                    if continuous {
                        let frame = next_group.frames()[0].clone();
                        self.active_group_id = Some(next_group.id());
                        self.active_group_idx = idx + 1;
                        self.active_frame_idx = 1;
                        self.last_dts_us = Some(frame.dts_us);
                        return Some(frame);
                    }
                }
                return None;
            }
            // Active group was replaced (ABR switch) or evicted; resume only
            // from a surviving keyframe strictly after our last DTS so tail
            // eviction never rewinds back to t=0.
            let resume_idx = match self.last_dts_us {
                Some(dts) => groups.iter().position(|g| g.start_dts_us() > dts),
                None => track
                    .group_containing(self.min_start_pts)
                    .and_then(|target| groups.iter().position(|g| g.id() == target.id())),
            }?;
            let group = &groups[resume_idx];
            let frame = group.frames()[0].clone();
            self.active_group_id = Some(group.id());
            self.active_group_idx = resume_idx;
            self.active_frame_idx = 1;
            self.last_dts_us = Some(frame.dts_us);
            return Some(frame);
        }

        let start_idx = if let Some(containing) = track.group_containing(self.min_start_pts) {
            let hint = groups.partition_point(|g| g.start_pts_us() < containing.start_pts_us());
            groups[hint..]
                .iter()
                .position(|g| g.id() == containing.id())
                .map(|off| hint + off)?
        } else {
            let idx = groups.partition_point(|g| g.start_pts_us() < self.min_start_pts);
            if idx >= groups.len() {
                return None;
            }
            idx
        };
        let group = &groups[start_idx];
        let frame = group.frames()[0].clone();
        self.active_group_id = Some(group.id());
        self.active_group_idx = start_idx;
        self.active_frame_idx = 1;
        self.last_dts_us = Some(frame.dts_us);
        Some(frame)
    }
}

// ---------------------------------------------------------------------------
// MSE stream demuxer state + control commands
// ---------------------------------------------------------------------------

enum MseCmd {
    AddStream { id: u64, mime: String },
    PushData { id: u64, data: Vec<u8> },
    RemoveStream { id: u64 },
    EndOfStream,
}

enum MseStreamDemuxer {
    Pending(Vec<u8>),
    Fmp4(Fmp4Demuxer),
    Webm(WebmDemuxer),
}

struct MseDemuxStream {
    mime: String,
    demuxer: MseStreamDemuxer,
    video_track_id: Option<u64>,
    audio_track_id: Option<u64>,
    video_config: Option<VideoStreamConfig>,
    audio_config: Option<AudioStreamConfig>,
    video_active: bool,
    audio_active: bool,
    last_video_config_err: Option<String>,
    last_audio_config_err: Option<String>,
}

impl MseDemuxStream {
    fn new(mime: String) -> Self {
        let demuxer = match sniff_container_from_mime(&mime) {
            MseContainerFormat::FragmentedMp4 => MseStreamDemuxer::Fmp4(Fmp4Demuxer::new()),
            MseContainerFormat::WebM => MseStreamDemuxer::Webm(WebmDemuxer::new()),
            MseContainerFormat::Unknown => MseStreamDemuxer::Pending(Vec::new()),
        };
        Self {
            mime,
            demuxer,
            video_track_id: None,
            audio_track_id: None,
            video_config: None,
            audio_config: None,
            video_active: false,
            audio_active: false,
            last_video_config_err: None,
            last_audio_config_err: None,
        }
    }
}

fn demux_sample_to_coded_frame(sample: DemuxSample, force_keyframe: bool) -> CodedFrame {
    let duration_us = i64::try_from(sample.duration_us).unwrap_or(i64::MAX).max(0);
    CodedFrame {
        track_id: u32::try_from(sample.track_id).unwrap_or(0),
        pts_us: sample.pts_us,
        dts_us: sample.dts_us,
        duration_us,
        is_keyframe: force_keyframe || sample.is_keyframe,
        data: sample.data.into(),
    }
}

/// Replace missing (`<= 0`) coded-frame durations (common in WebM
/// `SimpleBlock`s) using the delta to the next sample in the batch, falling
/// back to the track's nominal `DefaultDuration` and finally a sensible
/// per-kind default so GOPs and buffered ranges stay contiguous.
pub(crate) fn infer_missing_frame_durations(
    frames: &mut [CodedFrame],
    nominal_duration_us: Option<i64>,
    is_audio: bool,
) {
    if frames.is_empty() {
        return;
    }
    let nominal = nominal_duration_us.filter(|&d| d > 0);
    let default_us = if is_audio {
        DEFAULT_AUDIO_FRAME_DURATION_US
    } else {
        DEFAULT_VIDEO_FRAME_DURATION_US
    };
    let mut last_known = nominal.or_else(|| {
        frames
            .iter()
            .find_map(|f| (f.duration_us > 0).then_some(f.duration_us))
    });
    let len = frames.len();
    for i in 0..len {
        if frames[i].duration_us > 0 {
            last_known = Some(frames[i].duration_us);
            continue;
        }
        let next_delta = if i + 1 < len {
            let primary = if is_audio {
                frames[i + 1].pts_us.saturating_sub(frames[i].pts_us)
            } else {
                frames[i + 1].dts_us.saturating_sub(frames[i].dts_us)
            };
            let candidate = if primary > 0 {
                primary
            } else if is_audio {
                frames[i + 1].dts_us.saturating_sub(frames[i].dts_us)
            } else {
                frames[i + 1].pts_us.saturating_sub(frames[i].pts_us)
            };
            (candidate > 0 && candidate <= 1_000_000).then_some(candidate)
        } else {
            None
        };
        let inferred = next_delta.or(last_known).or(nominal).unwrap_or(default_us);
        frames[i].duration_us = inferred.max(1);
        last_known = Some(frames[i].duration_us);
    }
}

fn fmp4_video_config(track: &Fmp4Track) -> Result<VideoStreamConfig, String> {
    let (width, height) = (track.width, track.height);
    match &track.codec_config {
        TrackCodecConfig::Avc { avcc, .. } => Ok(VideoStreamConfig::H264 {
            avcc: avcc.clone(),
            width,
            height,
        }),
        TrackCodecConfig::Hevc(hvcc) => Ok(VideoStreamConfig::Hevc {
            hvcc: hvcc.clone(),
            width,
            height,
        }),
        TrackCodecConfig::Vp9(vpcc) => Ok(VideoStreamConfig::Vp9 {
            vpcc: vpcc.clone(),
            width,
            height,
        }),
        TrackCodecConfig::Av1(av1c) => Ok(VideoStreamConfig::Av1 {
            av1c: av1c.clone(),
            width,
            height,
        }),
        _ => Err(format!("unsupported fMP4 video codec {}", track.codec)),
    }
}

fn fmp4_audio_config(track: &Fmp4Track) -> Result<AudioStreamConfig, String> {
    match &track.codec_config {
        TrackCodecConfig::Aac {
            decoder_specific_config,
            sample_rate,
            channels,
        } => Ok(AudioStreamConfig::Aac {
            asc: decoder_specific_config.clone(),
            sample_rate: if *sample_rate > 0 {
                *sample_rate
            } else {
                track.sample_rate
            },
            channels: if *channels > 0 {
                *channels
            } else {
                track.channels
            },
        }),
        TrackCodecConfig::Opus(dops) => Ok(AudioStreamConfig::Opus {
            extra_data: dops.clone(),
            sample_rate: if track.sample_rate > 0 {
                track.sample_rate
            } else {
                48_000
            },
            channels: track.channels.max(1),
        }),
        TrackCodecConfig::Vorbis(extra) => Ok(AudioStreamConfig::Vorbis {
            codec_private: extra.clone(),
            sample_rate: track.sample_rate,
            channels: track.channels.max(1),
        }),
        _ => match &track.codec_fourcc {
            b".mp3" => Ok(AudioStreamConfig::Mp3 {
                sample_rate: track.sample_rate,
                channels: track.channels.max(1),
            }),
            _ => Err(format!("unsupported fMP4 audio codec {}", track.codec)),
        },
    }
}

fn webm_video_config(track: &WebmTrack) -> Result<VideoStreamConfig, String> {
    let (width, height) = track
        .video
        .as_ref()
        .map(|v| (v.pixel_width, v.pixel_height))
        .unwrap_or((0, 0));
    match track.codec {
        WebmCodec::Vp9 => Ok(VideoStreamConfig::Vp9 {
            vpcc: track.codec_private.clone(),
            width,
            height,
        }),
        WebmCodec::Av1 => Ok(VideoStreamConfig::Av1 {
            av1c: track.codec_private.clone(),
            width,
            height,
        }),
        WebmCodec::H264 => Ok(VideoStreamConfig::H264 {
            avcc: track.codec_private.clone(),
            width,
            height,
        }),
        WebmCodec::Hevc => Ok(VideoStreamConfig::Hevc {
            hvcc: track.codec_private.clone(),
            width,
            height,
        }),
        other => Err(format!(
            "unsupported WebM video codec {other:?} ({})",
            track.codec_id
        )),
    }
}

fn webm_audio_config(track: &WebmTrack) -> Result<AudioStreamConfig, String> {
    let (sample_rate, channels) = track
        .audio
        .as_ref()
        .map(|a| {
            let hz = a.output_sampling_frequency.unwrap_or(a.sampling_frequency);
            let sr = if hz.is_finite() && hz > 0.0 {
                hz.round().min(f64::from(u32::MAX)) as u32
            } else {
                48_000
            };
            (sr, a.channels.clamp(1, u32::from(u16::MAX)) as u16)
        })
        .unwrap_or((48_000, 2));
    match track.codec {
        WebmCodec::Vorbis => Ok(AudioStreamConfig::Vorbis {
            codec_private: track.codec_private.clone(),
            sample_rate,
            channels,
        }),
        WebmCodec::Aac => Ok(AudioStreamConfig::Aac {
            asc: track.codec_private.clone(),
            sample_rate,
            channels,
        }),
        WebmCodec::Opus => Ok(AudioStreamConfig::Opus {
            extra_data: track.codec_private.clone(),
            sample_rate: 48_000,
            channels,
        }),
        _ => match track.codec_id.as_str() {
            "A_FLAC" => Ok(AudioStreamConfig::Flac {
                extra_data: track.codec_private.clone(),
                sample_rate,
                channels,
            }),
            "A_MPEG/L3" => Ok(AudioStreamConfig::Mp3 {
                sample_rate,
                channels,
            }),
            "A_ALAC" => Ok(AudioStreamConfig::Alac {
                extra_data: track.codec_private.clone(),
                sample_rate,
                channels,
            }),
            other => Err(format!("unsupported WebM audio codec {other}")),
        },
    }
}

// ---------------------------------------------------------------------------
// Control state shared between `RustMediaPlayer` and its worker thread
// ---------------------------------------------------------------------------

struct SharedInner {
    paused: bool,
    can_resume: bool,
    muted: bool,
    volume: f64,
    playback_rate: f64,
    input_size: Option<u64>,
    seekable: bool,
    duration: Option<Duration>,
    buffered_end_secs: f64,
    buffered_ranges: Vec<Range<f64>>,
    pending_data: VecDeque<Vec<u8>>,
    pending_data_bytes: usize,
    backpressured_data: bool,
    pending_mse_cmds: VecDeque<MseCmd>,
    pending_mse_bytes: usize,
    backpressured_mse_streams: FxHashSet<u64>,
    mse_stream_ids: FxHashSet<u64>,
    audio_enabled: bool,
    video_enabled: bool,
    live_audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    live_video_ring: Option<Arc<Mutex<VideoFrameRing>>>,
    live_only_stream_locked: bool,
    eos: bool,
    seek_request: Option<f64>,
    pending_seek: Option<f64>,
    stopped: bool,
}

struct Shared {
    inner: Mutex<SharedInner>,
    cond: Condvar,
    live_worker_bytes: AtomicUsize,
}

impl Shared {
    fn new(stream_type: StreamType) -> Self {
        Self {
            inner: Mutex::new(SharedInner {
                paused: true,
                can_resume: false,
                muted: false,
                volume: 1.0,
                playback_rate: 1.0,
                input_size: None,
                seekable: stream_type != StreamType::Stream,
                duration: None,
                buffered_end_secs: 0.0,
                buffered_ranges: Vec::new(),
                pending_data: VecDeque::new(),
                pending_data_bytes: 0,
                backpressured_data: false,
                pending_mse_cmds: VecDeque::new(),
                pending_mse_bytes: 0,
                backpressured_mse_streams: FxHashSet::default(),
                mse_stream_ids: FxHashSet::default(),
                audio_enabled: true,
                video_enabled: true,
                live_audio_ring: None,
                live_video_ring: None,
                live_only_stream_locked: false,
                eos: false,
                seek_request: None,
                pending_seek: None,
                stopped: false,
            }),
            cond: Condvar::new(),
            live_worker_bytes: AtomicUsize::new(0),
        }
    }

    fn wait_timeout(&self, timeout: Duration) {
        let guard = lock_or_recover(&self.inner);
        if guard.stopped
            || !guard.pending_data.is_empty()
            || !guard.pending_mse_cmds.is_empty()
            || guard.seek_request.is_some()
        {
            return;
        }
        let (_guard, _) = self
            .cond
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }

    /// Block indefinitely on `self.cond` while idle (paused with no preroll, or
    /// finished at EOS) until state/data/seek/stop changes, burning 0% CPU.
    fn wait_while_idle(
        &self,
        expected_paused: bool,
        expected_eos: bool,
        expected_rate: f64,
        expected_audio_enabled: bool,
        expected_video_enabled: bool,
    ) {
        let mut guard = lock_or_recover(&self.inner);
        while !guard.stopped
            && guard.paused == expected_paused
            && guard.eos == expected_eos
            && (guard.playback_rate - expected_rate).abs() <= 1e-9
            && guard.audio_enabled == expected_audio_enabled
            && guard.video_enabled == expected_video_enabled
            && guard.pending_data.is_empty()
            && guard.pending_mse_cmds.is_empty()
            && guard.seek_request.is_none()
        {
            guard = self
                .cond
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn pending_heap_bytes(&self) -> usize {
        let c = lock_or_recover(&self.inner);
        let mse_cmd_bytes: usize = c
            .pending_mse_cmds
            .iter()
            .map(|cmd| match cmd {
                MseCmd::AddStream { mime, .. } => mime.capacity(),
                MseCmd::PushData { data, .. } => data.capacity(),
                MseCmd::RemoveStream { .. } | MseCmd::EndOfStream => 0,
            })
            .sum();
        let data_bytes: usize = c.pending_data.iter().map(Vec::capacity).sum();
        data_bytes
            .saturating_add(mse_cmd_bytes)
            .saturating_add(
                c.pending_data
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Vec<u8>>()),
            )
            .saturating_add(
                c.pending_mse_cmds
                    .capacity()
                    .saturating_mul(std::mem::size_of::<MseCmd>()),
            )
            .saturating_add(
                c.buffered_ranges
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Range<f64>>()),
            )
    }
}

// ---------------------------------------------------------------------------
// Decode / presentation worker engine
// ---------------------------------------------------------------------------

struct ProgressiveTrack {
    index: usize,
    timescale: u64,
}

struct VideoState {
    config: VideoStreamConfig,
    decoder: RustVideoDecoder,
    media_time_us: i64,
    eos: bool,
    flushed: bool,
    queue: Vec<DecodedFrame>,
    last_dts_us: i64,
    drop_before_us: i64,
}

struct AudioState {
    config: Option<AudioStreamConfig>,
    params: AudioCodecParameters,
    decoder: Box<dyn SymphoniaAudioDecoderTrait>,
    gapless: bool,
    media_time_us: i64,
    sample_rate: u32,
    channels: usize,
    eos: bool,
    resampler: Option<AudioResampler>,
    drop_before_us: i64,
    decoded_end_us: i64,
    decode_planes: Vec<Vec<f32>>,
    resample_planes: Vec<Vec<f32>>,
    interleaved_scratch: Vec<f32>,
}

enum DemuxBackend {
    ProgressiveMp4 {
        demuxer: Mp4Demuxer,
        video_track: Option<ProgressiveTrack>,
        audio_track: Option<ProgressiveTrack>,
        cap_exceeded: bool,
    },
    Webm {
        demuxer: WebmDemuxer,
        mse: RustMseEngine,
        video_track_number: Option<u64>,
        audio_track_number: Option<u64>,
        video_cursor: TrackCursor,
        audio_cursor: TrackCursor,
    },
    Fmp4 {
        demuxer: Fmp4Demuxer,
        mse: RustMseEngine,
        video_track_id: Option<u32>,
        audio_track_id: Option<u32>,
        video_cursor: TrackCursor,
        audio_cursor: TrackCursor,
        flushed: bool,
    },
    SymphoniaAudio {
        format: Box<dyn FormatReader>,
        track_id: u32,
        time_base: Option<TimeBase>,
        source_bytes: usize,
    },
    Mse {
        streams: FxHashMap<u64, MseDemuxStream>,
        mse: RustMseEngine,
        video_cursor: TrackCursor,
        audio_cursor: TrackCursor,
        metadata_emitted: bool,
        video_codec_label: Option<String>,
        audio_codec_label: Option<String>,
    },
    LiveStream {
        metadata_emitted: bool,
        resampler: Option<AudioResampler>,
    },
}

enum VideoSamplePayload {
    Scratch,
    Shared(Arc<[u8]>),
}

enum PullVideoSample {
    Sample {
        payload: VideoSamplePayload,
        raw_pts_us: i64,
        dts_us: i64,
        is_keyframe: bool,
    },
    WaitingForData,
    End,
}

enum AudioPacketPayload {
    Scratch,
    Shared(Arc<[u8]>),
    Owned(Packet),
}

enum PullAudioSample {
    Sample {
        payload: AudioPacketPayload,
        pts_us: i64,
        dur_us: i64,
    },
    WaitingForData,
    End,
}

struct WorkerInit {
    backend: DemuxBackend,
    initial_metadata: Option<Metadata>,
    video: Option<VideoState>,
    audio: Option<AudioState>,
    audio_out: Option<AudioOutput>,
    renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    shared: Arc<Shared>,
}

struct RustEngine {
    backend: DemuxBackend,
    video: Option<VideoState>,
    audio: Option<AudioState>,
    audio_out: Option<AudioOutput>,
    renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    shared: Arc<Shared>,
    rate: f64,
    base_pos_us: i64,
    wall_epoch: Instant,
    tail_anchor: Option<(i64, Instant)>,
    needs_preroll: bool,
    pending_seek_event: Option<f64>,
    playing: bool,
    audio_suppressed_for_rate: bool,
    last_position_emit: Instant,
    eos_emitted: bool,
    audio_enabled: bool,
    video_enabled: bool,
    buffered_dirty: bool,
    last_eos_seen: bool,
    pending_data_scratch: VecDeque<Vec<u8>>,
    pending_mse_scratch: VecDeque<MseCmd>,
    video_sample_scratch: Vec<u8>,
    audio_sample_scratch: Vec<u8>,
    live_samples_scratch: Vec<f32>,
    live_planes_scratch: Vec<Vec<f32>>,
    live_resample_scratch: Vec<Vec<f32>>,
    live_interleaved_scratch: Vec<f32>,
}

impl RustEngine {
    fn emit(&self, event: PlayerEvent) {
        let _ = lock_or_recover(&self.observer).send(event);
    }

    fn can_play_audio_at(&self, rate: f64) -> bool {
        if self.audio_renderer.is_some() {
            return self.audio.is_some() && rate_supports_audio(rate);
        }
        match (&self.audio, &self.audio_out) {
            (Some(audio), Some(out)) => {
                audio_params_support_rate(audio.channels, audio.sample_rate, out.sample_rate, rate)
            },
            _ => false,
        }
    }

    fn audio_active_for_current_rate(&self) -> bool {
        self.audio_enabled && !self.audio_suppressed_for_rate && self.can_play_audio_at(self.rate)
    }

    fn ensure_audio_out(&mut self, preferred_rate: u32) {
        if self.audio_renderer.is_some() || self.audio_out.is_some() {
            return;
        }
        match AudioOutput::new(preferred_rate) {
            Ok(output) => {
                let (volume, muted) = {
                    let c = lock_or_recover(&self.shared.inner);
                    (c.volume, c.muted)
                };
                output.set_volume(volume);
                output.set_muted(muted);
                self.audio_out = Some(output);
                let should_play = self.playing
                    && ((matches!(self.backend, DemuxBackend::LiveStream { .. })
                        && self.audio_enabled)
                        || self.audio_active_for_current_rate());
                if should_play {
                    let started = match self.audio_out.as_mut() {
                        Some(out) => out.play(),
                        None => true,
                    };
                    if !started {
                        log::warn!(
                            "RustMediaPlayer: audio output failed to start; continuing without sound"
                        );
                        self.audio_out = None;
                    }
                }
            },
            Err(err) => {
                log::warn!(
                    "RustMediaPlayer: audio output unavailable ({err}); continuing without sound"
                );
            },
        }
    }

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
        if !self.playing {
            return self.base_pos_us;
        }
        let audio_eos = self.audio.as_ref().map(|audio| audio.eos);
        let audio_clock = if self.audio_renderer.is_none() && self.audio_active_for_current_rate() {
            match &self.audio_out {
                Some(audio_out) if audio_out.is_playing() => {
                    let played = audio_out.frames_played() as f64;
                    let audio_us = self.base_pos_us as f64
                        + played * 1_000_000.0 * self.rate / audio_out.sample_rate as f64;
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
        self.base_pos_us
            .saturating_add((elapsed_us * self.rate) as i64)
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

    fn rebase(&mut self, pos_us: i64) {
        self.base_pos_us = pos_us;
        self.wall_epoch = Instant::now();
        self.tail_anchor = None;
        if let Some(out) = &self.audio_out {
            out.reset_frames_played();
        }
    }

    fn refresh_live_worker_bytes(&self) {
        let backend_bytes = match &self.backend {
            DemuxBackend::ProgressiveMp4 { demuxer, .. } => demuxer.heap_size_bytes(),
            DemuxBackend::Webm { demuxer, mse, .. } => demuxer
                .heap_size_bytes()
                .saturating_add(mse.total_buffered_bytes()),
            DemuxBackend::Fmp4 { demuxer, mse, .. } => demuxer
                .heap_size_bytes()
                .saturating_add(mse.total_buffered_bytes()),
            DemuxBackend::SymphoniaAudio { source_bytes, .. } => *source_bytes,
            DemuxBackend::Mse { streams, mse, .. } => {
                let demux_bytes: usize = streams
                    .values()
                    .map(|s| match &s.demuxer {
                        MseStreamDemuxer::Pending(buf) => buf.capacity(),
                        MseStreamDemuxer::Fmp4(d) => d.heap_size_bytes(),
                        MseStreamDemuxer::Webm(d) => d.heap_size_bytes(),
                    })
                    .sum();
                demux_bytes.saturating_add(mse.total_buffered_bytes())
            },
            DemuxBackend::LiveStream { .. } => 0,
        };
        let video_bytes = self.video.as_ref().map_or(0, |v| {
            v.queue
                .iter()
                .map(|f| f.data.capacity())
                .sum::<usize>()
                .saturating_add(
                    v.queue
                        .capacity()
                        .saturating_mul(std::mem::size_of::<DecodedFrame>()),
                )
        });
        let audio_out_bytes = self
            .audio_out
            .as_ref()
            .map_or(0, AudioOutput::heap_size_bytes);
        let scratch_bytes = self
            .video_sample_scratch
            .capacity()
            .saturating_add(self.audio_sample_scratch.capacity());
        let total = backend_bytes
            .saturating_add(video_bytes)
            .saturating_add(audio_out_bytes)
            .saturating_add(scratch_bytes);
        self.shared
            .live_worker_bytes
            .store(total, Ordering::Relaxed);
    }

    fn push_chunks_into_backend(&mut self, eos: bool) {
        let pos_us = self.position_us().max(0);
        let mut progressive_cap_error: Option<String> = None;
        match &mut self.backend {
            DemuxBackend::ProgressiveMp4 {
                demuxer,
                cap_exceeded,
                ..
            } => {
                while let Some(chunk) = self.pending_data_scratch.pop_front() {
                    if *cap_exceeded {
                        continue;
                    }
                    if demuxer.buffered_len().saturating_add(chunk.len()) as u64
                        > MAX_PROGRESSIVE_BUFFER_BYTES
                    {
                        *cap_exceeded = true;
                        demuxer.shrink_buffer_to_fit();
                        progressive_cap_error = Some(format!(
                            "progressive MP4 stream exceeds {} MiB pure-Rust buffer cap",
                            MAX_PROGRESSIVE_BUFFER_BYTES / (1024 * 1024)
                        ));
                        continue;
                    }
                    demuxer.push(&chunk);
                }
                if eos {
                    demuxer.shrink_buffer_to_fit();
                }
            },
            DemuxBackend::Webm {
                demuxer,
                mse,
                video_track_number,
                audio_track_number,
                ..
            } => {
                mse.set_current_time_us(pos_us);
                while let Some(chunk) = self.pending_data_scratch.pop_front() {
                    if let Err(err) = demuxer.push(&chunk) {
                        log::warn!("RustMediaPlayer: WebM demux push error: {err}");
                        demuxer.reset_for_seek();
                        self.pending_data_scratch.clear();
                        break;
                    }
                    drain_webm_samples(demuxer, mse, *video_track_number, *audio_track_number);
                }
                if eos {
                    mse.end_of_stream();
                }
            },
            DemuxBackend::Fmp4 {
                demuxer,
                mse,
                video_track_id,
                audio_track_id,
                flushed,
                ..
            } => {
                mse.set_current_time_us(pos_us);
                while let Some(chunk) = self.pending_data_scratch.pop_front() {
                    if let Err(err) = demuxer.push(&chunk) {
                        log::warn!("RustMediaPlayer: fMP4 demux push error: {err}");
                        demuxer.reset_parser_state();
                        self.pending_data_scratch.clear();
                        break;
                    }
                    drain_fmp4_samples(demuxer, mse, *video_track_id, *audio_track_id);
                }
                if eos && !*flushed {
                    *flushed = true;
                    let _ = demuxer.flush_segment();
                    drain_fmp4_samples(demuxer, mse, *video_track_id, *audio_track_id);
                    mse.end_of_stream();
                }
            },
            DemuxBackend::SymphoniaAudio { .. }
            | DemuxBackend::Mse { .. }
            | DemuxBackend::LiveStream { .. } => {
                self.pending_data_scratch.clear();
            },
        }
        if let Some(err) = progressive_cap_error {
            log::warn!("RustMediaPlayer: {err}");
            self.emit(PlayerEvent::Error(err));
        }
    }

    fn process_mse_commands(&mut self) {
        if self.pending_mse_scratch.is_empty() || !matches!(self.backend, DemuxBackend::Mse { .. })
        {
            self.pending_mse_scratch.clear();
            return;
        }
        let pos_us = self.position_us().max(0);
        if let DemuxBackend::Mse { mse, .. } = &mut self.backend {
            mse.set_current_time_us(pos_us);
        }

        let mut metadata_dirty = false;
        let mut error_to_emit: Option<String> = None;

        while let Some(cmd) = self.pending_mse_scratch.pop_front() {
            match cmd {
                MseCmd::AddStream { id, mime } => {
                    if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                        let _ = mse.add_stream(id, &mime);
                        // Keep active track flags synced to successfully
                        // initialized decoders rather than unverified MIME hints.
                        mse.set_video_active(self.video.is_some());
                        mse.set_audio_active(self.audio.is_some());
                        streams.insert(id, MseDemuxStream::new(mime));
                    }
                },
                MseCmd::RemoveStream { id } => {
                    let (clear_video, clear_audio) =
                        if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                            let removed = streams.remove(&id);
                            mse.remove_stream(id);
                            let clear_video = removed
                                .as_ref()
                                .is_some_and(|s| s.video_active || s.video_track_id.is_some())
                                && !streams.values().any(|s| s.video_active);
                            let clear_audio = removed
                                .as_ref()
                                .is_some_and(|s| s.audio_active || s.audio_track_id.is_some())
                                && !streams.values().any(|s| s.audio_active);
                            (clear_video, clear_audio)
                        } else {
                            (false, false)
                        };
                    if clear_video {
                        self.video = None;
                        if let DemuxBackend::Mse {
                            mse,
                            video_cursor,
                            video_codec_label,
                            ..
                        } = &mut self.backend
                        {
                            mse.video_track_mut().clear();
                            mse.set_video_active(false);
                            video_cursor.seek_to(pos_us);
                            *video_codec_label = None;
                        }
                    }
                    if clear_audio {
                        let current_pos = if self.playing {
                            self.position_us().max(0)
                        } else {
                            self.base_pos_us.max(0)
                        };
                        self.audio = None;
                        if let Some(out) = self.audio_out.as_mut() {
                            out.pause();
                            out.clear();
                        }
                        if let DemuxBackend::Mse {
                            mse,
                            audio_cursor,
                            audio_codec_label,
                            ..
                        } = &mut self.backend
                        {
                            mse.audio_track_mut().clear();
                            mse.set_audio_active(false);
                            audio_cursor.seek_to(current_pos);
                            *audio_codec_label = None;
                        }
                        self.rebase(current_pos);
                    }
                },
                MseCmd::EndOfStream => {
                    if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                        mse.set_current_time_us(pos_us);
                        for stream in streams.values_mut() {
                            if let MseStreamDemuxer::Fmp4(demuxer) = &mut stream.demuxer {
                                let _ = demuxer.flush_segment();
                                drain_fmp4_samples(
                                    demuxer,
                                    mse,
                                    stream
                                        .video_active
                                        .then_some(stream.video_track_id)
                                        .flatten()
                                        .map(|t| t as u32),
                                    stream
                                        .audio_active
                                        .then_some(stream.audio_track_id)
                                        .flatten()
                                        .map(|t| t as u32),
                                );
                            }
                        }
                        mse.end_of_stream();
                    }
                },
                MseCmd::PushData { id, data } => {
                    let mut candidate_video: Option<(u64, VideoStreamConfig, String)> = None;
                    let mut candidate_audio: Option<(u64, AudioStreamConfig, String)> = None;

                    if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                        let Some(stream) = streams.get_mut(&id) else {
                            continue;
                        };
                        if let MseStreamDemuxer::Pending(buf) = &mut stream.demuxer {
                            // Fast-sniff directly on `data` when `buf` is empty
                            // so large valid first segments never need a copy or
                            // hit the 64 KiB Pending sniff cap.
                            let direct_detected = if buf.is_empty() {
                                match sniff_container_format(&data) {
                                    MseContainerFormat::Unknown => {
                                        sniff_container_from_mime(&stream.mime)
                                    },
                                    fmt => fmt,
                                }
                            } else {
                                MseContainerFormat::Unknown
                            };
                            match direct_detected {
                                MseContainerFormat::FragmentedMp4 => {
                                    let mut demuxer = Fmp4Demuxer::new();
                                    if let Err(err) = demuxer.push(&data) {
                                        demuxer.reset_parser_state();
                                        error_to_emit =
                                            Some(format!("MSE fMP4 demux error: {err}"));
                                    }
                                    stream.demuxer = MseStreamDemuxer::Fmp4(demuxer);
                                },
                                MseContainerFormat::WebM => {
                                    let mut demuxer = WebmDemuxer::new();
                                    if let Err(err) = demuxer.push(&data) {
                                        demuxer.reset_for_seek();
                                        error_to_emit =
                                            Some(format!("MSE WebM demux error: {err}"));
                                    }
                                    stream.demuxer = MseStreamDemuxer::Webm(demuxer);
                                },
                                MseContainerFormat::Unknown => {
                                    if buf.len().saturating_add(data.len())
                                        > MAX_MSE_PENDING_SNIFF_BYTES
                                    {
                                        *buf = Vec::new();
                                        error_to_emit = Some(format!(
                                            "MSE stream container format unrecognized within {} KiB cap",
                                            MAX_MSE_PENDING_SNIFF_BYTES / 1024
                                        ));
                                        continue;
                                    }
                                    buf.extend_from_slice(&data);
                                    let detected = match sniff_container_format(buf) {
                                        MseContainerFormat::Unknown => {
                                            sniff_container_from_mime(&stream.mime)
                                        },
                                        fmt => fmt,
                                    };
                                    match detected {
                                        MseContainerFormat::FragmentedMp4 => {
                                            let pending = std::mem::take(buf);
                                            let mut demuxer = Fmp4Demuxer::new();
                                            if let Err(err) = demuxer.push(&pending) {
                                                demuxer.reset_parser_state();
                                                error_to_emit =
                                                    Some(format!("MSE fMP4 demux error: {err}"));
                                            }
                                            stream.demuxer = MseStreamDemuxer::Fmp4(demuxer);
                                        },
                                        MseContainerFormat::WebM => {
                                            let pending = std::mem::take(buf);
                                            let mut demuxer = WebmDemuxer::new();
                                            if let Err(err) = demuxer.push(&pending) {
                                                demuxer.reset_for_seek();
                                                error_to_emit =
                                                    Some(format!("MSE WebM demux error: {err}"));
                                            }
                                            stream.demuxer = MseStreamDemuxer::Webm(demuxer);
                                        },
                                        MseContainerFormat::Unknown => {
                                            continue;
                                        },
                                    }
                                },
                            }
                        } else {
                            match &mut stream.demuxer {
                                MseStreamDemuxer::Fmp4(demuxer) => {
                                    if let Err(err) = demuxer.push(&data) {
                                        demuxer.reset_parser_state();
                                        error_to_emit =
                                            Some(format!("MSE fMP4 demux error: {err}"));
                                    }
                                },
                                MseStreamDemuxer::Webm(demuxer) => {
                                    if let Err(err) = demuxer.push(&data) {
                                        demuxer.reset_for_seek();
                                        error_to_emit =
                                            Some(format!("MSE WebM demux error: {err}"));
                                    }
                                },
                                MseStreamDemuxer::Pending(_) => {},
                            }
                        }

                        // Inspect init-segment / track metadata on every push so
                        // initial wiring and ABR init-segment switches both
                        // configure/reconfigure decoders cleanly.
                        match &stream.demuxer {
                            MseStreamDemuxer::Fmp4(demuxer) => {
                                if let Some(init) = demuxer.init_segment() {
                                    if let Some(dur) = init.duration {
                                        mse.set_duration_us(Some(
                                            i64::try_from(dur.as_micros()).unwrap_or(i64::MAX),
                                        ));
                                    }
                                    if let Some(track) =
                                        init.tracks.iter().find(|t| t.kind == TrackKind::Video)
                                    {
                                        let tid = u64::from(track.track_id);
                                        match fmp4_video_config(track) {
                                            Ok(cfg) => {
                                                stream.last_video_config_err = None;
                                                let changed = stream.video_config.as_ref()
                                                    != Some(&cfg)
                                                    || (stream.video_active
                                                        && self
                                                            .video
                                                            .as_ref()
                                                            .is_none_or(|v| v.config != cfg));
                                                if changed {
                                                    candidate_video =
                                                        Some((tid, cfg, track.codec.clone()));
                                                } else if stream.video_active {
                                                    stream.video_track_id = Some(tid);
                                                }
                                            },
                                            Err(err) => {
                                                stream.video_active = false;
                                                stream.video_track_id = None;
                                                if stream.last_video_config_err.as_deref()
                                                    != Some(err.as_str())
                                                {
                                                    stream.last_video_config_err =
                                                        Some(err.clone());
                                                    error_to_emit = Some(err);
                                                }
                                            },
                                        }
                                    }
                                    if let Some(track) =
                                        init.tracks.iter().find(|t| t.kind == TrackKind::Audio)
                                    {
                                        let tid = u64::from(track.track_id);
                                        match fmp4_audio_config(track) {
                                            Ok(cfg) => {
                                                stream.last_audio_config_err = None;
                                                let changed = stream.audio_config.as_ref()
                                                    != Some(&cfg)
                                                    || (stream.audio_active
                                                        && self.audio.as_ref().is_none_or(|a| {
                                                            a.config.as_ref() != Some(&cfg)
                                                        }));
                                                if changed {
                                                    candidate_audio =
                                                        Some((tid, cfg, track.codec.clone()));
                                                } else if stream.audio_active {
                                                    stream.audio_track_id = Some(tid);
                                                }
                                            },
                                            Err(err) => {
                                                stream.audio_active = false;
                                                stream.audio_track_id = None;
                                                if stream.last_audio_config_err.as_deref()
                                                    != Some(err.as_str())
                                                {
                                                    stream.last_audio_config_err =
                                                        Some(err.clone());
                                                    error_to_emit = Some(err);
                                                }
                                            },
                                        }
                                    }
                                }
                            },
                            MseStreamDemuxer::Webm(demuxer) => {
                                if let Some(tracks) = demuxer.tracks() {
                                    if let Some(dur) = tracks.info.duration {
                                        mse.set_duration_us(Some(
                                            i64::try_from(dur.as_micros()).unwrap_or(i64::MAX),
                                        ));
                                    }
                                    if let Some(track) =
                                        tracks.iter().find(|t| t.kind == TrackKind::Video)
                                    {
                                        let tid = track.track_number;
                                        match webm_video_config(track) {
                                            Ok(cfg) => {
                                                stream.last_video_config_err = None;
                                                let changed = stream.video_config.as_ref()
                                                    != Some(&cfg)
                                                    || (stream.video_active
                                                        && self
                                                            .video
                                                            .as_ref()
                                                            .is_none_or(|v| v.config != cfg));
                                                if changed {
                                                    candidate_video =
                                                        Some((tid, cfg, track.codec_id.clone()));
                                                } else if stream.video_active {
                                                    stream.video_track_id = Some(tid);
                                                }
                                            },
                                            Err(err) => {
                                                stream.video_active = false;
                                                stream.video_track_id = None;
                                                if stream.last_video_config_err.as_deref()
                                                    != Some(err.as_str())
                                                {
                                                    stream.last_video_config_err =
                                                        Some(err.clone());
                                                    error_to_emit = Some(err);
                                                }
                                            },
                                        }
                                    }
                                    if let Some(track) =
                                        tracks.iter().find(|t| t.kind == TrackKind::Audio)
                                    {
                                        let tid = track.track_number;
                                        match webm_audio_config(track) {
                                            Ok(cfg) => {
                                                stream.last_audio_config_err = None;
                                                let changed = stream.audio_config.as_ref()
                                                    != Some(&cfg)
                                                    || (stream.audio_active
                                                        && self.audio.as_ref().is_none_or(|a| {
                                                            a.config.as_ref() != Some(&cfg)
                                                        }));
                                                if changed {
                                                    candidate_audio =
                                                        Some((tid, cfg, track.codec_id.clone()));
                                                } else if stream.audio_active {
                                                    stream.audio_track_id = Some(tid);
                                                }
                                            },
                                            Err(err) => {
                                                stream.audio_active = false;
                                                stream.audio_track_id = None;
                                                if stream.last_audio_config_err.as_deref()
                                                    != Some(err.as_str())
                                                {
                                                    stream.last_audio_config_err =
                                                        Some(err.clone());
                                                    error_to_emit = Some(err);
                                                }
                                            },
                                        }
                                    }
                                }
                            },
                            MseStreamDemuxer::Pending(_) => {},
                        }
                    }

                    // Build or rebuild decoders BEFORE draining frames into
                    // `mse` so active flags and buffered frames only exist for
                    // codecs whose decoder initialized successfully.
                    if let Some((track_id, video_cfg, label)) = candidate_video {
                        let already_matches =
                            self.video.as_ref().is_some_and(|v| v.config == video_cfg);
                        let init_result = if already_matches {
                            Ok(None)
                        } else {
                            RustVideoDecoder::new(&video_cfg).map(Some)
                        };
                        match init_result {
                            Ok(maybe_decoder) => {
                                if let Some(decoder) = maybe_decoder {
                                    let (mut queue, last_dts_us, drop_before_us) =
                                        if let Some(mut old) = self.video.take() {
                                            let media_time_us = old.media_time_us;
                                            let drop_before = old.drop_before_us;
                                            if let Ok(frames) = old.decoder.flush() {
                                                for mut frame in frames {
                                                    frame.pts_us =
                                                        edit_time_us(frame.pts_us, media_time_us);
                                                    insert_video_frame(
                                                        &mut old.queue,
                                                        drop_before,
                                                        frame,
                                                    );
                                                }
                                            }
                                            (old.queue, old.last_dts_us, old.drop_before_us)
                                        } else {
                                            (Vec::new(), -1, 0)
                                        };
                                    queue.truncate(VIDEO_QUEUE_MAX_FRAMES);
                                    self.video = Some(VideoState {
                                        config: video_cfg.clone(),
                                        decoder,
                                        media_time_us: 0,
                                        eos: false,
                                        flushed: false,
                                        queue,
                                        last_dts_us,
                                        drop_before_us,
                                    });
                                    if !self.playing {
                                        self.needs_preroll = true;
                                    }
                                    metadata_dirty = true;
                                }
                                if let DemuxBackend::Mse {
                                    streams,
                                    mse,
                                    video_codec_label,
                                    ..
                                } = &mut self.backend
                                {
                                    if let Some(stream) = streams.get_mut(&id) {
                                        stream.video_track_id = Some(track_id);
                                        stream.video_config = Some(video_cfg);
                                        stream.video_active = true;
                                    }
                                    mse.set_video_active(true);
                                    *video_codec_label = Some(label);
                                }
                            },
                            Err(err) => {
                                error_to_emit =
                                    Some(format!("MSE video decoder init failed: {err}"));
                                if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                                    if let Some(stream) = streams.get_mut(&id) {
                                        stream.video_track_id = None;
                                        stream.video_config = Some(video_cfg);
                                        stream.video_active = false;
                                    }
                                    mse.set_video_active(self.video.is_some());
                                }
                            },
                        }
                    }

                    if let Some((track_id, audio_cfg, label)) = candidate_audio {
                        let already_matches = self
                            .audio
                            .as_ref()
                            .is_some_and(|a| a.config.as_ref() == Some(&audio_cfg));
                        let params = audio_cfg.to_codec_parameters();
                        let init_result = if already_matches {
                            Ok(None)
                        } else {
                            make_packet_audio_decoder(&params, false).map(Some)
                        };
                        match init_result {
                            Ok(maybe_decoder) => {
                                let sr = audio_cfg.sample_rate().max(8_000);
                                let ch = usize::from(audio_cfg.channels().max(1));
                                if let Some(decoder) = maybe_decoder {
                                    let (drop_before_us, decoded_end_us) = self
                                        .audio
                                        .as_ref()
                                        .map_or((0, 0), |a| (a.drop_before_us, a.decoded_end_us));
                                    self.audio = Some(AudioState {
                                        config: Some(audio_cfg.clone()),
                                        params,
                                        decoder,
                                        gapless: false,
                                        media_time_us: 0,
                                        sample_rate: sr,
                                        channels: ch,
                                        eos: false,
                                        resampler: None,
                                        drop_before_us,
                                        decoded_end_us,
                                        decode_planes: Vec::with_capacity(ch),
                                        resample_planes: Vec::with_capacity(ch),
                                        interleaved_scratch: Vec::new(),
                                    });
                                    self.ensure_audio_out(sr);
                                    metadata_dirty = true;
                                }
                                if let DemuxBackend::Mse {
                                    streams,
                                    mse,
                                    audio_codec_label,
                                    ..
                                } = &mut self.backend
                                {
                                    if let Some(stream) = streams.get_mut(&id) {
                                        stream.audio_track_id = Some(track_id);
                                        stream.audio_config = Some(audio_cfg);
                                        stream.audio_active = true;
                                    }
                                    mse.set_audio_active(true);
                                    *audio_codec_label = Some(label);
                                }
                            },
                            Err(err) => {
                                error_to_emit =
                                    Some(format!("MSE audio decoder init failed: {err}"));
                                if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                                    if let Some(stream) = streams.get_mut(&id) {
                                        stream.audio_track_id = None;
                                        stream.audio_config = Some(audio_cfg);
                                        stream.audio_active = false;
                                    }
                                    mse.set_audio_active(self.audio.is_some());
                                }
                            },
                        }
                    }

                    // Drain ready demuxed samples into the shared `RustMseEngine`
                    // (only for tracks whose decoder initialized cleanly).
                    if let DemuxBackend::Mse { streams, mse, .. } = &mut self.backend {
                        mse.set_current_time_us(pos_us);
                        if let Some(stream) = streams.get_mut(&id) {
                            let video_id = stream
                                .video_active
                                .then_some(stream.video_track_id)
                                .flatten();
                            let audio_id = stream
                                .audio_active
                                .then_some(stream.audio_track_id)
                                .flatten();
                            match &mut stream.demuxer {
                                MseStreamDemuxer::Fmp4(demuxer) => drain_fmp4_samples(
                                    demuxer,
                                    mse,
                                    video_id.map(|t| t as u32),
                                    audio_id.map(|t| t as u32),
                                ),
                                MseStreamDemuxer::Webm(demuxer) => {
                                    drain_webm_samples(demuxer, mse, video_id, audio_id)
                                },
                                MseStreamDemuxer::Pending(_) => {},
                            }
                        }
                    }
                },
            }
        }

        if let Some(err) = error_to_emit {
            log::warn!("RustMediaPlayer: {err}");
            self.emit(PlayerEvent::Error(err));
        }

        // Emit MSE metadata whenever a video/audio stream initializes or
        // switches representation (so audio-first + video-second MSE or ABR
        // resolution switches update metadata), while emitting the initial
        // `StateChanged` only once.
        let metadata_to_emit = if let DemuxBackend::Mse {
            mse,
            metadata_emitted,
            video_codec_label,
            audio_codec_label,
            ..
        } = &mut self.backend
        {
            if metadata_dirty && (self.video.is_some() || self.audio.is_some()) {
                let first_emit = !*metadata_emitted;
                *metadata_emitted = true;
                let (width, height) = self
                    .video
                    .as_ref()
                    .map(|v| v.config.dimensions())
                    .unwrap_or((0, 0));
                let duration = mse
                    .duration_us()
                    .map(|us| Duration::from_micros(us.max(0) as u64));
                Some((
                    Metadata {
                        duration,
                        width,
                        height,
                        format: "MediaSource".to_owned(),
                        is_seekable: true,
                        video_tracks: video_codec_label.iter().cloned().collect(),
                        audio_tracks: audio_codec_label.iter().cloned().collect(),
                        is_live: false,
                        title: None,
                    },
                    first_emit,
                ))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((metadata, first_emit)) = metadata_to_emit {
            let duration = metadata.duration;
            if let Some(dur) = duration {
                lock_or_recover(&self.shared.inner).duration = Some(dur);
            }
            self.emit(PlayerEvent::MetadataUpdated(metadata));
            if let Some(duration) = duration {
                self.emit(PlayerEvent::DurationChanged(Some(duration)));
            }
            if first_emit {
                self.emit(PlayerEvent::StateChanged(if self.playing {
                    PlaybackState::Playing
                } else {
                    PlaybackState::Paused
                }));
            }
        }
    }

    fn update_buffered(&mut self, eos: bool) {
        let pos_us = self.position_us().max(0);
        match &mut self.backend {
            DemuxBackend::ProgressiveMp4 { demuxer, .. } => {
                let buffered_len = demuxer.buffered_len();
                let mut c = lock_or_recover(&self.shared.inner);
                let Some(duration) = c.duration else {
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
                c.buffered_ranges = if end > 0.0 {
                    vec![0.0..end.min(duration_secs)]
                } else {
                    Vec::new()
                };
            },
            DemuxBackend::Webm { mse, .. }
            | DemuxBackend::Fmp4 { mse, .. }
            | DemuxBackend::Mse { mse, .. } => {
                mse.set_current_time_us(pos_us);
                let ranges = mse.buffered_time_ranges();
                let duration = mse
                    .duration_us()
                    .map(|us| Duration::from_micros(us.max(0) as u64));
                let mut c = lock_or_recover(&self.shared.inner);
                if let Some(dur) = duration {
                    c.duration = Some(dur);
                }
                c.buffered_end_secs = ranges.last().map_or(0.0, |r| r.end);
                c.buffered_ranges = ranges;
            },
            DemuxBackend::SymphoniaAudio { .. } => {
                let mut c = lock_or_recover(&self.shared.inner);
                if let Some(duration) = c.duration {
                    let end = duration.as_secs_f64();
                    c.buffered_end_secs = end;
                    c.buffered_ranges = if end > 0.0 {
                        vec![0.0..end]
                    } else {
                        Vec::new()
                    };
                }
            },
            DemuxBackend::LiveStream { .. } => {},
        }
    }

    fn resync_audio_to(&mut self, pos_us: i64) {
        let target_us = pos_us.max(0);
        let time = target_us as f64 / 1_000_000.0;
        let target = Duration::from_micros(target_us as u64);

        match &mut self.backend {
            DemuxBackend::ProgressiveMp4 {
                demuxer,
                audio_track,
                ..
            } => {
                if let (Some(atrack), Some(audio)) = (audio_track.as_ref(), self.audio.as_ref()) {
                    let audio_target = demux_seek_time(target, audio.media_time_us);
                    if let Ok(Some(index)) =
                        demuxer.sample_index_at_time(atrack.index, audio_target)
                    {
                        if let Err(err) = demuxer.seek_to_sample(atrack.index, index) {
                            log::warn!("RustMediaPlayer: audio resync seek failed: {err}");
                        }
                    }
                }
            },
            DemuxBackend::Webm { audio_cursor, .. }
            | DemuxBackend::Fmp4 { audio_cursor, .. }
            | DemuxBackend::Mse { audio_cursor, .. } => {
                audio_cursor.seek_to(target_us);
            },
            DemuxBackend::SymphoniaAudio {
                format, track_id, ..
            } => {
                if let Some(seek_time) = Time::try_from_secs_f64(time) {
                    if let Err(err) = format.seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time: seek_time,
                            track_id: Some(*track_id),
                        },
                    ) {
                        log::warn!("RustMediaPlayer: Symphonia audio resync failed: {err}");
                    }
                }
            },
            DemuxBackend::LiveStream { .. } => return,
        }

        if let Some(audio) = self.audio.as_mut() {
            audio.eos = false;
            audio.drop_before_us = target_us;
            audio.decoded_end_us = target_us;
            match make_packet_audio_decoder(&audio.params, audio.gapless) {
                Ok(decoder) => audio.decoder = decoder,
                Err(_) => audio.decoder.reset(),
            }
            if let Some(resampler) = audio.resampler.as_mut() {
                resampler.reset();
            }
        }

        let can_play_audio = self.audio_active_for_current_rate();
        let mut drop_audio_out = false;
        if let Some(out) = self.audio_out.as_mut() {
            out.clear();
            if self.playing && can_play_audio && !out.play() {
                log::warn!(
                    "RustMediaPlayer: audio output failed to restart on track enable; continuing without sound"
                );
                drop_audio_out = true;
            } else if !can_play_audio {
                out.pause();
            }
        }
        if drop_audio_out {
            self.audio_out = None;
        }
        self.rebase(target_us);
    }

    fn perform_seek(&mut self, time: f64, emit_seek_done: bool) {
        let time = if time.is_finite() { time.max(0.0) } else { 0.0 };
        let target_us = (time * 1_000_000.0).round() as i64;
        let target = Duration::try_from_secs_f64(time).unwrap_or(Duration::MAX);

        let mut mse_unbuffered_streams: Vec<u64> = Vec::new();
        match &mut self.backend {
            DemuxBackend::ProgressiveMp4 {
                demuxer,
                video_track,
                audio_track,
                ..
            } => {
                if let (Some(vtrack), Some(video)) = (video_track.as_ref(), self.video.as_ref()) {
                    let video_target = demux_seek_time(target, video.media_time_us);
                    if let Ok(Some(index)) =
                        demuxer.sample_index_at_time(vtrack.index, video_target)
                    {
                        if let Err(err) = demuxer.seek_to_sample(vtrack.index, index) {
                            log::warn!("RustMediaPlayer: video seek failed: {err}");
                        }
                    }
                }
                if let (Some(atrack), Some(audio)) = (audio_track.as_ref(), self.audio.as_ref()) {
                    let audio_target = demux_seek_time(target, audio.media_time_us);
                    if let Ok(Some(index)) =
                        demuxer.sample_index_at_time(atrack.index, audio_target)
                    {
                        if let Err(err) = demuxer.seek_to_sample(atrack.index, index) {
                            log::warn!("RustMediaPlayer: audio seek failed: {err}");
                        }
                    }
                }
            },
            DemuxBackend::Webm {
                mse,
                video_cursor,
                audio_cursor,
                ..
            }
            | DemuxBackend::Fmp4 {
                mse,
                video_cursor,
                audio_cursor,
                ..
            } => {
                let _ = mse.seek(target_us);
                video_cursor.seek_to(target_us);
                audio_cursor.seek_to(target_us);
            },
            DemuxBackend::Mse {
                streams,
                mse,
                video_cursor,
                audio_cursor,
                ..
            } => {
                let buffered = mse.seek(target_us).map(|r| r.buffered).unwrap_or(false);
                video_cursor.seek_to(target_us);
                audio_cursor.seek_to(target_us);
                if !buffered {
                    mse_unbuffered_streams = streams.keys().copied().collect();
                    for stream in streams.values_mut() {
                        match &mut stream.demuxer {
                            MseStreamDemuxer::Fmp4(demuxer) => demuxer.reset_parser_state(),
                            MseStreamDemuxer::Webm(demuxer) => demuxer.reset_for_seek(),
                            MseStreamDemuxer::Pending(_) => {},
                        }
                    }
                }
            },
            DemuxBackend::SymphoniaAudio {
                format, track_id, ..
            } => {
                if let Some(seek_time) = Time::try_from_secs_f64(time) {
                    if let Err(err) = format.seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time: seek_time,
                            track_id: Some(*track_id),
                        },
                    ) {
                        log::warn!("RustMediaPlayer: Symphonia audio seek failed: {err}");
                    }
                }
            },
            DemuxBackend::LiveStream { .. } => return,
        }

        for stream_id in mse_unbuffered_streams {
            self.emit(PlayerEvent::StreamSeekData(stream_id, time));
        }

        let mut video_reset_err: Option<String> = None;
        if let Some(video) = self.video.as_mut() {
            video.eos = false;
            video.flushed = false;
            video.queue.clear();
            video.last_dts_us = -1;
            video.drop_before_us = target_us;
            let cfg = video.config.clone();
            if let Err(err) = video.decoder.reset(&cfg) {
                log::warn!("RustMediaPlayer: video decoder reset on seek failed: {err}");
                video.eos = true;
                video.flushed = true;
                video_reset_err = Some(format!("video decoder reset failed: {err}"));
            }
        }
        if let Some(err) = video_reset_err {
            self.emit(PlayerEvent::Error(err));
        }

        if let Some(audio) = self.audio.as_mut() {
            audio.eos = false;
            audio.drop_before_us = target_us;
            audio.decoded_end_us = target_us;
            match make_packet_audio_decoder(&audio.params, audio.gapless) {
                Ok(decoder) => audio.decoder = decoder,
                Err(_) => audio.decoder.reset(),
            }
            if let Some(resampler) = audio.resampler.as_mut() {
                resampler.reset();
            }
        }

        self.audio_suppressed_for_rate = false;
        let can_play_audio = self.audio_active_for_current_rate();
        let mut drop_audio_out = false;
        if let Some(out) = self.audio_out.as_mut() {
            out.clear();
            if self.playing && can_play_audio && !out.play() {
                log::warn!(
                    "RustMediaPlayer: audio output failed to restart on seek; continuing without sound"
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
        self.needs_preroll = self.video.is_some();

        if emit_seek_done {
            if self.playing || self.video.is_none() {
                self.pending_seek_event = None;
                self.emit(PlayerEvent::SeekDone(time));
                self.emit_position();
            } else {
                self.pending_seek_event = Some(time);
            }
        }
    }

    fn pull_next_video_sample(&mut self, eos: bool) -> PullVideoSample {
        let media_time_us = self.video.as_ref().map_or(0, |v| v.media_time_us);
        match &mut self.backend {
            DemuxBackend::ProgressiveMp4 {
                demuxer,
                video_track,
                ..
            } => {
                let Some(track) = video_track.as_ref() else {
                    return PullVideoSample::End;
                };
                match demuxer.next_sample_state(track.index) {
                    Ok(NextSample::Sample(sample)) => {
                        self.video_sample_scratch.clear();
                        self.video_sample_scratch.extend_from_slice(sample.data);
                        PullVideoSample::Sample {
                            payload: VideoSamplePayload::Scratch,
                            raw_pts_us: cts_to_us(sample.info.cts, track.timescale),
                            dts_us: edit_time_us(
                                units_to_us(sample.info.dts, track.timescale),
                                media_time_us,
                            ),
                            is_keyframe: sample.info.is_sync,
                        }
                    },
                    Ok(NextSample::WaitingForData) => {
                        if eos {
                            PullVideoSample::End
                        } else {
                            PullVideoSample::WaitingForData
                        }
                    },
                    Ok(NextSample::End) => PullVideoSample::End,
                    Err(err) => {
                        log::warn!("RustMediaPlayer: progressive video demux failed: {err}");
                        PullVideoSample::End
                    },
                }
            },
            DemuxBackend::Webm {
                mse, video_cursor, ..
            }
            | DemuxBackend::Fmp4 {
                mse, video_cursor, ..
            }
            | DemuxBackend::Mse {
                mse, video_cursor, ..
            } => {
                let ended = eos || mse.ready_state() == MseReadyState::Ended;
                match video_cursor.next_frame(mse.video_track(), ended) {
                    Some(frame) => PullVideoSample::Sample {
                        payload: VideoSamplePayload::Shared(frame.data),
                        raw_pts_us: frame.pts_us,
                        dts_us: frame.dts_us,
                        is_keyframe: frame.is_keyframe,
                    },
                    None => {
                        if ended {
                            PullVideoSample::End
                        } else {
                            PullVideoSample::WaitingForData
                        }
                    },
                }
            },
            DemuxBackend::SymphoniaAudio { .. } | DemuxBackend::LiveStream { .. } => {
                PullVideoSample::End
            },
        }
    }

    fn pull_next_audio_sample(&mut self, eos: bool) -> PullAudioSample {
        let media_time_us = self.audio.as_ref().map_or(0, |a| a.media_time_us);
        match &mut self.backend {
            DemuxBackend::ProgressiveMp4 {
                demuxer,
                audio_track,
                ..
            } => {
                let Some(track) = audio_track.as_ref() else {
                    return PullAudioSample::End;
                };
                match demuxer.next_sample_state(track.index) {
                    Ok(NextSample::Sample(sample)) => {
                        self.audio_sample_scratch.clear();
                        self.audio_sample_scratch.extend_from_slice(sample.data);
                        PullAudioSample::Sample {
                            payload: AudioPacketPayload::Scratch,
                            pts_us: edit_time_us(
                                cts_to_us(sample.info.cts, track.timescale),
                                media_time_us,
                            ),
                            dur_us: units_to_us(u64::from(sample.info.duration), track.timescale),
                        }
                    },
                    Ok(NextSample::WaitingForData) => {
                        if eos {
                            PullAudioSample::End
                        } else {
                            PullAudioSample::WaitingForData
                        }
                    },
                    Ok(NextSample::End) => PullAudioSample::End,
                    Err(err) => {
                        log::warn!("RustMediaPlayer: progressive audio demux failed: {err}");
                        PullAudioSample::End
                    },
                }
            },
            DemuxBackend::Webm {
                mse, audio_cursor, ..
            }
            | DemuxBackend::Fmp4 {
                mse, audio_cursor, ..
            }
            | DemuxBackend::Mse {
                mse, audio_cursor, ..
            } => {
                let ended = eos || mse.ready_state() == MseReadyState::Ended;
                match audio_cursor.next_frame(mse.audio_track(), ended) {
                    Some(frame) => PullAudioSample::Sample {
                        payload: AudioPacketPayload::Shared(frame.data),
                        pts_us: frame.pts_us,
                        dur_us: frame.duration_us,
                    },
                    None => {
                        if ended {
                            PullAudioSample::End
                        } else {
                            PullAudioSample::WaitingForData
                        }
                    },
                }
            },
            DemuxBackend::SymphoniaAudio {
                format,
                track_id,
                time_base,
                ..
            } => loop {
                match format.next_packet() {
                    Ok(Some(packet)) => {
                        if packet.track_id != *track_id {
                            continue;
                        }
                        let pts_us = time_base
                            .and_then(|tb| tb.calc_time(packet.pts))
                            .map(|t| i64::try_from(t.as_micros()).unwrap_or(0))
                            .unwrap_or(0);
                        let dur_us = time_base
                            .and_then(|tb| tb.calc_duration(packet.dur))
                            .map(|t| i64::try_from(t.as_micros()).unwrap_or(0))
                            .unwrap_or(0);
                        return PullAudioSample::Sample {
                            payload: AudioPacketPayload::Owned(packet),
                            pts_us,
                            dur_us,
                        };
                    },
                    Ok(None) => return PullAudioSample::End,
                    Err(err) => {
                        log::warn!("RustMediaPlayer: Symphonia audio packet read failed: {err}");
                        return PullAudioSample::End;
                    },
                }
            },
            DemuxBackend::LiveStream { .. } => PullAudioSample::End,
        }
    }

    fn decode_audio(&mut self, eos: bool) -> bool {
        if !self.audio_active_for_current_rate() {
            return false;
        }
        let mut did_work = false;
        let mut resampler_failed = false;
        let rate = self.rate;
        let use_renderer = self.audio_renderer.is_some();

        let renderer_ahead_us =
            (AUDIO_QUEUE_SECONDS * 1_000_000.0 * rate).clamp(50_000.0, 2_000_000.0) as i64;

        loop {
            let out_rate = if use_renderer {
                let pos_us = self.position_us();
                let Some(audio) = self.audio.as_ref() else {
                    break;
                };
                if audio.decoded_end_us >= pos_us.saturating_add(renderer_ahead_us) {
                    break;
                }
                audio.sample_rate as usize
            } else {
                let Some(out) = self.audio_out.as_ref() else {
                    return did_work;
                };
                let Some(out_rate) = effective_audio_out_rate(out.sample_rate, rate) else {
                    resampler_failed = true;
                    break;
                };
                let ahead = (out.sample_rate as f64 * AUDIO_QUEUE_SECONDS).max(2048.0) as usize;
                if out.queued_frames() >= ahead {
                    break;
                }
                out_rate
            };

            if self.audio.as_ref().is_none_or(|a| a.eos) {
                break;
            }

            let pulled = self.pull_next_audio_sample(eos);
            let Some(audio) = self.audio.as_mut() else {
                break;
            };
            let decoded_meta = match pulled {
                PullAudioSample::Sample {
                    payload,
                    pts_us,
                    dur_us,
                } => {
                    let decode_res = match &payload {
                        AudioPacketPayload::Scratch => {
                            let pkt = PacketRef::new(
                                0,
                                Timestamp::new(0),
                                SymphoniaDuration::new(0),
                                &self.audio_sample_scratch,
                            );
                            audio.decoder.decode_ref(&pkt)
                        },
                        AudioPacketPayload::Shared(bytes) => {
                            let pkt = PacketRef::new(
                                0,
                                Timestamp::new(0),
                                SymphoniaDuration::new(0),
                                bytes,
                            );
                            audio.decoder.decode_ref(&pkt)
                        },
                        AudioPacketPayload::Owned(packet) => audio.decoder.decode(packet),
                    };
                    match decode_res {
                        Ok(buffer) => {
                            let spec_rate = buffer.spec().rate();
                            let src_rate = if spec_rate > 0 {
                                spec_rate
                            } else {
                                audio.sample_rate
                            };
                            copy_decoded_to_planar(buffer, &mut audio.decode_planes);
                            Some((src_rate, pts_us, dur_us))
                        },
                        Err(SymphoniaError::ResetRequired) => {
                            audio.decoder.reset();
                            None
                        },
                        Err(err) => {
                            log::debug!("RustMediaPlayer: audio packet decode failed: {err}");
                            None
                        },
                    }
                },
                PullAudioSample::WaitingForData => break,
                PullAudioSample::End => {
                    audio.eos = true;
                    if let Some(resampler) = audio.resampler.as_mut() {
                        match resampler.flush_eos() {
                            Ok(tail) if !tail.is_empty() => {
                                let tail_frames = tail.iter().map(Vec::len).max().unwrap_or(0);
                                if tail_frames > 0 && out_rate > 0 {
                                    let tail_us = (tail_frames as u128 * 1_000_000
                                        / out_rate as u128)
                                        .min(i64::MAX as u128)
                                        as i64;
                                    audio.decoded_end_us =
                                        audio.decoded_end_us.saturating_add(tail_us);
                                }
                                if self.audio_enabled {
                                    push_audio_planes_with_scratch(
                                        self.audio_out.as_ref(),
                                        self.audio_renderer.as_ref(),
                                        &tail,
                                        &mut audio.interleaved_scratch,
                                    );
                                }
                                did_work = true;
                            },
                            Ok(_) => {},
                            Err(err) => {
                                log::warn!("RustMediaPlayer: resampler EOS drain failed: {err}");
                            },
                        }
                    }
                    break;
                },
            };

            let Some((src_rate, pts_us, dur_us)) = decoded_meta else {
                continue;
            };
            did_work = true;

            let decoded_frames = audio.decode_planes.iter().map(Vec::len).max().unwrap_or(0);
            let actual_dur_us = if decoded_frames > 0 && src_rate > 0 {
                (decoded_frames as u128 * 1_000_000 / u128::from(src_rate)).min(i64::MAX as u128)
                    as i64
            } else {
                0
            };
            let effective_dur_us = dur_us.max(actual_dur_us);

            if pts_us < audio.drop_before_us
                && pts_us.saturating_add(effective_dur_us) <= audio.drop_before_us
            {
                continue;
            }
            let effective_start_us = if pts_us < audio.drop_before_us {
                let trim_u128 = audio.drop_before_us.saturating_sub(pts_us) as u128
                    * u128::from(src_rate)
                    / 1_000_000;
                let trim = usize::try_from(trim_u128).unwrap_or(usize::MAX);
                if trim > 0 {
                    for plane in audio.decode_planes.iter_mut() {
                        let count = trim.min(plane.len());
                        plane.drain(..count);
                    }
                }
                audio.drop_before_us
            } else if pts_us > 0 || audio.decoded_end_us == 0 {
                pts_us
            } else {
                audio.decoded_end_us
            };

            let src_channels = audio.decode_planes.len();
            if src_channels == 0 || audio.decode_planes.iter().all(Vec::is_empty) {
                continue;
            }
            audio.drop_before_us = 0;

            let kept_frames = audio.decode_planes.iter().map(Vec::len).max().unwrap_or(0);
            let kept_dur_us = if kept_frames > 0 && src_rate > 0 {
                (kept_frames as u128 * 1_000_000 / u128::from(src_rate)).min(i64::MAX as u128)
                    as i64
            } else {
                effective_dur_us.max(0)
            };
            audio.decoded_end_us = audio
                .decoded_end_us
                .max(effective_start_us.saturating_add(kept_dur_us));

            let in_rate = src_rate as usize;
            if in_rate == 0 {
                continue;
            }

            if in_rate == out_rate {
                audio.resampler = None;
                if self.audio_enabled {
                    push_audio_planes_with_scratch(
                        self.audio_out.as_ref(),
                        self.audio_renderer.as_ref(),
                        &audio.decode_planes,
                        &mut audio.interleaved_scratch,
                    );
                }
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
                                "RustMediaPlayer: resampler creation failed \
                                 (channels={src_channels}, {in_rate}->{out_rate}): {err}"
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
                if let Err(err) =
                    resampler.process_planar_into(&audio.decode_planes, &mut audio.resample_planes)
                {
                    log::warn!("RustMediaPlayer: audio resampling failed: {err}");
                    continue;
                }
                if self.audio_enabled {
                    push_audio_planes_with_scratch(
                        self.audio_out.as_ref(),
                        self.audio_renderer.as_ref(),
                        &audio.resample_planes,
                        &mut audio.interleaved_scratch,
                    );
                }
            }
        }

        if resampler_failed {
            self.fallback_to_wall_clock();
        }
        did_work
    }

    fn decode_video(&mut self, eos: bool, max_packets: usize) -> bool {
        let mut did_work = false;
        let mut packets_decoded = 0usize;
        loop {
            if packets_decoded >= max_packets {
                break;
            }
            let (should_stop, last_dts_us) = match self.video.as_ref() {
                Some(video) => (
                    video.eos || video.queue.len() >= VIDEO_QUEUE_MAX_FRAMES,
                    video.last_dts_us,
                ),
                None => return false,
            };
            if should_stop {
                break;
            }
            let pos_us = self.position_us();
            if last_dts_us >= 0 && last_dts_us > pos_us.saturating_add(VIDEO_LOOKAHEAD_US) {
                break;
            }
            match self.pull_next_video_sample(eos) {
                PullVideoSample::Sample {
                    payload,
                    raw_pts_us,
                    dts_us,
                    is_keyframe,
                } => {
                    did_work = true;
                    packets_decoded += 1;
                    let data_slice: &[u8] = match &payload {
                        VideoSamplePayload::Scratch => &self.video_sample_scratch,
                        VideoSamplePayload::Shared(bytes) => bytes,
                    };
                    if let Some(video) = self.video.as_mut() {
                        video.last_dts_us = dts_us;
                        let media_time_us = video.media_time_us;
                        let drop_before_us = video.drop_before_us;
                        match video.decoder.decode(data_slice, raw_pts_us, is_keyframe) {
                            Ok(frames) => {
                                for mut frame in frames {
                                    frame.pts_us = edit_time_us(frame.pts_us, media_time_us);
                                    insert_video_frame(&mut video.queue, drop_before_us, frame);
                                }
                            },
                            Err(err) => {
                                log::warn!("RustMediaPlayer: video decode failed: {err}");
                            },
                        }
                    }
                },
                PullVideoSample::WaitingForData => break,
                PullVideoSample::End => {
                    if let Some(video) = self.video.as_mut() {
                        video.eos = true;
                    }
                    break;
                },
            }
        }
        if let Some(video) = self.video.as_mut() {
            if video.eos && !video.flushed {
                video.flushed = true;
                let media_time_us = video.media_time_us;
                let drop_before_us = video.drop_before_us;
                match video.decoder.flush() {
                    Ok(frames) => {
                        for mut frame in frames {
                            frame.pts_us = edit_time_us(frame.pts_us, media_time_us);
                            insert_video_frame(&mut video.queue, drop_before_us, frame);
                        }
                    },
                    Err(err) => log::warn!("RustMediaPlayer: video flush failed: {err}"),
                }
            }
        }
        did_work
    }

    fn present_video(&mut self, pos_us: i64) -> bool {
        let mut did_work = false;
        loop {
            let frame_opt = {
                let Some(video) = self.video.as_mut() else {
                    break;
                };
                let Some(front) = video.queue.first() else {
                    break;
                };
                if front.pts_us > pos_us {
                    break;
                }
                let frame = video.queue.remove(0);
                let covering = frame.pts_us < video.drop_before_us;
                let is_last = video.eos && video.flushed && video.queue.is_empty();
                Some((frame, covering, is_last))
            };
            let Some((frame, covering, is_last)) = frame_opt else {
                break;
            };
            did_work = true;
            if !covering
                && !is_last
                && frame.pts_us < pos_us.saturating_sub(LATE_FRAME_TOLERANCE_US)
            {
                continue;
            }
            if !self.video_enabled {
                continue;
            }
            self.render_bgra_frame(frame.width, frame.height, frame.data);
        }
        did_work
    }

    fn render_bgra_frame(&self, width: u32, height: u32, data: Vec<u8>) {
        let Some(renderer) = self.renderer.as_ref() else {
            return;
        };
        let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
            return;
        };
        if w <= 0 || h <= 0 {
            return;
        }
        let buffer = Arc::new(RawFrameBuffer(Arc::new(data)));
        if let Some(video_frame) = VideoFrame::new(w, h, buffer) {
            lock_or_recover(renderer).render(video_frame);
            self.emit(PlayerEvent::VideoFrameUpdated);
        }
    }

    fn tick_live_stream(&mut self) -> bool {
        let (audio_ring, video_ring) = {
            let c = lock_or_recover(&self.shared.inner);
            (c.live_audio_ring.clone(), c.live_video_ring.clone())
        };
        let mut did_work = false;

        if let DemuxBackend::LiveStream {
            metadata_emitted, ..
        } = &mut self.backend
        {
            if !*metadata_emitted && (audio_ring.is_some() || video_ring.is_some()) {
                *metadata_emitted = true;
                let metadata = Metadata {
                    duration: None,
                    width: 0,
                    height: 0,
                    format: "MediaStream".to_owned(),
                    is_seekable: false,
                    video_tracks: if video_ring.is_some() {
                        vec!["raw-bgra".to_owned()]
                    } else {
                        Vec::new()
                    },
                    audio_tracks: if audio_ring.is_some() {
                        vec!["raw-pcm".to_owned()]
                    } else {
                        Vec::new()
                    },
                    is_live: true,
                    title: None,
                };
                self.emit(PlayerEvent::MetadataUpdated(metadata));
                self.emit(PlayerEvent::StateChanged(if self.playing {
                    PlaybackState::Playing
                } else {
                    PlaybackState::Paused
                }));
            }
        }

        if self.playing && self.video_enabled {
            if let Some(ring) = video_ring {
                if let Some(frame) = lock_or_recover(&ring).pop_frame() {
                    self.render_bgra_frame(frame.width, frame.height, frame.data);
                    did_work = true;
                }
            }
        }

        if self.playing && self.audio_enabled {
            if let Some(ring) = audio_ring {
                let (channels, sample_rate) = {
                    let mut guard = lock_or_recover(&ring);
                    let ch = guard.channels().max(1);
                    let sr = guard.sample_rate().max(8_000.0) as u32;
                    guard.pop_samples_into(4096 * ch, &mut self.live_samples_scratch);
                    (ch, sr)
                };
                if !self.live_samples_scratch.is_empty() {
                    self.ensure_audio_out(sample_rate);
                    let frames = self.live_samples_scratch.len() / channels;
                    self.live_planes_scratch.resize_with(channels, Vec::new);
                    for plane in &mut self.live_planes_scratch {
                        plane.clear();
                        if plane.capacity() < frames {
                            plane.reserve(frames - plane.len());
                        }
                    }
                    for frame in 0..frames {
                        let base = frame * channels;
                        for (ch, plane) in self.live_planes_scratch.iter_mut().enumerate() {
                            plane.push(self.live_samples_scratch[base + ch]);
                        }
                    }
                    let out_rate = self
                        .audio_out
                        .as_ref()
                        .map(|out| out.sample_rate as usize)
                        .unwrap_or(sample_rate as usize);
                    let in_rate = sample_rate as usize;
                    let use_resampled = if self.audio_renderer.is_none()
                        && in_rate > 0
                        && out_rate > 0
                        && in_rate != out_rate
                    {
                        if let DemuxBackend::LiveStream { resampler, .. } = &mut self.backend {
                            let needs_new = !resampler
                                .as_ref()
                                .is_some_and(|r| r.matches(channels, in_rate, out_rate));
                            if needs_new {
                                *resampler = AudioResampler::new(channels, in_rate, out_rate)
                                    .map_err(|err| {
                                        log::warn!(
                                            "RustMediaPlayer: live audio resampler init failed \
                                             (channels={channels}, {in_rate}->{out_rate}): {err}"
                                        );
                                        err
                                    })
                                    .ok();
                            }
                            match resampler.as_mut() {
                                Some(r) => match r.process_planar_into(
                                    &self.live_planes_scratch,
                                    &mut self.live_resample_scratch,
                                ) {
                                    Ok(()) => true,
                                    Err(err) => {
                                        log::warn!(
                                            "RustMediaPlayer: live audio resampling failed: {err}"
                                        );
                                        false
                                    },
                                },
                                None => false,
                            }
                        } else {
                            false
                        }
                    } else {
                        if let DemuxBackend::LiveStream { resampler, .. } = &mut self.backend {
                            *resampler = None;
                        }
                        false
                    };
                    let planes_ref = if use_resampled {
                        &self.live_resample_scratch
                    } else {
                        &self.live_planes_scratch
                    };
                    push_audio_planes_with_scratch(
                        self.audio_out.as_ref(),
                        self.audio_renderer.as_ref(),
                        planes_ref,
                        &mut self.live_interleaved_scratch,
                    );
                    did_work = true;
                }
            }
        }

        did_work
    }

    fn preroll(&mut self, eos: bool) -> bool {
        let pos_us = self.base_pos_us;
        let mut did_work = false;
        if self.decode_audio(eos) {
            did_work = true;
        }
        if self.decode_video(eos, VIDEO_QUEUE_MAX_FRAMES) {
            did_work = true;
        }
        let Some(video) = self.video.as_ref() else {
            self.needs_preroll = false;
            if let Some(time) = self.pending_seek_event.take() {
                self.emit(PlayerEvent::SeekDone(time));
                self.emit_position();
            }
            return did_work;
        };
        let first_pts = video.queue.first().map(|frame| frame.pts_us);
        let reached_target = video.queue.iter().any(|frame| frame.pts_us >= pos_us);
        let ready = reached_target
            || video.queue.len() >= VIDEO_QUEUE_MAX_FRAMES
            || (video.eos && video.flushed);
        if ready {
            if let Some(pts_us) = first_pts {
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

    fn media_finished(&mut self) -> bool {
        if matches!(self.backend, DemuxBackend::LiveStream { .. }) {
            return false;
        }
        if let Some(video) = self.video.as_ref() {
            if !video.eos || !video.flushed || !video.queue.is_empty() {
                return false;
            }
        }
        if self.audio.is_none() && self.video.is_none() {
            return false;
        }
        if !self.audio_active_for_current_rate() {
            if self.video.is_some() {
                return true;
            }
            let duration = lock_or_recover(&self.shared.inner).duration;
            if let Some(duration) = duration {
                let dur_us = i64::try_from(duration.as_micros()).unwrap_or(i64::MAX);
                return self.position_us() >= dur_us;
            }
            return true;
        }
        let Some(audio) = self.audio.as_ref() else {
            return true;
        };
        if !audio.eos {
            return false;
        }
        if let Some(out) = self.audio_out.as_ref() {
            return out.queued_frames() == 0;
        }
        if self.audio_renderer.is_some() {
            let decoded_end_us = audio.decoded_end_us;
            return self.position_us() >= decoded_end_us;
        }
        true
    }

    fn run_loop(&mut self) {
        loop {
            self.pending_data_scratch.clear();
            self.pending_mse_scratch.clear();
            let (
                stopped,
                paused,
                rate,
                muted,
                volume,
                eos,
                audio_enabled,
                video_enabled,
                seek_request,
                resume_need_data,
                resume_mse_streams,
            ) = {
                let mut c = lock_or_recover(&self.shared.inner);
                if !c.pending_data.is_empty() {
                    std::mem::swap(&mut self.pending_data_scratch, &mut c.pending_data);
                }
                c.pending_data_bytes = 0;
                let resume_need_data = std::mem::take(&mut c.backpressured_data);
                if !c.pending_mse_cmds.is_empty() {
                    std::mem::swap(&mut self.pending_mse_scratch, &mut c.pending_mse_cmds);
                }
                c.pending_mse_bytes = 0;
                let resume_mse_streams = if c.backpressured_mse_streams.is_empty() {
                    FxHashSet::default()
                } else {
                    std::mem::take(&mut c.backpressured_mse_streams)
                };
                let seek_request = c.seek_request.take();
                (
                    c.stopped,
                    c.paused,
                    c.playback_rate,
                    c.muted,
                    c.volume,
                    c.eos,
                    c.audio_enabled,
                    c.video_enabled,
                    seek_request,
                    resume_need_data,
                    resume_mse_streams,
                )
            };
            if stopped {
                self.shared.live_worker_bytes.store(0, Ordering::Relaxed);
                break;
            }

            let mut audio_reenabled_at_us: Option<i64> = None;
            if audio_enabled != self.audio_enabled {
                let pos_us = if self.playing {
                    self.position_us()
                } else {
                    self.base_pos_us
                };
                self.audio_enabled = audio_enabled;
                if !audio_enabled {
                    if let Some(audio) = self.audio.as_mut() {
                        audio.resampler = None;
                    }
                    if let Some(out) = self.audio_out.as_mut() {
                        out.pause();
                        out.clear();
                    }
                    if !matches!(self.backend, DemuxBackend::LiveStream { .. }) {
                        self.rebase(pos_us);
                    }
                } else {
                    audio_reenabled_at_us = Some(pos_us);
                }
            }
            self.video_enabled = video_enabled;

            let had_chunks =
                !self.pending_data_scratch.is_empty() || !self.pending_mse_scratch.is_empty();
            let eos_changed = eos != self.last_eos_seen;
            self.last_eos_seen = eos;

            if !self.pending_data_scratch.is_empty() || eos_changed {
                self.push_chunks_into_backend(eos);
                self.buffered_dirty = true;
            }
            if !self.pending_mse_scratch.is_empty() {
                self.process_mse_commands();
                self.buffered_dirty = true;
            }
            if resume_need_data {
                self.emit(PlayerEvent::NeedData);
            }
            for stream_id in resume_mse_streams {
                self.emit(PlayerEvent::StreamNeedData(stream_id));
            }

            if let Some(pos_us) = audio_reenabled_at_us {
                if seek_request.is_none() {
                    if matches!(self.backend, DemuxBackend::LiveStream { .. }) {
                        if self.playing {
                            let audio_started = match self.audio_out.as_mut() {
                                Some(out) => out.play(),
                                None => true,
                            };
                            if !audio_started {
                                log::warn!(
                                    "RustMediaPlayer: live audio output failed to restart; continuing without sound"
                                );
                                self.audio_out = None;
                            }
                        }
                    } else {
                        self.resync_audio_to(pos_us);
                    }
                }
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
                let has_audio_rate = self.audio_enabled && self.can_play_audio_at(rate);
                self.rate = rate;
                if !has_audio_rate {
                    if let Some(out) = &mut self.audio_out {
                        out.pause();
                        out.clear();
                    }
                    self.rebase(pos_us);
                } else if self.playing
                    || (self.audio.is_some() && self.audio_out.is_some())
                    || !had_audio_rate
                {
                    let pos_secs = pos_us.max(0) as f64 / 1_000_000.0;
                    self.perform_seek(pos_secs, false);
                } else {
                    self.rebase(pos_us);
                }
            }

            if let Some(time) = seek_request {
                self.perform_seek(time, true);
                self.buffered_dirty = true;
            }

            let want_playing = !paused;
            if want_playing != self.playing {
                if want_playing {
                    let pos_us = self.base_pos_us;
                    self.rebase(pos_us);
                    if (matches!(self.backend, DemuxBackend::LiveStream { .. })
                        && self.audio_enabled)
                        || self.audio_active_for_current_rate()
                    {
                        let audio_started = match &mut self.audio_out {
                            Some(out) => out.play(),
                            None => true,
                        };
                        if !audio_started {
                            log::warn!(
                                "RustMediaPlayer: audio output failed to start; continuing without sound"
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

            if self.buffered_dirty {
                self.buffered_dirty = false;
                self.update_buffered(eos);
                self.refresh_live_worker_bytes();
            }

            if matches!(self.backend, DemuxBackend::LiveStream { .. }) {
                if !self.playing {
                    self.shared
                        .wait_while_idle(paused, eos, rate, audio_enabled, video_enabled);
                    continue;
                }
                let live_work = self.tick_live_stream();
                if live_work {
                    thread::yield_now();
                } else {
                    self.shared.wait_timeout(WORKER_SHORT_WAIT);
                }
                continue;
            }

            if !self.playing {
                if self.needs_preroll && (self.video.is_some() || self.audio.is_some()) {
                    let prerolled = self.preroll(eos);
                    self.refresh_live_worker_bytes();
                    if prerolled {
                        thread::yield_now();
                    } else {
                        self.shared.wait_timeout(WORKER_SHORT_WAIT);
                    }
                } else {
                    self.refresh_live_worker_bytes();
                    self.shared
                        .wait_while_idle(paused, eos, rate, audio_enabled, video_enabled);
                }
                continue;
            }

            if self.eos_emitted {
                self.shared
                    .wait_while_idle(paused, eos, rate, audio_enabled, video_enabled);
                continue;
            }

            let mut did_work = had_chunks;
            if self.decode_audio(eos) {
                did_work = true;
            }
            if self.decode_video(eos, MAX_VIDEO_DECODES_PER_TICK) {
                did_work = true;
            }
            let pos_us = self.position_us();
            if self.present_video(pos_us) {
                self.needs_preroll = false;
                did_work = true;
            }
            if did_work {
                self.refresh_live_worker_bytes();
            }
            if let Some(time) = self.pending_seek_event.take() {
                self.emit(PlayerEvent::SeekDone(time));
                self.emit_position();
            }

            if self.media_finished() {
                if let Some(out) = &mut self.audio_out {
                    out.pause();
                    out.clear();
                }
                if let Some(video) = &mut self.video {
                    video.queue.clear();
                    video.queue.shrink_to_fit();
                }
                self.eos_emitted = true;
                self.refresh_live_worker_bytes();
                self.emit_position();
                self.emit(PlayerEvent::EndOfStream);
                self.emit(PlayerEvent::StateChanged(PlaybackState::Stopped));
                continue;
            }

            if self.last_position_emit.elapsed() >= POSITION_EVENT_INTERVAL {
                self.emit_position();
                self.last_position_emit = Instant::now();
            }

            if did_work {
                thread::yield_now();
            } else {
                // Sleep only until the next due video frame or position event,
                // bounded by WORKER_SHORT_WAIT so audio never underruns.
                let next_video_wait = self
                    .video
                    .as_ref()
                    .and_then(|v| v.queue.first())
                    .map(|front| {
                        let delta_us = front.pts_us.saturating_sub(pos_us).max(0);
                        let scaled_us = if self.rate > 0.0 {
                            (delta_us as f64 / self.rate) as u64
                        } else {
                            delta_us as u64
                        };
                        Duration::from_micros(scaled_us)
                    })
                    .unwrap_or(WORKER_SHORT_WAIT);
                self.shared
                    .wait_timeout(next_video_wait.min(WORKER_SHORT_WAIT));
            }
        }
    }
}

fn coalesce_audio_group_keyframes(frames: &mut [CodedFrame]) {
    let mut in_group = 0usize;
    let mut prev_end_dts: Option<i64> = None;
    for frame in frames.iter_mut() {
        let discontinuous = prev_end_dts.is_some_and(|prev| {
            frame.dts_us < prev || frame.dts_us.saturating_sub(prev) > DISCONTINUITY_THRESHOLD_US
        });
        if in_group == 0 || in_group >= MSE_AUDIO_GROUP_COALESCE_FRAMES || discontinuous {
            frame.is_keyframe = true;
            in_group = 1;
        } else {
            frame.is_keyframe = false;
            in_group += 1;
        }
        prev_end_dts = Some(frame.dts_us.saturating_add(frame.duration_us.max(0)));
    }
}

fn drain_webm_samples(
    demuxer: &mut WebmDemuxer,
    mse: &mut RustMseEngine,
    video_track_number: Option<u64>,
    audio_track_number: Option<u64>,
) {
    let video_nominal_us = video_track_number.and_then(|num| {
        demuxer
            .tracks()?
            .find_by_number(num)?
            .default_duration_ns
            .and_then(|ns| i64::try_from(ns / 1_000).ok())
            .filter(|&us| us > 0)
    });
    let audio_nominal_us = audio_track_number.and_then(|num| {
        demuxer
            .tracks()?
            .find_by_number(num)?
            .default_duration_ns
            .and_then(|ns| i64::try_from(ns / 1_000).ok())
            .filter(|&us| us > 0)
    });
    let mut video_frames = Vec::new();
    let mut audio_frames = Vec::new();
    while let Ok(Some(sample)) = demuxer.next_sample() {
        if Some(sample.track_id) == video_track_number {
            video_frames.push(demux_sample_to_coded_frame(sample, false));
        } else if Some(sample.track_id) == audio_track_number {
            audio_frames.push(demux_sample_to_coded_frame(sample, true));
        }
    }
    if !video_frames.is_empty() {
        infer_missing_frame_durations(&mut video_frames, video_nominal_us, false);
        let _ = mse.append_video_frames(video_frames, 0, (0, i64::MAX));
    }
    if !audio_frames.is_empty() {
        infer_missing_frame_durations(&mut audio_frames, audio_nominal_us, true);
        coalesce_audio_group_keyframes(&mut audio_frames);
        let _ = mse.append_audio_frames(audio_frames, 0, (0, i64::MAX));
    }
}

fn drain_fmp4_samples(
    demuxer: &mut Fmp4Demuxer,
    mse: &mut RustMseEngine,
    video_track_id: Option<u32>,
    audio_track_id: Option<u32>,
) {
    let mut video_frames = Vec::new();
    let mut audio_frames = Vec::new();
    while let Ok(Some(sample)) = demuxer.next_sample() {
        let tid = u32::try_from(sample.track_id).ok();
        if video_track_id.is_some() && tid == video_track_id {
            video_frames.push(demux_sample_to_coded_frame(sample, false));
        } else if audio_track_id.is_some() && tid == audio_track_id {
            audio_frames.push(demux_sample_to_coded_frame(sample, true));
        }
    }
    if !video_frames.is_empty() {
        infer_missing_frame_durations(&mut video_frames, None, false);
        let _ = mse.append_video_frames(video_frames, 0, (0, i64::MAX));
    }
    if !audio_frames.is_empty() {
        infer_missing_frame_durations(&mut audio_frames, None, true);
        coalesce_audio_group_keyframes(&mut audio_frames);
        let _ = mse.append_audio_frames(audio_frames, 0, (0, i64::MAX));
    }
}

fn run_worker(init: WorkerInit) {
    let WorkerInit {
        backend,
        initial_metadata,
        video,
        audio,
        audio_out,
        renderer,
        audio_renderer,
        observer,
        shared,
    } = init;
    let (stopped, paused, rate, audio_enabled, video_enabled, eos) = {
        let c = lock_or_recover(&shared.inner);
        (
            c.stopped,
            c.paused,
            c.playback_rate,
            c.audio_enabled,
            c.video_enabled,
            c.eos,
        )
    };
    if stopped {
        shared.live_worker_bytes.store(0, Ordering::Relaxed);
        return;
    }
    let needs_preroll = video.is_some();
    let mut engine = RustEngine {
        backend,
        video,
        audio,
        audio_out,
        renderer,
        audio_renderer,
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
        needs_preroll,
        pending_seek_event: None,
        playing: !paused,
        audio_suppressed_for_rate: false,
        last_position_emit: Instant::now(),
        eos_emitted: false,
        audio_enabled,
        video_enabled,
        buffered_dirty: true,
        last_eos_seen: eos,
        pending_data_scratch: VecDeque::new(),
        pending_mse_scratch: VecDeque::new(),
        video_sample_scratch: Vec::new(),
        audio_sample_scratch: Vec::new(),
        live_samples_scratch: Vec::new(),
        live_planes_scratch: Vec::new(),
        live_resample_scratch: Vec::new(),
        live_interleaved_scratch: Vec::new(),
    };
    engine.refresh_live_worker_bytes();

    if let Some(metadata) = initial_metadata {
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
                log::warn!(
                    "RustMediaPlayer: audio output failed to start; continuing without sound"
                );
                engine.audio_out = None;
            }
        }
        engine.emit(PlayerEvent::StateChanged(if paused {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        }));
    }
    engine.run_loop();
}

// ---------------------------------------------------------------------------
// Container preparation helpers (`Mp4Demuxer`, `WebmDemuxer`, `Fmp4Demuxer`,
// and standalone Symphonia audio containers)
// ---------------------------------------------------------------------------

struct PreparedBackend {
    backend: DemuxBackend,
    metadata: Metadata,
    video: Option<VideoState>,
    audio: Option<AudioState>,
}

fn prepare_progressive_mp4(
    mut demuxer: Mp4Demuxer,
) -> Result<PreparedBackend, (String, Mp4Demuxer)> {
    let tracks = match demuxer.tracks() {
        Ok(tracks) => tracks.to_vec(),
        Err(err) => return Err((err.to_string(), demuxer)),
    };
    let mut metadata = match demuxer.metadata() {
        Ok(metadata) => metadata,
        Err(err) => return Err((err.to_string(), demuxer)),
    };

    let mut selected_video: Option<(ProgressiveTrack, i64, VideoStreamConfig)> = None;
    let mut selected_audio: Option<(ProgressiveTrack, i64, AudioStreamConfig)> = None;
    let mut last_video_err: Option<String> = None;
    let mut last_audio_err: Option<String> = None;

    {
        let raw_bytes = demuxer.buffered_bytes();
        let Some(context) = demuxer.context() else {
            return Err(("missing mp4parse context".to_owned(), demuxer));
        };
        for info in &tracks {
            let Some(raw_track) = context.tracks.get(info.index) else {
                return Err((
                    "track index missing from mp4parse context".to_owned(),
                    demuxer,
                ));
            };
            match info.kind {
                TrackKind::Video if selected_video.is_none() => {
                    if info.timescale == 0 || info.sample_count == 0 {
                        continue;
                    }
                    let cfg = match &info.codec_config {
                        Some(TrackCodecConfig::Avc {
                            avcc,
                            width,
                            height,
                        }) if !avcc.is_empty() && *width > 0 && *height > 0 => {
                            Ok(VideoStreamConfig::H264 {
                                avcc: avcc.clone(),
                                width: *width,
                                height: *height,
                            })
                        },
                        _ => {
                            // Try `mp4parse` AV1 config, then fall back to raw
                            // ISO BMFF `stsd` atom extraction (HEVC / VP9 / AV1).
                            let av1_from_ctx = raw_track
                                .stsd
                                .as_ref()
                                .and_then(|stsd| stsd.descriptions.iter().next())
                                .and_then(|entry| match entry {
                                    mp4parse::SampleEntry::Video(video) => {
                                        match &video.codec_specific {
                                            mp4parse::VideoCodecSpecific::AV1Config(av1)
                                                if !av1.raw_config.is_empty() =>
                                            {
                                                Some(VideoStreamConfig::Av1 {
                                                    av1c: av1.raw_config.iter().copied().collect(),
                                                    width: u32::from(video.width),
                                                    height: u32::from(video.height),
                                                })
                                            },
                                            _ => None,
                                        }
                                    },
                                    _ => None,
                                });
                            av1_from_ctx
                                .or_else(|| extract_mp4_video_config(raw_bytes, info.track_id))
                                .ok_or_else(|| {
                                    format!("unsupported MP4 video codec {}", info.codec)
                                })
                        },
                    };
                    match cfg {
                        Ok(cfg) => {
                            let (w, h) = cfg.dimensions();
                            if metadata.width == 0 && w > 0 {
                                metadata.width = w;
                            }
                            if metadata.height == 0 && h > 0 {
                                metadata.height = h;
                            }
                            if metadata.video_tracks.is_empty()
                                || metadata.video_tracks.iter().all(|t| t == "unknown")
                            {
                                metadata.video_tracks = vec![cfg.codec_label().to_owned()];
                            }
                            let media_time_us =
                                media_time_offset_us(info.media_time, info.timescale);
                            selected_video = Some((
                                ProgressiveTrack {
                                    index: info.index,
                                    timescale: info.timescale,
                                },
                                media_time_us,
                                cfg,
                            ));
                        },
                        Err(err) => last_video_err = Some(err),
                    }
                },
                TrackKind::Audio if selected_audio.is_none() => {
                    if info.timescale == 0 || info.sample_count == 0 {
                        continue;
                    }
                    let audio_entry = raw_track
                        .stsd
                        .as_ref()
                        .and_then(|stsd| stsd.descriptions.iter().next())
                        .and_then(|entry| match entry {
                            mp4parse::SampleEntry::Audio(a) => Some(a),
                            _ => None,
                        });
                    let cfg = match &info.codec_config {
                        Some(TrackCodecConfig::Aac {
                            decoder_specific_config,
                            sample_rate,
                            channels,
                        }) if !decoder_specific_config.is_empty()
                            && *sample_rate > 0
                            && *channels > 0 =>
                        {
                            let is_lc = audio_entry.is_some_and(|a| {
                                matches!(
                                    &a.codec_specific,
                                    mp4parse::AudioCodecSpecific::ES_Descriptor(esds)
                                        if is_aac_lc_config(
                                            esds.audio_object_type,
                                            esds.extended_audio_object_type,
                                            decoder_specific_config,
                                        )
                                )
                            });
                            if is_lc {
                                Ok(AudioStreamConfig::Aac {
                                    asc: decoder_specific_config.clone(),
                                    sample_rate: *sample_rate,
                                    channels: *channels,
                                })
                            } else {
                                Err("unsupported non-AAC-LC audio profile (e.g. HE-AAC)".to_owned())
                            }
                        },
                        _ => match audio_entry {
                            Some(a) if a.codec_type == mp4parse::CodecType::MP3 => {
                                Ok(AudioStreamConfig::Mp3 {
                                    sample_rate: a.samplerate.round().max(8_000.0) as u32,
                                    channels: a.channelcount.clamp(1, u32::from(u16::MAX)) as u16,
                                })
                            },
                            Some(a) if a.codec_type == mp4parse::CodecType::FLAC => {
                                let streaminfo = match &a.codec_specific {
                                    mp4parse::AudioCodecSpecific::FLACSpecificBox(flac) => flac
                                        .blocks
                                        .iter()
                                        .find(|b| b.block_type == 0)
                                        .map(|b| b.data.iter().copied().collect::<Vec<u8>>()),
                                    _ => None,
                                }
                                .or_else(|| {
                                    extract_mp4_audio_atom(raw_bytes, info.track_id, *b"dfLa")
                                        .and_then(|dfla| {
                                            // FullBox(4) + block_header(4) + STREAMINFO(34).
                                            dfla.get(8..42).map(|s| s.to_vec())
                                        })
                                })
                                .unwrap_or_default();
                                Ok(AudioStreamConfig::Flac {
                                    extra_data: streaminfo,
                                    sample_rate: a.samplerate.round().max(8_000.0) as u32,
                                    channels: a.channelcount.clamp(1, u32::from(u16::MAX)) as u16,
                                })
                            },
                            Some(a) if a.codec_type == mp4parse::CodecType::ALAC => {
                                let cookie =
                                    extract_mp4_audio_atom(raw_bytes, info.track_id, *b"alac")
                                        .and_then(|raw| raw.get(4..).map(|s| s.to_vec()))
                                        .unwrap_or_default();
                                Ok(AudioStreamConfig::Alac {
                                    extra_data: cookie,
                                    sample_rate: a.samplerate.round().max(8_000.0) as u32,
                                    channels: a.channelcount.clamp(1, u32::from(u16::MAX)) as u16,
                                })
                            },
                            Some(a) if a.codec_type == mp4parse::CodecType::Opus => {
                                let dops =
                                    extract_mp4_audio_atom(raw_bytes, info.track_id, *b"dOps")
                                        .unwrap_or_default();
                                Ok(AudioStreamConfig::Opus {
                                    extra_data: dops,
                                    sample_rate: 48_000,
                                    channels: a.channelcount.clamp(1, u32::from(u16::MAX)) as u16,
                                })
                            },
                            _ => Err(format!("unsupported MP4 audio codec {}", info.codec)),
                        },
                    };
                    match cfg {
                        Ok(cfg) => {
                            let media_time_us =
                                media_time_offset_us(info.media_time, info.timescale);
                            selected_audio = Some((
                                ProgressiveTrack {
                                    index: info.index,
                                    timescale: info.timescale,
                                },
                                media_time_us,
                                cfg,
                            ));
                        },
                        Err(err) => last_audio_err = Some(err),
                    }
                },
                _ => {},
            }
        }
    }

    // Drop duplicate `mp4parse::MediaContext` raw vectors immediately now that
    // track codec configs have been extracted.
    demuxer.drop_context();

    let mut video_state: Option<VideoState> = None;
    let mut video_track: Option<ProgressiveTrack> = None;
    if let Some((track, media_time_us, cfg)) = selected_video {
        match RustVideoDecoder::new(&cfg) {
            Ok(decoder) => {
                video_track = Some(track);
                video_state = Some(VideoState {
                    config: cfg,
                    decoder,
                    media_time_us,
                    eos: false,
                    flushed: false,
                    queue: Vec::new(),
                    last_dts_us: -1,
                    drop_before_us: 0,
                });
            },
            Err(err) => last_video_err = Some(err),
        }
    }

    let mut audio_state: Option<AudioState> = None;
    let mut audio_track: Option<ProgressiveTrack> = None;
    if let Some((track, media_time_us, cfg)) = selected_audio {
        let params = cfg.to_codec_parameters();
        match make_packet_audio_decoder(&params, false) {
            Ok(decoder) => {
                let ch = usize::from(cfg.channels().max(1));
                audio_track = Some(track);
                audio_state = Some(AudioState {
                    config: Some(cfg.clone()),
                    params,
                    decoder,
                    gapless: false,
                    media_time_us,
                    sample_rate: cfg.sample_rate().max(8_000),
                    channels: ch,
                    eos: false,
                    resampler: None,
                    drop_before_us: 0,
                    decoded_end_us: 0,
                    decode_planes: Vec::with_capacity(ch),
                    resample_planes: Vec::with_capacity(ch),
                    interleaved_scratch: Vec::new(),
                });
            },
            Err(err) => last_audio_err = Some(err),
        }
    }

    if video_state.is_none() && audio_state.is_none() {
        let err = last_video_err
            .or(last_audio_err)
            .unwrap_or_else(|| "MP4 has no decodable audio or video track".to_owned());
        return Err((err, demuxer));
    }

    Ok(PreparedBackend {
        backend: DemuxBackend::ProgressiveMp4 {
            demuxer,
            video_track,
            audio_track,
            cap_exceeded: false,
        },
        metadata,
        video: video_state,
        audio: audio_state,
    })
}

fn prepare_webm_from_demuxer(
    mut demuxer: WebmDemuxer,
    eos: bool,
) -> Result<Option<PreparedBackend>, String> {
    let Some(tracks) = demuxer.tracks().cloned() else {
        return Ok(None);
    };

    let mut video_track_number: Option<u64> = None;
    let mut audio_track_number: Option<u64> = None;
    let mut video_state: Option<VideoState> = None;
    let mut audio_state: Option<AudioState> = None;
    let mut video_tracks = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut last_err: Option<String> = None;

    for track in tracks.iter() {
        match track.kind {
            TrackKind::Video if video_state.is_none() => match webm_video_config(track) {
                Ok(cfg) => match RustVideoDecoder::new(&cfg) {
                    Ok(decoder) => {
                        let (w, h) = cfg.dimensions();
                        width = w;
                        height = h;
                        video_tracks.push(track.codec_id.clone());
                        video_track_number = Some(track.track_number);
                        video_state = Some(VideoState {
                            config: cfg,
                            decoder,
                            media_time_us: 0,
                            eos: false,
                            flushed: false,
                            queue: Vec::new(),
                            last_dts_us: -1,
                            drop_before_us: 0,
                        });
                    },
                    Err(err) => last_err = Some(err),
                },
                Err(err) => last_err = Some(err),
            },
            TrackKind::Audio if audio_state.is_none() => match webm_audio_config(track) {
                Ok(cfg) => {
                    let params = cfg.to_codec_parameters();
                    match make_packet_audio_decoder(&params, false) {
                        Ok(decoder) => {
                            let ch = usize::from(cfg.channels().max(1));
                            audio_tracks.push(track.codec_id.clone());
                            audio_track_number = Some(track.track_number);
                            audio_state = Some(AudioState {
                                config: Some(cfg.clone()),
                                params,
                                decoder,
                                gapless: false,
                                media_time_us: 0,
                                sample_rate: cfg.sample_rate().max(8_000),
                                channels: ch,
                                eos: false,
                                resampler: None,
                                drop_before_us: 0,
                                decoded_end_us: 0,
                                decode_planes: Vec::with_capacity(ch),
                                resample_planes: Vec::with_capacity(ch),
                                interleaved_scratch: Vec::new(),
                            });
                        },
                        Err(err) => last_err = Some(err),
                    }
                },
                Err(err) => last_err = Some(err),
            },
            _ => {},
        }
    }

    if video_state.is_none() && audio_state.is_none() {
        return Err(
            last_err.unwrap_or_else(|| "WebM has no decodable audio or video track".to_owned())
        );
    }

    let mut mse = RustMseEngine::new();
    mse.set_video_active(video_state.is_some());
    mse.set_audio_active(audio_state.is_some());
    if let Some(dur) = tracks.info.duration {
        mse.set_duration_us(Some(i64::try_from(dur.as_micros()).unwrap_or(i64::MAX)));
    }
    drain_webm_samples(
        &mut demuxer,
        &mut mse,
        video_track_number,
        audio_track_number,
    );
    if eos {
        mse.end_of_stream();
    }

    let duration = tracks.info.duration.or_else(|| {
        mse.duration_us()
            .map(|us| Duration::from_micros(us.max(0) as u64))
    });
    let metadata = Metadata {
        duration,
        width,
        height,
        format: tracks.doc_type,
        is_seekable: true,
        video_tracks,
        audio_tracks,
        is_live: false,
        title: tracks.info.title,
    };

    Ok(Some(PreparedBackend {
        backend: DemuxBackend::Webm {
            demuxer,
            mse,
            video_track_number,
            audio_track_number,
            video_cursor: TrackCursor::default(),
            audio_cursor: TrackCursor::default(),
        },
        metadata,
        video: video_state,
        audio: audio_state,
    }))
}

fn prepare_fmp4_from_demuxer(
    mut demuxer: Fmp4Demuxer,
    eos: bool,
) -> Result<Option<PreparedBackend>, (Option<Fmp4Demuxer>, String)> {
    if eos {
        let _ = demuxer.flush_segment();
    }
    let Some(init) = demuxer.init_segment().cloned() else {
        return Ok(None);
    };

    let mut video_track_id: Option<u32> = None;
    let mut audio_track_id: Option<u32> = None;
    let mut video_state: Option<VideoState> = None;
    let mut audio_state: Option<AudioState> = None;
    let mut video_tracks = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut last_err: Option<String> = None;

    for track in &init.tracks {
        match track.kind {
            TrackKind::Video if video_state.is_none() => match fmp4_video_config(track) {
                Ok(cfg) => match RustVideoDecoder::new(&cfg) {
                    Ok(decoder) => {
                        let (w, h) = cfg.dimensions();
                        width = w;
                        height = h;
                        video_tracks.push(track.codec.clone());
                        video_track_id = Some(track.track_id);
                        video_state = Some(VideoState {
                            config: cfg,
                            decoder,
                            media_time_us: 0,
                            eos: false,
                            flushed: false,
                            queue: Vec::new(),
                            last_dts_us: -1,
                            drop_before_us: 0,
                        });
                    },
                    Err(err) => last_err = Some(err),
                },
                Err(err) => last_err = Some(err),
            },
            TrackKind::Audio if audio_state.is_none() => match fmp4_audio_config(track) {
                Ok(cfg) => {
                    let params = cfg.to_codec_parameters();
                    match make_packet_audio_decoder(&params, false) {
                        Ok(decoder) => {
                            let ch = usize::from(cfg.channels().max(1));
                            audio_tracks.push(track.codec.clone());
                            audio_track_id = Some(track.track_id);
                            audio_state = Some(AudioState {
                                config: Some(cfg.clone()),
                                params,
                                decoder,
                                gapless: false,
                                media_time_us: 0,
                                sample_rate: cfg.sample_rate().max(8_000),
                                channels: ch,
                                eos: false,
                                resampler: None,
                                drop_before_us: 0,
                                decoded_end_us: 0,
                                decode_planes: Vec::with_capacity(ch),
                                resample_planes: Vec::with_capacity(ch),
                                interleaved_scratch: Vec::new(),
                            });
                        },
                        Err(err) => last_err = Some(err),
                    }
                },
                Err(err) => last_err = Some(err),
            },
            _ => {},
        }
    }

    if video_state.is_none() && audio_state.is_none() {
        return Err((
            None,
            last_err.unwrap_or_else(|| "fMP4 has no decodable audio or video track".to_owned()),
        ));
    }

    let mut mse = RustMseEngine::new();
    mse.set_video_active(video_state.is_some());
    mse.set_audio_active(audio_state.is_some());
    if let Some(dur) = init.duration {
        mse.set_duration_us(Some(i64::try_from(dur.as_micros()).unwrap_or(i64::MAX)));
    }
    drain_fmp4_samples(&mut demuxer, &mut mse, video_track_id, audio_track_id);
    if eos {
        mse.end_of_stream();
    }

    let duration = init.duration.or_else(|| {
        mse.duration_us()
            .map(|us| Duration::from_micros(us.max(0) as u64))
    });
    let metadata = Metadata {
        duration,
        width,
        height,
        format: "fMP4".to_owned(),
        is_seekable: true,
        video_tracks,
        audio_tracks,
        is_live: false,
        title: None,
    };

    Ok(Some(PreparedBackend {
        backend: DemuxBackend::Fmp4 {
            demuxer,
            mse,
            video_track_id,
            audio_track_id,
            video_cursor: TrackCursor::default(),
            audio_cursor: TrackCursor::default(),
            flushed: eos,
        },
        metadata,
        video: video_state,
        audio: audio_state,
    }))
}

fn prepare_symphonia_audio(mut bytes: Vec<u8>) -> Result<PreparedBackend, String> {
    bytes.shrink_to_fit();
    let source_bytes = bytes.capacity();
    let hint = build_probe_hint(&bytes);
    let mss = MediaSourceStream::new(
        Box::new(CursorSource(Cursor::new(bytes))),
        Default::default(),
    );
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| format!("Symphonia format probe failed: {err}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| "audio container has no audio track".to_owned())?;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| "audio track missing codec parameters".to_owned())?
        .clone();
    let track_id = track.id;
    let time_base = track.time_base;
    let sample_rate = codec_params.sample_rate.unwrap_or(44_100).max(8_000);
    let channels = codec_params
        .channels
        .as_ref()
        .map_or(2, Channels::count)
        .max(1);
    let duration = time_base
        .and_then(|tb| track.duration.and_then(|dur| tb.calc_duration(dur)))
        .or_else(|| {
            track.num_frames.and_then(|n| {
                let micros = u128::from(n) * 1_000_000 / u128::from(sample_rate);
                u64::try_from(micros).ok().map(Time::from_micros_u64)
            })
        })
        .and_then(|t| {
            let ns = u64::try_from(t.as_nanos()).ok()?;
            Some(Duration::from_nanos(ns))
        });

    let decoder = make_packet_audio_decoder(&codec_params, true)?;
    let format_name = format.format_info().short_name.to_owned();
    let codec_label = format!("{}", codec_params.codec);

    let metadata = Metadata {
        duration,
        width: 0,
        height: 0,
        format: format_name,
        is_seekable: true,
        video_tracks: Vec::new(),
        audio_tracks: vec![codec_label],
        is_live: false,
        title: None,
    };

    Ok(PreparedBackend {
        backend: DemuxBackend::SymphoniaAudio {
            format,
            track_id,
            time_base,
            source_bytes,
        },
        metadata,
        video: None,
        audio: Some(AudioState {
            config: None,
            params: codec_params,
            decoder,
            gapless: true,
            media_time_us: 0,
            sample_rate,
            channels,
            eos: false,
            resampler: None,
            drop_before_us: 0,
            decoded_end_us: 0,
            decode_planes: Vec::with_capacity(channels),
            resample_planes: Vec::with_capacity(channels),
            interleaved_scratch: Vec::new(),
        }),
    })
}

// ---------------------------------------------------------------------------
// `RustMediaPlayer`
// ---------------------------------------------------------------------------

/// Single-buffer progressive container probe state: holds at most ONE raw byte
/// buffer or ONE incremental streaming demuxer (never duplicating bytes across
/// both `Vec<u8>` and `Mp4Demuxer`).
enum UndecidedProbe {
    /// Leading `< 16` bytes awaiting magic-byte classification.
    Sniffing(Vec<u8>),
    /// Progressive ISO BMFF (`Mp4Demuxer` owns the single buffer).
    Mp4(Mp4Demuxer),
    /// Incremental streaming WebM/Matroska demuxer (compacts parsed clusters).
    Webm {
        demuxer: WebmDemuxer,
        total_bytes: usize,
    },
    /// Incremental streaming fragmented MP4 demuxer.
    Fmp4 {
        demuxer: Fmp4Demuxer,
        total_bytes: usize,
    },
    /// Standalone audio container (MP3 / WAV / FLAC / Ogg / AIFF / CAF / ADTS).
    Audio(Vec<u8>),
}

impl UndecidedProbe {
    fn total_bytes(&self) -> usize {
        match self {
            Self::Sniffing(buf) | Self::Audio(buf) => buf.len(),
            Self::Mp4(demuxer) => demuxer.buffered_len(),
            Self::Webm { total_bytes, .. } | Self::Fmp4 { total_bytes, .. } => *total_bytes,
        }
    }

    fn heap_size_bytes(&self) -> usize {
        match self {
            Self::Sniffing(buf) | Self::Audio(buf) => buf.capacity(),
            Self::Mp4(demuxer) => demuxer.heap_size_bytes(),
            Self::Webm { demuxer, .. } => demuxer.heap_size_bytes(),
            Self::Fmp4 { demuxer, .. } => demuxer.heap_size_bytes(),
        }
    }
}

enum PlayerState {
    Undecided(UndecidedProbe),
    Running { worker: Option<JoinHandle<()>> },
    Stopped,
}

/// Pure-Rust [`Player`] implementation for `servo-media-rust` (zero GStreamer /
/// GLib).
pub struct RustMediaPlayer {
    id: usize,
    context_id: ClientContextId,
    backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
    stream_type: StreamType,
    observer: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    shared: Arc<Shared>,
    state: Mutex<PlayerState>,
}

impl RustMediaPlayer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: usize,
        context_id: ClientContextId,
        backend_chan: Arc<Mutex<Sender<BackendMsg>>>,
        stream_type: StreamType,
        event_sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    ) -> Self {
        let observer = Arc::new(Mutex::new(event_sender));
        let shared = Arc::new(Shared::new(stream_type));

        let initial_state = match stream_type {
            StreamType::Seekable => {
                let _ = lock_or_recover(&observer).send(PlayerEvent::NeedData);
                PlayerState::Undecided(UndecidedProbe::Sniffing(Vec::new()))
            },
            StreamType::MediaSource => {
                let init = WorkerInit {
                    backend: DemuxBackend::Mse {
                        streams: FxHashMap::default(),
                        mse: RustMseEngine::new(),
                        video_cursor: TrackCursor::default(),
                        audio_cursor: TrackCursor::default(),
                        metadata_emitted: false,
                        video_codec_label: None,
                        audio_codec_label: None,
                    },
                    initial_metadata: None,
                    video: None,
                    audio: None,
                    audio_out: None,
                    renderer: video_renderer.clone(),
                    audio_renderer: audio_renderer.clone(),
                    observer: observer.clone(),
                    shared: shared.clone(),
                };
                match thread::Builder::new()
                    .name("RustMediaPlayerMSE".to_owned())
                    .spawn(move || run_worker(init))
                {
                    Ok(handle) => PlayerState::Running {
                        worker: Some(handle),
                    },
                    Err(err) => {
                        let _ = lock_or_recover(&observer).send(PlayerEvent::Error(format!(
                            "failed to spawn MSE player worker: {err}"
                        )));
                        PlayerState::Stopped
                    },
                }
            },
            StreamType::Stream => {
                let init = WorkerInit {
                    backend: DemuxBackend::LiveStream {
                        metadata_emitted: false,
                        resampler: None,
                    },
                    initial_metadata: None,
                    video: None,
                    audio: None,
                    audio_out: None,
                    renderer: video_renderer.clone(),
                    audio_renderer: audio_renderer.clone(),
                    observer: observer.clone(),
                    shared: shared.clone(),
                };
                match thread::Builder::new()
                    .name("RustMediaPlayerStream".to_owned())
                    .spawn(move || run_worker(init))
                {
                    Ok(handle) => PlayerState::Running {
                        worker: Some(handle),
                    },
                    Err(err) => {
                        let _ = lock_or_recover(&observer).send(PlayerEvent::Error(format!(
                            "failed to spawn live stream worker: {err}"
                        )));
                        PlayerState::Stopped
                    },
                }
            },
        };

        Self {
            id,
            context_id,
            backend_chan,
            stream_type,
            observer,
            video_renderer,
            audio_renderer,
            shared,
            state: Mutex::new(initial_state),
        }
    }

    fn take_undecided(state: &mut PlayerState) -> Option<UndecidedProbe> {
        if !matches!(&*state, PlayerState::Undecided(_)) {
            return None;
        }
        match std::mem::replace(state, PlayerState::Stopped) {
            PlayerState::Undecided(probe) => Some(probe),
            _ => None,
        }
    }

    fn fail_with_error(&self, slot: &mut PlayerState, reason: String) {
        log::warn!("RustMediaPlayer: {reason}");
        *slot = PlayerState::Stopped;
        self.shared.live_worker_bytes.store(0, Ordering::Relaxed);
        let _ = lock_or_recover(&self.observer).send(PlayerEvent::Error(reason));
    }

    fn launch_prepared(
        &self,
        slot: &mut PlayerState,
        prepared: PreparedBackend,
        buffered_bytes_len: usize,
    ) {
        let PreparedBackend {
            backend,
            metadata,
            video,
            audio,
        } = prepared;
        let audio_out = if self.audio_renderer.is_none() {
            audio.as_ref().and_then(|audio| {
                AudioOutput::new(audio.sample_rate)
                    .map_err(|err| {
                        log::warn!(
                            "RustMediaPlayer: audio output unavailable ({err}); continuing without sound"
                        );
                        err
                    })
                    .ok()
            })
        } else {
            None
        };

        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.duration = metadata.duration;
            c.buffered_end_secs = match (metadata.duration, c.input_size) {
                (Some(duration), _) if c.eos => duration.as_secs_f64(),
                (Some(duration), Some(size)) if size > 0 => {
                    duration.as_secs_f64()
                        * (buffered_bytes_len as f64 / size as f64).clamp(0.0, 1.0)
                },
                _ => 0.0,
            };
            if c.buffered_end_secs > 0.0 {
                c.buffered_ranges = vec![0.0..c.buffered_end_secs];
            }
            c.pending_data.clear();
            c.pending_data_bytes = 0;
            c.backpressured_data = false;
            c.stopped = false;
            let pending = c.pending_seek.take();
            if c.seek_request.is_none() {
                c.seek_request = pending;
            }
        }

        let init = WorkerInit {
            backend,
            initial_metadata: Some(metadata),
            video,
            audio,
            audio_out,
            renderer: self.video_renderer.clone(),
            audio_renderer: self.audio_renderer.clone(),
            observer: self.observer.clone(),
            shared: self.shared.clone(),
        };

        match thread::Builder::new()
            .name("RustMediaPlayer".to_owned())
            .spawn(move || run_worker(init))
        {
            Ok(handle) => {
                *slot = PlayerState::Running {
                    worker: Some(handle),
                };
            },
            Err(err) => {
                self.fail_with_error(
                    slot,
                    format!("failed to spawn RustMediaPlayer worker: {err}"),
                );
            },
        }
    }

    fn classify_sniff_buffer(raw: Vec<u8>) -> Result<UndecidedProbe, String> {
        let len = raw.len();
        if is_webm(&raw) {
            let mut demuxer = WebmDemuxer::new();
            demuxer
                .push(&raw)
                .map_err(|err| format!("WebM parse failed: {err}"))?;
            Ok(UndecidedProbe::Webm {
                demuxer,
                total_bytes: len,
            })
        } else if is_fmp4_media_segment(&raw) {
            let mut demuxer = Fmp4Demuxer::new();
            demuxer
                .push(&raw)
                .map_err(|err| format!("fMP4 demux failed: {err}"))?;
            Ok(UndecidedProbe::Fmp4 {
                demuxer,
                total_bytes: len,
            })
        } else if is_mp4(&raw) || is_fmp4_init_segment(&raw) {
            // Zero-copy handoff of the single `Vec<u8>` buffer to `Mp4Demuxer`.
            Ok(UndecidedProbe::Mp4(Mp4Demuxer::from_buffer(raw)))
        } else {
            Ok(UndecidedProbe::Audio(raw))
        }
    }

    fn try_decide_progressive(&self, slot: &mut PlayerState, eos: bool) {
        let input_size = lock_or_recover(&self.shared.inner).input_size;
        let known_size_fits =
            input_size.is_some_and(|size| size > 0 && size <= MAX_PROGRESSIVE_BUFFER_BYTES);

        // Step 1: Classify `Sniffing` once we have >= 16 magic bytes (or EOS).
        if let PlayerState::Undecided(UndecidedProbe::Sniffing(buf)) = &mut *slot {
            if buf.is_empty() {
                if eos {
                    self.fail_with_error(slot, "empty media stream".to_owned());
                }
                return;
            }
            if buf.len() < 16 && !eos {
                return;
            }
            let raw = std::mem::take(buf);
            match Self::classify_sniff_buffer(raw) {
                Ok(classified) => *slot = PlayerState::Undecided(classified),
                Err(err) => {
                    self.fail_with_error(slot, err);
                    return;
                },
            }
        }

        // Step 2: If `Mp4` discovers a fragmented MP4 (`mvex`/`moof` or EOF
        // without `stbl`), hand its buffer off zero-copy to `Fmp4Demuxer`.
        let switch_mp4_to_fmp4 =
            if let PlayerState::Undecided(UndecidedProbe::Mp4(mp4)) = &mut *slot {
                let parse_res = if eos {
                    mp4.finish().map(|()| true)
                } else {
                    mp4.try_parse()
                };
                match parse_res {
                    Ok(true) if known_size_fits || eos => false,
                    Ok(true) => return,
                    Ok(false) if !eos => return,
                    Ok(false) | Err(DemuxError::Unsupported(_)) => true,
                    Err(err) => {
                        if eos {
                            self.fail_with_error(slot, format!("MP4 parse failed: {err}"));
                        }
                        return;
                    },
                }
            } else {
                false
            };

        if switch_mp4_to_fmp4 {
            let Some(UndecidedProbe::Mp4(mp4)) = Self::take_undecided(slot) else {
                return;
            };
            let raw = mp4.into_buffer();
            let total_bytes = raw.len();
            let mut fmp4 = Fmp4Demuxer::new();
            if let Err(err) = fmp4.push(&raw) {
                drop(raw);
                self.fail_with_error(slot, format!("fMP4 demux failed: {err}"));
                return;
            }
            drop(raw);
            *slot = PlayerState::Undecided(UndecidedProbe::Fmp4 {
                demuxer: fmp4,
                total_bytes,
            });
        }

        // Step 3: Check readiness of the single active probe without re-parsing
        // from offset 0.
        let ready = match &*slot {
            PlayerState::Undecided(UndecidedProbe::Mp4(mp4)) => {
                mp4.is_ready() && (known_size_fits || eos)
            },
            PlayerState::Undecided(UndecidedProbe::Webm { demuxer, .. }) => {
                if demuxer.tracks().is_some() {
                    true
                } else if eos {
                    self.fail_with_error(slot, "WebM stream ended before Tracks header".to_owned());
                    return;
                } else {
                    false
                }
            },
            PlayerState::Undecided(UndecidedProbe::Fmp4 { demuxer, .. }) => {
                demuxer.init_segment().is_some() || eos
            },
            PlayerState::Undecided(UndecidedProbe::Audio(bytes)) => {
                eos || input_size.is_some_and(|s| bytes.len() as u64 >= s && s > 0)
            },
            _ => false,
        };
        if !ready {
            return;
        }

        let Some(probe) = Self::take_undecided(slot) else {
            return;
        };
        match probe {
            UndecidedProbe::Mp4(demuxer) => {
                let len = demuxer.buffered_len();
                match prepare_progressive_mp4(demuxer) {
                    Ok(prepared) => self.launch_prepared(slot, prepared, len),
                    Err((mp4_err, demuxer)) => {
                        if eos {
                            match prepare_symphonia_audio(demuxer.into_buffer()) {
                                Ok(prepared) => self.launch_prepared(slot, prepared, len),
                                Err(_) => self.fail_with_error(slot, mp4_err),
                            }
                        } else {
                            self.fail_with_error(slot, mp4_err);
                        }
                    },
                }
            },
            UndecidedProbe::Webm {
                demuxer,
                total_bytes,
            } => match prepare_webm_from_demuxer(demuxer, eos) {
                Ok(Some(prepared)) => self.launch_prepared(slot, prepared, total_bytes),
                Ok(None) => {
                    self.fail_with_error(slot, "WebM stream missing track metadata".to_owned())
                },
                Err(err) => self.fail_with_error(slot, err),
            },
            UndecidedProbe::Fmp4 {
                demuxer,
                total_bytes,
            } => match prepare_fmp4_from_demuxer(demuxer, eos) {
                Ok(Some(prepared)) => self.launch_prepared(slot, prepared, total_bytes),
                Ok(None) => {
                    self.fail_with_error(slot, "fMP4 stream missing init segment".to_owned())
                },
                Err((_, err)) => self.fail_with_error(slot, err),
            },
            UndecidedProbe::Audio(bytes) => {
                let len = bytes.len();
                match prepare_symphonia_audio(bytes) {
                    Ok(prepared) => self.launch_prepared(slot, prepared, len),
                    Err(err) => self.fail_with_error(slot, err),
                }
            },
            UndecidedProbe::Sniffing(_) => {},
        }
    }
}

impl Drop for RustMediaPlayer {
    fn drop(&mut self) {
        let old = {
            let mut slot = lock_or_recover(&self.state);
            std::mem::replace(&mut *slot, PlayerState::Stopped)
        };
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.live_audio_ring = None;
            c.live_video_ring = None;
            c.stopped = true;
            self.shared.cond.notify_all();
        }
        if let PlayerState::Running { mut worker } = old {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
        self.shared.live_worker_bytes.store(0, Ordering::Relaxed);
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
        let state_bytes = {
            let state = lock_or_recover(&self.state);
            match &*state {
                PlayerState::Undecided(probe) => probe.heap_size_bytes(),
                PlayerState::Running { .. } => {
                    self.shared.live_worker_bytes.load(Ordering::Relaxed)
                },
                PlayerState::Stopped => 0,
            }
        };
        state_bytes.saturating_add(self.shared.pending_heap_bytes())
    }
}

impl MediaInstance for RustMediaPlayer {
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

impl Player for RustMediaPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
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
        let mut c = lock_or_recover(&self.shared.inner);
        if !c.paused {
            c.paused = true;
            c.can_resume = true;
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn paused(&self) -> bool {
        lock_or_recover(&self.shared.inner).paused
    }

    fn can_resume(&self) -> bool {
        lock_or_recover(&self.shared.inner).can_resume
    }

    fn stop(&self) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.paused = true;
            c.can_resume = false;
            c.pending_data.clear();
            c.pending_data.shrink_to_fit();
            c.pending_data_bytes = 0;
            c.backpressured_data = false;
            c.pending_mse_cmds.clear();
            c.pending_mse_cmds.shrink_to_fit();
            c.pending_mse_bytes = 0;
            c.backpressured_mse_streams.clear();
            c.backpressured_mse_streams.shrink_to_fit();
            c.mse_stream_ids.clear();
            c.mse_stream_ids.shrink_to_fit();
            c.live_audio_ring = None;
            c.live_video_ring = None;
            c.live_only_stream_locked = false;
            c.seek_request = None;
            c.pending_seek = None;
            c.eos = false;
            c.duration = None;
            c.buffered_end_secs = 0.0;
            c.buffered_ranges.clear();
            c.buffered_ranges.shrink_to_fit();
            c.stopped = true;
            self.shared.cond.notify_all();
        }
        let was_running = matches!(&*state, PlayerState::Running { .. });
        if let PlayerState::Running { worker } = &mut *state {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
        self.shared.live_worker_bytes.store(0, Ordering::Relaxed);
        *state = PlayerState::Stopped;
        if was_running {
            let _ = lock_or_recover(&self.observer)
                .send(PlayerEvent::StateChanged(PlaybackState::Stopped));
        }
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        let state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        if !time.is_finite() || time < 0.0 {
            return Err(PlayerError::SeekOutOfRange);
        }
        let is_running = matches!(&*state, PlayerState::Running { .. });
        let mut c = lock_or_recover(&self.shared.inner);
        if !c.seekable {
            return Err(PlayerError::NonSeekableStream);
        }
        if let Some(duration) = c.duration {
            if time > duration.as_secs_f64() && self.stream_type != StreamType::MediaSource {
                return Err(PlayerError::SeekOutOfRange);
            }
        }
        if is_running {
            c.seek_request = Some(time);
        } else {
            c.pending_seek = Some(time);
        }
        self.shared.cond.notify_all();
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        let c = lock_or_recover(&self.shared.inner);
        if !c.seekable {
            return if !c.buffered_ranges.is_empty() {
                c.buffered_ranges.clone()
            } else {
                Vec::new()
            };
        }
        match c.duration {
            Some(duration) if duration.as_secs_f64() > 0.0 => vec![0.0..duration.as_secs_f64()],
            _ => Vec::new(),
        }
    }

    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        let mut c = lock_or_recover(&self.shared.inner);
        c.muted = muted;
        self.shared.cond.notify_all();
        Ok(())
    }

    fn muted(&self) -> bool {
        lock_or_recover(&self.shared.inner).muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        if volume.is_finite() {
            let mut c = lock_or_recover(&self.shared.inner);
            c.volume = volume.clamp(0.0, 1.0);
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn volume(&self) -> f64 {
        lock_or_recover(&self.shared.inner).volume
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.input_size = Some(size);
        }
        if matches!(&*state, PlayerState::Undecided(_)) {
            self.try_decide_progressive(&mut state, false);
        }
        self.shared.cond.notify_all();
        Ok(())
    }

    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
        lock_or_recover(&self.shared.inner).seekable = seekable;
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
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
        lock_or_recover(&self.shared.inner).playback_rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        if self.stream_type == StreamType::MediaSource {
            return Err(PlayerError::BufferPushFailed);
        }
        let mut state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Err(PlayerError::BufferPushFailed);
        }
        if matches!(&*state, PlayerState::Running { .. }) {
            if !data.is_empty() {
                let mut c = lock_or_recover(&self.shared.inner);
                if c.pending_data_bytes >= MAX_PENDING_DATA_BYTES
                    || (c.pending_data_bytes > 0
                        && c.pending_data_bytes.saturating_add(data.len()) > MAX_PENDING_DATA_BYTES)
                {
                    c.backpressured_data = true;
                    return Err(PlayerError::EnoughData);
                }
                c.pending_data_bytes = c.pending_data_bytes.saturating_add(data.len());
                c.pending_data.push_back(data);
                self.shared.cond.notify_all();
            }
            return Ok(());
        }

        if let PlayerState::Undecided(probe) = &mut *state {
            if probe.total_bytes().saturating_add(data.len()) as u64 > MAX_PROGRESSIVE_BUFFER_BYTES
            {
                let _ = Self::take_undecided(&mut state);
                self.fail_with_error(
                    &mut state,
                    format!(
                        "progressive media exceeds {} MiB pure-Rust buffer cap",
                        MAX_PROGRESSIVE_BUFFER_BYTES / (1024 * 1024)
                    ),
                );
                return Ok(());
            }
            match probe {
                UndecidedProbe::Sniffing(buf) => {
                    if buf.is_empty() {
                        *buf = data;
                    } else {
                        buf.extend_from_slice(&data);
                    }
                },
                UndecidedProbe::Mp4(mp4) => {
                    mp4.append_bytes(&data);
                },
                UndecidedProbe::Webm {
                    demuxer,
                    total_bytes,
                } => {
                    *total_bytes = total_bytes.saturating_add(data.len());
                    if let Err(err) = demuxer.push(&data) {
                        let _ = Self::take_undecided(&mut state);
                        self.fail_with_error(&mut state, format!("WebM parse failed: {err}"));
                        return Ok(());
                    }
                },
                UndecidedProbe::Fmp4 {
                    demuxer,
                    total_bytes,
                } => {
                    *total_bytes = total_bytes.saturating_add(data.len());
                    if let Err(err) = demuxer.push(&data) {
                        let _ = Self::take_undecided(&mut state);
                        self.fail_with_error(&mut state, format!("fMP4 demux failed: {err}"));
                        return Ok(());
                    }
                },
                UndecidedProbe::Audio(bytes) => {
                    if bytes.is_empty() {
                        *bytes = data;
                    } else {
                        bytes.extend_from_slice(&data);
                    }
                },
            }
        }
        self.try_decide_progressive(&mut state, false);
        Ok(())
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        let mut state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Ok(());
        }
        {
            let mut c = lock_or_recover(&self.shared.inner);
            c.eos = true;
            if self.stream_type == StreamType::MediaSource {
                c.pending_mse_cmds.push_back(MseCmd::EndOfStream);
            }
            self.shared.cond.notify_all();
        }
        if matches!(&*state, PlayerState::Undecided(_)) {
            self.try_decide_progressive(&mut state, true);
        }
        Ok(())
    }

    fn add_stream(&self, id: u64, mime: &str) -> Result<(), PlayerError> {
        if self.stream_type != StreamType::MediaSource {
            return Err(PlayerError::Backend(
                "add_stream requires StreamType::MediaSource".to_owned(),
            ));
        }
        let state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Err(PlayerError::Backend("player is stopped".to_owned()));
        }
        {
            let mut c = lock_or_recover(&self.shared.inner);
            if c.mse_stream_ids.len() >= MAX_MEDIA_SOURCE_STREAMS && !c.mse_stream_ids.contains(&id)
            {
                return Err(PlayerError::Backend(
                    "maximum MediaSource stream count reached".to_owned(),
                ));
            }
            c.mse_stream_ids.insert(id);
            c.pending_mse_cmds.push_back(MseCmd::AddStream {
                id,
                mime: mime.to_owned(),
            });
            self.shared.cond.notify_all();
        }
        drop(state);
        let _ = lock_or_recover(&self.observer).send(PlayerEvent::StreamNeedData(id));
        Ok(())
    }

    fn push_stream_data(&self, id: u64, data: &[u8]) -> Result<(), PlayerError> {
        if self.stream_type != StreamType::MediaSource {
            return Err(PlayerError::BufferPushFailed);
        }
        let state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Err(PlayerError::BufferPushFailed);
        }
        let mut c = lock_or_recover(&self.shared.inner);
        if !c.mse_stream_ids.contains(&id) {
            return Err(PlayerError::BufferPushFailed);
        }
        if !data.is_empty() {
            if c.pending_mse_bytes >= MAX_PENDING_MSE_BYTES
                || (c.pending_mse_bytes > 0
                    && c.pending_mse_bytes.saturating_add(data.len()) > MAX_PENDING_MSE_BYTES)
            {
                c.backpressured_mse_streams.insert(id);
                return Err(PlayerError::EnoughData);
            }
            c.pending_mse_bytes = c.pending_mse_bytes.saturating_add(data.len());
            c.pending_mse_cmds.push_back(MseCmd::PushData {
                id,
                data: data.to_vec(),
            });
            self.shared.cond.notify_all();
        }
        Ok(())
    }

    fn remove_stream(&self, id: u64) -> Result<(), PlayerError> {
        if self.stream_type != StreamType::MediaSource {
            return Err(PlayerError::Backend(
                "remove_stream requires StreamType::MediaSource".to_owned(),
            ));
        }
        let state = lock_or_recover(&self.state);
        if matches!(&*state, PlayerState::Stopped) {
            return Err(PlayerError::Backend("player is stopped".to_owned()));
        }
        let mut c = lock_or_recover(&self.shared.inner);
        c.mse_stream_ids.remove(&id);
        c.backpressured_mse_streams.remove(&id);
        c.pending_mse_cmds.push_back(MseCmd::RemoveStream { id });
        self.shared.cond.notify_all();
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        let c = lock_or_recover(&self.shared.inner);
        if !c.buffered_ranges.is_empty() {
            return c.buffered_ranges.clone();
        }
        match c.duration {
            Some(duration) if c.buffered_end_secs > 0.0 => {
                let end = c.buffered_end_secs.min(duration.as_secs_f64());
                if end > 0.0 {
                    vec![0.0..end]
                } else {
                    Vec::new()
                }
            },
            _ => Vec::new(),
        }
    }

    fn set_stream(&self, stream: &MediaStreamId, only_stream: bool) -> Result<(), PlayerError> {
        if self.stream_type != StreamType::Stream {
            return Err(PlayerError::SetStreamFailed);
        }
        let Some(registered) = get_stream(stream) else {
            return Err(PlayerError::SetStreamFailed);
        };
        let (ty, audio_ring, video_ring) = {
            let guard = lock_or_recover(&registered);
            let Some(rust_stream) = guard.as_any().downcast_ref::<RustMediaStream>() else {
                return Err(PlayerError::SetStreamFailed);
            };
            (
                guard.ty(),
                rust_stream.audio_ring(),
                rust_stream.video_ring(),
            )
        };
        associate_stream_context(stream, self.context_id);
        let mut c = lock_or_recover(&self.shared.inner);
        if c.live_only_stream_locked {
            return Err(PlayerError::SetStreamFailed);
        }
        match ty {
            MediaStreamType::Audio => c.live_audio_ring = audio_ring,
            MediaStreamType::Video => c.live_video_ring = video_ring,
        }
        if only_stream {
            c.live_only_stream_locked = true;
        }
        self.shared.cond.notify_all();
        Ok(())
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, _stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        let mut c = lock_or_recover(&self.shared.inner);
        c.audio_enabled = enabled;
        self.shared.cond.notify_all();
        Ok(())
    }

    fn set_video_track(&self, _stream_index: i32, enabled: bool) -> Result<(), PlayerError> {
        let mut c = lock_or_recover(&self.shared.inner);
        c.video_enabled = enabled;
        self.shared.cond.notify_all();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RustVideoDecoder, TrackCursor, VideoStreamConfig, audio_params_support_rate, cts_to_us,
        demux_seek_time, edit_time_us, extract_mp4_video_config, infer_missing_frame_durations,
        insert_video_frame, is_aac_lc_config, media_time_offset_us, normalize_vp9_vpcc,
        prepare_progressive_mp4, rate_supports_audio, units_to_us,
    };
    use crate::rust_mse::{CodedFrame, TrackBuffer};
    use crate::video_toolbox::DecodedFrame;
    use servo_media_demux::Mp4Demuxer;
    use std::time::Duration;

    const AV1_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/av1.mp4");
    const H265_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/h265.mp4");
    const VP9_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/vp9.mp4");

    #[test]
    fn vp9_vpcc_normalizes_both_iso_and_webm_tlv() {
        // Already an ISO BMFF vpcC v1 FullBox -> returned unchanged.
        let iso = vec![1, 0, 0, 0, 0, 10, 0x82, 1, 1, 1, 0, 0];
        assert_eq!(normalize_vp9_vpcc(&iso), iso);

        // WebM V_VP9 TLV CodecPrivate -> converted to 12-byte vpcC v1 FullBox.
        let tlv = [1, 1, 2, 2, 1, 31, 3, 1, 10, 4, 1, 1];
        let normalized = normalize_vp9_vpcc(&tlv);
        assert_eq!(normalized.len(), 12);
        assert_eq!(&normalized[..4], &[1, 0, 0, 0]);
        assert_eq!(normalized[4], 2); // profile 2
        assert_eq!(normalized[5], 31); // level 31
        assert_eq!(normalized[6], (10 << 4) | (1 << 1)); // 10-bit, chroma 1

        // Empty WebM CodecPrivate -> valid 8-bit 4:2:0 default vpcC v1.
        let empty = normalize_vp9_vpcc(&[]);
        assert_eq!(empty.len(), 12);
        assert_eq!(&empty[..4], &[1, 0, 0, 0]);
    }

    #[test]
    fn extracts_hevc_vp9_and_av1_configs_from_wpt_mp4_fixtures() {
        assert!(matches!(
            extract_mp4_video_config(H265_MP4, None),
            Some(VideoStreamConfig::Hevc {
                width: 320,
                height: 240,
                ..
            })
        ));
        assert!(matches!(
            extract_mp4_video_config(VP9_MP4, None),
            Some(VideoStreamConfig::Vp9 {
                width: 320,
                height: 240,
                ..
            })
        ));
        assert!(matches!(
            extract_mp4_video_config(AV1_MP4, None),
            Some(VideoStreamConfig::Av1 {
                width: 320,
                height: 240,
                ..
            })
        ));
    }

    #[test]
    fn progressive_av1_mp4_prepares_and_decodes_cross_platform() {
        let demuxer = Mp4Demuxer::from_bytes(AV1_MP4).expect("av1.mp4 parses");
        let prepared = prepare_progressive_mp4(demuxer)
            .ok()
            .expect("av1.mp4 prepares");
        assert_eq!(prepared.metadata.width, 320);
        assert_eq!(prepared.metadata.height, 240);
        let mut video = prepared.video.expect("video state");
        let mut decoder = RustVideoDecoder::new(&video.config).expect("AV1 decoder opens");
        // Verify reset succeeds cleanly on both software and hardware paths.
        decoder.reset(&video.config).expect("reset succeeds");
        video.decoder.reset(&video.config).expect("reset succeeds");
    }

    #[test]
    fn track_cursor_traverses_gops_handles_seek_and_survives_eviction() {
        let mut track = TrackBuffer::new();
        let make = |pts: i64, kf: bool| CodedFrame {
            track_id: 1,
            pts_us: pts,
            dts_us: pts,
            duration_us: 1_000_000,
            is_keyframe: kf,
            data: vec![1u8; 64].into(),
        };
        track.append_frames(
            vec![make(0, true), make(1_000_000, false)],
            0,
            (0, i64::MAX),
        );
        track.append_frames(
            vec![make(2_000_000, true), make(3_000_000, false)],
            0,
            (0, i64::MAX),
        );

        let mut cursor = TrackCursor::default();
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 0);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 1_000_000);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 2_000_000);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 3_000_000);
        assert!(cursor.next_frame(&track, false).is_none());

        // Tail eviction must NOT rewind back to GOP 0 (t=0).
        track.remove_range(2_000_000, 4_000_000);
        assert!(cursor.next_frame(&track, false).is_none());

        // Out-of-order append with an unbuffered hole [2s, 4s) must wait when
        // not ended, pick up late middle segment [2s, 4s), or cross once ended.
        track.append_frames(
            vec![make(4_000_000, true), make(5_000_000, false)],
            0,
            (0, i64::MAX),
        );
        cursor.seek_to(0);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 0);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 1_000_000);
        assert!(cursor.next_frame(&track, false).is_none());
        assert_eq!(cursor.next_frame(&track, true).unwrap().pts_us, 4_000_000);

        // Seeking into middle of GOP at 4s starts from its keyframe.
        cursor.seek_to(4_500_000);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 4_000_000);
        assert_eq!(cursor.next_frame(&track, false).unwrap().pts_us, 5_000_000);

        // Zero-duration WebM samples infer durations from next-sample deltas.
        let mut zero_dur = vec![
            CodedFrame {
                track_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 0,
                is_keyframe: true,
                data: vec![1].into(),
            },
            CodedFrame {
                track_id: 1,
                pts_us: 20_000,
                dts_us: 20_000,
                duration_us: 0,
                is_keyframe: true,
                data: vec![2].into(),
            },
        ];
        infer_missing_frame_durations(&mut zero_dur, None, true);
        assert_eq!(zero_dur[0].duration_us, 20_000);
        assert_eq!(zero_dur[1].duration_us, 20_000);
    }

    #[test]
    fn timing_and_rate_helpers_behave_consistently() {
        assert_eq!(cts_to_us(24_000, 24_000), 1_000_000);
        assert_eq!(units_to_us(1024, 44_100), 23_219);
        assert_eq!(media_time_offset_us(Some(664), 10_000), 66_400);
        assert_eq!(edit_time_us(0, 66_400), -66_400);
        assert_eq!(
            demux_seek_time(Duration::from_micros(500_000), 66_400),
            Duration::from_micros(566_400)
        );
        assert!(rate_supports_audio(1.0));
        assert!(!rate_supports_audio(0.001));
        assert!(audio_params_support_rate(2, 44_100, 48_000, 1.0));
        assert!(!audio_params_support_rate(0, 44_100, 48_000, 1.0));
        assert!(is_aac_lc_config(Some(2), None, &[0x12, 0x10]));
        assert!(!is_aac_lc_config(Some(2), Some(5), &[0x12, 0x10]));

        let mut queue = Vec::new();
        let f = |pts_us| DecodedFrame {
            data: Vec::new(),
            width: 2,
            height: 2,
            pts_us,
        };
        insert_video_frame(&mut queue, 50_000, f(0));
        insert_video_frame(&mut queue, 50_000, f(33_000));
        insert_video_frame(&mut queue, 50_000, f(66_000));
        let pts: Vec<i64> = queue.iter().map(|fr| fr.pts_us).collect();
        assert_eq!(pts, vec![33_000, 66_000]);
    }
}
