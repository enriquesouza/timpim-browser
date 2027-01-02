/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust [`MediaDeviceMonitor`] enumerating audio devices via `cpal` and
//! macOS video capture devices via `AVFoundation` (`objc2`, without triggering
//! a TCC permission prompt).

use servo_media_streams::device_monitor::{MediaDeviceInfo, MediaDeviceKind, MediaDeviceMonitor};

#[derive(Default)]
pub struct RustDeviceMonitor;

impl RustDeviceMonitor {
    pub fn new() -> Self {
        Self
    }
}

fn info(name: String, kind: MediaDeviceKind) -> MediaDeviceInfo {
    MediaDeviceInfo {
        device_id: name.clone(),
        kind,
        label: name,
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn enumerate_audio() -> Vec<MediaDeviceInfo> {
    std::panic::catch_unwind(enumerate_audio_with_host).unwrap_or_else(|_| {
        log::debug!("RustDeviceMonitor: cpal host enumeration panicked");
        Vec::new()
    })
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn enumerate_audio_with_host() -> Vec<MediaDeviceInfo> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let host = cpal::default_host();
    let mut devices = Vec::new();

    fn collect(
        iterated: Option<impl Iterator<Item = cpal::Device>>,
        kind: MediaDeviceKind,
        devices: &mut Vec<MediaDeviceInfo>,
    ) {
        if let Some(iterated) = iterated {
            for device in iterated {
                if let Ok(name) = device.name() {
                    devices.push(info(name, kind));
                }
            }
        }
    }

    collect(
        host.input_devices().ok(),
        MediaDeviceKind::AudioInput,
        &mut devices,
    );
    collect(
        host.output_devices().ok(),
        MediaDeviceKind::AudioOutput,
        &mut devices,
    );
    devices
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
)))]
fn enumerate_audio() -> Vec<MediaDeviceInfo> {
    Vec::new()
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn video_inputs_from_names(
    names: impl IntoIterator<Item = String>,
) -> Vec<MediaDeviceInfo> {
    names
        .into_iter()
        .filter(|name| !name.trim().is_empty())
        .map(|name| info(name, MediaDeviceKind::VideoInput))
        .collect()
}

#[cfg(target_os = "macos")]
mod avfoundation {
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{msg_send, sel};
    use objc2_foundation::NSString;
    use servo_media_streams::device_monitor::MediaDeviceInfo;

    use super::video_inputs_from_names;

    const MEDIA_TYPE_VIDEO: &str = "vide";

    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {}

    pub(super) fn enumerate_video_devices() -> Vec<MediaDeviceInfo> {
        let Some(device_class) = AnyClass::get(c"AVCaptureDevice") else {
            return Vec::new();
        };
        if device_class
            .class_method(sel!(devicesWithMediaType:))
            .is_none()
        {
            return Vec::new();
        }
        let media_type = NSString::from_str(MEDIA_TYPE_VIDEO);
        let names = autoreleasepool(|_| {
            let devices: Option<Retained<AnyObject>> =
                unsafe { msg_send![device_class, devicesWithMediaType: &*media_type] };
            let Some(devices) = devices else {
                return Vec::new();
            };
            let count: usize = unsafe { msg_send![&*devices, count] };
            let mut names = Vec::with_capacity(count);
            for index in 0..count {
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
            names
        });
        video_inputs_from_names(names)
    }
}

#[cfg(target_os = "macos")]
fn enumerate_video() -> Vec<MediaDeviceInfo> {
    avfoundation::enumerate_video_devices()
}

#[cfg(not(target_os = "macos"))]
fn enumerate_video() -> Vec<MediaDeviceInfo> {
    Vec::new()
}

impl MediaDeviceMonitor for RustDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let mut devices = enumerate_audio();
        devices.extend(enumerate_video());
        Some(devices)
    }
}
