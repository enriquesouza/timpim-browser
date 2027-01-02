/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): a pure-Rust `decodeAudioData` decoder on Symphonia.
//!
//! The whole input is decoded into memory first; only a fully successful
//! decode is reported through the callbacks. Anything Symphonia cannot
//! handle (unknown container, unsupported codec such as Opus until an Opus
//! decoder crate is plugged into [`build_codec_registry`] /
//! [`try_make_external_opus_decoder`], no audio track) is handed to the
//! GStreamer decoder with the original bytes and callbacks untouched, so
//! flipping this piece loses no format support.
//! Sample-rate conversion to the context rate (which GStreamer did with
//! `audioresample`) uses the same Speex resampler the WebAudio graph
//! already ships.
//!
//! Container support verified in `symphonia 0.6.1` (`all-formats`,
//! `all-codecs`, `opt-simd`): ISOMP4, Matroska/WebM (`symphonia-format-mkv`),
//! Ogg, WAV/AIFF, CAF, FLAC, ADTS, and MP1/2/3. Matroska/WebM audio tracks
//! carrying Vorbis, FLAC, AAC, MP3, ALAC, or PCM decode purely in Rust;
//! `A_OPUS` tracks are probed and parsed via [`OpusHead`] (RFC 7845) and
//! routed through [`route_audio_codec`] so plugging in `symphonia-opus` or
//! `mousiki` flips Opus off GStreamer in ~5 lines.
//!
//! AAC in an MP4/M4A container additionally gets its encoder priming
//! (and trailing padding) cut before resampling: Symphonia 0.6's ISOMP4
//! demuxer never fills `Track::delay`/`padding` from the edit list and
//! its AAC decoder never trims packets, so without this the decoded
//! `AudioBuffer` starts with roughly 1634 samples of encoder delay at
//! 48 kHz that other browsers drop. The trim amounts come from the
//! file itself (iTunSMPB tag, `Track` delay/padding, or the MP4 edit
//! list); a file that declares none decodes exactly as before.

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
    AudioCodecParameters, AudioDecoder as SymphoniaCodecDecoder,
    AudioDecoderOptions as SymphoniaDecoderOptions,
};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::{FORMAT_ID_ISOMP4, FORMAT_ID_MKV};
use symphonia::core::formats::{FormatId, FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, RawValue};

use crate::audio_decoder::GStreamerAudioDecoder;

/// Speex resampler quality (0-10); 5 matches GStreamer's `audioresample`
/// default closely enough for `decodeAudioData`.
const RESAMPLER_QUALITY: usize = 5;

/// Nominal output sample rate of all Opus bitstreams (RFC 7845 §5.1).
pub const OPUS_SAMPLE_RATE: u32 = 48_000;

/// RFC 7845 `OpusHead` identification header signature.
const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";

/// Minimum byte length of an RFC 7845 `OpusHead` header (channel mapping
/// family 0).
const OPUS_HEAD_MIN_LEN: usize = 19;

/// Minimum byte length of an ISO BMFF `dOps` box payload (without `OpusHead`
/// magic).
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

/// Extract the EBML `DocType` element (`0x42 0x82`) from the leading header
/// prefix of an EBML container, if present.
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
fn build_probe_hint(data: &[u8]) -> Hint {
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
    /// (as carried by Ogg Opus and WebM/Matroska `CodecPrivate`).
    pub fn parse(data: &[u8]) -> Result<Self, OpusHeadError> {
        if data.len() < OPUS_HEAD_MIN_LEN {
            return Err(OpusHeadError::TooShort);
        }
        if &data[..8] != OPUS_HEAD_MAGIC {
            return Err(OpusHeadError::InvalidMagic);
        }
        let version = data[8];
        // RFC 7845 §5.1: version 1 for current spec; decoders accept minor
        // versions with upper 4 bits == 0 (`1..=15`) and reject 0 or >= 16.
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

    /// Parse an ISO BMFF `dOps` (`OpusSpecificBox`) payload where `version == 0`
    /// and multi-byte fields are big-endian.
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

    /// Parse Opus codec extra data from any container demuxer:
    /// - Ogg / WebM / Matroska (`OpusHead` with RFC 7845 version `1..=15`)
    /// - Symphonia 0.6.1 `isomp4` (which prepends `b"OpusHead"` onto the raw
    ///   big-endian `dOps` payload starting with version `0`)
    /// - Raw ISO BMFF `dOps` box payload (starting with version `0`)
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
            // Family 0 (RTP): mono or stereo, no mapping table.
            0 => {
                if channel_count > 2 {
                    return Err(OpusHeadError::InvalidChannelCount);
                }
                None
            },
            // Family 1 (Vorbis 1..=8 channels), 2/3 (Ambisonics), 255 (discrete).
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

    /// Number of leading 48 kHz samples to drop before presentation.
    #[inline]
    pub fn pre_skip_samples(&self) -> usize {
        usize::from(self.pre_skip)
    }

    /// Output gain in dB (RFC 7845 §5.1 Q7.8 fixed-point).
    #[inline]
    pub fn output_gain_db(&self) -> f64 {
        f64::from(self.output_gain) / 256.0
    }

    /// Linear amplitude scale factor corresponding to [`Self::output_gain_db`].
    #[inline]
    pub fn output_gain_linear(&self) -> f32 {
        if self.output_gain == 0 {
            return 1.0;
        }
        10.0_f64.powf(self.output_gain_db() / 20.0) as f32
    }

    /// Trim `pre_skip` leading 48 kHz samples from every channel plane,
    /// clamping safely so short buffers never panic.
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

    /// Apply RFC 7845 `output_gain` scaling to decoded planar f32 samples.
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

/// Pure-Rust codec routing decision for a probed Symphonia audio track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioCodecRoute {
    /// Decoded by the built-in or registered [`CodecRegistry`] decoder
    /// (AAC, Vorbis, FLAC, MP1/2/3, PCM, ALAC, ADPCM, or a registered
    /// `symphonia-opus` decoder).
    SymphoniaRegistry,
    /// Opus bitstream with a parsed RFC 7845 [`OpusHead`] ready for an
    /// external pure-Rust Opus decoder hook (`mousiki` / `symphonia-opus`);
    /// falls back to GStreamer until an Opus decoder crate is wired in.
    OpusHook(OpusHead),
    /// No pure-Rust codec registered; fall back to [`GStreamerAudioDecoder`].
    FallbackGStreamer,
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

/// Build the pure-Rust Symphonia [`CodecRegistry`].
///
/// To flip Opus decoding off GStreamer with a Symphonia-compatible crate such
/// as `symphonia-opus`, register it right after `register_enabled_codecs`:
/// ```ignore
/// registry.register_audio_decoder::<symphonia_opus::OpusDecoder>();
/// ```
fn build_codec_registry() -> CodecRegistry {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    // Drop-in hook (1 line): register `symphonia-opus` here when added to Cargo.toml.
    registry
}

/// Access the shared pure-Rust codec registry.
pub fn codec_registry() -> &'static CodecRegistry {
    &CODEC_REGISTRY
}

/// Decide how `codec_params` should be routed between the Symphonia registry,
/// the pure-Rust Opus hook, and the GStreamer fallback.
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
    AudioCodecRoute::FallbackGStreamer
}

/// External pure-Rust Opus decoder hook for crates that do not implement
/// Symphonia's `RegisterableAudioDecoder` directly (e.g. `mousiki`).
///
/// Wiring `mousiki` flips Opus off GStreamer in ~5 lines: construct a
/// `SymphoniaCodecDecoder` wrapper around `mousiki::Decoder::new(48000, ...)`
/// using `head.channel_count` / `head.channel_mapping`, return `Some(Box::new(...))`,
/// and `decode_with_symphonia` automatically trims `head.pre_skip` (for
/// WebM/MKV & ISOMP4 where Symphonia 0.6.1 leaves `Track::delay == None`),
/// applies `head.output_gain`, and resamples from 48 kHz to `target_rate`.
fn try_make_external_opus_decoder(
    head: &OpusHead,
    codec_params: &AudioCodecParameters,
) -> Option<Box<dyn SymphoniaCodecDecoder>> {
    let _ = (head, codec_params);
    None
}

/// Probe `data` through Symphonia's registered container readers (including
/// `MkvReader` for Matroska/WebM) and return the container format, default
/// audio track ID, and pure-Rust codec routing decision.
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

#[derive(Default)]
pub struct SymphoniaAudioDecoder {}

impl SymphoniaAudioDecoder {
    pub fn new() -> Self {
        Default::default()
    }
}

/// A seekable in-memory `MediaSource` over the input bytes.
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

/// Append one decoded planar buffer to the per-channel sample vectors,
/// converting every sample to f32.
fn append_planes<S: Sample + IntoSample<f32>>(buf: &AudioBuffer<S>, channels: &mut [Vec<f32>]) {
    for (index, channel) in channels.iter_mut().enumerate() {
        if let Some(plane) = buf.plane(index) {
            channel.extend(plane.iter().map(|sample| (*sample).into_sample()));
        }
    }
}

/// Encoder priming/padding to cut, in samples at the source rate.
/// `total_samples` is the sample count the tag declares for the
/// original audio (0 when the source declares none, e.g. an edit
/// list); a declared total that does not add up against the decoded
/// length marks the tag as stale and the trim is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GaplessTrim {
    priming: u32,
    padding: u32,
    total_samples: u64,
}

/// Parse an iTunSMPB value: whitespace-separated hex fields
/// `version priming padding total-samples...`.
fn parse_itunsmpb(value: &str) -> Option<GaplessTrim> {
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
        // Writers that store iTunSMPB with data type 0 (implicit)
        // surface as Binary even though the payload is the same hex
        // text.
        RawValue::Binary(bytes) => Some(String::from_utf8_lossy(bytes)),
        _ => None,
    }
}

fn itunsmpb_in_revision(revision: &MetadataRevision, track_id: u32) -> Option<GaplessTrim> {
    // File-level tags describe the (single) song; per-track tags must
    // belong to the track actually being decoded, or a second audio
    // track's trim would cut this track's samples.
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

/// Find the iTunSMPB gapless trim in any metadata revision. Walking the
/// revisions with `pop` discards the ones already checked, which is
/// harmless here: this reader is local to one `decodeAudioData` call
/// and nothing else consumes its metadata.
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

/// One MP4 box: `(body_start, box_end)` byte range.
fn mp4_box(data: &[u8], offset: usize, limit: usize) -> Option<([u8; 4], usize, usize)> {
    let size32 = read_u32_be(data, offset)?;
    let kind: [u8; 4] = data
        .get(offset.checked_add(4)?..offset.checked_add(8)?)?
        .try_into()
        .ok()?;
    let (body_start, box_end) = match size32 {
        // Box extends to the end of its container.
        0 => (offset.checked_add(8)?, limit),
        // 64-bit large size follows the type.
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

/// First child box of `kind` inside `data[start..end]`.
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

/// The `mdhd` timescale of one track's `mdia` box.
fn mp4_mdhd_timescale(data: &[u8], mdia: (usize, usize)) -> Option<u32> {
    let (start, _) = mp4_find_box(data, mdia.0, mdia.1, b"mdhd")?;
    // After version/flags: v1 has two u64 timestamps, v0 two u32.
    let timescale_offset = match data.get(start)? {
        1 => start.checked_add(20)?,
        _ => start.checked_add(12)?,
    };
    read_u32_be(data, timescale_offset).filter(|timescale| *timescale > 0)
}

/// Whether one track's `mdia` declares an audio (`soun`) handler. A
/// missing `hdlr` box counts as audio so odd-but-valid files still work.
fn mp4_is_audio_track(data: &[u8], mdia: (usize, usize)) -> bool {
    match mp4_find_box(data, mdia.0, mdia.1, b"hdlr") {
        // Handler type follows version/flags and a pre-defined u32.
        Some((start, _)) => data.get(start + 8..start + 12) == Some(b"soun".as_slice()),
        None => true,
    }
}

/// First positive `media_time` in one track's edit list, converted from
/// `mdhd` timescale units to samples at `source_rate`.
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
        // Negative media_time is an empty (dwell) edit holding silence
        // before the media starts; zero means the media plays from its
        // first sample, so no priming is declared.
        if media_time < 0 {
            continue;
        }
        if media_time == 0 {
            return None;
        }
        // Only a normal-speed first edit declares encoder priming. A
        // rate other than 1 (still frame, slow/fast editorial edit)
        // describes presentation, not samples to drop.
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

/// The `tkhd` track ID of one track, if present and parseable.
fn mp4_tkhd_track_id(data: &[u8], trak: (usize, usize)) -> Option<u32> {
    let (start, _) = mp4_find_box(data, trak.0, trak.1, b"tkhd")?;
    // After version/flags: v1 has two u64 timestamps, v0 two u32,
    // then the track ID.
    let id_offset = match data.get(start)? {
        1 => start.checked_add(20)?,
        _ => start.checked_add(12)?,
    };
    read_u32_be(data, id_offset)
}

/// Priming declared by the MP4 edit list (`moov/trak/edts/elst`), which
/// Symphonia 0.6's ISOMP4 demuxer parses into a private atom and never
/// surfaces. Scans box headers only; `mdat` bodies are skipped by size.
/// With a single audio track the choice is unambiguous; with several,
/// only the decoded track's own edit list (matched by `tkhd` ID) may
/// cut its samples.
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

/// Resolve the AAC gapless trim for one decoded file. iTunSMPB is the
/// encoder's own account of priming+padding and wins outright; then
/// `Track` delay/padding (always empty from ISOMP4 today, but correct
/// if a future demuxer fills it — the AAC decoder itself never trims,
/// so this cannot double-cut); then the edit list, which carries only
/// priming. `None` keeps today's behaviour sample-for-sample.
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

/// Cut `trim` from every channel, in samples at `source_rate`. A trim
/// that disagrees with the decoded audio — implausible for encoder
/// priming (over one second, or at least the whole buffer), or an
/// iTunSMPB whose declared total does not add up (a stale tag copied
/// across a re-encode) — is ignored: the untrimmed samples are
/// exactly what this decoder returned before the trim existed, while
/// failing the decode would make a playable file depend on the
/// GStreamer fallback for no benefit.
fn apply_gapless_trim(channels: &mut [Vec<f32>], trim: GaplessTrim, source_rate: u32) {
    let priming = trim.priming as usize;
    let padding = trim.padding as usize;
    if priming == 0 && padding == 0 {
        return;
    }
    let len = channels.first().map_or(0, |channel| channel.len());
    let max_sane = source_rate as usize;
    // The decoded stream is a whole number of 1024-sample AAC frames,
    // so the declared priming+total+padding may fall up to two frames
    // short of the decoded length; more than that means the tag
    // describes different audio.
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
        log::debug!(
            "Ignoring implausible AAC gapless trim {trim:?} for {len} samples at {source_rate} Hz"
        );
        return;
    }
    log::debug!(
        "Cutting AAC priming ({priming} samples) and padding ({padding}) at {source_rate} Hz"
    );
    for channel in channels.iter_mut() {
        channel.drain(..priming);
        let keep = channel.len() - padding;
        channel.truncate(keep);
    }
}

/// Decode `data` fully into per-channel f32 samples at `target_rate`.
/// Returns the channel buffers (all of equal length) on success.
fn decode_with_symphonia(
    data: &[u8],
    target_rate: u32,
) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
    let hint = build_probe_hint(data);
    let mss = MediaSourceStream::new(
        Box::new(CursorSource(Cursor::new(data.to_vec()))),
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
            try_make_external_opus_decoder(head, codec_params)
                .ok_or(AudioDecoderError::InvalidMediaFormat)?
        },
        AudioCodecRoute::FallbackGStreamer => {
            return Err(AudioDecoderError::InvalidMediaFormat);
        },
    };
    let track_id = track.id;
    // Copied out before the packet loop: the gapless trim below needs
    // them after `track`'s borrow of `format` has ended. The trim is
    // gated to AAC because other codecs here (MP3, Vorbis, ...) are
    // already trimmed inside their Symphonia decoders via packet
    // trim, so cutting again would remove real samples twice.
    let is_aac = codec_params.codec == CODEC_ID_AAC;
    let is_opus = codec_params.codec == CODEC_ID_OPUS;
    let track_delay = track.delay;
    let track_padding = track.padding;

    let mut channels: Vec<Vec<f32>> = Vec::new();
    let mut source_rate: u32 = 0;
    let mut skipped_packet = false;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            // End of stream.
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => {
                return Err(AudioDecoderError::InvalidMediaFormat);
            },
            Err(_) => return Err(AudioDecoderError::InvalidMediaFormat),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // Skip undecodable packets, as GStreamer's decodebin would
            // drop corrupted frames and keep going.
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
            if count == 0 || count > 32 {
                return Err(AudioDecoderError::InvalidMediaFormat);
            }
            channels = vec![Vec::new(); count];
        }
        // Buffers are planar: one plane per channel, in canonical order.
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

    if channels.is_empty() || channels.iter().all(|channel| channel.is_empty()) {
        return Err(AudioDecoderError::InvalidMediaFormat);
    }

    // Cut AAC encoder priming/padding now, while the samples are still
    // at the source rate the container metadata counts in, and before
    // the callbacks in `SymphoniaAudioDecoder::decode` can see them.
    // Reading the metadata after the packet loop also picks up
    // revisions a fragmented file only surfaces while demuxing. A file
    // that declares no trim is returned exactly as decoded.
    // A decode that dropped packets no longer lines up with the
    // container's sample accounting, so it is never trimmed.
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

    // Symphonia 0.6.1's `MkvReader` and `IsoMp4Reader` do not populate
    // `Track::delay` from Opus `CodecDelay`/`pre_skip` (only `OggReader` does).
    // When an Opus decoder plugin is active, cut RFC 7845 `pre_skip` at 48 kHz;
    // apply `output_gain` only on the external hook path so a `CodecRegistry`
    // Opus decoder that already scales output gain cannot double-apply it.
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

    if source_rate != target_rate {
        channels = resample(&channels, source_rate as usize, target_rate as usize)?;
    }
    Ok(channels)
}

/// Resample every channel from `in_rate` to `out_rate` with the Speex
/// resampler, flushing the filter tail with silence so the output length
/// matches the true duration.
fn resample(
    channels: &[Vec<f32>],
    in_rate: usize,
    out_rate: usize,
) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
    let mut state =
        speexdsp_resampler::State::new(channels.len(), in_rate, out_rate, RESAMPLER_QUALITY)
            .map_err(|_| AudioDecoderError::Backend("resampler creation failed".to_owned()))?;
    let mut output = Vec::with_capacity(channels.len());
    for (index, channel) in channels.iter().enumerate() {
        let expected = (channel.len() * out_rate).div_ceil(in_rate);
        let mut resampled: Vec<f32> = Vec::with_capacity(expected + 1024);
        let mut scratch = vec![0f32; 8192];
        let mut consumed_total = 0;
        while consumed_total < channel.len() {
            let (consumed, produced) = state
                .process_float(index, &channel[consumed_total..], &mut scratch)
                .map_err(|_| AudioDecoderError::Backend("resampling failed".to_owned()))?;
            consumed_total += consumed;
            resampled.extend_from_slice(&scratch[..produced]);
            if consumed == 0 && produced == 0 {
                break;
            }
        }
        // Flush the resampler's internal latency with silence.
        let silence = [0f32; 1024];
        let mut guard = 0;
        while resampled.len() < expected && guard < 64 {
            let (_, produced) = state
                .process_float(index, &silence, &mut scratch)
                .map_err(|_| AudioDecoderError::Backend("resampling failed".to_owned()))?;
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

impl AudioDecoder for SymphoniaAudioDecoder {
    fn decode(
        &self,
        data: Vec<u8>,
        callbacks: AudioDecoderCallbacks,
        options: Option<AudioDecoderOptions>,
    ) {
        let target_rate = options
            .as_ref()
            .map_or(44100, |options| options.sample_rate as u32);
        match decode_with_symphonia(&data, target_rate) {
            Ok(channels) => {
                callbacks.ready(channels.len() as u32);
                for (index, channel) in channels.into_iter().enumerate() {
                    // The consumer derives the channel index as log2(mask).
                    callbacks.progress(Box::new(channel), 1u32 << index);
                }
                callbacks.eos();
            },
            Err(error) => {
                log::debug!(
                    "Symphonia could not decode this audio ({error:?}); \
                     falling back to the GStreamer decoder"
                );
                GStreamerAudioDecoder::new().decode(data, callbacks, options);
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
        tkhd.extend_from_slice(&[0, 0, 0, 0]); // version/flags
        tkhd.extend_from_slice(&0u32.to_be_bytes()); // creation time
        tkhd.extend_from_slice(&0u32.to_be_bytes()); // modification time
        tkhd.extend_from_slice(&track_id.to_be_bytes());
        tkhd.extend_from_slice(&[0; 16]);
        mp4_box_bytes(b"tkhd", &tkhd)
    }

    /// One `trak(tkhd, edts(elst), mdia(mdhd, hdlr))` declaring
    /// `media_time` at edit `rate` in a `timescale`-unit edit list.
    fn trak_bytes(
        timescale: u32,
        media_time: i32,
        handler: &[u8; 4],
        track_id: u32,
        rate: i16,
    ) -> Vec<u8> {
        let mut elst = Vec::new();
        elst.extend_from_slice(&[0, 0, 0, 0]); // version/flags
        elst.extend_from_slice(&1u32.to_be_bytes()); // entry count
        elst.extend_from_slice(&48000u32.to_be_bytes()); // segment duration
        elst.extend_from_slice(&media_time.to_be_bytes());
        elst.extend_from_slice(&rate.to_be_bytes());
        elst.extend_from_slice(&0i16.to_be_bytes()); // reserved
        let edts = mp4_box_bytes(b"edts", &mp4_box_bytes(b"elst", &elst));

        let mut mdhd = Vec::new();
        mdhd.extend_from_slice(&[0, 0, 0, 0]);
        mdhd.extend_from_slice(&0u32.to_be_bytes()); // creation time
        mdhd.extend_from_slice(&0u32.to_be_bytes()); // modification time
        mdhd.extend_from_slice(&timescale.to_be_bytes());
        mdhd.extend_from_slice(&48000u32.to_be_bytes()); // duration
        mdhd.extend_from_slice(&[0, 0, 0, 0]);

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&[0, 0, 0, 0]);
        hdlr.extend_from_slice(&0u32.to_be_bytes()); // pre-defined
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

    fn mp4_with_elst(timescale: u32, media_time: i32, handler: &[u8; 4]) -> Vec<u8> {
        mp4_box_bytes(b"moov", &trak_bytes(timescale, media_time, handler, 1, 1))
    }

    #[test]
    fn itunsmpb_priming_and_padding_are_hex() {
        // 0x662 = 1634, the classic AAC-LC priming at 48 kHz.
        assert_eq!(
            parse_itunsmpb(" 0 00000662 000002A4 000000000004B320"),
            Some(GaplessTrim {
                priming: 1634,
                padding: 676,
                total_samples: 308_000
            })
        );
        assert_eq!(parse_itunsmpb("not a tag"), None);
        assert_eq!(parse_itunsmpb("0 123"), None);
    }

    #[test]
    fn elst_media_time_is_the_priming() {
        let data = mp4_with_elst(48000, 1634, b"soun");
        assert_eq!(mp4_elst_priming(&data, 48000, 1), Some(1634));
    }

    #[test]
    fn elst_media_time_is_scaled_from_the_timescale() {
        // 34 units at a 1000 Hz timescale is 1632 samples at 48 kHz.
        let data = mp4_with_elst(1000, 34, b"soun");
        assert_eq!(mp4_elst_priming(&data, 48000, 1), Some(1632));
    }

    #[test]
    fn elst_of_a_video_track_is_ignored() {
        let data = mp4_with_elst(48000, 1634, b"vide");
        assert_eq!(mp4_elst_priming(&data, 48000, 1), None);
    }

    #[test]
    fn elst_without_positive_media_time_declares_no_priming() {
        assert_eq!(
            mp4_elst_priming(&mp4_with_elst(48000, 0, b"soun"), 48000, 1),
            None
        );
        assert_eq!(
            mp4_elst_priming(&mp4_with_elst(48000, -1, b"soun"), 48000, 1),
            None
        );
        assert_eq!(mp4_elst_priming(b"not an mp4", 48000, 1), None);
        assert_eq!(mp4_elst_priming(&[], 48000, 1), None);
    }

    #[test]
    fn trim_cuts_head_and_tail_of_every_channel() {
        let mut channels = vec![
            vec![0.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7],
            vec![1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7],
        ];
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 2,
                padding: 3,
                total_samples: 0,
            },
            48000,
        );
        assert_eq!(channels[0], vec![0.2, 0.3, 0.4]);
        assert_eq!(channels[1], vec![1.2, 1.3, 1.4]);
    }

    #[test]
    fn zero_trim_keeps_every_sample() {
        let mut channels = vec![vec![0.0, 0.5, 1.0]];
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 0,
                padding: 0,
                total_samples: 0,
            },
            48000,
        );
        assert_eq!(channels[0], vec![0.0, 0.5, 1.0]);
    }

    #[test]
    fn implausible_trim_is_ignored() {
        // Over one second cannot be encoder priming.
        let mut channels = vec![vec![0.0; 96000]];
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 48001,
                padding: 0,
                total_samples: 0,
            },
            48000,
        );
        assert_eq!(channels[0].len(), 96000, "ignored trim must not mutate");
        // A trim swallowing the whole buffer must not yield silence.
        let mut channels = vec![vec![0.0; 100]];
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 60,
                padding: 40,
                total_samples: 0,
            },
            48000,
        );
        assert_eq!(channels[0].len(), 100, "ignored trim must not mutate");
    }

    #[test]
    fn stale_itunsmpb_total_is_not_cut() {
        // The tag account (2 + 999 + 3) disagrees with the 8 decoded
        // samples: the tag describes different audio, so nothing is cut.
        let mut channels = vec![vec![0.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7]];
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 2,
                padding: 3,
                total_samples: 999,
            },
            48000,
        );
        assert_eq!(channels[0].len(), 8);
        // A total that adds up (2 + 3 + 3 = 8) is cut.
        apply_gapless_trim(
            &mut channels,
            GaplessTrim {
                priming: 2,
                padding: 3,
                total_samples: 3,
            },
            48000,
        );
        assert_eq!(channels[0], vec![0.2, 0.3, 0.4]);
    }

    #[test]
    fn elst_with_rate_other_than_one_declares_no_priming() {
        // A still/editorial edit (rate 0) is presentation, not priming.
        let data = mp4_box_bytes(b"moov", &trak_bytes(48000, 1634, b"soun", 1, 0));
        assert_eq!(mp4_elst_priming(&data, 48000, 1), None);
    }

    #[test]
    fn elst_priming_comes_from_the_decoded_track() {
        let mut moov_body = trak_bytes(48000, 100, b"soun", 1, 1);
        moov_body.extend_from_slice(&trak_bytes(48000, 200, b"soun", 2, 1));
        let data = mp4_box_bytes(b"moov", &moov_body);
        assert_eq!(mp4_elst_priming(&data, 48000, 2), Some(200));
        assert_eq!(mp4_elst_priming(&data, 48000, 1), Some(100));
        assert_eq!(mp4_elst_priming(&data, 48000, 9), None);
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
        buf.push(1); // RFC 7845 version
        buf.push(2); // stereo
        buf.extend_from_slice(&pre_skip.to_le_bytes());
        buf.extend_from_slice(&input_rate.to_le_bytes());
        buf.extend_from_slice(&gain.to_le_bytes());
        buf.push(0); // RTP channel mapping family
        buf
    }

    /// Minimal valid WebM container carrying one `A_OPUS` track with `OpusHead`
    /// `CodecPrivate`, matching `symphonia-format-mkv 0.6.1`'s required schema
    /// elements (`DocType`, `MuxingApp`, `WritingApp`, `TrackNumber`,
    /// `TrackUID`, `CodecID`, `Audio`, and `Cluster`).
    fn minimal_webm_opus(opus_head: &[u8]) -> Vec<u8> {
        let ebml_body = ebml_elem(&[0x42, 0x82], b"webm");
        let ebml = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_body);

        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()));
        info_body.extend_from_slice(&ebml_elem(&[0x4D, 0x80], b"servo-test"));
        info_body.extend_from_slice(&ebml_elem(&[0x57, 0x41], b"servo-test"));
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);

        let mut audio_body = Vec::new();
        audio_body.extend_from_slice(&ebml_elem(&[0xB5], &48000.0f32.to_be_bytes()));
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
    fn opus_head_parses_stereo_and_multichannel_and_rejects_malformed() {
        // Standard stereo OpusHead (pre_skip = 312, 48 kHz input, +2.0 dB = 512 Q7.8).
        let raw = opus_head_stereo_bytes(312, 48_000, 512);
        let head = OpusHead::parse(&raw).unwrap();
        assert_eq!(head.version, 1);
        assert_eq!(head.channel_count, 2);
        assert_eq!(head.pre_skip, 312);
        assert_eq!(head.input_sample_rate, 48_000);
        assert_eq!(head.output_gain, 512);
        assert_eq!(head.mapping_family, 0);
        assert_eq!(head.channel_mapping, None);
        assert!((head.output_gain_db() - 2.0).abs() < 1e-9);
        assert!((head.output_gain_linear() - 10.0_f32.powf(0.1)).abs() < 1e-5);

        // 5.1 Vorbis channel mapping (family 1, 6 channels, 4 streams, 2 coupled).
        let mut surround = Vec::new();
        surround.extend_from_slice(b"OpusHead");
        surround.push(1);
        surround.push(6);
        surround.extend_from_slice(&3840u16.to_le_bytes());
        surround.extend_from_slice(&48_000u32.to_le_bytes());
        surround.extend_from_slice(&0i16.to_le_bytes());
        surround.push(1);
        surround.push(4);
        surround.push(2);
        surround.extend_from_slice(&[0, 4, 1, 2, 3, 5]);
        let head51 = OpusHead::parse(&surround).unwrap();
        assert_eq!(head51.channel_count, 6);
        assert_eq!(
            head51.channel_mapping,
            Some(OpusChannelMapping {
                stream_count: 4,
                coupled_count: 2,
                mapping: vec![0, 4, 1, 2, 3, 5],
            })
        );

        // ISO BMFF `dOps` (version 0, big-endian) + Symphonia's `OpusHead`+`dOps` wrapper.
        let mut dops = Vec::new();
        dops.push(0); // version 0
        dops.push(2); // stereo
        dops.extend_from_slice(&312u16.to_be_bytes());
        dops.extend_from_slice(&48_000u32.to_be_bytes());
        dops.extend_from_slice(&(-256i16).to_be_bytes());
        dops.push(0);
        let parsed_dops = OpusHead::parse_dops(&dops).unwrap();
        assert_eq!(parsed_dops.pre_skip, 312);
        assert_eq!(parsed_dops.output_gain, -256);

        let mut symphonia_mp4_extra = b"OpusHead".to_vec();
        symphonia_mp4_extra.extend_from_slice(&dops);
        assert_eq!(
            OpusHead::parse_extra_data(&symphonia_mp4_extra).unwrap(),
            parsed_dops
        );

        // Malformed cases never panic.
        assert_eq!(OpusHead::parse(b"OpusHead"), Err(OpusHeadError::TooShort));
        assert_eq!(
            OpusHead::parse(&[0u8; 19]),
            Err(OpusHeadError::InvalidMagic)
        );
        let mut bad_ver = raw.clone();
        bad_ver[8] = 0x10;
        assert_eq!(
            OpusHead::parse(&bad_ver),
            Err(OpusHeadError::UnsupportedVersion(0x10))
        );
        let mut zero_ch = raw.clone();
        zero_ch[9] = 0;
        assert_eq!(
            OpusHead::parse(&zero_ch),
            Err(OpusHeadError::InvalidChannelCount)
        );
        let mut bad_fam = raw;
        bad_fam[18] = 42;
        assert_eq!(
            OpusHead::parse(&bad_fam),
            Err(OpusHeadError::UnsupportedMappingFamily(42))
        );
    }

    #[test]
    fn opus_pre_skip_and_output_gain_apply_cleanly() {
        let head = OpusHead::parse(&opus_head_stereo_bytes(2, 48_000, 0)).unwrap();
        let mut channels = vec![vec![0.1, 0.2, 0.3, 0.4], vec![1.1, 1.2, 1.3, 1.4]];
        head.trim_pre_skip(&mut channels);
        assert_eq!(channels[0], vec![0.3, 0.4]);
        assert_eq!(channels[1], vec![1.3, 1.4]);

        // Clamping when pre_skip exceeds decoded length must not panic.
        let huge = OpusHead::parse(&opus_head_stereo_bytes(999, 48_000, 0)).unwrap();
        huge.trim_pre_skip(&mut channels);
        assert!(channels[0].is_empty() && channels[1].is_empty());

        // -6.0206 dB (~0.5x amplitude): -1541 Q7.8 (~ -6.0195 dB).
        let atten = OpusHead::parse(&opus_head_stereo_bytes(0, 48_000, -1541)).unwrap();
        let mut samples = vec![vec![1.0, -1.0]];
        atten.apply_output_gain(&mut samples);
        assert!((samples[0][0] - 0.5).abs() < 0.002);
        assert!((samples[0][1] + 0.5).abs() < 0.002);
    }

    #[test]
    fn webm_opus_container_sniffs_and_routes_to_opus_hook() {
        let opus_head = opus_head_stereo_bytes(312, 48_000, 0);
        let webm = minimal_webm_opus(&opus_head);

        assert_eq!(sniff_audio_container(&webm), AudioContainerKind::Webm);

        let probed = probe_audio_stream(&webm).unwrap();
        assert_eq!(probed.container_kind, AudioContainerKind::Webm);
        assert_eq!(probed.format_id, FORMAT_ID_MKV);
        assert_eq!(probed.track_id, 1);
        assert_eq!(
            probed.route,
            AudioCodecRoute::OpusHook(OpusHead::parse(&opus_head).unwrap())
        );

        // Until `symphonia-opus` / `mousiki` is plugged in, `decode_with_symphonia`
        // returns `Err(InvalidMediaFormat)` so `SymphoniaAudioDecoder::decode`
        // falls back cleanly to GStreamer.
        assert!(decode_with_symphonia(&webm, 48_000).is_err());
    }
}
