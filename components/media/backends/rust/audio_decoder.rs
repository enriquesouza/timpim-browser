/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust multi-codec audio decoder (`symphonia 0.6.1`) and per-channel
//! `speexdsp-resampler` resampler with **zero** GStreamer or GLib fallback.
//!
//! Supports AAC, MP1/2/3, Vorbis, FLAC, WAV/AIFF/CAF PCM, ALAC, and ADPCM
//! across MP4/M4A, WebM/Matroska, Ogg, WAV, FLAC, AIFF, CAF, and ADTS
//! containers, including AAC gapless priming/padding trimming (`iTunSMPB`,
//! `Track::delay/padding`, and MP4 `elst` edit lists) and RFC 7845 `OpusHead`
//! / ISO BMFF `dOps` header parsing.
//!
//! Codecs not implemented by `symphonia 0.6.1` (such as Opus until a pure-Rust
//! Opus decoder crate is plugged into [`codec_registry`]) return an explicit,
//! honest error without ever falling back to GStreamer or C codecs.

use std::fmt;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::LazyLock;

use servo_media_audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use symphonia::core::audio::conv::IntoSample;
use symphonia::core::audio::sample::Sample;
use symphonia::core::audio::{Audio, AudioBuffer, GenericAudioBufferRef};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioCodecParameters, AudioDecoder as SymphoniaCodecDecoder,
    AudioDecoderOptions as SymphoniaDecoderOptions,
};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::{FORMAT_ID_ISOMP4, FORMAT_ID_MKV};
use symphonia::core::formats::{FormatId, FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, RawValue};

/// Speex resampler quality (0-10).
pub(crate) const RESAMPLER_QUALITY: usize = 5;
/// Safe sample-rate and ratio bounds for `speexdsp_resampler` (whose
/// `State::new` panics on zero rates/channels and overflows `u32` filter
/// arithmetic on extreme ratios).
pub(crate) const MIN_RESAMPLE_RATE: usize = 1;
pub(crate) const MAX_RESAMPLE_RATE: usize = 1_000_000;
pub(crate) const MAX_RESAMPLE_RATIO: usize = 64;
pub(crate) const MAX_RESAMPLE_CHANNELS: usize = 32;
/// Maximum input slice fed to a single `process_float` call so
/// `input.len() as u32` inside `speexdsp_resampler` can never truncate.
pub(crate) const MAX_RESAMPLER_INPUT_CHUNK: usize = 65_536;
/// Hard cap on consecutive resampler calls that emit output without consuming
/// input.
pub(crate) const MAX_RESAMPLER_DRAINS: usize = 32;
/// Hard cap on total resampled `f32` samples across all channels (~512 MiB) so
/// hostile metadata or huge inputs cannot trigger unbounded allocations.
const MAX_RESAMPLED_TOTAL_SAMPLES: usize = 128 * 1024 * 1024;

/// Nominal output sample rate of all Opus bitstreams (RFC 7845 §5.1).
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// RFC 7845 `OpusHead` identification header signature.
const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";
/// Minimum byte length of an RFC 7845 `OpusHead` header (channel mapping 0).
const OPUS_HEAD_MIN_LEN: usize = 19;
/// Minimum byte length of an ISO BMFF `dOps` box payload.
const OPUS_DOPS_MIN_LEN: usize = 11;

/// Container format sniffed from the leading bytes of an input buffer to guide
/// Symphonia's probe (including explicit Matroska/WebM detection).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioContainerKind {
    Mp4,
    Webm,
    Matroska,
    Ogg,
    Wav,
    Flac,
    Aiff,
    Caf,
    Unknown,
}

/// Sniff the container format of `data` from magic bytes (zero allocations,
/// panic-free).
pub fn sniff_audio_container(data: &[u8]) -> AudioContainerKind {
    if data.len() >= 4 && data[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return match ebml_doc_type(data) {
            Some(b"webm") | None => AudioContainerKind::Webm,
            Some(b"matroska") => AudioContainerKind::Matroska,
            Some(_) => AudioContainerKind::Unknown,
        };
    }
    if data.len() >= 4 && &data[..4] == b"OggS" {
        return AudioContainerKind::Ogg;
    }
    if data.len() >= 4 && &data[..4] == b"fLaC" {
        return AudioContainerKind::Flac;
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return AudioContainerKind::Wav;
    }
    if data.len() >= 12 && &data[..4] == b"FORM" && matches!(&data[8..12], b"AIFF" | b"AIFC") {
        return AudioContainerKind::Aiff;
    }
    if data.len() >= 4 && &data[..4] == b"caff" {
        return AudioContainerKind::Caf;
    }
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        return AudioContainerKind::Mp4;
    }
    AudioContainerKind::Unknown
}

fn ebml_doc_type(data: &[u8]) -> Option<&[u8]> {
    let header_end = if data.len() >= 5 && (data[4] & 0x80) != 0 {
        let header_len = usize::from(data[4] & 0x7F);
        5usize.saturating_add(header_len)
    } else {
        128
    };
    let prefix = &data[..data.len().min(header_end).min(128)];
    let mut i = 4;
    while i + 3 <= prefix.len() {
        if prefix[i] == 0x42 && prefix[i + 1] == 0x82 {
            let size_byte = prefix[i + 2];
            if (size_byte & 0x80) != 0 {
                let len = usize::from(size_byte & 0x7F);
                let start = i + 3;
                let end = start.checked_add(len)?;
                if end <= prefix.len() {
                    let mut slice = &prefix[start..end];
                    while slice.last() == Some(&0) {
                        slice = &slice[..slice.len() - 1];
                    }
                    return Some(slice);
                }
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Build a Symphonia probe [`Hint`] populated from [`sniff_audio_container`].
pub(crate) fn build_probe_hint(data: &[u8]) -> Hint {
    let mut hint = Hint::new();
    match sniff_audio_container(data) {
        AudioContainerKind::Webm => {
            hint.with_extension("webm").mime_type("audio/webm");
        },
        AudioContainerKind::Matroska => {
            hint.with_extension("mkv").mime_type("audio/x-matroska");
        },
        AudioContainerKind::Ogg => {
            hint.with_extension("ogg").mime_type("audio/ogg");
        },
        AudioContainerKind::Mp4 => {
            hint.with_extension("mp4").mime_type("audio/mp4");
        },
        AudioContainerKind::Wav => {
            hint.with_extension("wav").mime_type("audio/wav");
        },
        AudioContainerKind::Flac => {
            hint.with_extension("flac").mime_type("audio/flac");
        },
        AudioContainerKind::Aiff => {
            hint.with_extension("aiff").mime_type("audio/aiff");
        },
        AudioContainerKind::Caf => {
            hint.with_extension("caf").mime_type("audio/x-caf");
        },
        AudioContainerKind::Unknown => {},
    }
    hint
}

/// Errors encountered while parsing an RFC 7845 `OpusHead` or ISO BMFF `dOps`
/// configuration header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpusHeadError {
    TooShort,
    InvalidMagic,
    UnsupportedVersion(u8),
    InvalidChannelCount,
    UnsupportedMappingFamily(u8),
    InvalidMappingTable,
}

impl fmt::Display for OpusHeadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpusHeadError::TooShort => write!(f, "OpusHead header truncated"),
            OpusHeadError::InvalidMagic => write!(f, "missing OpusHead magic signature"),
            OpusHeadError::UnsupportedVersion(v) => {
                write!(f, "unsupported OpusHead version {v}")
            },
            OpusHeadError::InvalidChannelCount => write!(f, "invalid OpusHead channel count"),
            OpusHeadError::UnsupportedMappingFamily(fam) => {
                write!(f, "unsupported Opus channel mapping family {fam}")
            },
            OpusHeadError::InvalidMappingTable => write!(f, "invalid Opus channel mapping table"),
        }
    }
}

impl std::error::Error for OpusHeadError {}

/// Multi-stream channel mapping table present when `mapping_family != 0`
/// (RFC 7845 §5.1.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusChannelMapping {
    pub stream_count: u8,
    pub coupled_count: u8,
    pub mapping: Vec<u8>,
}

/// Parsed RFC 7845 §5.1 `OpusHead` identification header (also constructible
/// from an ISO BMFF `dOps` box payload via [`OpusHead::parse_dops`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusHead {
    pub version: u8,
    pub channel_count: u8,
    /// Leading samples at 48 kHz to discard from the start of decoded output.
    pub pre_skip: u16,
    /// Informational original input sample rate in Hz (Opus always decodes at
    /// [`OPUS_SAMPLE_RATE`]).
    pub input_sample_rate: u32,
    /// Signed Q7.8 dB output gain (`gain_db = output_gain / 256.0`).
    pub output_gain: i16,
    pub mapping_family: u8,
    pub channel_mapping: Option<OpusChannelMapping>,
}

impl OpusHead {
    /// Parse an RFC 7845 §5.1 little-endian `OpusHead` identification packet
    /// (Ogg Opus and WebM/Matroska `CodecPrivate`).
    pub fn parse(data: &[u8]) -> Result<Self, OpusHeadError> {
        if data.len() < OPUS_HEAD_MIN_LEN {
            return Err(OpusHeadError::TooShort);
        }
        if &data[..8] != OPUS_HEAD_MAGIC {
            return Err(OpusHeadError::InvalidMagic);
        }
        let version = data[8];
        if version == 0 || (version & 0xF0) != 0 {
            return Err(OpusHeadError::UnsupportedVersion(version));
        }
        let channel_count = data[9];
        let pre_skip = u16::from_le_bytes([data[10], data[11]]);
        let input_sample_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        let output_gain = i16::from_le_bytes([data[16], data[17]]);
        let mapping_family = data[18];

        Self::finish_parse(
            version,
            channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
            mapping_family,
            &data[OPUS_HEAD_MIN_LEN..],
        )
    }

    /// Parse an ISO BMFF `dOps` (`OpusSpecificBox`) payload (`version == 0`,
    /// big-endian fields).
    pub fn parse_dops(data: &[u8]) -> Result<Self, OpusHeadError> {
        if data.len() < OPUS_DOPS_MIN_LEN {
            return Err(OpusHeadError::TooShort);
        }
        let version = data[0];
        if version != 0 {
            return Err(OpusHeadError::UnsupportedVersion(version));
        }
        let channel_count = data[1];
        let pre_skip = u16::from_be_bytes([data[2], data[3]]);
        let input_sample_rate = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        let output_gain = i16::from_be_bytes([data[8], data[9]]);
        let mapping_family = data[10];

        Self::finish_parse(
            version,
            channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
            mapping_family,
            &data[OPUS_DOPS_MIN_LEN..],
        )
    }

    /// Parse Opus codec extra data from Ogg / WebM / Matroska / ISOMP4 (`dOps`).
    pub fn parse_extra_data(data: &[u8]) -> Result<Self, OpusHeadError> {
        if data.len() >= OPUS_HEAD_MIN_LEN && &data[..8] == OPUS_HEAD_MAGIC {
            if data[8] == 0 {
                return Self::parse_dops(&data[8..]);
            }
            return Self::parse(data);
        }
        Self::parse_dops(data)
    }

    fn finish_parse(
        version: u8,
        channel_count: u8,
        pre_skip: u16,
        input_sample_rate: u32,
        output_gain: i16,
        mapping_family: u8,
        tail: &[u8],
    ) -> Result<Self, OpusHeadError> {
        if channel_count == 0 {
            return Err(OpusHeadError::InvalidChannelCount);
        }

        let channel_mapping = match mapping_family {
            0 => {
                if channel_count > 2 {
                    return Err(OpusHeadError::InvalidChannelCount);
                }
                None
            },
            1 | 2 | 3 | 255 => {
                if mapping_family == 1 && channel_count > 8 {
                    return Err(OpusHeadError::InvalidChannelCount);
                }
                let expected_len = 2usize
                    .checked_add(usize::from(channel_count))
                    .ok_or(OpusHeadError::InvalidMappingTable)?;
                if tail.len() < expected_len {
                    return Err(OpusHeadError::TooShort);
                }
                let stream_count = tail[0];
                let coupled_count = tail[1];
                if stream_count == 0
                    || coupled_count > stream_count
                    || stream_count.checked_add(coupled_count).is_none()
                {
                    return Err(OpusHeadError::InvalidMappingTable);
                }
                let max_index = stream_count + coupled_count;
                let mapping = tail[2..expected_len].to_vec();
                if mapping.iter().any(|&idx| idx != 255 && idx >= max_index) {
                    return Err(OpusHeadError::InvalidMappingTable);
                }
                Some(OpusChannelMapping {
                    stream_count,
                    coupled_count,
                    mapping,
                })
            },
            other => return Err(OpusHeadError::UnsupportedMappingFamily(other)),
        };

        Ok(Self {
            version,
            channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
            mapping_family,
            channel_mapping,
        })
    }

    #[inline]
    pub fn pre_skip_samples(&self) -> usize {
        usize::from(self.pre_skip)
    }

    #[inline]
    pub fn output_gain_db(&self) -> f64 {
        f64::from(self.output_gain) / 256.0
    }

    #[inline]
    pub fn output_gain_linear(&self) -> f32 {
        if self.output_gain == 0 {
            return 1.0;
        }
        10.0_f64.powf(self.output_gain_db() / 20.0) as f32
    }

    pub fn trim_pre_skip(&self, channels: &mut [Vec<f32>]) {
        let skip = self.pre_skip_samples();
        if skip == 0 {
            return;
        }
        for channel in channels.iter_mut() {
            let cut = skip.min(channel.len());
            channel.drain(..cut);
        }
    }

    pub fn apply_output_gain(&self, channels: &mut [Vec<f32>]) {
        if self.output_gain == 0 {
            return;
        }
        let gain = self.output_gain_linear();
        for channel in channels.iter_mut() {
            for sample in channel.iter_mut() {
                *sample *= gain;
            }
        }
    }
}

/// Pure-Rust codec routing decision for a probed Symphonia audio track (zero
/// GStreamer fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioCodecRoute {
    /// Decoded by the built-in or registered [`CodecRegistry`] decoder
    /// (AAC, Vorbis, FLAC, MP1/2/3, PCM, ALAC, ADPCM, or a registered
    /// pure-Rust Opus decoder).
    SymphoniaRegistry,
    /// Opus bitstream with a parsed RFC 7845 [`OpusHead`]; returns an explicit
    /// unsupported-codec error until a pure-Rust Opus decoder crate is wired.
    OpusHook(OpusHead),
    /// Codec not supported by the pure-Rust registry; surfaces an explicit
    /// error to the caller.
    UnsupportedCodec(AudioCodecId),
}

/// Snapshot of a probed container + default audio track returned by
/// [`probe_audio_stream`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbedAudioTrack {
    pub container_kind: AudioContainerKind,
    pub format_id: FormatId,
    pub track_id: u32,
    pub route: AudioCodecRoute,
}

static CODEC_REGISTRY: LazyLock<CodecRegistry> = LazyLock::new(build_codec_registry);

fn build_codec_registry() -> CodecRegistry {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry
}

/// Access the shared pure-Rust Symphonia codec registry.
pub fn codec_registry() -> &'static CodecRegistry {
    &CODEC_REGISTRY
}

/// Decide how `codec_params` is handled in pure Rust.
pub fn route_audio_codec(codec_params: &AudioCodecParameters) -> AudioCodecRoute {
    if codec_registry()
        .get_audio_decoder(codec_params.codec)
        .is_some()
    {
        return AudioCodecRoute::SymphoniaRegistry;
    }
    if codec_params.codec == CODEC_ID_OPUS {
        if let Some(extra) = codec_params.extra_data.as_deref() {
            if let Ok(head) = OpusHead::parse_extra_data(extra) {
                return AudioCodecRoute::OpusHook(head);
            }
        }
    }
    AudioCodecRoute::UnsupportedCodec(codec_params.codec)
}

fn try_make_external_opus_decoder(
    head: &OpusHead,
    codec_params: &AudioCodecParameters,
) -> Option<Box<dyn SymphoniaCodecDecoder>> {
    let _ = (head, codec_params);
    None
}

/// Construct a packet-level Symphonia audio decoder from `codec_params`,
/// returning an explicit honest error for codecs not implemented in pure-Rust
/// `symphonia 0.6.1` (such as Opus).
pub(crate) fn make_packet_audio_decoder(
    codec_params: &AudioCodecParameters,
    gapless: bool,
) -> Result<Box<dyn SymphoniaCodecDecoder>, String> {
    match route_audio_codec(codec_params) {
        AudioCodecRoute::SymphoniaRegistry => codec_registry()
            .make_audio_decoder(
                codec_params,
                &SymphoniaDecoderOptions::default().gapless(gapless),
            )
            .map_err(|err| format!("Symphonia audio decoder init failed: {err}")),
        AudioCodecRoute::OpusHook(ref head) => try_make_external_opus_decoder(head, codec_params)
            .ok_or_else(|| {
                "Opus audio decoding is not yet implemented in pure-Rust symphonia 0.6.1".to_owned()
            }),
        AudioCodecRoute::UnsupportedCodec(id) => {
            if id == CODEC_ID_OPUS {
                Err(
                    "Opus audio decoding is not yet implemented in pure-Rust symphonia 0.6.1"
                        .to_owned(),
                )
            } else {
                Err(format!("unsupported pure-Rust audio codec {id}"))
            }
        },
    }
}

/// Probe `data` through Symphonia's registered container readers and return
/// container format, default audio track ID, and pure-Rust codec route.
pub fn probe_audio_stream(data: &[u8]) -> Result<ProbedAudioTrack, AudioDecoderError> {
    let container_kind = sniff_audio_container(data);
    let hint = build_probe_hint(data);
    let mss = MediaSourceStream::new(
        Box::new(CursorSource(Cursor::new(data.to_vec()))),
        Default::default(),
    );
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|_| AudioDecoderError::InvalidMediaFormat)?;
    let format_id = format.format_info().format;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or(AudioDecoderError::InvalidMediaFormat)?;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or(AudioDecoderError::InvalidMediaFormat)?;
    let route = route_audio_codec(codec_params);
    Ok(ProbedAudioTrack {
        container_kind,
        format_id,
        track_id: track.id,
        route,
    })
}

/// Validate resampler arguments before touching `speexdsp_resampler`.
pub(crate) fn validate_resample_params(
    channels: usize,
    in_rate: usize,
    out_rate: usize,
) -> Result<(), &'static str> {
    if channels == 0 || channels > MAX_RESAMPLE_CHANNELS {
        return Err("unsupported channel count for resampler");
    }
    if !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&in_rate)
        || !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&out_rate)
    {
        return Err("sample rate out of safe resampler range");
    }
    let (lo, hi) = if in_rate <= out_rate {
        (in_rate, out_rate)
    } else {
        (out_rate, in_rate)
    };
    if hi.div_ceil(lo) > MAX_RESAMPLE_RATIO {
        return Err("resampling ratio exceeds safe bound");
    }
    Ok(())
}

/// Panic-free wrapper over `speexdsp_resampler::State`.
///
/// Uses one mono resampler per channel (always passing channel index `0`) to
/// avoid upstream `speexdsp-resampler 0.1.0`'s multi-channel channel-0 filter
/// memory aliasing bug, validates all parameters up front, and never passes an
/// empty input slice to `process_float`.
pub(crate) struct AudioResampler {
    states: Vec<speexdsp_resampler::State>,
    scratch: Vec<f32>,
    channels: usize,
    in_rate: usize,
    out_rate: usize,
    has_processed: bool,
}

impl AudioResampler {
    pub(crate) fn new(
        channels: usize,
        in_rate: usize,
        out_rate: usize,
    ) -> Result<Self, &'static str> {
        validate_resample_params(channels, in_rate, out_rate)?;
        let mut states = Vec::with_capacity(channels);
        for _ in 0..channels {
            let state = speexdsp_resampler::State::new(1, in_rate, out_rate, RESAMPLER_QUALITY)
                .map_err(|_| "speexdsp_resampler creation failed")?;
            states.push(state);
        }
        Ok(Self {
            states,
            scratch: vec![0.0f32; 8192],
            channels,
            in_rate,
            out_rate,
            has_processed: false,
        })
    }

    #[inline]
    pub(crate) fn matches(&self, channels: usize, in_rate: usize, out_rate: usize) -> bool {
        self.channels == channels && self.in_rate == in_rate && self.out_rate == out_rate
    }

    pub(crate) fn reset(&mut self) {
        for state in &mut self.states {
            state.reset();
        }
        self.has_processed = false;
    }

    fn process_channel_into(
        state: &mut speexdsp_resampler::State,
        input: &[f32],
        in_rate: usize,
        out_rate: usize,
        scratch: &mut [f32],
        out: &mut Vec<f32>,
    ) -> Result<(), &'static str> {
        out.clear();
        if input.is_empty() || scratch.is_empty() {
            return Ok(());
        }
        let capacity = input
            .len()
            .saturating_mul(out_rate)
            .checked_div(in_rate)
            .unwrap_or(0)
            .saturating_add(512)
            .min(1_048_576);
        if out.capacity() < capacity {
            out.reserve(capacity - out.len());
        }
        let mut offset = 0usize;
        let mut dry_rounds = 0usize;
        while offset < input.len() {
            let end = offset
                .saturating_add(MAX_RESAMPLER_INPUT_CHUNK)
                .min(input.len());
            let slice = &input[offset..end];
            if slice.is_empty() {
                break;
            }
            match state.process_float(0, slice, scratch) {
                Ok((consumed, produced)) => {
                    let produced = produced.min(scratch.len());
                    out.extend_from_slice(&scratch[..produced]);
                    offset = offset.saturating_add(consumed.min(slice.len()));
                    if consumed == 0 && produced == 0 {
                        break;
                    }
                    if consumed == 0 {
                        dry_rounds += 1;
                        if dry_rounds > MAX_RESAMPLER_DRAINS {
                            log::warn!(
                                "servo-media-rust: resampler produced output without consuming \
                                 input for {MAX_RESAMPLER_DRAINS} rounds; dropping packet tail"
                            );
                            break;
                        }
                    } else {
                        dry_rounds = 0;
                    }
                },
                Err(_) => return Err("speexdsp_resampler process_float failed"),
            }
        }
        Ok(())
    }

    pub(crate) fn process_planar_into(
        &mut self,
        planes: &[Vec<f32>],
        out_planes: &mut Vec<Vec<f32>>,
    ) -> Result<(), &'static str> {
        if planes.len() != self.states.len() {
            return Err("resampler channel count mismatch");
        }
        out_planes.resize_with(planes.len(), Vec::new);
        if self.scratch.len() < 8192 {
            self.scratch.resize(8192, 0.0);
        }
        let mut any_non_empty = false;
        for ((state, plane), dst) in self
            .states
            .iter_mut()
            .zip(planes.iter())
            .zip(out_planes.iter_mut())
        {
            if plane.is_empty() {
                dst.clear();
                continue;
            }
            any_non_empty = true;
            Self::process_channel_into(
                state,
                plane,
                self.in_rate,
                self.out_rate,
                &mut self.scratch,
                dst,
            )?;
        }
        if any_non_empty {
            self.has_processed = true;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn process_planar(
        &mut self,
        planes: &[Vec<f32>],
    ) -> Result<Vec<Vec<f32>>, &'static str> {
        let mut out_planes = Vec::with_capacity(planes.len());
        self.process_planar_into(planes, &mut out_planes)?;
        Ok(out_planes)
    }

    pub(crate) fn flush_eos(&mut self) -> Result<Vec<Vec<f32>>, &'static str> {
        if !self.has_processed || self.states.is_empty() {
            return Ok(Vec::new());
        }
        let latency = self.states[0].get_input_latency().clamp(1, 4096);
        let silence_chunk = [0.0f32; 256];
        if self.scratch.len() < 8192 {
            self.scratch.resize(8192, 0.0);
        }
        let mut out_planes = Vec::with_capacity(self.states.len());
        for state in &mut self.states {
            let mut out = Vec::new();
            let mut remaining = latency;
            let mut tmp = Vec::new();
            while remaining > 0 {
                let take = remaining.min(silence_chunk.len());
                Self::process_channel_into(
                    state,
                    &silence_chunk[..take],
                    self.in_rate,
                    self.out_rate,
                    &mut self.scratch,
                    &mut tmp,
                )?;
                out.extend_from_slice(&tmp);
                remaining -= take;
            }
            out_planes.push(out);
        }
        self.reset();
        Ok(out_planes)
    }
}

#[derive(Default)]
pub struct RustAudioDecoder;

impl RustAudioDecoder {
    pub fn new() -> Self {
        Self
    }
}

/// Seekable in-memory `MediaSource` shared by `decodeAudioData` and standalone
/// audio playback in [`crate::player`].
pub(crate) struct CursorSource(pub(crate) Cursor<Vec<u8>>);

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

#[inline]
fn append_f32_planes(buf: &AudioBuffer<f32>, channels: &mut [Vec<f32>]) {
    for (index, channel) in channels.iter_mut().enumerate() {
        if let Some(plane) = buf.plane(index) {
            channel.extend_from_slice(plane);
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
        let key = tag.raw.key.as_str();
        let matches_key = key.eq_ignore_ascii_case("itunsmpb")
            || (key.len() >= 9
                && key.as_bytes()[key.len() - 9] == b':'
                && key[key.len() - 8..].eq_ignore_ascii_case("itunsmpb"));
        if !matches_key {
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

fn itunsmpb_trim(format: &mut Box<dyn FormatReader + '_>, track_id: u32) -> Option<GaplessTrim> {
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

fn mp4_find_box(data: &[u8], start: usize, end: usize, want: &[u8; 4]) -> Option<(usize, usize)> {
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

fn mp4_tkhd_track_id(data: &[u8], trak: (usize, usize)) -> Option<u32> {
    let (start, _) = mp4_find_box(data, trak.0, trak.1, b"tkhd")?;
    let id_offset = match data.get(start)? {
        1 => start.checked_add(20)?,
        _ => start.checked_add(12)?,
    };
    read_u32_be(data, id_offset)
}

fn mp4_is_audio_track(data: &[u8], mdia: (usize, usize)) -> bool {
    match mp4_find_box(data, mdia.0, mdia.1, b"hdlr") {
        Some((start, _)) => data.get(start + 8..start + 12) == Some(b"soun".as_slice()),
        None => true,
    }
}

#[derive(Clone, Copy)]
struct Mp4ElstTrack {
    track_id: Option<u32>,
    timescale: u64,
    media_time: u64,
}

fn mp4_trak_elst_entry(data: &[u8], trak: (usize, usize)) -> Option<(u64, u64)> {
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
        return Some((timescale, media_time as u64));
    }
    None
}

fn pre_extract_mp4_elst_tracks(data: &[u8]) -> Vec<Mp4ElstTrack> {
    let Some(moov) = mp4_find_box(data, 0, data.len(), b"moov") else {
        return Vec::new();
    };
    let mut audio_traks: Vec<Mp4ElstTrack> = Vec::new();
    let mut offset = moov.0;
    while offset < moov.1 {
        let Some((kind, body_start, box_end)) = mp4_box(data, offset, moov.1) else {
            break;
        };
        if kind == *b"trak" {
            let trak = (body_start, box_end);
            if let Some(mdia) = mp4_find_box(data, trak.0, trak.1, b"mdia") {
                if mp4_is_audio_track(data, mdia) {
                    let track_id = mp4_tkhd_track_id(data, trak);
                    let (timescale, media_time) = mp4_trak_elst_entry(data, trak).unwrap_or((0, 0));
                    audio_traks.push(Mp4ElstTrack {
                        track_id,
                        timescale,
                        media_time,
                    });
                }
            }
        }
        offset = box_end;
    }
    audio_traks
}

fn resolve_mp4_elst_priming(
    audio_traks: &[Mp4ElstTrack],
    source_rate: u32,
    track_id: u32,
) -> Option<u32> {
    if source_rate == 0 || audio_traks.is_empty() {
        return None;
    }
    let chosen = if audio_traks.len() == 1 {
        audio_traks.first()
    } else {
        audio_traks.iter().find(|t| t.track_id == Some(track_id))
    }?;
    if chosen.timescale == 0 || chosen.media_time == 0 {
        return None;
    }
    let samples = chosen
        .media_time
        .checked_mul(source_rate as u64)?
        .checked_add(chosen.timescale / 2)?
        / chosen.timescale;
    u32::try_from(samples).ok()
}

#[cfg(test)]
fn mp4_elst_priming(data: &[u8], source_rate: u32, track_id: u32) -> Option<u32> {
    let tracks = pre_extract_mp4_elst_tracks(data);
    resolve_mp4_elst_priming(&tracks, source_rate, track_id)
}

fn aac_gapless_trim(
    format: &mut Box<dyn FormatReader + '_>,
    track_id: u32,
    track_delay: Option<u32>,
    track_padding: Option<u32>,
    mp4_elst_tracks: &[Mp4ElstTrack],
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
    resolve_mp4_elst_priming(mp4_elst_tracks, source_rate, track_id).map(|priming| GaplessTrim {
        priming,
        padding: 0,
        total_samples: 0,
    })
}

pub(crate) fn apply_gapless_trim(channels: &mut [Vec<f32>], trim: GaplessTrim, source_rate: u32) {
    let priming = trim.priming as usize;
    let padding = trim.padding as usize;
    if priming == 0 && padding == 0 {
        return;
    }
    let len = channels.first().map_or(0, Vec::len);
    let max_sane = source_rate as usize;
    let stale_total = trim.total_samples > 0 && {
        let declared = trim
            .total_samples
            .saturating_add(u64::from(trim.priming))
            .saturating_add(u64::from(trim.padding));
        declared > len as u64 || (len as u64).saturating_sub(declared) >= 2048
    };
    if max_sane == 0
        || priming > max_sane
        || padding > max_sane
        || stale_total
        || channels
            .iter()
            .any(|channel| priming.saturating_add(padding) >= channel.len())
    {
        return;
    }
    for channel in channels.iter_mut() {
        channel.drain(..priming);
        let keep = channel.len().saturating_sub(padding);
        channel.truncate(keep);
    }
}

fn resample_single_channel(
    channel: &[f32],
    in_rate: usize,
    out_rate: usize,
    max_per_channel: usize,
    scratch: &mut [f32],
) -> Result<Vec<f32>, AudioDecoderError> {
    if channel.is_empty() {
        return Ok(Vec::new());
    }
    let expected_u128 = (channel.len() as u128)
        .saturating_mul(out_rate as u128)
        .div_ceil(in_rate as u128);
    let expected = usize::try_from(expected_u128).map_err(|_| {
        AudioDecoderError::Backend("resampled audio length overflows usize".to_owned())
    })?;
    if expected > max_per_channel {
        return Err(AudioDecoderError::Backend(
            "resampled audio exceeds memory cap".to_owned(),
        ));
    }
    let mut state = speexdsp_resampler::State::new(1, in_rate, out_rate, RESAMPLER_QUALITY)
        .map_err(|_| AudioDecoderError::Backend("resampler creation failed".to_owned()))?;
    let mut resampled = Vec::with_capacity(expected.saturating_add(1024));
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
            .process_float(0, slice, scratch)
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
            .process_float(0, &silence, scratch)
            .map_err(|_| AudioDecoderError::Backend("resampling failed".to_owned()))?;
        let produced = produced.min(scratch.len());
        resampled.extend_from_slice(&scratch[..produced]);
        guard += 1;
        if produced == 0 {
            break;
        }
    }
    resampled.truncate(expected);
    Ok(resampled)
}

/// Resample every channel independently using one mono `speexdsp_resampler`
/// state per channel, freeing each input channel's memory immediately after
/// resampling it so multi-channel resampling does not hold both full input and
/// full output PCM arrays simultaneously.
fn resample_planar_owned(
    mut channels: Vec<Vec<f32>>,
    in_rate: usize,
    out_rate: usize,
) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
    validate_resample_params(channels.len(), in_rate, out_rate)
        .map_err(|err| AudioDecoderError::Backend(err.to_owned()))?;

    let max_per_channel = MAX_RESAMPLED_TOTAL_SAMPLES / channels.len().max(1);
    let mut output = Vec::with_capacity(channels.len());
    let mut scratch = vec![0.0f32; 8192];
    for channel in &mut channels {
        let src = std::mem::take(channel);
        let resampled =
            resample_single_channel(&src, in_rate, out_rate, max_per_channel, &mut scratch)?;
        drop(src);
        output.push(resampled);
    }
    Ok(output)
}

/// Decode `data` fully in pure Rust into per-channel `f32` samples at
/// `target_rate`.
///
/// Accepts an owned `Vec<u8>` (zero-copy handoff into `MediaSourceStream`,
/// dropped before resampling) or a `&[u8]` slice.
pub fn decode_with_symphonia(
    data: impl Into<Vec<u8>>,
    target_rate: u32,
) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
    let data: Vec<u8> = data.into();
    let hint = build_probe_hint(&data);
    let mp4_elst_tracks = if sniff_audio_container(&data) == AudioContainerKind::Mp4 {
        pre_extract_mp4_elst_tracks(&data)
    } else {
        Vec::new()
    };
    let mss = MediaSourceStream::new(
        Box::new(CursorSource(Cursor::new(data))),
        Default::default(),
    );
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|_| AudioDecoderError::InvalidMediaFormat)?;
    let format_id = format.format_info().format;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or(AudioDecoderError::InvalidMediaFormat)?;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or(AudioDecoderError::InvalidMediaFormat)?;

    let opus_head = if codec_params.codec == CODEC_ID_OPUS {
        codec_params
            .extra_data
            .as_deref()
            .and_then(|extra| OpusHead::parse_extra_data(extra).ok())
    } else {
        None
    };

    let mut used_external_opus_hook = false;
    let mut decoder = match route_audio_codec(codec_params) {
        AudioCodecRoute::SymphoniaRegistry => codec_registry()
            .make_audio_decoder(codec_params, &SymphoniaDecoderOptions::default())
            .map_err(|_| AudioDecoderError::InvalidMediaFormat)?,
        AudioCodecRoute::OpusHook(ref head) => {
            used_external_opus_hook = true;
            try_make_external_opus_decoder(head, codec_params).ok_or_else(|| {
                AudioDecoderError::Backend(
                    "Opus audio decoding is not yet implemented in pure-Rust symphonia 0.6.1"
                        .to_owned(),
                )
            })?
        },
        AudioCodecRoute::UnsupportedCodec(id) => {
            return Err(AudioDecoderError::Backend(if id == CODEC_ID_OPUS {
                "Opus audio decoding is not yet implemented in pure-Rust symphonia 0.6.1".to_owned()
            } else {
                format!("unsupported pure-Rust audio codec {id}")
            }));
        },
    };

    let track_id = track.id;
    let is_aac = codec_params.codec == CODEC_ID_AAC;
    let is_opus = codec_params.codec == CODEC_ID_OPUS;
    let track_delay = track.delay;
    let track_padding = track.padding;
    let track_num_frames = track.num_frames;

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
        let spec = decoded.spec();
        let pkt_rate = spec.rate();
        let pkt_channels = spec.channels().count();
        if pkt_rate == 0 || pkt_channels == 0 || pkt_channels > MAX_RESAMPLE_CHANNELS {
            return Err(AudioDecoderError::InvalidMediaFormat);
        }
        let max_per_channel = MAX_RESAMPLED_TOTAL_SAMPLES / pkt_channels;
        if channels.is_empty() {
            source_rate = pkt_rate;
            let initial_cap = track_num_frames.map_or(0, |n| {
                usize::try_from(n)
                    .unwrap_or(1_048_576)
                    .min(max_per_channel)
                    .min(1_048_576)
            });
            channels = (0..pkt_channels)
                .map(|_| Vec::with_capacity(initial_cap))
                .collect();
        } else if pkt_rate != source_rate || pkt_channels != channels.len() {
            return Err(AudioDecoderError::InvalidMediaFormat);
        }

        // Enforce `MAX_RESAMPLED_TOTAL_SAMPLES` inside the packet decode loop
        // so long / compressed-silence inputs cannot OOM even when
        // `source_rate == target_rate`.
        let new_frames_per_ch = channels[0].len().saturating_add(decoded.frames());
        if new_frames_per_ch > max_per_channel {
            return Err(AudioDecoderError::Backend(
                "decoded audio exceeds memory cap".to_owned(),
            ));
        }
        if target_rate > 0 && target_rate != source_rate {
            let projected = (new_frames_per_ch as u128)
                .saturating_mul(target_rate as u128)
                .div_ceil(source_rate as u128);
            if projected > max_per_channel as u128 {
                return Err(AudioDecoderError::Backend(
                    "resampled audio exceeds memory cap".to_owned(),
                ));
            }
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
            GenericAudioBufferRef::F32(buf) => append_f32_planes(buf, &mut channels),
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
            &mp4_elst_tracks,
            source_rate,
        ) {
            apply_gapless_trim(&mut channels, trim, source_rate);
        }
    }

    // Release the codec decoder, container reader, and owned input byte buffer
    // BEFORE allocating resampled PCM output.
    drop(decoder);
    drop(format);

    if is_opus && !skipped_packet {
        if let Some(ref head) = opus_head {
            if track_delay.is_none() && matches!(format_id, FORMAT_ID_MKV | FORMAT_ID_ISOMP4) {
                head.trim_pre_skip(&mut channels);
            }
            if used_external_opus_hook {
                head.apply_output_gain(&mut channels);
            }
        }
    }

    if source_rate != target_rate && target_rate > 0 {
        channels = resample_planar_owned(channels, source_rate as usize, target_rate as usize)?;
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
        match decode_with_symphonia(data, target_rate) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    fn tkhd_bytes(track_id: u32) -> Vec<u8> {
        let mut tkhd = Vec::new();
        tkhd.extend_from_slice(&[0, 0, 0, 0]);
        tkhd.extend_from_slice(&0u32.to_be_bytes());
        tkhd.extend_from_slice(&0u32.to_be_bytes());
        tkhd.extend_from_slice(&track_id.to_be_bytes());
        tkhd.extend_from_slice(&[0; 16]);
        mp4_box_bytes(b"tkhd", &tkhd)
    }

    fn trak_bytes(
        timescale: u32,
        media_time: i32,
        handler: &[u8; 4],
        track_id: u32,
        rate: i16,
    ) -> Vec<u8> {
        let mut elst = Vec::new();
        elst.extend_from_slice(&[0, 0, 0, 0]);
        elst.extend_from_slice(&1u32.to_be_bytes());
        elst.extend_from_slice(&48_000u32.to_be_bytes());
        elst.extend_from_slice(&media_time.to_be_bytes());
        elst.extend_from_slice(&rate.to_be_bytes());
        elst.extend_from_slice(&0i16.to_be_bytes());
        let edts = mp4_box_bytes(b"edts", &mp4_box_bytes(b"elst", &elst));

        let mut mdhd = Vec::new();
        mdhd.extend_from_slice(&[0, 0, 0, 0]);
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&timescale.to_be_bytes());
        mdhd.extend_from_slice(&48_000u32.to_be_bytes());
        mdhd.extend_from_slice(&[0, 0, 0, 0]);

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&[0, 0, 0, 0]);
        hdlr.extend_from_slice(&0u32.to_be_bytes());
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0; 12]);

        let mut mdia_body = mp4_box_bytes(b"mdhd", &mdhd);
        mdia_body.extend_from_slice(&mp4_box_bytes(b"hdlr", &hdlr));
        let mdia = mp4_box_bytes(b"mdia", &mdia_body);

        let mut trak_body = tkhd_bytes(track_id);
        trak_body.extend_from_slice(&edts);
        trak_body.extend_from_slice(&mdia);
        mp4_box_bytes(b"trak", &trak_body)
    }

    fn ebml_vint_size(len: usize) -> Vec<u8> {
        if len < 0x7F {
            vec![0x80 | (len as u8)]
        } else {
            assert!(len < 0x3FFF);
            vec![0x40 | ((len >> 8) as u8), (len & 0xFF) as u8]
        }
    }

    fn ebml_elem(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(id.len() + 2 + body.len());
        out.extend_from_slice(id);
        out.extend_from_slice(&ebml_vint_size(body.len()));
        out.extend_from_slice(body);
        out
    }

    fn opus_head_stereo_bytes(pre_skip: u16, input_rate: u32, gain: i16) -> Vec<u8> {
        let mut buf = Vec::with_capacity(19);
        buf.extend_from_slice(b"OpusHead");
        buf.push(1);
        buf.push(2);
        buf.extend_from_slice(&pre_skip.to_le_bytes());
        buf.extend_from_slice(&input_rate.to_le_bytes());
        buf.extend_from_slice(&gain.to_le_bytes());
        buf.push(0);
        buf
    }

    fn minimal_webm_opus(opus_head: &[u8]) -> Vec<u8> {
        let ebml_body = ebml_elem(&[0x42, 0x82], b"webm");
        let ebml = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_body);

        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()));
        info_body.extend_from_slice(&ebml_elem(&[0x4D, 0x80], b"servo-test"));
        info_body.extend_from_slice(&ebml_elem(&[0x57, 0x41], b"servo-test"));
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);

        let mut audio_body = Vec::new();
        audio_body.extend_from_slice(&ebml_elem(&[0xB5], &48_000.0f32.to_be_bytes()));
        audio_body.extend_from_slice(&ebml_elem(&[0x9F], &[2]));
        let audio = ebml_elem(&[0xE1], &audio_body);

        let mut track_entry_body = Vec::new();
        track_entry_body.extend_from_slice(&ebml_elem(&[0xD7], &[1]));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x73, 0xC5], &[1]));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x86], b"A_OPUS"));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x63, 0xA2], opus_head));
        track_entry_body.extend_from_slice(&audio);
        let track_entry = ebml_elem(&[0xAE], &track_entry_body);
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &track_entry);

        let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &ebml_elem(&[0xE7], &[0]));

        let mut segment_body = Vec::new();
        segment_body.extend_from_slice(&info);
        segment_body.extend_from_slice(&tracks);
        segment_body.extend_from_slice(&cluster);
        let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &segment_body);

        let mut out = ebml;
        out.extend_from_slice(&segment);
        out
    }

    #[test]
    fn elst_priming_selects_matching_audio_track() {
        let mut moov_body = trak_bytes(48_000, 100, b"soun", 1, 1);
        moov_body.extend_from_slice(&trak_bytes(48_000, 200, b"soun", 2, 1));
        let data = mp4_box_bytes(b"moov", &moov_body);
        assert_eq!(mp4_elst_priming(&data, 48_000, 1), Some(100));
        assert_eq!(mp4_elst_priming(&data, 48_000, 2), Some(200));
        assert_eq!(mp4_elst_priming(&data, 48_000, 9), None);
    }

    #[test]
    fn opus_head_parses_and_reports_honest_unsupported_error() {
        let opus_head = opus_head_stereo_bytes(312, 48_000, 0);
        let webm = minimal_webm_opus(&opus_head);
        assert_eq!(sniff_audio_container(&webm), AudioContainerKind::Webm);

        let probed = probe_audio_stream(&webm).unwrap();
        assert_eq!(probed.container_kind, AudioContainerKind::Webm);
        assert_eq!(probed.format_id, FORMAT_ID_MKV);
        assert_eq!(
            probed.route,
            AudioCodecRoute::OpusHook(OpusHead::parse(&opus_head).unwrap())
        );

        let err = decode_with_symphonia(webm, 48_000).unwrap_err();
        assert!(matches!(err, AudioDecoderError::Backend(msg) if msg.contains("Opus")));
    }

    #[test]
    fn per_channel_resampler_keeps_stereo_channels_independent() {
        let mut stereo = AudioResampler::new(2, 44_100, 48_000).expect("stereo resampler");
        let left = vec![0.5f32; 1024];
        let right = vec![-0.5f32; 1024];
        let out = stereo
            .process_planar(&[left, right])
            .expect("stereo packet resamples");
        assert_eq!(out.len(), 2);
        assert!(out[0].iter().skip(128).all(|&v| v > 0.2));
        assert!(out[1].iter().skip(128).all(|&v| v < -0.2));
        assert!(stereo.flush_eos().expect("eos drain").len() == 2);
    }

    #[test]
    fn gapless_trim_handles_hostile_overflow_metadata() {
        let mut channels = vec![vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]];
        let original = channels.clone();
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 1,
                padding: 1,
                total_samples: u64::MAX,
            },
            48_000,
        );
        // Hostile total_samples must be treated as stale without panicking or wrapping.
        assert_eq!(channels, original);
    }
}
