/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! YUV-to-sRGB conversion for decoded AV1 frames.
//!
//! The pipeline follows H.273: range expansion, matrix decode in the
//! signal's own primaries, linearization through the transfer function,
//! a chromaticity conversion to sRGB primaries when needed, and sRGB
//! encoding. HDR transfers (PQ/HLG) are tone-mapped crudely to SDR —
//! enough to be recognizable, not a color-managed rendering.

use crate::decoder::{PixelLayout, RawPicture};

/// H.273 color description codes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ColorInfo {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

impl Default for ColorInfo {
    fn default() -> Self {
        // Unspecified everywhere; the matrix guess happens in `to_rgba`.
        ColorInfo {
            primaries: 2,
            transfer: 2,
            matrix: 2,
            full_range: false,
        }
    }
}

impl ColorInfo {
    pub(crate) fn from_sequence(picture: &RawPicture) -> Self {
        picture.sequence_color
    }
}

const LUT_SIZE: usize = 4096;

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
        // SMPTE ST 2084 (PQ): result is luminance relative to 10 000 nits;
        // anchor 1 000 nits to 1.0 and let the sRGB encode clip above it.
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
        // sRGB (13), unspecified (2), and anything else: sRGB curve.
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

fn lut_lookup(lut: &[f32; LUT_SIZE], v: f32) -> f32 {
    let index = (v.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32).round() as usize;
    lut[index]
}

/// (Kr, Kb) luma coefficients for an H.273 matrix code.
fn luma_coefficients(matrix: u16) -> (f32, f32) {
    match matrix {
        1 => (0.2126, 0.0722),      // BT.709
        4 => (0.30, 0.11),          // FCC
        5 | 6 => (0.299, 0.114),    // BT.601
        7 => (0.212, 0.087),        // SMPTE 240M
        9 | 10 => (0.2627, 0.0593), // BT.2020
        11 => (0.2627, 0.0593),     // SMPTE 2085: approximated as BT.2020
        14 => (0.2627, 0.0593),     // ICTCP: approximated as BT.2020
        _ => (0.2126, 0.0722),
    }
}

/// Chromaticities (R, G, B, white) as xy pairs for an H.273 primaries code.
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

type Mat3 = [[f32; 3]; 3];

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

/// RGB-(linear)-to-XYZ matrix for a set of chromaticities.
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

/// Bilinear sample of a packed plane at fractional coordinates.
fn sample_bilinear(plane: &[u16], width: u32, height: u32, x: f32, y: f32) -> f32 {
    let x = x.clamp(0.0, width.saturating_sub(1) as f32);
    let y = y.clamp(0.0, height.saturating_sub(1) as f32);
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = (
        (x0 + 1).min(width.saturating_sub(1) as usize),
        (y0 + 1).min(height.saturating_sub(1) as usize),
    );
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let w = width as usize;
    let (a, b) = (plane[y0 * w + x0] as f32, plane[y0 * w + x1] as f32);
    let (c, d) = (plane[y1 * w + x0] as f32, plane[y1 * w + x1] as f32);
    (a * (1.0 - tx) + b * tx) * (1.0 - ty) + (c * (1.0 - tx) + d * tx) * ty
}

pub(crate) fn to_rgba(picture: &RawPicture, info: &ColorInfo) -> Vec<u8> {
    let (width, height) = (picture.width, picture.height);
    let matrix = match info.matrix {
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

    let max_value = ((1u32 << picture.bit_depth) - 1) as f32;
    let shift = picture.bit_depth.saturating_sub(8);
    // Sample-to-normalized-scale factors, applied as (s - offset) * scale.
    let (y_offset, y_scale, c_offset, c_scale) = if info.full_range || identity {
        (
            0.0,
            1.0 / max_value,
            (1 << (picture.bit_depth - 1)) as f32,
            1.0 / max_value,
        )
    } else {
        (
            (16 << shift) as f32,
            1.0 / ((235 - 16) << shift) as f32,
            (128 << shift) as f32,
            1.0 / ((240 - 16) << shift) as f32,
        )
    };

    let linearize_lut = build_lut(|v| linearize(info.transfer, v));
    let encode_lut = build_lut(srgb_encode);
    let primaries_matrix: Option<Mat3> = if info.primaries == 1 || info.primaries == 2 {
        None
    } else {
        Some(mat_mul(
            &mat_invert(&primaries_to_xyz(1)),
            &primaries_to_xyz(info.primaries),
        ))
    };

    let (ssx, ssy) = picture.layout.subsampling();
    let chroma_width = width.div_ceil(ssx.max(1));
    let chroma_height = height.div_ceil(ssy.max(1));
    let y_plane = &picture.planes[0];
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    for row in 0..height as usize {
        for col in 0..width as usize {
            let y_sample = y_plane[row * width as usize + col] as f32;
            let (r, g, b);
            if picture.layout == PixelLayout::Monochrome {
                let y = (y_sample - y_offset) * y_scale;
                (r, g, b) = (y, y, y);
            } else {
                let cx = (col as f32 + 0.5) / ssx as f32 - 0.5;
                let cy = (row as f32 + 0.5) / ssy as f32 - 0.5;
                let u_sample =
                    sample_bilinear(&picture.planes[1], chroma_width, chroma_height, cx, cy);
                let v_sample =
                    sample_bilinear(&picture.planes[2], chroma_width, chroma_height, cx, cy);
                if identity {
                    // Identity matrix: planes are G, B, R in that order.
                    g = y_sample / max_value;
                    b = u_sample / max_value;
                    r = v_sample / max_value;
                } else {
                    let y = (y_sample - y_offset) * y_scale;
                    let cb = (u_sample - c_offset) * c_scale;
                    let cr = (v_sample - c_offset) * c_scale;
                    if ycgco {
                        // Plane order is Y, Cg, Co.
                        let (cg, co) = (cb, cr);
                        g = y + cg;
                        b = y - cg - co;
                        r = b + 2.0 * co;
                    } else {
                        r = y + 2.0 * (1.0 - kr) * cr;
                        b = y + 2.0 * (1.0 - kb) * cb;
                        g = (y - kr * r - kb * b) / kg;
                    }
                }
            }
            let (mut lr, mut lg, mut lb) = (
                lut_lookup(&linearize_lut, r),
                lut_lookup(&linearize_lut, g),
                lut_lookup(&linearize_lut, b),
            );
            if let Some(m) = &primaries_matrix {
                (lr, lg, lb) = (
                    m[0][0] * lr + m[0][1] * lg + m[0][2] * lb,
                    m[1][0] * lr + m[1][1] * lg + m[1][2] * lb,
                    m[2][0] * lr + m[2][1] * lg + m[2][2] * lb,
                );
            }
            let pixel = &mut rgba[(row * width as usize + col) * 4..];
            pixel[0] = (lut_lookup(&encode_lut, lr) * 255.0 + 0.5) as u8;
            pixel[1] = (lut_lookup(&encode_lut, lg) * 255.0 + 0.5) as u8;
            pixel[2] = (lut_lookup(&encode_lut, lb) * 255.0 + 0.5) as u8;
            pixel[3] = 255;
        }
    }
    rgba
}
