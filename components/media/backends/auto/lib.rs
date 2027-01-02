/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Automatic platform backend selection for standalone `servo-media` consumers.
//!
//! Selection rules:
//! - When the `rust-backend` feature is enabled: `RustMediaBackend` (zero
//!   GStreamer / GLib pure-Rust backend on all platforms when built with
//!   `--no-default-features --features rust-backend`).
//! - Otherwise when the `gstreamer` feature (enabled by default) is active:
//!   - `GStreamerBackend` on `x86_64`, `aarch64`, and Android `arm`/`aarch64`.
//!   - `DummyBackend` on all other targets.
//! - Otherwise (neither feature enabled): `DummyBackend` on all targets.
//! - OpenHarmony (`target_env = "ohos"`) selects `servo-media-ohos` directly
//!   in `components/servo/servo.rs`.

#[cfg(feature = "rust-backend")]
mod platform {
    pub use servo_media_rust::RustMediaBackend as Backend;
}

#[cfg(all(
    feature = "gstreamer",
    not(feature = "rust-backend"),
    any(
        all(
            target_os = "android",
            any(target_arch = "arm", target_arch = "aarch64")
        ),
        target_arch = "x86_64",
        target_arch = "aarch64",
    )
))]
mod platform {
    pub use servo_media_gstreamer::GStreamerBackend as Backend;
}

#[cfg(all(
    not(feature = "rust-backend"),
    any(
        not(feature = "gstreamer"),
        not(any(
            all(
                target_os = "android",
                any(target_arch = "arm", target_arch = "aarch64")
            ),
            target_arch = "x86_64",
            target_arch = "aarch64",
        ))
    )
))]
mod platform {
    pub use servo_media_dummy::DummyBackend as Backend;
}

pub type Backend = platform::Backend;
