/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust, cross-platform AV1 software video decoder backed by `rav1d`
//! (1.1.0), emitting packed top-down BGRA [`DecodedFrame`]s compatible with
//! [`crate::video_toolbox`].
//!
//! Design notes:
//!
//! * All `rav1d` FFI handles (`Dav1dContext`, `Dav1dData`, `Dav1dPicture`) are
//!   wrapped in RAII guards (`OwnedDav1dContext`, `OwnedDav1dData`,
//!   `OwnedDav1dPicture`) so every error or early-return path releases memory
//!   cleanly without leaks.
//! * Presentation timestamps (`pts_us`) round-trip through `Dav1dData.m.timestamp`
//!   → `Dav1dPicture.m.timestamp`, preserving timestamps across multi-frame
//!   temporal units and show-existing-frame OBUs.
//! * Color conversion follows H.273 for 8-bit, 10-bit, and 12-bit YUV planes
//!   across `I400` (monochrome), `I420`, `I422`, and `I444` layouts, handling
//!   BT.709, BT.601, BT.2020, FCC, SMPTE 240M, Identity (GBR), and YCgCo
//!   matrices in both limited (studio) and full range, plus wide-gamut / HDR
//!   (PQ, HLG) tone-mapping to sRGB packed BGRA (`[B, G, R, 255]`).
//! * Zero `.unwrap()` / `.expect()` on media data; malformed or truncated OBUs
//!   return `Err(String)` without panicking.

use std::ffi::c_int;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::LazyLock;

use rav1d::Dav1dResult;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_flush,
    dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use crate::video_toolbox::DecodedFrame;

/// Upper bound on decoded frame pixels (~256 MP, ~1 GiB BGRA) matching
/// `components/avif` so malicious headers cannot trigger unbounded OOM
/// allocations.
const MAX_PIXELS: u64 = 1 << 28;
/// Hard cap on per-packet send/drain iterations to guarantee forward progress
/// on hostile streams.
const MAX_DECODE_ITERATIONS: usize = 256;
/// Number of entries in the linearization / sRGB encoding lookup tables used
/// for wide-gamut and HDR frames.
const LUT_SIZE: usize = 4096;

/// Subsampling layout of a decoded YUV picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelLayout {
    Monochrome,
    Yuv420,
    Yuv422,
    Yuv444,
}

impl PixelLayout {
    /// Chroma subsampling factors `(x, y)`; `(0, 0)` for monochrome.
    pub fn subsampling(self) -> (u32, u32) {
        match self {
            Self::Monochrome => (0, 0),
            Self::Yuv420 => (2, 2),
            Self::Yuv422 => (2, 1),
            Self::Yuv444 => (1, 1),
        }
    }
}

/// H.273 color description metadata associated with a decoded YUV frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YuvColorInfo {
    /// H.273 colour primaries (`1` = BT.709, `2` = unspecified, `5`/`6` = BT.601,
    /// `9` = BT.2020, `12` = Display P3).
    pub primaries: u16,
    /// H.273 transfer characteristics (`1` = BT.709, `2` = unspecified,
    /// `6` = BT.601, `8` = linear, `13` = sRGB, `16` = PQ, `18` = HLG).
    pub transfer: u16,
    /// H.273 matrix coefficients (`0` = identity GBR, `1` = BT.709,
    /// `2` = unspecified, `4` = FCC, `5`/`6` = BT.601, `7` = SMPTE 240M,
    /// `8` = YCgCo, `9`/`10` = BT.2020).
    pub matrix: u16,
    /// `false` for studio/limited range (`16..=235` / `16..=240` at 8-bit),
    /// `true` for full range (`0..=255` at 8-bit).
    pub full_range: bool,
}

impl Default for YuvColorInfo {
    fn default() -> Self {
        Self {
            primaries: 2,
            transfer: 2,
            matrix: 2,
            full_range: false,
        }
    }
}

impl YuvColorInfo {
    /// Standard HD SDR color space: BT.709 limited range.
    pub const fn bt709_limited() -> Self {
        Self {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: false,
        }
    }

    /// BT.709 full range.
    pub const fn bt709_full() -> Self {
        Self {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: true,
        }
    }

    /// Standard SD SDR color space: BT.601 limited range.
    pub const fn bt601_limited() -> Self {
        Self {
            primaries: 6,
            transfer: 6,
            matrix: 6,
            full_range: false,
        }
    }

    /// BT.601 full range.
    pub const fn bt601_full() -> Self {
        Self {
            primaries: 6,
            transfer: 6,
            matrix: 6,
            full_range: true,
        }
    }
}

/// RAII wrapper around an open `Dav1dContext`.
struct OwnedDav1dContext(Option<Dav1dContext>);

impl Drop for OwnedDav1dContext {
    fn drop(&mut self) {
        if self.0.is_some() {
            // SAFETY: `self.0` was created by `dav1d_open` and is closed once.
            unsafe {
                dav1d_close(Some(NonNull::from(&mut self.0)));
            }
        }
    }
}

/// RAII wrapper around a `Dav1dData` buffer.
struct OwnedDav1dData(Dav1dData);

impl Drop for OwnedDav1dData {
    fn drop(&mut self) {
        // SAFETY: `dav1d_data_unref` is a no-op when `self.0` was already
        // consumed by `dav1d_send_data` and otherwise frees its allocation.
        unsafe {
            dav1d_data_unref(Some(NonNull::from(&mut self.0)));
        }
    }
}

/// RAII wrapper around a decoded `Dav1dPicture`.
struct OwnedDav1dPicture(Dav1dPicture);

impl Drop for OwnedDav1dPicture {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by a successful `dav1d_get_picture`.
        unsafe {
            dav1d_picture_unref(Some(NonNull::from(&mut self.0)));
        }
    }
}

/// Pure-Rust AV1 OBU frame decoder using `rav1d` 1.1.0.
pub struct Av1SoftwareDecoder {
    ctx: OwnedDav1dContext,
    /// Optional `configOBUs` extracted from an `av1C` configuration record
    /// (prepended to the first packet and again after [`Self::reset`]).
    config_obus: Vec<u8>,
    config_obus_pending: bool,
    max_frame_delay: c_int,
    /// Cached H.273 inverse-transfer LUT `(transfer, lut)` reused across HDR /
    /// wide-gamut frames so `powf` is not recomputed 4,096 times per frame.
    linearize_lut_cache: Option<(u16, Box<[f32; LUT_SIZE]>)>,
}

// SAFETY: `rav1d`'s underlying `Rav1dContext` is `Send + Sync` and
// `Av1SoftwareDecoder` only exposes `&mut self` methods, so no concurrent
// access occurs and moving the decoder across worker threads is sound.
unsafe impl Send for Av1SoftwareDecoder {}

fn default_tile_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8) as u32)
        .unwrap_or(2)
}

impl Av1SoftwareDecoder {
    /// Creates a low-latency multi-threaded AV1 software decoder
    /// (`max_frame_delay = 1` for immediate single-frame output with tile
    /// parallelism across 2..=8 worker threads, film grain synthesis enabled).
    pub fn new() -> Result<Self, String> {
        Self::with_threads(default_tile_threads(), 1)
    }

    /// Creates an AV1 software decoder with explicit thread count and maximum
    /// frame delay (clamped to `rav1d`'s supported bounds).
    pub fn with_threads(n_threads: u32, max_frame_delay: u32) -> Result<Self, String> {
        Self::open_internal(n_threads, max_frame_delay, Vec::new())
    }

    /// Creates an AV1 software decoder initialized with a raw `av1C`
    /// (`AV1CodecConfigurationRecord`) payload. Any trailing `configOBUs`
    /// inside `av1c` are prepended to the first submitted packet (and after
    /// [`Self::reset`]) so streams whose sequence header lives only in `av1C`
    /// decode cleanly.
    pub fn with_av1c(av1c: &[u8]) -> Result<Self, String> {
        if av1c.len() < 4 {
            return Err(format!(
                "av1C record is too short ({} bytes, need at least 4)",
                av1c.len()
            ));
        }
        if av1c[0] != 0x81 {
            return Err(format!(
                "unsupported av1C header byte {:#04x} (expected 0x81 for marker=1, version=1)",
                av1c[0]
            ));
        }
        let config_obus = av1c[4..].to_vec();
        Self::open_internal(default_tile_threads(), 1, config_obus)
    }

    fn open_internal(
        n_threads: u32,
        max_frame_delay: u32,
        config_obus: Vec<u8>,
    ) -> Result<Self, String> {
        let clamped_threads = n_threads.min(256) as c_int;
        let clamped_delay = max_frame_delay.clamp(1, 256) as c_int;

        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: `settings` points to valid writable storage of `Dav1dSettings`.
        let mut settings = unsafe {
            dav1d_default_settings(NonNull::from(&mut settings).cast::<Dav1dSettings>());
            settings.assume_init()
        };
        settings.n_threads = clamped_threads;
        settings.max_frame_delay = clamped_delay;
        settings.apply_grain = 1;
        settings.frame_size_limit = MAX_PIXELS as u32;

        let mut ctx = OwnedDav1dContext(None);
        // SAFETY: both pointers are valid for the duration of `dav1d_open`.
        let res = unsafe {
            dav1d_open(
                Some(NonNull::from(&mut ctx.0)),
                Some(NonNull::from(&mut settings)),
            )
        };
        if res.0 != 0 || ctx.0.is_none() {
            return Err(format!("rav1d dav1d_open failed (code {})", res.0));
        }
        let config_obus_pending = !config_obus.is_empty();
        Ok(Self {
            ctx,
            config_obus,
            config_obus_pending,
            max_frame_delay: clamped_delay,
            linearize_lut_cache: None,
        })
    }

    /// Decodes one AV1 OBU packet (temporal unit) and returns all packed BGRA
    /// [`DecodedFrame`]s that became ready.
    ///
    /// Empty slices return `Ok(Vec::new())`. Malformed or unsupported OBUs
    /// return `Err(String)` without panicking and leave the decoder usable for
    /// subsequent keyframes.
    pub fn decode(&mut self, data: &[u8], pts_us: i64) -> Result<Vec<DecodedFrame>, String> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let Some(ctx) = self.ctx.0 else {
            return Err("AV1 decoder context is closed".to_owned());
        };

        // Prepend out-of-band `av1C` configOBUs once before the first packet
        // (and after `reset()`). Decoders tolerate a repeated sequence header
        // when the keyframe also carries one in-band.
        let combined;
        let payload: &[u8] = if self.config_obus_pending && !self.config_obus.is_empty() {
            let total = self
                .config_obus
                .len()
                .checked_add(data.len())
                .ok_or_else(|| "AV1 packet size overflows usize".to_owned())?;
            let mut buf = Vec::with_capacity(total);
            buf.extend_from_slice(&self.config_obus);
            buf.extend_from_slice(data);
            combined = buf;
            &combined
        } else {
            data
        };

        if payload.len() > usize::MAX / 2 {
            return Err("AV1 packet exceeds rav1d maximum buffer size".to_owned());
        }

        let mut dav1d_data = OwnedDav1dData(Dav1dData::default());
        // SAFETY: `dav1d_data.0` is writable; on success `buffer` points to
        // `payload.len()` writable bytes owned by `dav1d_data`.
        let buffer =
            unsafe { dav1d_data_create(Some(NonNull::from(&mut dav1d_data.0)), payload.len()) };
        if buffer.is_null() {
            return Err(format!(
                "rav1d dav1d_data_create failed for {} bytes",
                payload.len()
            ));
        }
        // SAFETY: `payload` and `buffer` are non-overlapping and both valid
        // for `payload.len()` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(payload.as_ptr(), buffer, payload.len());
        }
        // Set timestamp AFTER `dav1d_data_create`, which overwrites the struct
        // with default metadata (`timestamp = i64::MIN`).
        dav1d_data.0.m.timestamp = pts_us;

        let mut frames = Vec::new();
        let mut iterations = 0usize;
        while dav1d_data.0.sz > 0 {
            if iterations >= MAX_DECODE_ITERATIONS {
                return Err("rav1d exceeded maximum send iterations for AV1 packet".to_owned());
            }
            iterations += 1;

            // SAFETY: `ctx` is an open context and `dav1d_data.0` owns valid
            // input bytes.
            let send_res =
                unsafe { dav1d_send_data(Some(ctx), Some(NonNull::from(&mut dav1d_data.0))) };
            if send_res.0 == 0 {
                self.config_obus_pending = false;
                break;
            }
            if is_try_again(send_res) {
                // Output buffer full: drain ready pictures and retry sending.
                let drained_before = frames.len();
                self.drain_ready_pictures(ctx, pts_us, &mut frames)?;
                if frames.len() == drained_before {
                    return Err("rav1d returned EAGAIN on send with no picture ready".to_owned());
                }
                continue;
            }
            return Err(format!(
                "rav1d rejected AV1 OBU packet (code {})",
                send_res.0
            ));
        }

        self.drain_ready_pictures(ctx, pts_us, &mut frames)?;
        Ok(frames)
    }

    /// Drains all delayed frames still buffered inside `rav1d` at end-of-stream
    /// and returns them in presentation order.
    pub fn flush(&mut self) -> Result<Vec<DecodedFrame>, String> {
        let Some(ctx) = self.ctx.0 else {
            return Err("AV1 decoder context is closed".to_owned());
        };
        let mut frames = Vec::new();
        let mut seen_eagain = false;
        for _ in 0..MAX_DECODE_ITERATIONS {
            let mut out = MaybeUninit::<Dav1dPicture>::uninit();
            // SAFETY: `ctx` is open and `out` is valid writable memory.
            let res = unsafe {
                dav1d_get_picture(
                    Some(ctx),
                    Some(NonNull::from(&mut out).cast::<Dav1dPicture>()),
                )
            };
            if res.0 == 0 {
                // SAFETY: zero status guarantees `out` was initialized with a
                // live picture reference.
                let picture = OwnedDav1dPicture(unsafe { out.assume_init() });
                frames.push(picture_to_decoded_frame(
                    &picture.0,
                    0,
                    &mut self.linearize_lut_cache,
                )?);
                seen_eagain = false;
                continue;
            }
            if is_try_again(res) {
                // When frame threading is enabled (`max_frame_delay > 1`), the
                // first `dav1d_get_picture` call after `dav1d_send_data` flips
                // rav1d's internal drain flag from `false` to `true` before
                // returning `EAGAIN`; retry once so delayed frame threads drain.
                if self.max_frame_delay > 1 && !seen_eagain {
                    seen_eagain = true;
                    continue;
                }
                break;
            }
            return Err(format!("rav1d flush failed (code {})", res.0));
        }
        Ok(frames)
    }

    /// Discards all buffered frames and reference state (e.g. before seeking to
    /// a new keyframe).
    pub fn reset(&mut self) {
        if let Some(ctx) = self.ctx.0 {
            // SAFETY: `ctx` is an open `Dav1dContext` owned by `self`.
            unsafe {
                dav1d_flush(ctx);
            }
        }
        self.config_obus_pending = !self.config_obus.is_empty();
    }

    fn drain_ready_pictures(
        &mut self,
        ctx: Dav1dContext,
        fallback_pts_us: i64,
        frames: &mut Vec<DecodedFrame>,
    ) -> Result<(), String> {
        for _ in 0..MAX_DECODE_ITERATIONS {
            let mut out = MaybeUninit::<Dav1dPicture>::uninit();
            // SAFETY: `ctx` is open and `out` is valid writable memory.
            let res = unsafe {
                dav1d_get_picture(
                    Some(ctx),
                    Some(NonNull::from(&mut out).cast::<Dav1dPicture>()),
                )
            };
            if res.0 == 0 {
                // SAFETY: zero status guarantees `out` holds a live picture.
                let picture = OwnedDav1dPicture(unsafe { out.assume_init() });
                frames.push(picture_to_decoded_frame(
                    &picture.0,
                    fallback_pts_us,
                    &mut self.linearize_lut_cache,
                )?);
                continue;
            }
            if is_try_again(res) {
                return Ok(());
            }
            return Err(format!("rav1d dav1d_get_picture failed (code {})", res.0));
        }
        Err("rav1d exceeded maximum picture drain iterations".to_owned())
    }
}

/// Checks whether a `Dav1dResult` represents `-EAGAIN` without needing `libc`.
fn is_try_again(result: Dav1dResult) -> bool {
    #[cfg(unix)]
    {
        result.0 < 0
            && result.0.checked_neg().is_some_and(|errno| {
                std::io::Error::from_raw_os_error(errno).kind() == std::io::ErrorKind::WouldBlock
            })
    }
    #[cfg(not(unix))]
    {
        // On Windows CRT, `libc::EAGAIN` is 11.
        result.0 == -11
    }
}

static SRGB_ENCODE_LUT: LazyLock<[f32; LUT_SIZE]> = LazyLock::new(|| build_lut(srgb_encode));

#[derive(Clone, Copy)]
struct StridedPlane {
    base: *const u8,
    stride: usize,
}

trait PlaneSample: Copy {
    unsafe fn read_at_f32(base: *const u8, row_offset: usize, col: usize) -> f32;
}

impl PlaneSample for u8 {
    #[inline(always)]
    unsafe fn read_at_f32(base: *const u8, row_offset: usize, col: usize) -> f32 {
        unsafe { *base.add(row_offset + col) as f32 }
    }
}

impl PlaneSample for [u8; 2] {
    #[inline(always)]
    unsafe fn read_at_f32(base: *const u8, row_offset: usize, col: usize) -> f32 {
        let bytes = unsafe { *(base.add(row_offset + col * 2) as *const [u8; 2]) };
        u16::from_ne_bytes(bytes) as f32
    }
}

/// Converts a live `Dav1dPicture` directly from its strided `rav1d` planes into
/// a packed top-down BGRA [`DecodedFrame`] without intermediate `Vec<u16>`
/// plane copies.
fn picture_to_decoded_frame(
    picture: &Dav1dPicture,
    fallback_pts_us: i64,
    linearize_lut_cache: &mut Option<(u16, Box<[f32; LUT_SIZE]>)>,
) -> Result<DecodedFrame, String> {
    let raw_w = picture.p.w;
    let raw_h = picture.p.h;
    if raw_w <= 0 || raw_h <= 0 {
        return Err(format!(
            "rav1d returned invalid frame dimensions {raw_w}x{raw_h}"
        ));
    }
    let width = raw_w as u32;
    let height = raw_h as u32;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!(
            "AV1 frame {width}x{height} exceeds maximum allowed pixel count ({MAX_PIXELS})"
        ));
    }
    let bit_depth = u32::try_from(picture.p.bpc)
        .map_err(|_| format!("rav1d returned invalid bit depth {}", picture.p.bpc))?;
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(format!("unsupported AV1 bit depth {bit_depth}"));
    }
    let layout = match picture.p.layout {
        DAV1D_PIXEL_LAYOUT_I400 => PixelLayout::Monochrome,
        DAV1D_PIXEL_LAYOUT_I420 => PixelLayout::Yuv420,
        DAV1D_PIXEL_LAYOUT_I422 => PixelLayout::Yuv422,
        DAV1D_PIXEL_LAYOUT_I444 => PixelLayout::Yuv444,
        other => return Err(format!("unsupported AV1 pixel layout {other}")),
    };

    let (ssx, ssy) = layout.subsampling();
    let plane_sizes = [
        (width, height),
        (width.div_ceil(ssx.max(1)), height.div_ceil(ssy.max(1))),
    ];
    let plane_count = if layout == PixelLayout::Monochrome {
        1
    } else {
        3
    };
    let bytes_per_sample: usize = if bit_depth > 8 { 2 } else { 1 };
    let mut strided_planes = [StridedPlane {
        base: std::ptr::null(),
        stride: 0,
    }; 3];

    for (plane, slot) in strided_planes.iter_mut().enumerate().take(plane_count) {
        let (plane_width, plane_height) = plane_sizes[plane.min(1)];
        let stride = picture.stride[plane.min(1)];
        let Some(base) = picture.data[plane] else {
            return Err(format!(
                "rav1d picture missing data pointer for plane {plane}"
            ));
        };
        let row_bytes = (plane_width as usize)
            .checked_mul(bytes_per_sample)
            .ok_or_else(|| "AV1 plane row size overflows usize".to_owned())?;
        let stride_usize = usize::try_from(stride)
            .map_err(|_| format!("rav1d returned negative stride {stride} on plane {plane}"))?;
        if stride_usize < row_bytes {
            return Err(format!(
                "rav1d plane {plane} stride {stride_usize} is smaller than row width {row_bytes}"
            ));
        }
        let last_row = (plane_height as usize).saturating_sub(1);
        let _ = last_row
            .checked_mul(stride_usize)
            .and_then(|off| off.checked_add(row_bytes))
            .ok_or_else(|| "AV1 plane row offset overflows usize".to_owned())?;
        *slot = StridedPlane {
            base: base.as_ptr() as *const u8,
            stride: stride_usize,
        };
    }

    let color = picture
        .seq_hdr
        .map(|header| {
            // SAFETY: `seq_hdr` points to the sequence header kept alive by
            // `picture`'s `seq_hdr_ref`.
            let header = unsafe { header.as_ref() };
            if header.color_description_present != 0 {
                YuvColorInfo {
                    primaries: header.pri as u16,
                    transfer: header.trc as u16,
                    matrix: header.mtrx as u16,
                    full_range: header.color_range != 0,
                }
            } else {
                YuvColorInfo {
                    primaries: 2,
                    transfer: 2,
                    matrix: 2,
                    full_range: header.color_range != 0,
                }
            }
        })
        .unwrap_or_default();

    // SAFETY: Every plane in `strided_planes[..plane_count]` was validated
    // above to span `plane_height` rows of at least `row_bytes` bytes.
    let data = unsafe {
        if bytes_per_sample == 1 {
            convert_strided_to_bgra::<u8>(
                width,
                height,
                bit_depth,
                layout,
                &strided_planes[..plane_count],
                &color,
                linearize_lut_cache,
            )?
        } else {
            convert_strided_to_bgra::<[u8; 2]>(
                width,
                height,
                bit_depth,
                layout,
                &strided_planes[..plane_count],
                &color,
                linearize_lut_cache,
            )?
        }
    };
    let pts_us = if picture.m.timestamp == i64::MIN {
        fallback_pts_us
    } else {
        picture.m.timestamp
    };

    Ok(DecodedFrame {
        data,
        width,
        height,
        pts_us,
    })
}

/// Converts planar 8-bit, 10-bit, or 12-bit YUV samples to packed top-down
/// BGRA (`[B, G, R, 255]` per pixel) according to H.273 `color` metadata.
pub fn yuv_to_bgra(
    width: u32,
    height: u32,
    bit_depth: u32,
    layout: PixelLayout,
    planes: &[&[u16]],
    color: &YuvColorInfo,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err(format!(
            "invalid YUV frame dimensions {width}x{height} (must be non-zero)"
        ));
    }
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!(
            "YUV frame {width}x{height} exceeds maximum allowed pixel count ({MAX_PIXELS})"
        ));
    }
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(format!("unsupported YUV bit depth {bit_depth}"));
    }

    let width_usize = width as usize;
    let height_usize = height as usize;
    let luma_len = width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| "YUV luma plane size overflows usize".to_owned())?;
    let _ = luma_len
        .checked_mul(4)
        .ok_or_else(|| "BGRA output buffer size overflows usize".to_owned())?;

    let required_planes = if layout == PixelLayout::Monochrome {
        1
    } else {
        3
    };
    if planes.len() < required_planes {
        return Err(format!(
            "expected at least {required_planes} planes for {layout:?}, got {}",
            planes.len()
        ));
    }
    if planes[0].len() < luma_len {
        return Err(format!(
            "Y plane too short ({} samples, need {luma_len})",
            planes[0].len()
        ));
    }

    let (ssx, ssy) = layout.subsampling();
    let chroma_width = width.div_ceil(ssx.max(1));
    let chroma_height = height.div_ceil(ssy.max(1));
    let mut strided = [StridedPlane {
        base: planes[0].as_ptr() as *const u8,
        stride: width_usize * 2,
    }; 3];
    if layout != PixelLayout::Monochrome {
        let chroma_len = (chroma_width as usize)
            .checked_mul(chroma_height as usize)
            .ok_or_else(|| "YUV chroma plane size overflows usize".to_owned())?;
        for (idx, name) in [(1usize, "U"), (2usize, "V")] {
            if planes[idx].len() < chroma_len {
                return Err(format!(
                    "{name} plane too short ({} samples, need {chroma_len})",
                    planes[idx].len()
                ));
            }
            strided[idx] = StridedPlane {
                base: planes[idx].as_ptr() as *const u8,
                stride: (chroma_width as usize) * 2,
            };
        }
    }

    let mut lut_cache = None;
    // SAFETY: `planes` lengths were checked against `luma_len` and `chroma_len`,
    // and each `&[u16]` slice has `2 * plane_width` bytes per row.
    unsafe {
        convert_strided_to_bgra::<[u8; 2]>(
            width,
            height,
            bit_depth,
            layout,
            &strided[..required_planes],
            color,
            &mut lut_cache,
        )
    }
}

#[derive(Clone, Copy)]
enum MatrixKind {
    Identity {
        inv_max: f32,
    },
    YCgCo {
        y_offset: f32,
        y_scale: f32,
        c_offset: f32,
        c_scale: f32,
    },
    YCbCr {
        y_offset: f32,
        y_scale: f32,
        c_offset: f32,
        c_scale: f32,
        r_cr: f32,
        g_cr: f32,
        g_cb: f32,
        b_cb: f32,
    },
}

impl MatrixKind {
    #[inline(always)]
    fn to_rgb(self, y_sample: f32, u_sample: f32, v_sample: f32) -> (f32, f32, f32) {
        match self {
            Self::Identity { inv_max } => {
                (v_sample * inv_max, y_sample * inv_max, u_sample * inv_max)
            },
            Self::YCgCo {
                y_offset,
                y_scale,
                c_offset,
                c_scale,
            } => {
                let y = (y_sample - y_offset) * y_scale;
                let cg = (u_sample - c_offset) * c_scale;
                let co = (v_sample - c_offset) * c_scale;
                let g = y + cg;
                let b = y - cg - co;
                let r = b + 2.0 * co;
                (r, g, b)
            },
            Self::YCbCr {
                y_offset,
                y_scale,
                c_offset,
                c_scale,
                r_cr,
                g_cr,
                g_cb,
                b_cb,
            } => {
                let y = (y_sample - y_offset) * y_scale;
                let cb = (u_sample - c_offset) * c_scale;
                let cr = (v_sample - c_offset) * c_scale;
                let r = y + r_cr * cr;
                let g = y + g_cr * cr + g_cb * cb;
                let b = y + b_cb * cb;
                (r, g, b)
            },
        }
    }
}

#[inline(always)]
unsafe fn write_bgra_pixel(dst: *mut u8, pixel_idx: usize, r: f32, g: f32, b: f32) {
    let px = [float_to_u8(b), float_to_u8(g), float_to_u8(r), 255];
    unsafe {
        std::ptr::copy_nonoverlapping(px.as_ptr(), dst.add(pixel_idx * 4), 4);
    }
}

#[inline(always)]
fn apply_color_mgmt(
    r: f32,
    g: f32,
    b: f32,
    lin_lut: &[f32; LUT_SIZE],
    enc_lut: &[f32; LUT_SIZE],
    mat: &Option<Mat3>,
) -> (f32, f32, f32) {
    let (mut lr, mut lg, mut lb) = (
        lut_lookup(lin_lut, r),
        lut_lookup(lin_lut, g),
        lut_lookup(lin_lut, b),
    );
    if let Some(m) = mat {
        (lr, lg, lb) = (
            m[0][0] * lr + m[0][1] * lg + m[0][2] * lb,
            m[1][0] * lr + m[1][1] * lg + m[1][2] * lb,
            m[2][0] * lr + m[2][1] * lg + m[2][2] * lb,
        );
    }
    (
        lut_lookup(enc_lut, lr),
        lut_lookup(enc_lut, lg),
        lut_lookup(enc_lut, lb),
    )
}

#[inline(always)]
unsafe fn sample_bilinear_precomputed<S: PlaneSample>(
    plane: StridedPlane,
    row0_off: usize,
    row1_off: usize,
    ty: f32,
    x0: usize,
    x1: usize,
    tx: f32,
) -> f32 {
    let (a, b, c, d) = unsafe {
        (
            S::read_at_f32(plane.base, row0_off, x0),
            S::read_at_f32(plane.base, row0_off, x1),
            S::read_at_f32(plane.base, row1_off, x0),
            S::read_at_f32(plane.base, row1_off, x1),
        )
    };
    let top = a + (b - a) * tx;
    let bot = c + (d - c) * tx;
    top + (bot - top) * ty
}

/// # Safety
/// Every `StridedPlane` in `planes` must point to readable memory spanning the
/// luma or subsampled chroma dimensions for sample type `S`.
unsafe fn convert_strided_to_bgra<S: PlaneSample>(
    width: u32,
    height: u32,
    bit_depth: u32,
    layout: PixelLayout,
    planes: &[StridedPlane],
    color: &YuvColorInfo,
    linearize_lut_cache: &mut Option<(u16, Box<[f32; LUT_SIZE]>)>,
) -> Result<Vec<u8>, String> {
    let width_usize = width as usize;
    let height_usize = height as usize;
    let luma_len = width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| "YUV luma plane size overflows usize".to_owned())?;
    let bgra_len = luma_len
        .checked_mul(4)
        .ok_or_else(|| "BGRA output buffer size overflows usize".to_owned())?;

    let (ssx, ssy) = layout.subsampling();
    let chroma_width = width.div_ceil(ssx.max(1));
    let chroma_height = height.div_ceil(ssy.max(1));

    let matrix = match color.matrix {
        2 => {
            if width > 1024 || height > 576 {
                1 // BT.709
            } else {
                6 // BT.601
            }
        },
        other => other,
    };
    let identity = matrix == 0;
    let ycgco = matrix == 8;
    let (kr, kb) = luma_coefficients(matrix);
    let kg = 1.0 - kr - kb;

    let max_value = ((1u32 << bit_depth) - 1) as f32;
    let inv_max = 1.0 / max_value;
    let shift = bit_depth.saturating_sub(8);
    let (y_offset, y_scale, c_offset, c_scale) = if color.full_range || identity {
        (0.0f32, inv_max, (1u32 << (bit_depth - 1)) as f32, inv_max)
    } else {
        (
            (16u32 << shift) as f32,
            1.0 / ((235u32 - 16) << shift) as f32,
            (128u32 << shift) as f32,
            1.0 / ((240u32 - 16) << shift) as f32,
        )
    };

    let matrix_kind = if identity {
        MatrixKind::Identity { inv_max }
    } else if ycgco {
        MatrixKind::YCgCo {
            y_offset,
            y_scale,
            c_offset,
            c_scale,
        }
    } else {
        // Algebraically precompute green chroma multipliers once per frame so
        // the inner pixel loop executes zero divisions (`/ kg` eliminated).
        let r_cr = 2.0 * (1.0 - kr);
        let b_cb = 2.0 * (1.0 - kb);
        let g_cr = -2.0 * kr * (1.0 - kr) / kg;
        let g_cb = -2.0 * kb * (1.0 - kb) / kg;
        MatrixKind::YCbCr {
            y_offset,
            y_scale,
            c_offset,
            c_scale,
            r_cr,
            g_cr,
            g_cb,
            b_cb,
        }
    };

    let needs_color_management =
        !matches!(color.primaries, 1 | 2 | 5 | 6) || !matches!(color.transfer, 1 | 2 | 6 | 13);
    let primaries_matrix = if needs_color_management && !matches!(color.primaries, 1 | 2) {
        Some(mat_mul(
            &mat_invert(&primaries_to_xyz(1)),
            &primaries_to_xyz(color.primaries),
        ))
    } else {
        None
    };
    let lin_lut_ref: Option<&[f32; LUT_SIZE]> = if needs_color_management {
        let needs_build = linearize_lut_cache
            .as_ref()
            .is_none_or(|(trc, _)| *trc != color.transfer);
        if needs_build {
            let built = Box::new(build_lut(|v| linearize(color.transfer, v)));
            *linearize_lut_cache = Some((color.transfer, built));
        }
        linearize_lut_cache.as_ref().map(|(_, lut)| &**lut)
    } else {
        None
    };
    let enc_lut_ref: &[f32; LUT_SIZE] = &SRGB_ENCODE_LUT;

    let y_plane = planes[0];
    let mut bgra: Vec<u8> = Vec::with_capacity(bgra_len);
    let dst = bgra.spare_capacity_mut().as_mut_ptr() as *mut u8;

    match layout {
        PixelLayout::Monochrome => {
            if let Some(lin_lut) = lin_lut_ref {
                for row in 0..height_usize {
                    let y_row_off = row * y_plane.stride;
                    let row_base = row * width_usize;
                    for col in 0..width_usize {
                        let y_sample = unsafe { S::read_at_f32(y_plane.base, y_row_off, col) };
                        let y = (y_sample - y_offset) * y_scale;
                        let (r, g, b) =
                            apply_color_mgmt(y, y, y, lin_lut, enc_lut_ref, &primaries_matrix);
                        unsafe { write_bgra_pixel(dst, row_base + col, r, g, b) };
                    }
                }
            } else {
                for row in 0..height_usize {
                    let y_row_off = row * y_plane.stride;
                    let row_base = row * width_usize;
                    for col in 0..width_usize {
                        let y_sample = unsafe { S::read_at_f32(y_plane.base, y_row_off, col) };
                        let y = (y_sample - y_offset) * y_scale;
                        let gray = float_to_u8(y);
                        let px = [gray, gray, gray, 255];
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                px.as_ptr(),
                                dst.add((row_base + col) * 4),
                                4,
                            );
                        }
                    }
                }
            }
        },
        PixelLayout::Yuv444 => {
            let (u_plane, v_plane) = (planes[1], planes[2]);
            if let Some(lin_lut) = lin_lut_ref {
                for row in 0..height_usize {
                    let y_row_off = row * y_plane.stride;
                    let u_row_off = row * u_plane.stride;
                    let v_row_off = row * v_plane.stride;
                    let row_base = row * width_usize;
                    for col in 0..width_usize {
                        let (y_s, u_s, v_s) = unsafe {
                            (
                                S::read_at_f32(y_plane.base, y_row_off, col),
                                S::read_at_f32(u_plane.base, u_row_off, col),
                                S::read_at_f32(v_plane.base, v_row_off, col),
                            )
                        };
                        let (r, g, b) = matrix_kind.to_rgb(y_s, u_s, v_s);
                        let (r, g, b) =
                            apply_color_mgmt(r, g, b, lin_lut, enc_lut_ref, &primaries_matrix);
                        unsafe { write_bgra_pixel(dst, row_base + col, r, g, b) };
                    }
                }
            } else {
                for row in 0..height_usize {
                    let y_row_off = row * y_plane.stride;
                    let u_row_off = row * u_plane.stride;
                    let v_row_off = row * v_plane.stride;
                    let row_base = row * width_usize;
                    for col in 0..width_usize {
                        let (y_s, u_s, v_s) = unsafe {
                            (
                                S::read_at_f32(y_plane.base, y_row_off, col),
                                S::read_at_f32(u_plane.base, u_row_off, col),
                                S::read_at_f32(v_plane.base, v_row_off, col),
                            )
                        };
                        let (r, g, b) = matrix_kind.to_rgb(y_s, u_s, v_s);
                        unsafe { write_bgra_pixel(dst, row_base + col, r, g, b) };
                    }
                }
            }
        },
        PixelLayout::Yuv420 | PixelLayout::Yuv422 => {
            let (u_plane, v_plane) = (planes[1], planes[2]);
            let max_cx = chroma_width.saturating_sub(1);
            let max_cy = chroma_height.saturating_sub(1);
            let inv_ssx = 1.0 / ssx as f32;
            let inv_ssy = 1.0 / ssy as f32;

            // Precompute horizontal bilinear weights once per frame (fits in L1).
            let mut x_coords: Vec<(usize, usize, f32)> = Vec::with_capacity(width_usize);
            for col in 0..width_usize {
                let cx = ((col as f32 + 0.5) * inv_ssx - 0.5).clamp(0.0, max_cx as f32);
                let x0 = cx.floor() as usize;
                let x1 = (x0 + 1).min(max_cx as usize);
                x_coords.push((x0, x1, cx - x0 as f32));
            }

            if let Some(lin_lut) = lin_lut_ref {
                for row in 0..height_usize {
                    let cy = ((row as f32 + 0.5) * inv_ssy - 0.5).clamp(0.0, max_cy as f32);
                    let y0 = cy.floor() as usize;
                    let y1 = (y0 + 1).min(max_cy as usize);
                    let ty = cy - y0 as f32;
                    let y_row_off = row * y_plane.stride;
                    let u_row0 = y0 * u_plane.stride;
                    let u_row1 = y1 * u_plane.stride;
                    let v_row0 = y0 * v_plane.stride;
                    let v_row1 = y1 * v_plane.stride;
                    let row_base = row * width_usize;

                    for (col, &(x0, x1, tx)) in x_coords.iter().enumerate() {
                        let (y_s, u_s, v_s) = unsafe {
                            (
                                S::read_at_f32(y_plane.base, y_row_off, col),
                                sample_bilinear_precomputed::<S>(
                                    u_plane, u_row0, u_row1, ty, x0, x1, tx,
                                ),
                                sample_bilinear_precomputed::<S>(
                                    v_plane, v_row0, v_row1, ty, x0, x1, tx,
                                ),
                            )
                        };
                        let (r, g, b) = matrix_kind.to_rgb(y_s, u_s, v_s);
                        let (r, g, b) =
                            apply_color_mgmt(r, g, b, lin_lut, enc_lut_ref, &primaries_matrix);
                        unsafe { write_bgra_pixel(dst, row_base + col, r, g, b) };
                    }
                }
            } else {
                for row in 0..height_usize {
                    let cy = ((row as f32 + 0.5) * inv_ssy - 0.5).clamp(0.0, max_cy as f32);
                    let y0 = cy.floor() as usize;
                    let y1 = (y0 + 1).min(max_cy as usize);
                    let ty = cy - y0 as f32;
                    let y_row_off = row * y_plane.stride;
                    let u_row0 = y0 * u_plane.stride;
                    let u_row1 = y1 * u_plane.stride;
                    let v_row0 = y0 * v_plane.stride;
                    let v_row1 = y1 * v_plane.stride;
                    let row_base = row * width_usize;

                    for (col, &(x0, x1, tx)) in x_coords.iter().enumerate() {
                        let (y_s, u_s, v_s) = unsafe {
                            (
                                S::read_at_f32(y_plane.base, y_row_off, col),
                                sample_bilinear_precomputed::<S>(
                                    u_plane, u_row0, u_row1, ty, x0, x1, tx,
                                ),
                                sample_bilinear_precomputed::<S>(
                                    v_plane, v_row0, v_row1, ty, x0, x1, tx,
                                ),
                            )
                        };
                        let (r, g, b) = matrix_kind.to_rgb(y_s, u_s, v_s);
                        unsafe { write_bgra_pixel(dst, row_base + col, r, g, b) };
                    }
                }
            }
        },
    }

    // SAFETY: Every pixel `[0..width_usize * height_usize)` wrote 4 initialized
    // bytes (`bgra_len` total) into `bgra`'s allocation.
    unsafe {
        bgra.set_len(bgra_len);
    }
    Ok(bgra)
}

#[inline(always)]
fn float_to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// `(Kr, Kb)` luma coefficients for an H.273 matrix code.
fn luma_coefficients(matrix: u16) -> (f32, f32) {
    match matrix {
        1 => (0.2126, 0.0722),      // BT.709
        4 => (0.30, 0.11),          // FCC
        5 | 6 => (0.299, 0.114),    // BT.601
        7 => (0.212, 0.087),        // SMPTE 240M
        9 | 10 => (0.2627, 0.0593), // BT.2020
        11 => (0.2627, 0.0593),     // SMPTE 2085 (approx. BT.2020)
        14 => (0.2627, 0.0593),     // ICtCp (approx. BT.2020)
        _ => (0.2126, 0.0722),
    }
}

/// Inverse transfer (gamma-encoded → linear) for one normalized sample.
fn linearize(transfer: u16, v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    match transfer {
        // BT.709 / BT.601 / BT.2020 OETF family.
        1 | 6 | 14 | 15 => {
            if v < 0.0812 {
                v / 4.5
            } else {
                ((v + 0.099) / 1.099).powf(1.0 / 0.45)
            }
        },
        4 => v.powf(2.2),
        5 => v.powf(2.8),
        8 => v,
        // SMPTE ST 2084 (PQ): anchor 1 000 nits to 1.0.
        16 => {
            let (m1, m2) = (0.159_301_76f32, 78.843_75f32);
            let (c1, c2, c3) = (0.835_937_5f32, 18.851_563f32, 18.687_5f32);
            let vp = v.powf(1.0 / m2);
            let num = (vp - c1).max(0.0);
            let den = c2 - c3 * vp;
            if den <= 0.0 {
                10.0
            } else {
                (num / den).powf(1.0 / m1) * 10.0
            }
        },
        // HLG inverse OETF (BT.2100).
        18 => {
            let (a, b, c) = (0.178_832_77f32, 0.284_668_92f32, 0.559_910_7f32);
            if v <= 0.5 {
                v * v / 3.0
            } else {
                (((v - c) / a).exp() + b) / 12.0
            }
        },
        // sRGB (13), unspecified (2), and fallback.
        _ => {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        },
    }
}

fn srgb_encode(linear: f32) -> f32 {
    let v = linear.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn build_lut(f: impl Fn(f32) -> f32) -> [f32; LUT_SIZE] {
    let mut lut = [0f32; LUT_SIZE];
    for (index, entry) in lut.iter_mut().enumerate() {
        *entry = f(index as f32 / (LUT_SIZE - 1) as f32);
    }
    lut
}

#[inline(always)]
fn lut_lookup(lut: &[f32; LUT_SIZE], v: f32) -> f32 {
    let index = (v.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32).round() as usize;
    lut[index]
}

type Mat3 = [[f32; 3]; 3];

fn primaries_xy(code: u16) -> ([f32; 2], [f32; 2], [f32; 2], [f32; 2]) {
    const D65: [f32; 2] = [0.3127, 0.3290];
    const C: [f32; 2] = [0.310, 0.316];
    match code {
        4 => ([0.67, 0.33], [0.21, 0.71], [0.14, 0.08], C),
        5 => ([0.64, 0.33], [0.29, 0.60], [0.15, 0.06], D65),
        6 | 7 => ([0.63, 0.34], [0.31, 0.595], [0.155, 0.07], D65),
        8 => ([0.681, 0.319], [0.243, 0.692], [0.145, 0.049], C),
        9 => ([0.708, 0.292], [0.170, 0.797], [0.131, 0.046], D65),
        10 => ([1.0, 0.0], [0.0, 1.0], [0.0, 0.0], [1.0 / 3.0, 1.0 / 3.0]),
        11 => (
            [0.680, 0.320],
            [0.265, 0.690],
            [0.150, 0.060],
            [0.314, 0.351],
        ),
        12 => ([0.680, 0.320], [0.265, 0.690], [0.150, 0.060], D65),
        22 => ([0.630, 0.340], [0.295, 0.605], [0.155, 0.077], D65),
        _ => ([0.64, 0.33], [0.30, 0.60], [0.15, 0.06], D65),
    }
}

fn mat_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0f32; 3]; 3];
    for (row, out_row) in out.iter_mut().enumerate() {
        for (col, cell) in out_row.iter_mut().enumerate() {
            *cell = a[row][0] * b[0][col] + a[row][1] * b[1][col] + a[row][2] * b[2][col];
        }
    }
    out
}

fn mat_invert(m: &Mat3) -> Mat3 {
    let (a, b, c) = (m[0][0], m[0][1], m[0][2]);
    let (d, e, f) = (m[1][0], m[1][1], m[1][2]);
    let (g, h, i) = (m[2][0], m[2][1], m[2][2]);
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if det.abs() < 1e-12 {
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    let inv_det = 1.0 / det;
    [
        [
            (e * i - f * h) * inv_det,
            (c * h - b * i) * inv_det,
            (b * f - c * e) * inv_det,
        ],
        [
            (f * g - d * i) * inv_det,
            (a * i - c * g) * inv_det,
            (c * d - a * f) * inv_det,
        ],
        [
            (d * h - e * g) * inv_det,
            (b * g - a * h) * inv_det,
            (a * e - b * d) * inv_det,
        ],
    ]
}

fn primaries_to_xyz(code: u16) -> Mat3 {
    let (r, g, b, w) = primaries_xy(code);
    let to_xyz = |xy: [f32; 2]| [xy[0] / xy[1], 1.0, (1.0 - xy[0] - xy[1]) / xy[1]];
    let (r_xyz, g_xyz, b_xyz, w_xyz) = (to_xyz(r), to_xyz(g), to_xyz(b), to_xyz(w));
    let p = [
        [r_xyz[0], g_xyz[0], b_xyz[0]],
        [1.0, 1.0, 1.0],
        [r_xyz[2], g_xyz[2], b_xyz[2]],
    ];
    let p_inv = mat_invert(&p);
    let s = [
        p_inv[0][0] * w_xyz[0] + p_inv[0][1] * w_xyz[1] + p_inv[0][2] * w_xyz[2],
        p_inv[1][0] * w_xyz[0] + p_inv[1][1] * w_xyz[1] + p_inv[1][2] * w_xyz[2],
        p_inv[2][0] * w_xyz[0] + p_inv[2][1] * w_xyz[1] + p_inv[2][2] * w_xyz[2],
    ];
    [
        [p[0][0] * s[0], p[0][1] * s[1], p[0][2] * s[2]],
        [p[1][0] * s[0], p[1][1] * s[1], p[1][2] * s[2]],
        [p[2][0] * s[0], p[2][1] * s[1], p[2][2] * s[2]],
    ]
}

#[cfg(test)]
mod tests {
    use super::{Av1SoftwareDecoder, PixelLayout, YuvColorInfo, yuv_to_bgra};

    /// 4.0 KB progressive MP4: AV1 (`av01`) at 320x240, 10 samples.
    const AV1_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/av1.mp4");

    fn assert_bgra_close(actual: &[u8], expected: [u8; 4], tol: u8) {
        assert_eq!(actual.len(), 4);
        for (channel, (&a, e)) in actual.iter().zip(expected).enumerate() {
            assert!(
                a.abs_diff(e) <= tol,
                "BGRA channel {channel}: got {a}, expected {e} (tol {tol})"
            );
        }
    }

    #[test]
    fn yuv_to_bgra_bt709_limited_8bit_primaries() {
        let color = YuvColorInfo::bt709_limited();
        // White: Y=235, U=128, V=128 -> BGRA [255, 255, 255, 255].
        let white = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv420,
            &[&[235; 4], &[128], &[128]],
            &color,
        )
        .expect("white converts");
        for px in white.chunks_exact(4) {
            assert_bgra_close(px, [255, 255, 255, 255], 0);
        }

        // Black: Y=16, U=128, V=128 -> BGRA [0, 0, 0, 255].
        let black = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv420,
            &[&[16; 4], &[128], &[128]],
            &color,
        )
        .expect("black converts");
        for px in black.chunks_exact(4) {
            assert_bgra_close(px, [0, 0, 0, 255], 0);
        }

        // Pure Red in BT.709 limited 8-bit: Y=63, U=102, V=240 -> BGRA [0, 0, 255, 255].
        let red = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv420,
            &[&[63; 4], &[102], &[240]],
            &color,
        )
        .expect("red converts");
        for px in red.chunks_exact(4) {
            assert_bgra_close(px, [0, 0, 255, 255], 2);
        }

        // Pure Green in BT.709 limited 8-bit: Y=173, U=42, V=26 -> BGRA [0, 255, 0, 255].
        let green = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv420,
            &[&[173; 4], &[42], &[26]],
            &color,
        )
        .expect("green converts");
        for px in green.chunks_exact(4) {
            assert_bgra_close(px, [0, 255, 0, 255], 2);
        }

        // Pure Blue in BT.709 limited 8-bit: Y=32, U=240, V=118 -> BGRA [255, 0, 0, 255].
        let blue = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv420,
            &[&[32; 4], &[240], &[118]],
            &color,
        )
        .expect("blue converts");
        for px in blue.chunks_exact(4) {
            assert_bgra_close(px, [255, 0, 0, 255], 2);
        }
    }

    #[test]
    fn yuv_to_bgra_bt601_limited_and_full_range_8bit() {
        // Pure Red in BT.601 limited 8-bit: Y=81, U=90, V=240 -> BGRA [0, 0, 255, 255].
        let limited = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv420,
            &[&[81; 4], &[90], &[240]],
            &YuvColorInfo::bt601_limited(),
        )
        .expect("BT.601 limited red");
        assert_bgra_close(&limited[0..4], [0, 0, 255, 255], 2);

        // BT.601 full-range white (Y=255) and black (Y=0).
        let full_white = yuv_to_bgra(
            1,
            1,
            8,
            PixelLayout::Yuv444,
            &[&[255], &[128], &[128]],
            &YuvColorInfo::bt601_full(),
        )
        .expect("BT.601 full white");
        assert_bgra_close(&full_white, [255, 255, 255, 255], 0);

        let full_black = yuv_to_bgra(
            1,
            1,
            8,
            PixelLayout::Yuv444,
            &[&[0], &[128], &[128]],
            &YuvColorInfo::bt601_full(),
        )
        .expect("BT.601 full black");
        assert_bgra_close(&full_black, [0, 0, 0, 255], 0);

        // Confirm BT.709 and BT.601 produce distinct RGB for the same saturated YUV.
        let as_709 = yuv_to_bgra(
            1,
            1,
            8,
            PixelLayout::Yuv444,
            &[&[81], &[90], &[240]],
            &YuvColorInfo::bt709_limited(),
        )
        .expect("BT.709 comparison");
        assert_ne!(&limited[0..4], &as_709[0..4]);
    }

    #[test]
    fn yuv_to_bgra_10bit_limited_and_full_range() {
        // 10-bit BT.709 limited white (Y=940, U=512, V=512) and black (Y=64).
        let white_10 = yuv_to_bgra(
            2,
            2,
            10,
            PixelLayout::Yuv420,
            &[&[940; 4], &[512], &[512]],
            &YuvColorInfo::bt709_limited(),
        )
        .expect("10-bit limited white");
        assert_bgra_close(&white_10[0..4], [255, 255, 255, 255], 0);

        let black_10 = yuv_to_bgra(
            2,
            2,
            10,
            PixelLayout::Yuv420,
            &[&[64; 4], &[512], &[512]],
            &YuvColorInfo::bt709_limited(),
        )
        .expect("10-bit limited black");
        assert_bgra_close(&black_10[0..4], [0, 0, 0, 255], 0);

        // 10-bit BT.709 limited pure red: Y=250 (63<<2), U=409, V=960 -> BGRA [0, 0, 255, 255].
        let red_10 = yuv_to_bgra(
            2,
            2,
            10,
            PixelLayout::Yuv420,
            &[&[250; 4], &[409], &[960]],
            &YuvColorInfo::bt709_limited(),
        )
        .expect("10-bit limited red");
        assert_bgra_close(&red_10[0..4], [0, 0, 255, 255], 2);

        // 10-bit full range white (Y=1023) and black (Y=0).
        let full_white_10 = yuv_to_bgra(
            1,
            1,
            10,
            PixelLayout::Yuv444,
            &[&[1023], &[512], &[512]],
            &YuvColorInfo::bt709_full(),
        )
        .expect("10-bit full white");
        assert_bgra_close(&full_white_10, [255, 255, 255, 255], 0);

        // 10-bit monochrome (I400) mid-gray.
        let mono_10 = yuv_to_bgra(
            1,
            1,
            10,
            PixelLayout::Monochrome,
            &[&[512]],
            &YuvColorInfo::bt709_full(),
        )
        .expect("10-bit monochrome");
        assert_bgra_close(&mono_10, [128, 128, 128, 255], 1);
    }

    #[test]
    fn yuv_to_bgra_rejects_invalid_inputs() {
        let color = YuvColorInfo::bt709_limited();
        assert!(yuv_to_bgra(0, 2, 8, PixelLayout::Yuv420, &[&[], &[], &[]], &color).is_err());
        assert!(yuv_to_bgra(2, 2, 9, PixelLayout::Yuv420, &[&[0; 4], &[0], &[0]], &color).is_err());
        assert!(yuv_to_bgra(2, 2, 8, PixelLayout::Yuv420, &[&[0; 4]], &color).is_err());
        assert!(yuv_to_bgra(2, 2, 8, PixelLayout::Yuv420, &[&[0; 3], &[0], &[0]], &color).is_err());
    }

    #[test]
    fn yuv_to_bgra_identity_ycgco_422_and_hdr_color_management() {
        // Identity (matrix = 0): planes are G, B, R -> BGRA [B, G, R, 255].
        let identity_color = YuvColorInfo {
            primaries: 1,
            transfer: 13,
            matrix: 0,
            full_range: true,
        };
        let gbr = yuv_to_bgra(
            1,
            1,
            8,
            PixelLayout::Yuv444,
            &[&[100], &[200], &[50]],
            &identity_color,
        )
        .expect("identity converts");
        assert_bgra_close(&gbr, [200, 100, 50, 255], 0);

        // YUV 4:2:2 horizontal subsampling (2x2 image -> 1x2 chroma planes).
        let yuv422 = yuv_to_bgra(
            2,
            2,
            8,
            PixelLayout::Yuv422,
            &[&[235; 4], &[128; 2], &[128; 2]],
            &YuvColorInfo::bt709_limited(),
        )
        .expect("4:2:2 converts");
        for px in yuv422.chunks_exact(4) {
            assert_bgra_close(px, [255, 255, 255, 255], 0);
        }

        // Wide-gamut HDR (BT.2020 + HLG, 10-bit full range) exercises the
        // linearization LUT + primaries matrix + sRGB encode LUT path.
        let hdr_color = YuvColorInfo {
            primaries: 9,
            transfer: 18,
            matrix: 9,
            full_range: true,
        };
        let hdr_white = yuv_to_bgra(
            1,
            1,
            10,
            PixelLayout::Yuv444,
            &[&[1023], &[512], &[512]],
            &hdr_color,
        )
        .expect("HDR HLG white converts");
        assert_bgra_close(&hdr_white, [255, 255, 255, 255], 1);

        let hdr_black = yuv_to_bgra(
            1,
            1,
            10,
            PixelLayout::Yuv444,
            &[&[0], &[512], &[512]],
            &hdr_color,
        )
        .expect("HDR HLG black converts");
        assert_bgra_close(&hdr_black, [0, 0, 0, 255], 0);
    }

    #[test]
    fn rejects_invalid_obus_and_av1c_without_panicking() {
        assert!(Av1SoftwareDecoder::with_av1c(&[]).is_err());
        assert!(Av1SoftwareDecoder::with_av1c(&[0x01, 0x00, 0x0c, 0x00]).is_err());

        let mut decoder = Av1SoftwareDecoder::new().expect("rav1d opens");
        // Empty packet is a no-op.
        assert!(decoder.decode(&[], 0).expect("empty is ok").is_empty());

        // Overrunning / truncated OBUs must return `Err`, never panic.
        let invalid_obus: &[&[u8]] = &[
            &[0xff, 0xff, 0xff, 0xff],
            &[0x0a, 0x7f, 0x00],
            &[0x32, 0x7f, 0x00],
            &[0x0a, 0x01, 0x00],
        ];
        for (idx, packet) in invalid_obus.iter().enumerate() {
            assert!(
                decoder.decode(packet, idx as i64 * 1000).is_err(),
                "invalid OBU #{idx} must be rejected"
            );
        }

        // Unknown / zero-length OBU bytes must never panic even if ignored.
        for packet in [&[0x80u8][..], &[0x7a, 0x00][..]] {
            let _ = decoder.decode(packet, 99_000);
        }

        // Decoder remains safe to flush and reset afterwards.
        let _ = decoder.flush();
        decoder.reset();
    }

    #[test]
    fn decodes_wpt_av1_mp4_samples_to_bgra() {
        // Extract sample offsets/sizes from `av1.mp4` (`stsz` + `stco`) and
        // decode all 10 AV1 temporal units through `Av1SoftwareDecoder`.
        fn find_atom<'a>(data: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
            let pos = data
                .windows(4)
                .position(|w| w == tag)
                .expect("atom present in fixture");
            assert!(pos >= 4);
            let size =
                u32::from_be_bytes([data[pos - 4], data[pos - 3], data[pos - 2], data[pos - 1]])
                    as usize;
            &data[pos + 4..pos - 4 + size]
        }

        let av1c = find_atom(AV1_MP4, b"av1C");
        let stsz = find_atom(AV1_MP4, b"stsz");
        let sample_count = u32::from_be_bytes([stsz[8], stsz[9], stsz[10], stsz[11]]) as usize;
        assert!(sample_count > 0);
        let mut sizes = Vec::with_capacity(sample_count);
        for i in 0..sample_count {
            let off = 12 + i * 4;
            sizes.push(
                u32::from_be_bytes([stsz[off], stsz[off + 1], stsz[off + 2], stsz[off + 3]])
                    as usize,
            );
        }
        let stco = find_atom(AV1_MP4, b"stco");
        let mut offset = u32::from_be_bytes([stco[8], stco[9], stco[10], stco[11]]) as usize;

        let mut decoder = Av1SoftwareDecoder::with_av1c(av1c).expect("Av1SoftwareDecoder opens");
        let mut frames = Vec::new();
        for (idx, size) in sizes.into_iter().enumerate() {
            let sample = &AV1_MP4[offset..offset + size];
            offset += size;
            let pts_us = idx as i64 * 100_000;
            frames.extend(decoder.decode(sample, pts_us).expect("AV1 sample decodes"));
        }
        frames.extend(decoder.flush().expect("AV1 flush succeeds"));

        assert!(!frames.is_empty(), "must decode at least one AV1 frame");
        for frame in &frames {
            assert_eq!((frame.width, frame.height), (320, 240));
            assert_eq!(frame.data.len(), 320 * 240 * 4);
            assert!(
                frame.data.chunks_exact(4).all(|px| px[3] == 255),
                "all decoded BGRA pixels must have opaque alpha"
            );
        }
        assert!(
            frames[0]
                .data
                .chunks_exact(4)
                .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0),
            "first decoded AV1 frame must have non-zero pixel data"
        );
    }
}
