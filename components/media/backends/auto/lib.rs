/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Automatic platform backend selection for standalone `servo-media` consumers.
//!
//! Default selection (unchanged):
//! - `GStreamerBackend` on `x86_64`, `aarch64`, and Android `arm`/`aarch64`.
//! - `DummyBackend` on all other targets.
//! - OpenHarmony (`target_env = "ohos"`) selects `servo-media-ohos` directly
//!   in `components/servo/servo.rs`.
//!
//! Once `servo-media-rust` is registered in the workspace root `Cargo.toml` and
//! the `rust-backend` feature in `auto/Cargo.toml` is uncommented, enabling
//! `--features rust-backend` selects the zero-GStreamer/GLib pure-Rust backend:
//!
//! ```ignore
//! #[cfg(feature = "rust-backend")]
//! mod platform {
//!     pub use servo_media_rust::RustMediaBackend as Backend;
//! }
//! ```

#[cfg(any(
    all(
        target_os = "android",
        any(target_arch = "arm", target_arch = "aarch64")
    ),
    target_arch = "x86_64",
    target_arch = "aarch64",
))]
mod platform {
    pub use servo_media_gstreamer::GStreamerBackend as Backend;
}

#[cfg(not(any(
    all(
        target_os = "android",
        any(target_arch = "arm", target_arch = "aarch64")
    ),
    target_arch = "x86_64",
    target_arch = "aarch64",
)))]
mod platform {
    pub use servo_media_dummy::DummyBackend as Backend;
}

pub type Backend = platform::Backend;
