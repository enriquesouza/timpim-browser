/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): a pure-Rust `decodeAudioData` decoder on Symphonia.
//!
//! The whole input is decoded into memory first; only a fully successful
//! decode is reported through the callbacks. Anything Symphonia cannot
//! handle (unknown container, unsupported codec such as Opus, no audio
//! track) is handed to the GStreamer decoder with the original bytes and
//! callbacks untouched, so flipping this piece loses no format support.
//! Sample-rate conversion to the context rate (which GStreamer did with
//! `audioresample`) uses the same Speex resampler the WebAudio graph
//! already ships.

use std::io::{Cursor, Read, Seek, SeekFrom};

use servo_media_audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use symphonia::core::audio::conv::IntoSample;
use symphonia::core::audio::sample::Sample;
use symphonia::core::audio::{Audio, AudioBuffer, GenericAudioBufferRef};
use symphonia::core::codecs::audio::AudioDecoderOptions as SymphoniaDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;

use crate::audio_decoder::GStreamerAudioDecoder;

/// Speex resampler quality (0-10); 5 matches GStreamer's `audioresample`
/// default closely enough for `decodeAudioData`.
const RESAMPLER_QUALITY: usize = 5;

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

/// Decode `data` fully into per-channel f32 samples at `target_rate`.
/// Returns the channel buffers (all of equal length) on success.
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

    let mut channels: Vec<Vec<f32>> = Vec::new();
    let mut source_rate: u32 = 0;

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
            Err(SymphoniaError::IoError(_)) | Err(SymphoniaError::DecodeError(_)) => continue,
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
