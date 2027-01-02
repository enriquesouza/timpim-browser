# `servo-media-rust` — Pure-Rust Media Backend (Zero GStreamer / GLib)

`servo-media-rust` implements [`servo_media::Backend`], [`servo_media_audio::AudioBackend`],
and [`servo_media_webrtc::WebRtcBackend`] with **zero** `gstreamer*` or `glib*`
dependencies, providing a clean non-GStreamer build target (`media-rust`) for
`timpim` and Servo.

## Architecture & Migration Map

Every media subsystem flips independently from `servo-media-gstreamer` into
`servo-media-rust` until `gstreamer` / `glib` dynamic libraries link out of the
binary completely:

| Subsystem | Legacy (`servo-media-gstreamer`) | Pure-Rust (`servo-media-rust`) | Status |
|---|---|---|---|
| `can_play_type` | `GSTREAMER_REGISTRY_SCANNER` (`glib` / `GstRegistry`) | Container × codec capability matrix (`data-url` MIME parser) | Ready in `servo-media-rust` |
| WebAudio `decodeAudioData` | `GStreamerAudioDecoder` | `symphonia` (with AAC `iTunSMPB`/`elst` gapless trim) + per-channel `speexdsp-resampler` | Ready in `servo-media-rust` |
| WebAudio `AudioSink` + streams | `GStreamerAudioSink` + appsrc/proxysink | `cpal` realtime output + in-process `AudioRingBuffer` stream proxy (`RustMediaSocket` / `RustAudioStreamReader`) | Ready in `servo-media-rust` |
| `MediaDeviceMonitor` | `GStreamerDeviceMonitor` | `cpal` (audio in/out) + macOS `AVFoundation` via `objc2` (video, no TCC prompt) | Ready in `servo-media-rust` |
| WebRTC (`WebRtcBackend`) | Retired GStreamer WebRTC modules | `servo-webrtc` (`str0m` sans-IO stack) | Ready in `servo-media-rust` |
| Progressive playback (`Player`) | `GStreamerPlayer` + `RustPlayer` fallback | `RustMediaPlayer` backed by `servo-media-demux` (`Mp4Demuxer`), ready to absorb `RustPlayer` (VideoToolbox H.264/HEVC + `rav1d` AV1 + Symphonia + `cpal`) + Matroska/WebM demux | Demux + lifecycle hook ready; full decode/render migrates from `gstreamer/rust_player.rs` + `video_toolbox.rs` |
| Media Source Extensions (`StreamType::MediaSource`) | `GStreamerPlayer` (`mse.rs` `decodebin3` pipeline) | `RustMediaPlayer` `add_stream`/`push_stream_data`/`remove_stream` registry (`MAX_MEDIA_SOURCE_STREAMS`), ready for `RustMseEngine` (fMP4 `moof`/`traf`/`trun` + WebM) | Registry + seek/need-data hooks ready; `RustMseEngine` drops in directly |
| Live capture (`getUserMedia`) | `avfvideosrc`/`osxaudiosrc` + `media_capture_avfoundation.rs` (`appsrc`) | Mock capture ready; live `AVFoundation` / `cpal` capture moves here once decoupled from GStreamer `appsrc` | Hook ready |

## Enabling `media-rust` (Workspace Integration)

Once `components/media/backends/rust` is registered in the root `Cargo.toml`
(`members` and `[workspace.dependencies]`):

1. Add `media-rust = ["dep:servo-media-rust"]` to `components/servo/Cargo.toml`
   and `ports/servoshell/Cargo.toml` alongside `media-gstreamer`.
2. In `components/servo/servo.rs`, add a `#[cfg(all(feature = "media-rust", not(feature = "media-gstreamer")))]`
   `media_platform` arm calling `ServoMedia::init::<servo_media_rust::RustMediaBackend>()`.
3. Optionally enable the commented `rust-backend` feature in
   `components/media/backends/auto/{Cargo.toml,lib.rs}` for standalone
   `servo-media` examples.
4. Build without GStreamer/GLib:
   `cargo build -p servoshell --no-default-features --features default_base,media-rust`
