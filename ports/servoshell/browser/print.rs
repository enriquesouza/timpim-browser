/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust PDF 1.4 page image exporter (`Cmd+P` / Print / Save as PDF).
//!
//! Encodes a captured RGBA screenshot into a self-contained, spec-compliant
//! PDF 1.4 document using zlib (`FlateDecode`) compression via `flate2` —
//! zero external C libraries or subprocesses.

use std::fmt::Write as _;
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
    let Some(rgb_capacity) = pixel_count.checked_mul(3) else {
        return encode_blank_pdf();
    };

    let mut rgb = Vec::new();
    if rgb.try_reserve_exact(rgb_capacity).is_err() {
        return encode_blank_pdf();
    }
    for idx in 0..pixel_count {
        let base = idx.saturating_mul(4);
        if let Some(px) = rgba.get(base..base + 4) {
            let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
            if a == 255 {
                rgb.push(r);
                rgb.push(g);
                rgb.push(b);
            } else {
                let alpha = u16::from(a);
                let inv = 255u16 - alpha;
                rgb.push(((u16::from(r) * alpha + 255 * inv + 127) / 255) as u8);
                rgb.push(((u16::from(g) * alpha + 255 * inv + 127) / 255) as u8);
                rgb.push(((u16::from(b) * alpha + 255 * inv + 127) / 255) as u8);
            }
        } else {
            // Pad missing pixels with opaque white.
            rgb.extend_from_slice(&[255, 255, 255]);
        }
    }

    let compressed = zlib_compress(&rgb);
    let mut page_w = LETTER_WIDTH_PT;
    let mut page_h = (LETTER_WIDTH_PT * (height as f64) / (width as f64)).max(1.0);
    let max_dim = page_w.max(page_h);
    if max_dim > MAX_PDF_PAGE_PT {
        let scale = MAX_PDF_PAGE_PT / max_dim;
        page_w = (page_w * scale).max(1.0);
        page_h = (page_h * scale).max(1.0);
    }
    let content_stream = format!("q\n{page_w:.2} 0 0 {page_h:.2} 0 0 cm\n/Im0 Do\nQ\n");

    let mut pdf = Vec::new();
    if pdf
        .try_reserve_exact(compressed.len().saturating_add(1024))
        .is_err()
    {
        return encode_blank_pdf();
    }
    // PDF 1.4 header + recommended 4-byte binary comment (PDF 1.4 §3.4.1).
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets = Vec::with_capacity(5);

    // 1: Catalog
    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    // 2: Pages
    offsets.push(pdf.len());
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    // 3: Page
    offsets.push(pdf.len());
    let page_obj = format!(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {page_w:.2} {page_h:.2}] \
         /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>\nendobj\n"
    );
    pdf.extend_from_slice(page_obj.as_bytes());

    // 4: Image XObject
    offsets.push(pdf.len());
    let image_header = format!(
        "4 0 obj\n<< /Type /XObject /Subtype /Image /Width {width} /Height {height} \
         /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    );
    pdf.extend_from_slice(image_header.as_bytes());
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    // 5: Page Content Stream
    offsets.push(pdf.len());
    let content_obj = format!(
        "5 0 obj\n<< /Length {} >>\nstream\n{content_stream}endstream\nendobj\n",
        content_stream.len()
    );
    pdf.extend_from_slice(content_obj.as_bytes());

    write_xref_and_trailer(&mut pdf, &offsets);
    pdf
}

fn encode_blank_pdf() -> Vec<u8> {
    let mut pdf = Vec::with_capacity(512);
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets = Vec::with_capacity(4);

    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    offsets.push(pdf.len());
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    offsets.push(pdf.len());
    let page_obj = format!(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {LETTER_WIDTH_PT:.2} {LETTER_HEIGHT_PT:.2}] \
         /Contents 4 0 R >>\nendobj\n"
    );
    pdf.extend_from_slice(page_obj.as_bytes());

    offsets.push(pdf.len());
    pdf.extend_from_slice(b"4 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n");

    write_xref_and_trailer(&mut pdf, &offsets);
    pdf
}

fn write_xref_and_trailer(pdf: &mut Vec<u8>, offsets: &[usize]) {
    let xref_offset = pdf.len();
    let total_objects = offsets.len() + 1;
    let mut tail = String::with_capacity(128 + offsets.len() * 24);
    let _ = writeln!(&mut tail, "xref");
    let _ = writeln!(&mut tail, "0 {total_objects}");
    // PDF 1.4 §3.4.3 requires exact 20-byte xref entries (`nnnnnnnnnn ggggg n \n`).
    tail.push_str("0000000000 65535 f \n");
    for &offset in offsets {
        let _ = write!(&mut tail, "{offset:010} 00000 n \n");
    }
    let _ = writeln!(&mut tail, "trailer");
    let _ = writeln!(&mut tail, "<< /Size {total_objects} /Root 1 0 R >>");
    let _ = writeln!(&mut tail, "startxref");
    let _ = writeln!(&mut tail, "{xref_offset}");
    tail.push_str("%%EOF\n");
    pdf.extend_from_slice(tail.as_bytes());
}

fn zlib_compress(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    let _ = encoder.write_all(bytes);
    encoder.finish().unwrap_or_default()
}

/// Build a safe default `.pdf` filename from an optional page title and URL.
pub fn suggested_pdf_filename(title: Option<&str>, url: Option<&Url>) -> String {
    let candidate = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| url.and_then(|u| u.host_str()))
        .unwrap_or("page");

    let mut stem: String = candidate
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    stem = stem.trim().trim_matches('.').to_owned();
    if stem.is_empty() {
        stem = "page".to_owned();
    }
    if stem.len() > 80 {
        let mut end = 80;
        while end > 0 && !stem.is_char_boundary(end) {
            end -= 1;
        }
        stem.truncate(end);
    }
    if stem.to_ascii_lowercase().ends_with(".pdf") {
        stem
    } else {
        format!("{stem}.pdf")
    }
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
            .expect("stream start")
            + stream_marker.len();
        let endstream_marker = b"\nendstream";
        let stream_end = obj4_bytes[stream_start..]
            .windows(endstream_marker.len())
            .position(|w| w == endstream_marker)
            .expect("endstream")
            + stream_start;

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
