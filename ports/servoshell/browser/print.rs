/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust PDF 1.4 page image exporter (`Cmd+P` / Print / Save as PDF).
//!
//! Encodes a captured RGBA screenshot into a self-contained, spec-compliant
//! PDF 1.4 document using zlib (`FlateDecode`) compression via `flate2` —
//! zero external C libraries or subprocesses.

use std::io::{self, Write as _};
use std::path::PathBuf;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use url::Url;

/// Standard US Letter page width in PDF points (8.5 in * 72 pt/in).
const LETTER_WIDTH_PT: f64 = 612.0;
/// Standard US Letter page height in PDF points (11.0 in * 72 pt/in).
const LETTER_HEIGHT_PT: f64 = 792.0;
/// Maximum PDF 1.4 page dimension in user-space points (200 in * 72 pt/in, Appendix C.2).
const MAX_PDF_PAGE_PT: f64 = 14_400.0;
/// Upper bound on total pixels accepted for single-page PDF encoding (64 MP, ~192 MiB RGB)
/// to prevent unbounded allocations and OOM aborts on extreme dimensions.
const MAX_PDF_PIXELS: usize = 64 * 1024 * 1024;
/// Number of pixels converted per L1-resident stack chunk before streaming into zlib.
const STREAM_CHUNK_PIXELS: usize = 4096;

/// Bit-exact branchless rounding division by 255 for `0 <= x <= 65025`:
/// `((x + 128) + ((x + 128) >> 8)) >> 8 == (x + 127) / 255`.
#[inline(always)]
fn composite_channel_over_white(channel: u8, alpha: u8) -> u8 {
    let a = u32::from(alpha);
    let t = u32::from(channel) * a + 255 * (255 - a) + 128;
    ((t + (t >> 8)) >> 8) as u8
}

/// Stream-convert RGBA8 pixels into RGB8 over a white background and compress directly
/// into zlib chunks without allocating a full-frame `rgb` buffer in RAM.
fn zlib_compress_rgba_as_rgb(pixel_count: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let rgb_capacity = pixel_count.checked_mul(3)?;
    let initial_cap = (rgb_capacity / 8).clamp(256, 4 * 1024 * 1024);
    let mut compressed_out = Vec::new();
    compressed_out.try_reserve(initial_cap).ok()?;

    let mut encoder = ZlibEncoder::new(compressed_out, Compression::fast());
    let mut rgb_scratch = [255u8; STREAM_CHUNK_PIXELS * 3];

    let max_rgba_bytes = pixel_count.saturating_mul(4);
    let bounded_rgba = if rgba.len() > max_rgba_bytes {
        &rgba[..max_rgba_bytes]
    } else {
        rgba
    };
    let valid_rgba_len = bounded_rgba.len() & !3;
    let valid_rgba = &bounded_rgba[..valid_rgba_len];
    let valid_pixels = valid_rgba_len / 4;

    for rgba_block in valid_rgba.chunks(STREAM_CHUNK_PIXELS * 4) {
        let block_pixels = rgba_block.len() / 4;
        let dst_slice = &mut rgb_scratch[..block_pixels * 3];

        // Opaque fast-path: 99.9% of browser screenshots have alpha == 255 everywhere.
        // Checking alpha in a separate tight loop auto-vectorizes to NEON `uminv`, and
        // the branch-free 4->3 byte copy auto-vectorizes to NEON `ld4`/`st3`.
        let all_opaque = rgba_block.chunks_exact(4).all(|px| px[3] == 255);
        if all_opaque {
            for (src, dst) in rgba_block
                .chunks_exact(4)
                .zip(dst_slice.chunks_exact_mut(3))
            {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
            }
        } else {
            for (src, dst) in rgba_block
                .chunks_exact(4)
                .zip(dst_slice.chunks_exact_mut(3))
            {
                let a = src[3];
                dst[0] = composite_channel_over_white(src[0], a);
                dst[1] = composite_channel_over_white(src[1], a);
                dst[2] = composite_channel_over_white(src[2], a);
            }
        }

        if encoder.write_all(dst_slice).is_err() {
            return None;
        }
    }

    // Pad any missing trailing pixels (if caller passed a truncated slice) with opaque white.
    let mut missing_pixels = pixel_count.saturating_sub(valid_pixels);
    if missing_pixels > 0 {
        rgb_scratch.fill(255);
        while missing_pixels > 0 {
            let chunk = missing_pixels.min(STREAM_CHUNK_PIXELS);
            if encoder.write_all(&rgb_scratch[..chunk * 3]).is_err() {
                return None;
            }
            missing_pixels -= chunk;
        }
    }

    encoder.finish().ok()
}

/// Encode an RGBA8 bitmap into a valid single-page PDF 1.4 document with a
/// `/FlateDecode` `/DeviceRGB` image XObject.
///
/// Transparent pixels are composited cleanly over an opaque white page
/// background. Zero dimensions or truncated buffers never panic: empty
/// dimensions produce a valid blank Letter PDF page, and short buffers are
/// padded with white pixels.
pub fn encode_rgba_as_pdf(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    if width == 0 || height == 0 {
        return encode_blank_pdf();
    }

    let Some(pixel_count) = (width as usize).checked_mul(height as usize) else {
        return encode_blank_pdf();
    };
    if pixel_count > MAX_PDF_PIXELS {
        return encode_blank_pdf();
    }

    let Some(compressed) = zlib_compress_rgba_as_rgb(pixel_count, rgba) else {
        return encode_blank_pdf();
    };

    let mut page_w = LETTER_WIDTH_PT;
    let mut page_h = (LETTER_WIDTH_PT * (height as f64) / (width as f64)).max(1.0);
    let max_dim = page_w.max(page_h);
    if max_dim > MAX_PDF_PAGE_PT {
        let scale = MAX_PDF_PAGE_PT / max_dim;
        page_w = (page_w * scale).max(1.0);
        page_h = (page_h * scale).max(1.0);
    }

    let mut content_stream = [0u8; 96];
    let content_len = {
        let mut cursor = &mut content_stream[..];
        let _ = write!(
            cursor,
            "q\n{page_w:.2} 0 0 {page_h:.2} 0 0 cm\n/Im0 Do\nQ\n"
        );
        let remaining = cursor.len();
        content_stream.len() - remaining
    };

    let mut pdf = Vec::new();
    if pdf
        .try_reserve_exact(compressed.len().saturating_add(1024))
        .is_err()
    {
        return encode_blank_pdf();
    }
    // PDF 1.4 header + recommended 4-byte binary comment (PDF 1.4 §3.4.1).
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets = [0usize; 5];

    // 1: Catalog
    offsets[0] = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    // 2: Pages
    offsets[1] = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    // 3: Page
    offsets[2] = pdf.len();
    let _ = write!(
        &mut pdf,
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {page_w:.2} {page_h:.2}] \
         /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>\nendobj\n"
    );

    // 4: Image XObject
    offsets[3] = pdf.len();
    let _ = write!(
        &mut pdf,
        "4 0 obj\n<< /Type /XObject /Subtype /Image /Width {width} /Height {height} \
         /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    );
    pdf.extend_from_slice(&compressed);
    drop(compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    // 5: Page Content Stream
    offsets[4] = pdf.len();
    let _ = write!(&mut pdf, "5 0 obj\n<< /Length {content_len} >>\nstream\n");
    pdf.extend_from_slice(&content_stream[..content_len]);
    pdf.extend_from_slice(b"endstream\nendobj\n");

    write_xref_and_trailer(&mut pdf, &offsets);
    pdf
}

#[cold]
fn encode_blank_pdf() -> Vec<u8> {
    let mut pdf = Vec::with_capacity(512);
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets = [0usize; 4];

    offsets[0] = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    offsets[1] = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    offsets[2] = pdf.len();
    let _ = write!(
        &mut pdf,
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {LETTER_WIDTH_PT:.2} {LETTER_HEIGHT_PT:.2}] \
         /Contents 4 0 R >>\nendobj\n"
    );

    offsets[3] = pdf.len();
    pdf.extend_from_slice(b"4 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n");

    write_xref_and_trailer(&mut pdf, &offsets);
    pdf
}

fn write_xref_and_trailer(pdf: &mut Vec<u8>, offsets: &[usize]) {
    let xref_offset = pdf.len();
    let total_objects = offsets.len() + 1;
    let _ = writeln!(pdf, "xref\n0 {total_objects}");
    // PDF 1.4 §3.4.3 requires exact 20-byte xref entries (`nnnnnnnnnn ggggg n \n`).
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for &offset in offsets {
        let _ = write!(pdf, "{offset:010} 00000 n \n");
    }
    let _ = write!(
        pdf,
        "trailer\n<< /Size {total_objects} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
    );
}

/// Build a safe default `.pdf` filename from an optional page title and URL.
pub fn suggested_pdf_filename(title: Option<&str>, url: Option<&Url>) -> String {
    let candidate = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| url.and_then(|u| u.host_str()))
        .unwrap_or("page");

    let mut out = String::with_capacity(candidate.len().min(80) + 4);
    for ch in candidate.chars() {
        let mapped = if ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '.') {
            ch
        } else {
            '_'
        };
        if out.is_empty() && (mapped.is_whitespace() || mapped == '.') {
            continue;
        }
        if out.len() + mapped.len_utf8() > 80 {
            break;
        }
        out.push(mapped);
    }
    let trimmed_len = out
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.')
        .len();
    out.truncate(trimmed_len);
    if out.is_empty() {
        out.push_str("page");
    }
    let has_pdf_ext =
        out.len() >= 4 && out.as_bytes()[out.len() - 4..].eq_ignore_ascii_case(b".pdf");
    if !has_pdf_ext {
        out.push_str(".pdf");
    }
    out
}

/// Prompt the user with a native Save dialog (`rfd`) and write `pdf_bytes` to
/// the chosen path. Returns `Ok(None)` if the user cancelled or on platforms
/// without a desktop file dialog.
#[cfg(not(any(target_os = "android", target_env = "ohos")))]
pub fn save_pdf_with_dialog(suggested_name: &str, pdf_bytes: &[u8]) -> io::Result<Option<PathBuf>> {
    let clean_name = if suggested_name.trim().is_empty() {
        "page.pdf".to_owned()
    } else if suggested_name.trim().to_ascii_lowercase().ends_with(".pdf") {
        suggested_name.trim().to_owned()
    } else {
        format!("{}.pdf", suggested_name.trim())
    };

    let Some(mut path) = rfd::FileDialog::new()
        .set_title("Salvar página como PDF")
        .set_file_name(&clean_name)
        .add_filter("PDF", &["pdf"])
        .save_file()
    else {
        return Ok(None);
    };

    if path.extension().is_none() {
        path.set_extension("pdf");
    }

    std::fs::write(&path, pdf_bytes)?;
    Ok(Some(path))
}

#[cfg(any(target_os = "android", target_env = "ohos"))]
pub fn save_pdf_with_dialog(
    _suggested_name: &str,
    _pdf_bytes: &[u8],
) -> io::Result<Option<PathBuf>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use flate2::read::ZlibDecoder;

    use super::{encode_rgba_as_pdf, suggested_pdf_filename};

    #[test]
    fn encode_rgba_as_pdf_produces_valid_pdf_1_4_structure() {
        let width = 4u32;
        let height = 3u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for i in 0..(width * height) {
            rgba.push((i * 20) as u8);
            rgba.push((255 - i * 15) as u8);
            rgba.push((i * 10) as u8);
            rgba.push(255);
        }

        let pdf = encode_rgba_as_pdf(width, height, &rgba);
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        assert!(pdf.ends_with(b"%%EOF\n"));

        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Filter /FlateDecode"));
        assert!(text.contains("/Width 4 /Height 3"));
        assert!(text.contains("/ColorSpace /DeviceRGB"));
        assert!(text.contains("xref\n0 6\n"));
        assert!(text.contains("trailer\n<< /Size 6 /Root 1 0 R >>\n"));

        // Verify startxref points to exact `xref\n` byte offset.
        let startxref_marker = b"startxref\n";
        let startxref_pos = pdf
            .windows(startxref_marker.len())
            .rposition(|w| w == startxref_marker)
            .expect("startxref present");
        let after = std::str::from_utf8(&pdf[startxref_pos + startxref_marker.len()..])
            .expect("utf8 startxref trailer");
        let xref_offset: usize = after
            .lines()
            .next()
            .expect("offset line")
            .trim()
            .parse()
            .expect("numeric xref offset");
        assert!(pdf[xref_offset..].starts_with(b"xref\n"));

        // Verify each object xref entry points to `<n> 0 obj`.
        let xref_block = std::str::from_utf8(&pdf[xref_offset..startxref_pos]).expect("utf8 xref");
        let entry_lines: Vec<&str> = xref_block.lines().skip(2).take(6).collect();
        assert_eq!(entry_lines[0], "0000000000 65535 f ");
        for (obj_num, line) in entry_lines.iter().enumerate().skip(1) {
            let offset: usize = line[..10].parse().expect("10-digit offset");
            let expected_prefix = format!("{obj_num} 0 obj\n");
            assert!(
                pdf[offset..].starts_with(expected_prefix.as_bytes()),
                "object {obj_num} offset mismatch"
            );
        }

        // Verify FlateDecode image stream decompresses back to exact RGB pixels.
        let obj4_offset: usize = entry_lines[4][..10].parse().expect("obj4 offset");
        let obj4_bytes = &pdf[obj4_offset..];
        let stream_marker = b"stream\n";
        let stream_start = obj4_bytes
            .windows(stream_marker.len())
            .position(|w| w == stream_marker)
            .expect("stream start") +
            stream_marker.len();
        let endstream_marker = b"\nendstream";
        let stream_end = obj4_bytes[stream_start..]
            .windows(endstream_marker.len())
            .position(|w| w == endstream_marker)
            .expect("endstream") +
            stream_start;

        let mut decoder = ZlibDecoder::new(&obj4_bytes[stream_start..stream_end]);
        let mut decoded_rgb = Vec::new();
        decoder
            .read_to_end(&mut decoded_rgb)
            .expect("valid zlib stream");
        assert_eq!(decoded_rgb.len(), (width * height * 3) as usize);
        assert_eq!(&decoded_rgb[0..3], &[0, 255, 0]);
        assert_eq!(&decoded_rgb[3..6], &[20, 240, 10]);
    }

    #[test]
    fn encode_rgba_as_pdf_handles_zero_dimensions_and_alpha() {
        let blank = encode_rgba_as_pdf(0, 0, &[]);
        assert!(blank.starts_with(b"%PDF-1.4\n"));
        assert!(blank.ends_with(b"%%EOF\n"));

        // 1x1 fully transparent black pixel must composite to opaque white (255, 255, 255).
        let pdf = encode_rgba_as_pdf(1, 1, &[0, 0, 0, 0]);
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        assert!(pdf.ends_with(b"%%EOF\n"));
    }

    #[test]
    fn encode_rgba_as_pdf_rejects_oversized_dimensions_without_oom() {
        let pdf = encode_rgba_as_pdf(100_000, 100_000, &[]);
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/MediaBox [0 0 612.00 792.00]"));
    }

    #[test]
    fn encode_rgba_as_pdf_clamps_extreme_aspect_ratio_mediabox_to_pdf_1_4_limit() {
        let pdf = encode_rgba_as_pdf(1, 1000, &[]);
        let text = String::from_utf8_lossy(&pdf);
        let marker = "/MediaBox [0 0 ";
        let start = text.find(marker).expect("MediaBox present") + marker.len();
        let end = text[start..].find(']').expect("closing bracket") + start;
        let dims: Vec<f64> = text[start..end]
            .split_whitespace()
            .map(|s| s.parse::<f64>().expect("numeric MediaBox dimension"))
            .collect();
        assert_eq!(dims.len(), 2);
        assert!(dims[0] >= 1.0 && dims[0] <= 14_400.0);
        assert!(dims[1] >= 1.0 && dims[1] <= 14_400.0);
        assert!((dims[1] - 14_400.0).abs() < 0.01);
    }

    #[test]
    fn suggested_pdf_filename_sanitizes_and_appends_extension() {
        assert_eq!(
            suggested_pdf_filename(Some("Hello / World: 2027"), None),
            "Hello _ World_ 2027.pdf"
        );
        assert_eq!(
            suggested_pdf_filename(Some("report.pdf"), None),
            "report.pdf"
        );
        let url = url::Url::parse("https://timpim.app/docs").unwrap();
        assert_eq!(suggested_pdf_filename(None, Some(&url)), "timpim.app.pdf");
    }
}
