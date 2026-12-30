/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust AVIF still-image decoding.
//!
//! The pipeline is: ISOBMFF demuxing ([`demux`]) finds the primary image
//! item (including grid tiles and an optional alpha auxiliary item), the
//! AV1 samples are decoded with `rav1d` ([`decoder`]), and the resulting
//! YUV planes are converted to straight-alpha sRGB RGBA8 ([`color`]).
//! Animated sequences (`avis`) decode their primary still item, matching
//! what an `<img>` without animation support would show first.

mod color;
mod decoder;
mod demux;

use std::fmt;

use demux::{AvifFile, ItemId};

/// A decoded AVIF image: straight (unpremultiplied) alpha RGBA8 pixels in
/// sRGB, row-major, `width * height * 4` bytes.
#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Clockwise quarter turns to apply for display (`irot`), 0–3.
    pub quarter_turns_clockwise: u8,
    /// Whether the image is mirrored (`imir`): `Some(true)` mirrors across
    /// the vertical axis (left-right flip), `Some(false)` across the
    /// horizontal axis (top-bottom flip), `None` is unmirrored.
    pub mirrored: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AvifError {
    /// The data is not an AVIF file (no `avif`/`avis` brand).
    NotAvif,
    /// The file is truncated or structurally invalid.
    Malformed(&'static str),
    /// A feature this decoder does not implement yet.
    Unsupported(&'static str),
    /// The AV1 decoder rejected the sample data.
    DecodeFailed,
}

impl fmt::Display for AvifError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AvifError::NotAvif => write!(f, "not an AVIF file"),
            AvifError::Malformed(why) => write!(f, "malformed AVIF: {why}"),
            AvifError::Unsupported(why) => write!(f, "unsupported AVIF feature: {why}"),
            AvifError::DecodeFailed => write!(f, "AV1 decoding failed"),
        }
    }
}

impl std::error::Error for AvifError {}

pub type Result<T> = std::result::Result<T, AvifError>;

/// The largest image we will decode, in pixels. AVIF allows far bigger
/// images; this bounds readback memory the same way other decoders do.
pub(crate) const MAX_PIXELS: u64 = 1 << 28;

/// Whether `data` starts with an AVIF `ftyp` box (major brand `avif` or
/// `avis`, or `avif` among the compatible brands).
pub fn is_avif(data: &[u8]) -> bool {
    demux::has_avif_brand(data)
}

/// Decode the primary image of an AVIF file to RGBA8.
pub fn decode(data: &[u8]) -> Result<DecodedImage> {
    let file = AvifFile::parse(data)?;
    let primary = file.primary_item_id()?;
    let mut image = decode_item(&file, data, primary, 0)?;
    // The coded size should match `ispe`; trust the decoded planes, but
    // crop/pad defensively if a grid declared a smaller output size.
    if let Some(alpha_id) = file.alpha_item_id(primary) {
        match decode_item(&file, data, alpha_id, 0) {
            Ok(alpha) if alpha.width == image.width && alpha.height == image.height => {
                // The alpha item is monochrome: its red channel is the
                // (range-expanded) luma, which is the opacity.
                for (pixel, alpha_pixel) in image
                    .rgba
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(alpha.rgba.as_chunks::<4>().0.iter())
                {
                    pixel[3] = alpha_pixel[0];
                }
            },
            Ok(_) => log::warn!("AVIF alpha item size mismatch; ignoring alpha"),
            Err(error) => log::warn!("AVIF alpha item failed to decode ({error}); ignoring"),
        }
    }
    let (quarter_turns_clockwise, mirrored) = file.orientation(primary);
    image.quarter_turns_clockwise = quarter_turns_clockwise;
    image.mirrored = mirrored;
    Ok(image)
}

/// Decode one image item: an `av01` sample, or a `grid` of `av01` tiles
/// composited row-major and clipped to the grid's output size.
fn decode_item(file: &AvifFile<'_>, data: &[u8], item: ItemId, depth: u8) -> Result<DecodedImage> {
    if depth > 4 {
        return Err(AvifError::Malformed("item reference cycle"));
    }
    let item_type = file.item_type(item);
    match item_type.as_deref() {
        Some("grid") => decode_grid(file, data, item, depth),
        // Items without an `infe` type (older files) are treated as AV1
        // images when they carry an `av1C` property; `decode_av1_item`
        // checks that.
        Some("av01") | None => decode_av1_item(file, data, item),
        Some(other) => Err(AvifError::Unsupported(match other {
            "iovl" => "overlay images are not supported",
            _ => "unknown image item type",
        })),
    }
}

fn decode_av1_item(file: &AvifFile<'_>, data: &[u8], item: ItemId) -> Result<DecodedImage> {
    let sample = file.item_data(data, item)?;
    let mut stream = Vec::with_capacity(sample.len() + 64);
    // The `av1C` configuration OBUs precede the sample data; decoders
    // tolerate a repeated sequence header when it is also in-band.
    stream.extend_from_slice(file.config_obus(item));
    stream.extend_from_slice(&sample);
    let picture = decoder::decode_av1(&stream)?;
    let color_info = file
        .nclx_color(item)
        .unwrap_or_else(|| color::ColorInfo::from_sequence(&picture));
    let rgba = color::to_rgba(&picture, &color_info);
    Ok(DecodedImage {
        width: picture.width,
        height: picture.height,
        rgba,
        quarter_turns_clockwise: 0,
        mirrored: None,
    })
}

fn decode_grid(file: &AvifFile<'_>, data: &[u8], item: ItemId, depth: u8) -> Result<DecodedImage> {
    let grid_data = file.item_data(data, item)?;
    // Grid payload: version(1), flags(1), rows-1(1), columns-1(1), then the
    // output width/height as u32 each when flags bit 0 is set, else u16.
    if grid_data.len() < 8 {
        return Err(AvifError::Malformed("grid payload too short"));
    }
    let rows = grid_data[2] as usize + 1;
    let columns = grid_data[3] as usize + 1;
    let (out_width, out_height) = if grid_data[1] & 1 == 1 {
        if grid_data.len() < 12 {
            return Err(AvifError::Malformed("grid payload too short"));
        }
        (
            u32::from_be_bytes(grid_data[4..8].try_into().unwrap()),
            u32::from_be_bytes(grid_data[8..12].try_into().unwrap()),
        )
    } else {
        (
            u16::from_be_bytes(grid_data[4..6].try_into().unwrap()) as u32,
            u16::from_be_bytes(grid_data[6..8].try_into().unwrap()) as u32,
        )
    };
    if out_width as u64 * out_height as u64 > MAX_PIXELS {
        return Err(AvifError::Unsupported("image is too large"));
    }
    let tiles = file.derived_image_items(item);
    if tiles.len() != rows * columns || tiles.is_empty() {
        return Err(AvifError::Malformed("grid tile count mismatch"));
    }
    let mut rgba = vec![0u8; out_width as usize * out_height as usize * 4];
    let mut tile_width = 0u32;
    let mut tile_height = 0u32;
    for (index, tile_id) in tiles.iter().enumerate() {
        let tile = decode_item(file, data, *tile_id, depth + 1)?;
        if index == 0 {
            tile_width = tile.width;
            tile_height = tile.height;
        }
        let origin_x = (index % columns) as u32 * tile_width;
        let origin_y = (index / columns) as u32 * tile_height;
        let copy_width = tile.width.min(out_width.saturating_sub(origin_x));
        let copy_height = tile.height.min(out_height.saturating_sub(origin_y));
        for row in 0..copy_height as usize {
            let src = row * tile.width as usize * 4;
            let dst = ((origin_y as usize + row) * out_width as usize + origin_x as usize) * 4;
            let len = copy_width as usize * 4;
            rgba[dst..dst + len].copy_from_slice(&tile.rgba[src..src + len]);
        }
    }
    Ok(DecodedImage {
        width: out_width,
        height: out_height,
        rgba,
        quarter_turns_clockwise: 0,
        mirrored: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(image: &DecodedImage, x: u32, y: u32) -> [u8; 4] {
        let index = ((y * image.width + x) * 4) as usize;
        image.rgba[index..index + 4].try_into().unwrap()
    }

    fn assert_pixel_close(image: &DecodedImage, x: u32, y: u32, expected: [u8; 4], tol: u8) {
        let actual = pixel(image, x, y);
        for (channel, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            assert!(
                actual.abs_diff(expected) <= tol,
                "pixel ({x},{y}) channel {channel}: {actual} vs expected {expected} (tol {tol})"
            );
        }
    }

    fn assert_four_colors(data: &[u8], tol: u8) {
        let image = decode(data).expect("four-colors decodes");
        assert_eq!((image.width, image.height), (320, 240));
        assert_pixel_close(&image, 80, 60, [255, 255, 0, 255], tol);
        assert_pixel_close(&image, 240, 60, [255, 0, 0, 255], tol);
        assert_pixel_close(&image, 80, 180, [0, 0, 255, 255], tol);
        assert_pixel_close(&image, 240, 180, [0, 255, 0, 255], tol);
    }

    #[test]
    fn green_solid() {
        let data = include_bytes!("../../tests/wpt/tests/images/green.avif");
        let image = decode(data).expect("green decodes");
        assert_eq!((image.width, image.height), (2, 2));
        for y in 0..2 {
            for x in 0..2 {
                assert_pixel_close(&image, x, y, [0, 126, 3, 255], 3);
            }
        }
    }

    #[test]
    fn four_colors_identity() {
        assert_four_colors(
            include_bytes!("../../tests/wpt/tests/webcodecs/four-colors.avif"),
            4,
        );
    }

    #[test]
    fn four_colors_limited_range_420() {
        assert_four_colors(
            include_bytes!(
                "../../tests/wpt/tests/webcodecs/four-colors-limited-range-420-8bpc.avif"
            ),
            5,
        );
    }

    #[test]
    fn four_colors_hlg_10bit() {
        assert_four_colors(
            include_bytes!(
                "../../tests/wpt/tests/webcodecs/four-colors-full-range-hlg-420-10bpc.avif"
            ),
            10,
        );
    }

    #[test]
    fn alpha_auxiliary_item() {
        let data = include_bytes!(
            "../../tests/wpt/tests/html/canvas/element/manual/wide-gamut-canvas/resources/pattern-srgb-transparent.avif"
        );
        let image = decode(data).expect("transparent pattern decodes");
        assert_eq!((image.width, image.height), (20, 20));
        for y in 0..20 {
            for x in 0..20 {
                let alpha = pixel(&image, x, y)[3];
                assert!(alpha.abs_diff(128) <= 4, "alpha at ({x},{y}): {alpha}");
            }
        }
        assert_pixel_close(&image, 2, 2, [225, 30, 29, 128], 8);
    }

    #[test]
    fn animated_sequence_first_frame() {
        let data = include_bytes!("../../tests/wpt/tests/images/animated-avif.avif");
        let image = decode(data).expect("animated still item decodes");
        assert_eq!((image.width, image.height), (2, 2));
    }

    #[test]
    fn grid_tiles_composite() {
        // Generated with `avifenc -l --grid 2x2` from a 128x128 PNG with
        // red/green/blue/yellow quadrants; each tile is 64x64.
        let data = include_bytes!("tests/grid-2x2.avif");
        let image = decode(data).expect("grid decodes");
        assert_eq!((image.width, image.height), (128, 128));
        assert_pixel_close(&image, 32, 32, [255, 0, 0, 255], 3);
        assert_pixel_close(&image, 96, 32, [0, 255, 0, 255], 3);
        assert_pixel_close(&image, 32, 96, [0, 0, 255, 255], 3);
        assert_pixel_close(&image, 96, 96, [255, 255, 0, 255], 3);
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(
            decode(b"not an avif at all"),
            Err(AvifError::NotAvif)
        ));
        let data = include_bytes!("../../tests/wpt/tests/images/green.avif");
        // Truncations must error, never panic.
        for cut in [0, 12, 40, 100, 200, data.len() - 1] {
            assert!(decode(&data[..cut]).is_err(), "truncated at {cut}");
        }
    }
}
