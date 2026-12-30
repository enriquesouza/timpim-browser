/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): a Rust-first `MediaDeviceMonitor`.
//!
//! Audio devices are enumerated with cpal's default host. There is
//! no Rust video enumeration yet: sysfs cannot tell capture nodes
//! from metadata/output nodes of the same camera, so video always
//! comes from the existing `GStreamerDeviceMonitor` for now. The
//! GStreamer list also fills, per kind, anything the Rust path
//! could not enumerate (host error in one direction, an empty
//! result), so flipping this piece on never reports fewer kinds of
//! devices than today.
//!
//! Parity with the GStreamer monitor is deliberate: `device_id` and
//! `label` are both the device display name (capture selection never
//! consumed `device_id`; see `media_capture.rs`), unknown devices
//! are skipped instead of panicking, and pre-capture label exposure
//! is unchanged. Unlike the GStreamer monitor, nothing is cached
//! forever: every call enumerates afresh, so hot-plugged devices
//! appear without a restart. `EnumerateDevices()` already creates a
//! fresh monitor per call, so dropping the cache changes no other
//! observable behaviour.

use servo_media_streams::device_monitor::{MediaDeviceInfo, MediaDeviceKind, MediaDeviceMonitor};

use crate::device_monitor::GStreamerDeviceMonitor;

pub struct RustDeviceMonitor {
    fallback: GStreamerDeviceMonitor,
}

impl RustDeviceMonitor {
    pub fn new() -> Self {
        Self {
            fallback: GStreamerDeviceMonitor::new(),
        }
    }
}

impl Default for RustDeviceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// Build one info record with the GStreamer monitor's id==label parity.
fn info(name: String, kind: MediaDeviceKind) -> MediaDeviceInfo {
    MediaDeviceInfo {
        device_id: name.clone(),
        kind,
        label: name,
    }
}

fn has_kind(devices: &[MediaDeviceInfo], kind: &MediaDeviceKind) -> bool {
    devices
        .iter()
        .any(|device| std::mem::discriminant(&device.kind) == std::mem::discriminant(kind))
}

/// Fill each kind the Rust enumeration missed from the GStreamer
/// fallback. Kinds the Rust path did enumerate keep only its
/// entries, so the same physical device is not listed twice under
/// two providers' names.
fn union_missing_kinds(
    mut devices: Vec<MediaDeviceInfo>,
    fallback: &[MediaDeviceInfo],
) -> Vec<MediaDeviceInfo> {
    for kind in [
        MediaDeviceKind::AudioInput,
        MediaDeviceKind::AudioOutput,
        MediaDeviceKind::VideoInput,
    ] {
        if has_kind(&devices, &kind) {
            continue;
        }
        devices.extend(
            fallback
                .iter()
                .filter(|device| {
                    std::mem::discriminant(&device.kind) == std::mem::discriminant(&kind)
                })
                .cloned(),
        );
    }
    devices
}

/// Enumerate audio inputs/outputs through cpal. Returns `None` only
/// when the host can enumerate neither direction, which the caller
/// treats as "use the whole GStreamer result"; a single failing
/// direction just contributes no devices of that kind.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn enumerate_audio() -> Option<Vec<MediaDeviceInfo>> {
    // Host creation can panic on some backends (e.g. missing audio
    // server); on the GStreamer path that situation is an empty
    // list, so treat a panic as "host enumerated neither direction".
    std::panic::catch_unwind(enumerate_audio_with_host).unwrap_or_else(|_| {
        log::debug!("cpal host enumeration panicked; using GStreamer fallback");
        None
    })
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn enumerate_audio_with_host() -> Option<Vec<MediaDeviceInfo>> {
    use cpal::traits::HostTrait;

    let host = cpal::default_host();
    let inputs = host.input_devices();
    let outputs = host.output_devices();
    if inputs.is_err() && outputs.is_err() {
        log::debug!("cpal host enumerated neither inputs nor outputs; using GStreamer fallback");
        return None;
    }
    let mut devices = Vec::new();
    // cpal's device iterators are filtered views, not `cpal::Devices`
    // itself; accept any iterator of devices.
    fn collect(
        iterated: Option<impl Iterator<Item = cpal::Device>>,
        kind: MediaDeviceKind,
        devices: &mut Vec<MediaDeviceInfo>,
    ) {
        use cpal::traits::DeviceTrait;

        if let Some(iterated) = iterated {
            for device in iterated {
                match device.name() {
                    Ok(name) => devices.push(info(name, kind)),
                    Err(error) => {
                        log::debug!("skipping audio device with unreadable name: {error}");
                    },
                }
            }
        }
    }
    collect(inputs.ok(), MediaDeviceKind::AudioInput, &mut devices);
    collect(outputs.ok(), MediaDeviceKind::AudioOutput, &mut devices);
    Some(devices)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
)))]
fn enumerate_audio() -> Option<Vec<MediaDeviceInfo>> {
    None
}

/// No Rust video enumeration yet. On Linux, sysfs knows node names
/// but not capabilities, so counting `/dev/video*` would list one
/// camera's metadata/output nodes as extra cameras; a v4l2
/// capability query (or AVCaptureDevice / MediaFoundation ports)
/// is needed first. `None` makes the caller union the GStreamer
/// monitor's `VideoInput` entries, exactly as today.
fn enumerate_video() -> Option<Vec<MediaDeviceInfo>> {
    None
}

impl MediaDeviceMonitor for RustDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let Some(audio) = enumerate_audio() else {
            return self.fallback.enumerate_devices();
        };
        let mut devices = audio;
        if let Some(video) = enumerate_video() {
            devices.extend(video);
        }
        let missing_any = [
            MediaDeviceKind::AudioInput,
            MediaDeviceKind::AudioOutput,
            MediaDeviceKind::VideoInput,
        ]
        .iter()
        .any(|kind| !has_kind(&devices, kind));
        if missing_any {
            if let Some(fallback) = self.fallback.enumerate_devices() {
                devices = union_missing_kinds(devices, &fallback);
            }
        }
        Some(devices)
    }
}

#[cfg(test)]
mod test {
    use servo_media_streams::device_monitor::MediaDeviceKind;

    use super::{info, union_missing_kinds};

    #[test]
    fn info_id_equals_label_like_gstreamer() {
        let device = info(
            "Built-in Microphone".to_owned(),
            MediaDeviceKind::AudioInput,
        );
        assert_eq!(device.device_id, "Built-in Microphone");
        assert_eq!(device.label, device.device_id);
        assert!(matches!(device.kind, MediaDeviceKind::AudioInput));
    }

    #[test]
    fn union_fills_missing_video_from_fallback() {
        let devices = vec![info("Mic".to_owned(), MediaDeviceKind::AudioInput)];
        let fallback = vec![
            info("Gst Mic".to_owned(), MediaDeviceKind::AudioInput),
            info("Gst Cam".to_owned(), MediaDeviceKind::VideoInput),
        ];
        let merged = union_missing_kinds(devices, &fallback);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].label, "Mic");
        assert_eq!(merged[1].label, "Gst Cam");
    }

    #[test]
    fn union_fills_a_failed_audio_direction() {
        // cpal errored on outputs: only inputs came back.
        let devices = vec![info("Mic".to_owned(), MediaDeviceKind::AudioInput)];
        let fallback = vec![
            info("Gst Mic".to_owned(), MediaDeviceKind::AudioInput),
            info("Gst Speakers".to_owned(), MediaDeviceKind::AudioOutput),
        ];
        let merged = union_missing_kinds(devices, &fallback);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].label, "Gst Speakers");
    }

    #[test]
    fn union_keeps_rust_entries_without_duplicates() {
        let devices = vec![
            info("Mic".to_owned(), MediaDeviceKind::AudioInput),
            info("Speakers".to_owned(), MediaDeviceKind::AudioOutput),
            info("Cam".to_owned(), MediaDeviceKind::VideoInput),
        ];
        let fallback = vec![
            info("Gst Mic".to_owned(), MediaDeviceKind::AudioInput),
            info("Gst Cam".to_owned(), MediaDeviceKind::VideoInput),
        ];
        let merged = union_missing_kinds(devices, &fallback);
        assert_eq!(merged.len(), 3);
    }
}
