/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A small safe wrapper around rav1d's C API, just enough to decode one
//! still AV1 frame. All `unsafe` lives in this module: pointers handed to
//! rav1d are owned by the `Dav1dData`/`Dav1dPicture` values we create, and
//! plane bytes are copied out before the picture is released.

use std::mem::MaybeUninit;
use std::ptr::NonNull;

use rav1d::Dav1dResult;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use crate::color::ColorInfo;
use crate::{AvifError, MAX_PIXELS, Result};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PixelLayout {
    Monochrome,
    Yuv420,
    Yuv422,
    Yuv444,
}

impl PixelLayout {
    /// Chroma subsampling factors (x, y); (0, 0) for monochrome.
    pub(crate) fn subsampling(self) -> (u32, u32) {
        match self {
            PixelLayout::Monochrome => (0, 0),
            PixelLayout::Yuv420 => (2, 2),
            PixelLayout::Yuv422 => (2, 1),
            PixelLayout::Yuv444 => (1, 1),
        }
    }
}

/// One decoded frame with its planes copied into owned, packed buffers.
/// Samples keep their native bit depth inside `u16` containers.
pub(crate) struct RawPicture {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u32,
    pub layout: PixelLayout,
    /// Y plane first, then U and V (absent for monochrome).
    pub planes: Vec<Vec<u16>>,
    pub sequence_color: ColorInfo,
}

struct Context(Option<Dav1dContext>);

impl Drop for Context {
    fn drop(&mut self) {
        if self.0.is_some() {
            // SAFETY: `self.0` came from `dav1d_open` and is closed once.
            unsafe {
                dav1d_close(NonNull::new(&mut self.0));
            }
        }
    }
}

fn is_try_again(result: Dav1dResult) -> bool {
    // `Dav1dResult` carries negated errno values, like the C API.
    result.0 == -libc::EAGAIN
}

/// Decode the first frame of an AV1 low-overhead bitstream (the framing
/// AVIF stores in `mdat`, optionally preceded by `av1C` config OBUs).
pub(crate) fn decode_av1(stream: &[u8]) -> Result<RawPicture> {
    // SAFETY: every call below follows the C API contract documented at the
    // top of this module; see the per-call notes.
    unsafe {
        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: `settings` points to writable memory of the right type.
        dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).unwrap());
        // SAFETY: `dav1d_default_settings` initialized the struct.
        let mut settings = settings.assume_init();
        settings.n_threads = 1;
        settings.max_frame_delay = 1;
        settings.apply_grain = 1;
        settings.frame_size_limit = MAX_PIXELS as u32;

        let mut context = Context(None);
        // SAFETY: both pointers are valid for the duration of the call.
        let result = dav1d_open(NonNull::new(&mut context.0), NonNull::new(&mut settings));
        if result.0 != 0 || context.0.is_none() {
            return Err(AvifError::DecodeFailed);
        }
        let ctx = context.0;

        let mut data = Dav1dData::default();
        // SAFETY: `data` is a valid Dav1dData to fill with an allocation.
        let buffer = dav1d_data_create(NonNull::new(&mut data), stream.len());
        if buffer.is_null() {
            return Err(AvifError::DecodeFailed);
        }
        // SAFETY: `buffer` is `stream.len()` writable bytes owned by `data`.
        std::ptr::copy_nonoverlapping(stream.as_ptr(), buffer, stream.len());

        // Send until consumed, pulling pictures as they become available.
        let mut picture = None;
        for _ in 0..64 {
            if data.sz > 0 {
                // SAFETY: `ctx` is open; `data` holds the remaining bytes.
                let result = dav1d_send_data(ctx, NonNull::new(&mut data));
                if result.0 != 0 && !is_try_again(result) {
                    break;
                }
            }
            let mut out = MaybeUninit::<Dav1dPicture>::uninit();
            // SAFETY: `ctx` is open; `out` is writable memory.
            let result = dav1d_get_picture(ctx, NonNull::new(out.as_mut_ptr()));
            if result.0 == 0 {
                // SAFETY: a zero result means `out` was fully written.
                picture = Some(out.assume_init());
                break;
            }
            if !is_try_again(result) {
                break;
            }
        }
        let Some(mut picture) = picture else {
            // SAFETY: `data` may still own an allocation to release.
            dav1d_data_unref(NonNull::new(&mut data));
            return Err(AvifError::DecodeFailed);
        };
        let copied = copy_planes(&picture);
        // SAFETY: `picture` came from `dav1d_get_picture`; planes copied.
        dav1d_picture_unref(NonNull::new(&mut picture));
        // SAFETY: releasing any unconsumed input allocation.
        dav1d_data_unref(NonNull::new(&mut data));
        copied
    }
}

/// Copy the planes out of a decoded picture.
///
/// # Safety
/// `picture` must be a live picture from `dav1d_get_picture`; it stays
/// alive for the whole call (the caller unreferences it afterwards).
unsafe fn copy_planes(picture: &Dav1dPicture) -> Result<RawPicture> {
    let width = picture.p.w;
    let height = picture.p.h;
    if width <= 0 || height <= 0 || width as u64 * height as u64 > MAX_PIXELS {
        return Err(AvifError::DecodeFailed);
    }
    let (width, height) = (width as u32, height as u32);
    let bit_depth = picture.p.bpc as u32;
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(AvifError::DecodeFailed);
    }
    let layout = match picture.p.layout {
        DAV1D_PIXEL_LAYOUT_I400 => PixelLayout::Monochrome,
        DAV1D_PIXEL_LAYOUT_I420 => PixelLayout::Yuv420,
        DAV1D_PIXEL_LAYOUT_I422 => PixelLayout::Yuv422,
        DAV1D_PIXEL_LAYOUT_I444 => PixelLayout::Yuv444,
        _ => return Err(AvifError::DecodeFailed),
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
    let bytes_per_sample = if bit_depth > 8 { 2 } else { 1 };
    let mut planes = Vec::with_capacity(plane_count);
    for plane in 0..plane_count {
        let (plane_width, plane_height) = plane_sizes[plane.min(1)];
        let stride = picture.stride[plane.min(1)];
        let Some(base) = picture.data[plane] else {
            return Err(AvifError::DecodeFailed);
        };
        if stride < (plane_width as isize) * (bytes_per_sample as isize) {
            return Err(AvifError::DecodeFailed);
        }
        let base = base.as_ptr() as *const u8;
        let mut samples = Vec::with_capacity(plane_width as usize * plane_height as usize);
        for row in 0..plane_height as usize {
            // SAFETY: dav1d guarantees `stride` bytes per row for
            // `plane_height` rows starting at `base`.
            let row_ptr = unsafe { base.add(row * stride as usize) };
            if bytes_per_sample == 1 {
                // SAFETY: the row holds `plane_width` bytes.
                let row_bytes =
                    unsafe { std::slice::from_raw_parts(row_ptr, plane_width as usize) };
                samples.extend(row_bytes.iter().map(|byte| *byte as u16));
            } else {
                // SAFETY: the row holds `plane_width` little-endian u16s.
                let row_bytes =
                    unsafe { std::slice::from_raw_parts(row_ptr, plane_width as usize * 2) };
                samples.extend(
                    row_bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| u16::from_le_bytes(*pair)),
                );
            }
        }
        planes.push(samples);
    }

    let sequence_color = picture
        .seq_hdr
        .map(|header| {
            // SAFETY: `seq_hdr` points to the sequence header that owns
            // this picture's lifetime.
            let header = unsafe { header.as_ref() };
            if header.color_description_present != 0 {
                ColorInfo {
                    primaries: header.pri as u16,
                    transfer: header.trc as u16,
                    matrix: header.mtrx as u16,
                    full_range: header.color_range != 0,
                }
            } else {
                ColorInfo {
                    primaries: 2,
                    transfer: 2,
                    matrix: 2,
                    full_range: header.color_range != 0,
                }
            }
        })
        .unwrap_or_default();

    Ok(RawPicture {
        width,
        height,
        bit_depth,
        layout,
        planes,
        sequence_color,
    })
}
