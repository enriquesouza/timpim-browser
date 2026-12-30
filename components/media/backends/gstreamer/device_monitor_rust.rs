/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): a Rust-first `MediaDeviceMonitor`.
//!
//! Audio devices are enumerated with cpal's default host and video
//! devices with the operating system's own device nodes/APIs (Linux:
//! video4linux sysfs + `/dev/video*`). Anything this piece cannot do
//! on the current platform — no cpal host, an enumeration error, or a
//! platform without an OS video backend yet (macOS/Windows) — is
//! handed to the existing `GStreamerDeviceMonitor`, so flipping this
//! piece on can never report fewer devices than today for that part.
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

/// Merge cpal audio with OS video when available; otherwise take only
/// the `VideoInput` entries from the GStreamer fallback list.
fn merge(
    mut audio: Vec<MediaDeviceInfo>,
    os_video: Option<Vec<MediaDeviceInfo>>,
    fallback: &[MediaDeviceInfo],
) -> Vec<MediaDeviceInfo> {
    match os_video {
        Some(video) => audio.extend(video),
        None => audio.extend(
            fallback
                .iter()
                .filter(|device| matches!(device.kind, MediaDeviceKind::VideoInput))
                .cloned(),
        ),
    }
    audio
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
    use cpal::traits::{DeviceTrait, HostTrait};

    let host = cpal::default_host();
    let inputs = host.input_devices();
    let outputs = host.output_devices();
    if inputs.is_err() && outputs.is_err() {
        log::debug!("cpal host enumerated neither inputs nor outputs; using GStreamer fallback");
        return None;
    }
    let mut devices = Vec::new();
    let mut collect = |iterated: Option<cpal::Devices>, kind: MediaDeviceKind| {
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
    };
    collect(inputs.ok(), MediaDeviceKind::AudioInput);
    collect(outputs.ok(), MediaDeviceKind::AudioOutput);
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

/// Enumerate cameras through video4linux: one `VideoInput` per
/// `/dev/videoN` node that sysfs knows, labelled with the kernel's
/// device name. Sorted by node index for a stable order.
#[cfg(target_os = "linux")]
fn enumerate_video() -> Option<Vec<MediaDeviceInfo>> {
    let mut nodes: Vec<(u32, String)> = Vec::new();
    let entries = std::fs::read_dir("/sys/class/video4linux").ok()?;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(index) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix("video"))
            .and_then(|digits| digits.parse::<u32>().ok())
        else {
            continue;
        };
        if !std::path::Path::new(&format!("/dev/video{index}")).exists() {
            continue;
        }
        let name = std::fs::read_to_string(entry.path().join("name"))
            .map(|name| name.trim().to_owned())
            .unwrap_or_else(|_| format!("Video device {index}"));
        nodes.push((index, name));
    }
    nodes.sort_by_key(|(index, _)| *index);
    Some(
        nodes
            .into_iter()
            .map(|(_, name)| info(name, MediaDeviceKind::VideoInput))
            .collect(),
    )
}

/// No OS video backend yet off Linux: `None` makes the caller merge
/// the GStreamer monitor's `VideoInput` entries, exactly as today.
/// (macOS AVCaptureDevice / Windows MediaFoundation are the planned
/// ports; neither binding crate is in the tree yet.)
#[cfg(not(target_os = "linux"))]
fn enumerate_video() -> Option<Vec<MediaDeviceInfo>> {
    None
}

impl MediaDeviceMonitor for RustDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let Some(audio) = enumerate_audio() else {
            return self.fallback.enumerate_devices();
        };
        let merged = match enumerate_video() {
            Some(video) if !video.is_empty() => merge(audio, Some(video), &[]),
            _ => {
                let fallback = self.fallback.enumerate_devices().unwrap_or_default();
                merge(audio, None, &fallback)
            },
        };
        // Never report "no devices at all" when GStreamer still sees
        // some (headless host, cpal backend hiccup): today wins.
        if merged.is_empty() {
            if let Some(fallback) = self.fallback.enumerate_devices() {
                if !fallback.is_empty() {
                    return Some(fallback);
                }
            }
        }
        Some(merged)
    }
}

#[cfg(test)]
mod test {
    use super::{info, merge};
    use servo_media_streams::device_monitor::MediaDeviceKind;

    #[test]
    fn info_id_equals_label_like_gstreamer() {
        let device = info("Built-in Microphone".to_owned(), MediaDeviceKind::AudioInput);
        assert_eq!(device.device_id, "Built-in Microphone");
        assert_eq!(device.label, device.device_id);
        assert!(matches!(device.kind, MediaDeviceKind::AudioInput));
    }

    #[test]
    fn merge_prefers_os_video() {
        let audio = vec![info("Mic".to_owned(), MediaDeviceKind::AudioInput)];
        let video = vec![info("Cam".to_owned(), MediaDeviceKind::VideoInput)];
        let fallback = vec![info("Gst Cam".to_owned(), MediaDeviceKind::VideoInput)];
        let merged = merge(audio, Some(video), &fallback);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].label, "Cam");
    }

    #[test]
    fn merge_without_os_video_takes_only_fallback_video() {
        let audio = vec![info("Mic".to_owned(), MediaDeviceKind::AudioInput)];
        let fallback = vec![
            info("Gst Mic".to_owned(), MediaDeviceKind::AudioInput),
            info("Gst Cam".to_owned(), MediaDeviceKind::VideoInput),
        ];
        let merged = merge(audio, None, &fallback);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].label, "Gst Cam");
    }
}
