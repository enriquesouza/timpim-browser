/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): a Rust-first `MediaDeviceMonitor`.
//!
//! Audio devices are enumerated with cpal's default host. Video
//! devices are enumerated with AVFoundation on macOS
//! (`+[AVCaptureDevice devicesWithMediaType:]`), which lists
//! built-in, USB and Continuity cameras without opening a capture
//! session or requesting camera access, so it never triggers a TCC
//! prompt. Other platforms still have no Rust video enumeration:
//! sysfs cannot tell capture nodes from metadata/output nodes of the
//! same camera, so `VideoInput` there comes from the existing
//! `GStreamerDeviceMonitor`. The GStreamer list also fills, per kind,
//! anything the Rust path could not enumerate (host error in one
//! direction, an unavailable API, an empty result), so flipping this
//! piece on never reports fewer kinds of devices than today.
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
/// when the host can enumerate neither direction: the caller treats
/// that as "no Rust audio" (both audio kinds are then refilled from
/// the GStreamer fallback by `union_missing_kinds`, without dropping
/// the Rust video enumeration); a single failing direction just
/// contributes no devices of that kind.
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

/// Convert localized device names to `VideoInput` entries, skipping
/// blank names. Kept apart from the FFI so it can be tested without
/// hardware.
#[cfg(any(target_os = "macos", test))]
fn video_inputs_from_names(names: impl IntoIterator<Item = String>) -> Vec<MediaDeviceInfo> {
    names
        .into_iter()
        .filter(|name| !name.trim().is_empty())
        .map(|name| info(name, MediaDeviceKind::VideoInput))
        .collect()
}

/// macOS camera enumeration through AVFoundation, driven via the
/// objc2 runtime exactly like `media_capture_avfoundation.rs` (the
/// workspace does not vendor the generated `objc2-av-foundation`
/// bindings).
#[cfg(target_os = "macos")]
mod avfoundation {
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{msg_send, sel};
    use objc2_foundation::NSString;
    use servo_media_streams::device_monitor::MediaDeviceInfo;

    use super::video_inputs_from_names;

    // `AVMediaTypeVideo` is an `NSString` constant with this content.
    const MEDIA_TYPE_VIDEO: &str = "vide";

    // Bind the framework so the runtime class lookup resolves without
    // generated bindings.
    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {}

    /// Enumerate cameras with `+[AVCaptureDevice devicesWithMediaType:]`.
    /// `None` when the class or the class method is missing, so the
    /// caller can leave `VideoInput` to the GStreamer fallback; `Some`
    /// (possibly empty) when the query ran. Only devices are listed: no
    /// capture session is created and no camera access is requested, so
    /// this does not trigger a TCC prompt.
    pub(super) fn enumerate_video_devices() -> Option<Vec<MediaDeviceInfo>> {
        let device_class = AnyClass::get(c"AVCaptureDevice")?;
        // The class method is deprecated since macOS 14 but still
        // present; check it exists before messaging so a future removal
        // yields an empty list instead of raising an ObjC exception.
        if device_class
            .class_method(sel!(devicesWithMediaType:))
            .is_none()
        {
            log::debug!("AVFoundation: devicesWithMediaType: is unavailable");
            return None;
        }
        let media_type = NSString::from_str(MEDIA_TYPE_VIDEO);
        let names = autoreleasepool(|_| {
            let devices: Option<Retained<AnyObject>> =
                unsafe { msg_send![device_class, devicesWithMediaType: &*media_type] };
            let devices = devices?;
            let count: usize = unsafe { msg_send![&*devices, count] };
            let mut names = Vec::with_capacity(count);
            for index in 0..count {
                // `objectAtIndex:` and `localizedName` return
                // autoreleased objects; `Option<Retained<_>>` retains
                // them for the duration of this pool.
                let device: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*devices, objectAtIndex: index] };
                let Some(device) = device else {
                    continue;
                };
                let name: Option<Retained<NSString>> =
                    unsafe { msg_send![&*device, localizedName] };
                if let Some(name) = name {
                    names.push(name.to_string());
                }
            }
            Some(names)
        })?;
        Some(video_inputs_from_names(names))
    }
}

/// Enumerate cameras. On macOS this uses AVFoundation; an unavailable
/// API or a failed query returns an empty list so `VideoInput` falls
/// back to the GStreamer monitor.
#[cfg(target_os = "macos")]
fn enumerate_video() -> Vec<MediaDeviceInfo> {
    match avfoundation::enumerate_video_devices() {
        Some(devices) => devices,
        None => {
            log::debug!("AVFoundation video enumeration unavailable; using GStreamer fallback");
            Vec::new()
        },
    }
}

/// No Rust video enumeration on other platforms yet. On Linux, sysfs
/// knows node names but not capabilities, so counting `/dev/video*`
/// would list one camera's metadata/output nodes as extra cameras; a
/// v4l2 capability query (or MediaFoundation on Windows) is needed
/// first. An empty list makes the caller union the GStreamer monitor's
/// `VideoInput` entries, exactly as today.
#[cfg(not(target_os = "macos"))]
fn enumerate_video() -> Vec<MediaDeviceInfo> {
    Vec::new()
}

impl MediaDeviceMonitor for RustDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        // A cpal failure in both directions contributes no Rust audio,
        // not "skip everything": keep the Rust video enumeration and let
        // the GStreamer union below refill only the missing audio kinds.
        let mut devices = enumerate_audio().unwrap_or_default();
        devices.extend(enumerate_video());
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

    use super::{info, union_missing_kinds, video_inputs_from_names};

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
    fn video_names_become_video_inputs_with_id_equal_to_label() {
        let devices = video_inputs_from_names([
            "FaceTime HD Camera".to_owned(),
            String::new(),
            "   ".to_owned(),
            "USB Camera".to_owned(),
        ]);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].device_id, "FaceTime HD Camera");
        assert_eq!(devices[0].label, "FaceTime HD Camera");
        assert!(matches!(devices[0].kind, MediaDeviceKind::VideoInput));
        assert_eq!(devices[1].device_id, "USB Camera");
        assert_eq!(devices[1].label, "USB Camera");
        assert!(matches!(devices[1].kind, MediaDeviceKind::VideoInput));
    }

    #[test]
    fn video_names_skipping_only_blank_yields_no_devices() {
        assert!(video_inputs_from_names(["".to_owned(), " \t".to_owned()]).is_empty());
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
