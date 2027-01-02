# `servo-media-rust` — Pure-Rust Media Backend (Zero GStreamer / GLib)

`servo-media-rust` implements [`servo_media::Backend`], [`servo_media_audio::AudioBackend`],
and [`servo_media_webrtc::WebRtcBackend`] with **zero** `gstreamer*`, `glib*`, or
GStreamer runtime fallback dependencies on macOS and Linux.

## Module Architecture

All four pure-Rust media subsystems are wired directly inside `servo-media-rust`:

| Subsystem | Module / Crate | Capabilities | Platform Coverage |
|---|---|---|---|
| **Video decode** | `video_toolbox.rs` + `av1_decoder.rs` | Multi-codec Apple VideoToolbox hardware decode (`H.264`, `HEVC`, `VP9`, `AV1` → packed BGRA) + pure-Rust `rav1d 1.1.0` AV1 software decode (8/10/12-bit, H.273 SDR/HDR color management) | VideoToolbox on macOS (`#[cfg(target_os = "macos")]`); `rav1d` AV1 on macOS + Linux + all targets |
| **Demux** | `servo-media-demux` | Progressive `Mp4Demuxer`, streaming `webm::WebmDemuxer` (WebM/Matroska), streaming `fmp4::Fmp4Demuxer` (ISO BMFF `moof`/`traf`/`trun`) | All platforms |
| **MSE + Audio** | `rust_mse.rs` + `audio_decoder.rs` + `audio_sink.rs` | W3C MSE coded-frame engine (`TrackBuffer`, keyframe-aligned GOPs, overlap replacement, playhead-aware quota eviction, `video ∩ audio` buffered ranges), Symphonia multi-codec audio (`AAC-LC`, `MP1/2/3`, `Vorbis`, `FLAC`, `ALAC`, `WAV`/`PCM`, `ADPCM` + AAC `iTunSMPB`/`elst` gapless trim + RFC 7845 `OpusHead`/`dOps` parsing + per-channel `speexdsp-resampler`), and `cpal` realtime output + in-process PCM ring-buffer stream proxy | All platforms (explicit honest error for codecs not yet implemented in `symphonia 0.6.1`, e.g. Opus) |
| **Player + Capture + Backend** | `player.rs` + `streams.rs` + `media_capture_avfoundation.rs` + `device_monitor.rs` + `lib.rs` | `RustMediaPlayer` decoding & presenting progressive MP4, WebM, fMP4, multi-stream MSE (`StreamType::MediaSource`), standalone Symphonia audio containers, and live `MediaStream`s with audio/wall-clock A/V sync; native macOS `AVFoundation` camera/mic capture into `VideoFrameRing`/`AudioRingBuffer` (`#[cfg(target_os = "macos")]`); `cpal` + `AVFoundation` device enumeration; `servo-webrtc` (`str0m` sans-IO WebRTC); `can_play_type` matrix | macOS + Linux (`AVFoundation` capture/video enumeration macOS-only) |

## Usage

- **Standalone `servo-media-auto` opt-in**: enable `--features rust-backend` on
  `servo-media-auto` (`components/media/backends/auto/`) to select
  `servo_media_rust::RustMediaBackend` as `servo_media_auto::Backend`.
- **Servo / `servoshell`**: select the `media-rust` feature (without
  `media-gstreamer`) to link and run completely free of GStreamer and GLib.
