/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Hardware video decoding through Apple's VideoToolbox on macOS for
//! `servo-media-rust` (zero GStreamer / GLib).
//!
//! Two decoders are exposed:
//!
//! * [`HardwareVideoDecoder`] decodes **H.264 (`avc1`/`avcC`)**, **HEVC
//!   (`hvc1`/`hvcC`)**, **VP9 (`vp09`/`vpcC`)**, and **AV1 (`av01`/`av1C`)**
//!   samples into packed top-down BGRA frames via `VTDecompressionSession`.
//!   Supplemental decoders (VP9 and AV1) are opted into automatically via
//!   `VTRegisterSupplementalVideoDecoderIfAvailable`, and hardware support can
//!   be queried up front via [`is_hardware_codec_supported`].
//! * [`H264Decoder`] decodes AVCC H.264 samples into packed top-down BGRA
//!   frames one frame per call.
//!
//! Design notes:
//!
//! * Decoding is synchronous per sample. `VTDecompressionSessionDecodeFrame`
//!   is called with no decode flags, so VideoToolbox runs the output
//!   callback (possibly on its own thread) before the call returns. The
//!   callback only appends to an `Arc<Mutex<..>>` sink; `decode()` drains
//!   that sink and returns the frame(s) produced for the submitted sample.
//! * `pts_us` round-trips untouched: the sample buffer carries
//!   `CMTimeMake(pts_us, 1_000_000)` and the same value travels through
//!   `sourceFrameRefCon`; the callback stamps `DecodedFrame::pts_us`
//!   from the output timestamp (falling back to the refcon), so frames
//!   released with B-frame reordering keep the timestamp of their own
//!   sample.
//! * The session asks VideoToolbox for `kCVPixelFormatType_32BGRA`
//!   output backed by IOSurfaces (the hardware-decoder friendly
//!   configuration, the same keys `media_capture_avfoundation.rs` uses).
//!   The callback copies each row out of the (possibly padded) pixel
//!   buffer into a tightly packed `Vec<u8>` before unlocking it, since
//!   the image buffer belongs to VideoToolbox.
//! * Every CoreFoundation / CoreMedia / VideoToolbox handle is owned by an
//!   RAII guard (`CfOwned` / `VtSession`) whose `Drop` releases it on every
//!   path. The session handle is always declared before the format
//!   description and callback sink so `Drop` waits for outstanding callbacks
//!   and invalidates the session before releasing the format or sink.
//! * Sample bytes are copied into a `CMBlockBuffer` (through
//!   `CMBlockBufferReplaceDataBytes`): the session may keep references
//!   to compressed data past the decode call, so a zero-copy buffer
//!   over the caller's slice would not be sound.
//!
//! On non-macOS platforms the same API exists: decoders return
//! `Err("VideoToolbox is only available on macOS")` and
//! [`is_hardware_codec_supported`] returns `false`, so callers can use
//! pure-Rust software decoders (such as [`crate::av1_decoder`]) or report an
//! explicit unsupported-codec error.

/// FourCC `kCMVideoCodecType_H264` (`'avc1'`).
pub const CODEC_TYPE_H264: u32 = 0x6176_6331;
/// FourCC `kCMVideoCodecType_HEVC` (`'hvc1'`).
pub const CODEC_TYPE_HEVC: u32 = 0x6876_6331;
/// FourCC `kCMVideoCodecType_VP9` (`'vp09'`).
pub const CODEC_TYPE_VP9: u32 = 0x7670_3039;
/// FourCC `kCMVideoCodecType_AV1` (`'av01'`).
pub const CODEC_TYPE_AV1: u32 = 0x6176_3031;

/// One decoded video frame.
///
/// `data` is packed BGRA (`[B, G, R, A]` per pixel), rows top-down,
/// exactly `width * height * 4` bytes long.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The `pts_us` that was passed to the decoder for the sample this
    /// frame belongs to.
    pub pts_us: i64,
}

/// Video codec configuration for [`HardwareVideoDecoder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoCodecConfig {
    /// H.264 / AVC (`'avc1'`), configured with a raw `avcC` atom payload.
    H264 {
        avcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// H.265 / HEVC (`'hvc1'`), configured with a raw `hvcC` atom payload.
    Hevc {
        hvcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// VP9 (`'vp09'`), configured with a raw `vpcC` FullBox atom payload
    /// (4-byte version/flags header followed by `VPCodecConfigurationRecord`).
    Vp9 {
        vpcc: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// AV1 (`'av01'`), configured with a raw `av1C` atom payload
    /// (`AV1CodecConfigurationRecord`, optionally including `configOBUs`).
    Av1 {
        av1c: Vec<u8>,
        width: u32,
        height: u32,
    },
}

impl VideoCodecConfig {
    /// CoreMedia `CMVideoCodecType` FourCC for this codec.
    pub fn codec_type(&self) -> u32 {
        match self {
            Self::H264 { .. } => CODEC_TYPE_H264,
            Self::Hevc { .. } => CODEC_TYPE_HEVC,
            Self::Vp9 { .. } => CODEC_TYPE_VP9,
            Self::Av1 { .. } => CODEC_TYPE_AV1,
        }
    }

    /// ISO BMFF sample description extension atom name for this codec.
    pub fn atom_name(&self) -> &'static str {
        match self {
            Self::H264 { .. } => "avcC",
            Self::Hevc { .. } => "hvcC",
            Self::Vp9 { .. } => "vpcC",
            Self::Av1 { .. } => "av1C",
        }
    }

    /// Container display dimensions `(width, height)`.
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::H264 { width, height, .. }
            | Self::Hevc { width, height, .. }
            | Self::Vp9 { width, height, .. }
            | Self::Av1 { width, height, .. } => (*width, *height),
        }
    }

    /// Raw codec configuration atom payload (`avcC`, `hvcC`, `vpcC`, or `av1C`).
    pub fn extra_data(&self) -> &[u8] {
        match self {
            Self::H264 { avcc, .. } => avcc,
            Self::Hevc { hvcc, .. } => hvcc,
            Self::Vp9 { vpcc, .. } => vpcc,
            Self::Av1 { av1c, .. } => av1c,
        }
    }

    /// Whether this codec requires opting into macOS supplemental decoders via
    /// `VTRegisterSupplementalVideoDecoderIfAvailable`.
    pub fn requires_supplemental_registration(&self) -> bool {
        matches!(self, Self::Vp9 { .. } | Self::Av1 { .. })
    }
}

/// Returns `true` when the host system reports hardware-accelerated
/// VideoToolbox decode support for `codec_type` (`CODEC_TYPE_H264`,
/// `CODEC_TYPE_HEVC`, `CODEC_TYPE_VP9`, `CODEC_TYPE_AV1`, etc.).
///
/// For VP9 and AV1 this registers the macOS supplemental decoder first so the
/// hardware probe reflects availability accurately. Always returns `false` on
/// non-macOS platforms.
pub fn is_hardware_codec_supported(codec_type: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        imp::is_hardware_codec_supported(codec_type)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = codec_type;
        false
    }
}

#[cfg(not(target_os = "macos"))]
const UNSUPPORTED: &str = "VideoToolbox is only available on macOS";

/// Codec configuration record validators shared by macOS VideoToolbox setup
/// and cross-platform unit tests.
#[cfg(any(target_os = "macos", test))]
mod config_validation {
    use super::VideoCodecConfig;

    /// Parsed `AVCDecoderConfigurationRecord` (`avcC` box).
    pub(super) struct AvcConfig {
        /// SPS NAL units followed by PPS NAL units, as stored in the
        /// record (each including its NAL header byte).
        pub parameter_sets: Vec<Vec<u8>>,
        /// Size in bytes of the NAL length prefix in samples (1, 2 or 4).
        pub length_size: usize,
    }

    fn read_u16_be(
        bytes: &[u8],
        cursor: &mut usize,
        atom: &str,
        what: &str,
    ) -> Result<usize, String> {
        let pair = bytes
            .get(*cursor..)
            .and_then(|rest| rest.get(..2))
            .ok_or_else(|| format!("{atom} record is truncated before the {what} length"))?;
        *cursor += 2;
        Ok(usize::from(u16::from_be_bytes([pair[0], pair[1]])))
    }

    fn read_parameter_set(avcc: &[u8], cursor: &mut usize, what: &str) -> Result<Vec<u8>, String> {
        let len = read_u16_be(avcc, cursor, "avcC", what)?;
        let end = cursor
            .checked_add(len)
            .ok_or_else(|| format!("avcC record {what} length overflows"))?;
        let data = avcc
            .get(*cursor..end)
            .ok_or_else(|| format!("avcC record is truncated in the {what}"))?;
        *cursor = end;
        if data.is_empty() {
            return Err(format!("avcC record has an empty {what}"));
        }
        Ok(data.to_vec())
    }

    /// Parses the fields of `avcC` that VideoToolbox needs: the
    /// parameter sets and the NAL length field size. Trailing bytes
    /// (the high-profile extensions of the record) are ignored.
    pub(super) fn parse_avc_config(avcc: &[u8]) -> Result<AvcConfig, String> {
        // version(1) profile(1) compatibility(1) level(1)
        // lengthSizeMinusOne(1) numOfSPS(1) then at least one SPS+len.
        if avcc.len() < 7 {
            return Err(format!(
                "avcC record is too short ({} bytes, need at least 7)",
                avcc.len()
            ));
        }
        if avcc[0] != 1 {
            return Err(format!(
                "unsupported avcC configurationVersion {} (expected 1)",
                avcc[0]
            ));
        }
        let length_size = match avcc[4] & 0x03 {
            0 => 1,
            1 => 2,
            3 => 4,
            // The second value is reserved by ISO/IEC 14496-15.
            reserved => return Err(format!("invalid avcC NAL length size (2 bits: {reserved})")),
        };
        let mut cursor = 5;
        let num_sps = usize::from(avcc[cursor] & 0x1f);
        cursor += 1;
        if num_sps == 0 {
            return Err("avcC record has no SPS".to_owned());
        }
        let mut parameter_sets = Vec::with_capacity(num_sps + 1);
        for _ in 0..num_sps {
            parameter_sets.push(read_parameter_set(avcc, &mut cursor, "SPS")?);
        }
        let num_pps = match avcc.get(cursor) {
            Some(&count) => usize::from(count),
            None => return Err("avcC record is truncated before the PPS count".to_owned()),
        };
        cursor += 1;
        if num_pps == 0 {
            return Err("avcC record has no PPS".to_owned());
        }
        for _ in 0..num_pps {
            parameter_sets.push(read_parameter_set(avcc, &mut cursor, "PPS")?);
        }
        Ok(AvcConfig {
            parameter_sets,
            length_size,
        })
    }

    /// Validates a raw `HEVCDecoderConfigurationRecord` (`hvcC`, ISO/IEC
    /// 14496-15 §8.3.3.1) so malformed/truncated records are rejected cleanly
    /// before touching CoreMedia.
    pub(super) fn validate_hevc_config(hvcc: &[u8]) -> Result<(), String> {
        if hvcc.len() < 23 {
            return Err(format!(
                "hvcC record is too short ({} bytes, need at least 23)",
                hvcc.len()
            ));
        }
        if hvcc[0] != 1 {
            return Err(format!(
                "unsupported hvcC configurationVersion {} (expected 1)",
                hvcc[0]
            ));
        }
        if (hvcc[21] & 0x03) == 2 {
            return Err("invalid hvcC NAL length size (reserved value 2)".to_owned());
        }
        let num_arrays = usize::from(hvcc[22]);
        let mut cursor = 23;
        for _ in 0..num_arrays {
            if cursor >= hvcc.len() {
                return Err("hvcC record is truncated before NAL array header".to_owned());
            }
            cursor += 1; // array_completeness(1) | reserved(1) | NAL_unit_type(6)
            let num_nalus = read_u16_be(hvcc, &mut cursor, "hvcC", "NALU count")?;
            for _ in 0..num_nalus {
                let nal_len = read_u16_be(hvcc, &mut cursor, "hvcC", "NALU")?;
                let end = cursor
                    .checked_add(nal_len)
                    .ok_or_else(|| "hvcC record NALU length overflows".to_owned())?;
                if end > hvcc.len() {
                    return Err("hvcC record is truncated inside a NALU".to_owned());
                }
                cursor = end;
            }
        }
        Ok(())
    }

    /// Validates a raw `vpcC` FullBox payload (VP Codec ISO Media File Format
    /// Binding: 4-byte `version`/`flags` header + configuration fields).
    pub(super) fn validate_vp9_config(vpcc: &[u8]) -> Result<(), String> {
        if vpcc.len() < 10 {
            return Err(format!(
                "vpcC record is too short ({} bytes, need at least 10)",
                vpcc.len()
            ));
        }
        let version = vpcc[0];
        match version {
            0 => {
                // version(1) + flags(3) + profile(1) + level(1) +
                // bitDepth/colour/range(2) + codecInitDataSize(2) = 10 bytes.
                let init_len = usize::from(u16::from_be_bytes([vpcc[8], vpcc[9]]));
                let expected = 10usize
                    .checked_add(init_len)
                    .ok_or_else(|| "vpcC v0 codecInitializationDataSize overflows".to_owned())?;
                if vpcc.len() < expected {
                    return Err("vpcC v0 record is truncated in codecInitializationData".to_owned());
                }
                Ok(())
            },
            1 => {
                // version(1) + flags(3) + profile(1) + level(1) +
                // bitDepth/chroma/range(1) + pri(1) + trc(1) + mtrx(1) +
                // codecInitDataSize(2) = 12 bytes.
                if vpcc.len() < 12 {
                    return Err(format!(
                        "vpcC v1 record is too short ({} bytes, need at least 12)",
                        vpcc.len()
                    ));
                }
                let init_len = usize::from(u16::from_be_bytes([vpcc[10], vpcc[11]]));
                let expected = 12usize
                    .checked_add(init_len)
                    .ok_or_else(|| "vpcC v1 codecInitializationDataSize overflows".to_owned())?;
                if vpcc.len() < expected {
                    return Err("vpcC v1 record is truncated in codecInitializationData".to_owned());
                }
                Ok(())
            },
            other => Err(format!(
                "unsupported vpcC FullBox version {other} (expected 0 or 1)"
            )),
        }
    }

    /// Validates a raw `AV1CodecConfigurationRecord` (`av1C`, AV1 ISO BMFF
    /// Binding §2.3.3).
    pub(super) fn validate_av1_config(av1c: &[u8]) -> Result<(), String> {
        if av1c.len() < 4 {
            return Err(format!(
                "av1C record is too short ({} bytes, need at least 4)",
                av1c.len()
            ));
        }
        // marker (1 bit = 1) | version (7 bits = 1) => 0x81.
        if av1c[0] != 0x81 {
            return Err(format!(
                "unsupported av1C header byte {:#04x} (expected 0x81 for marker=1, version=1)",
                av1c[0]
            ));
        }
        Ok(())
    }

    /// Validates container dimensions for CoreMedia (`int32_t` > 0).
    pub(super) fn validate_dimensions(width: u32, height: u32) -> Result<(i32, i32), String> {
        if width == 0 || height == 0 {
            return Err(format!(
                "invalid video dimensions {width}x{height} (must be non-zero)"
            ));
        }
        let width_i32 =
            i32::try_from(width).map_err(|_| format!("video width {width} overflows i32"))?;
        let height_i32 =
            i32::try_from(height).map_err(|_| format!("video height {height} overflows i32"))?;
        Ok((width_i32, height_i32))
    }

    /// Validates both dimensions and codec-specific configuration bytes for
    /// `config`.
    pub(super) fn validate_video_codec_config(
        config: &VideoCodecConfig,
    ) -> Result<(i32, i32), String> {
        let (width, height) = config.dimensions();
        let dims = validate_dimensions(width, height)?;
        match config {
            VideoCodecConfig::H264 { avcc, .. } => {
                let _ = parse_avc_config(avcc)?;
            },
            VideoCodecConfig::Hevc { hvcc, .. } => validate_hevc_config(hvcc)?,
            VideoCodecConfig::Vp9 { vpcc, .. } => validate_vp9_config(vpcc)?,
            VideoCodecConfig::Av1 { av1c, .. } => validate_av1_config(av1c)?,
        }
        Ok(dims)
    }
}

/// Raw VideoToolbox / CoreMedia / CoreVideo / CoreFoundation FFI.
#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::c_void;

    // Bind the frameworks; the functions and constants below resolve
    // through them without generated binding crates (same pattern as
    // `media_capture_avfoundation.rs`).
    #[link(name = "CoreFoundation", kind = "framework")]
    #[link(name = "CoreMedia", kind = "framework")]
    #[link(name = "CoreVideo", kind = "framework")]
    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {}

    /// `noErr` / `kCVReturnSuccess` / `kCMBlockBufferNoErr` are all 0.
    pub const NO_ERR: i32 = 0;
    /// FourCC `kCVPixelFormatType_32BGRA` ('BGRA').
    pub const PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
    /// `kCVPixelBufferLock_ReadOnly`.
    pub const PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    /// `kCMBlockBufferAssureMemoryNowFlag`.
    pub const BLOCK_BUFFER_ASSURE_MEMORY_NOW: u32 = 1;
    /// `kCFStringEncodingUTF8`.
    pub const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    /// `kCFNumberSInt32Type`.
    pub const CF_NUMBER_SINT32_TYPE: isize = 3;

    /// `CMTime` (`CoreMedia/CMTime.h`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(dead_code, reason = "C ABI layout; not every field is read")]
    pub struct CMTime {
        pub value: i64,
        pub timescale: i32,
        pub flags: u32,
        pub epoch: i64,
    }

    impl CMTime {
        /// `kCMTimeFlags_Valid`.
        const FLAG_VALID: u32 = 1 << 0;

        /// `kCMTimeInvalid`: zeroed value/timescale with no flags.
        pub const INVALID: Self = Self {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        };

        /// `CMTimeMake(value, timescale)`.
        pub fn new(value: i64, timescale: i32) -> Self {
            Self {
                value,
                timescale,
                flags: Self::FLAG_VALID,
                epoch: 0,
            }
        }

        fn is_valid(self) -> bool {
            self.flags & Self::FLAG_VALID != 0 && self.timescale > 0
        }

        /// Microseconds described by this time; `None` when the time is
        /// invalid or does not fit in an `i64`.
        pub fn to_micros(self) -> Option<i64> {
            if !self.is_valid() {
                return None;
            }
            let micros = i128::from(self.value) * 1_000_000 / i128::from(self.timescale);
            i64::try_from(micros).ok()
        }
    }

    /// `CMSampleTimingInfo` (`CoreMedia/CMSampleBuffer.h`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(dead_code, reason = "C ABI layout; not every field is read")]
    pub struct CMSampleTimingInfo {
        pub duration: CMTime,
        pub presentation_time_stamp: CMTime,
        pub decode_time_stamp: CMTime,
    }

    /// `VTDecompressionOutputCallback`
    /// (`VideoToolbox/VTDecompressionSession.h`).
    pub type VTDecompressionOutputCallback = unsafe extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: i32,
        info_flags: u32,
        image_buffer: *mut c_void,
        presentation_time_stamp: CMTime,
        presentation_duration: CMTime,
    );

    /// `VTDecompressionOutputCallbackRecord`
    /// (`VideoToolbox/VTDecompressionSession.h`).
    #[repr(C)]
    #[allow(dead_code, reason = "C ABI layout; not every field is read")]
    pub struct VTDecompressionOutputCallbackRecord {
        pub decompression_output_callback: Option<VTDecompressionOutputCallback>,
        pub decompression_output_ref_con: *mut c_void,
    }

    unsafe extern "C" {
        // CoreFoundation constants (address-only for callback tables, pointer
        // values for CFTypeRef globals).
        #[allow(non_upper_case_globals)]
        pub static kCFTypeDictionaryKeyCallBacks: u8;
        #[allow(non_upper_case_globals)]
        pub static kCFTypeDictionaryValueCallBacks: u8;
        #[allow(non_upper_case_globals)]
        pub static kCFBooleanTrue: *const c_void;

        // CoreMedia / VideoToolbox CFStringRef keys.
        #[allow(non_upper_case_globals)]
        pub static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: *const c_void;
        #[allow(non_upper_case_globals)]
        pub static kCMSampleAttachmentKey_NotSync: *const c_void;
        #[allow(non_upper_case_globals)]
        pub static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder:
            *const c_void;

        // CoreFoundation.
        pub fn CFRelease(cf: *const c_void);
        pub fn CFDataCreate(
            allocator: *const c_void,
            bytes: *const u8,
            length: isize,
        ) -> *const c_void;
        pub fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        pub fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        pub fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        pub fn CFDictionarySetValue(
            the_dict: *mut c_void,
            key: *const c_void,
            value: *const c_void,
        );
        pub fn CFArrayGetCount(the_array: *const c_void) -> isize;
        pub fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;

        // CoreMedia `CMFormatDescription`.
        pub fn CMVideoFormatDescriptionCreate(
            allocator: *const c_void,
            codec_type: u32,
            width: i32,
            height: i32,
            extensions: *const c_void,
            format_description_out: *mut *mut c_void,
        ) -> i32;
        pub fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            allocator: *const c_void,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: i32,
            format_description_out: *mut *mut c_void,
        ) -> i32;

        // CoreMedia `CMBlockBuffer`.
        pub fn CMBlockBufferCreateWithMemoryBlock(
            structure_allocator: *const c_void,
            memory_block: *mut c_void,
            block_length: usize,
            block_allocator: *const c_void,
            custom_block_source: *const c_void,
            offset_to_data: usize,
            data_length: usize,
            flags: u32,
            block_buffer_out: *mut *mut c_void,
        ) -> i32;
        pub fn CMBlockBufferReplaceDataBytes(
            source_bytes: *const c_void,
            destination_buffer: *mut c_void,
            offset_into_destination: usize,
            data_length: usize,
        ) -> i32;

        // CoreMedia `CMSampleBuffer`.
        pub fn CMSampleBufferCreateReady(
            allocator: *const c_void,
            data_buffer: *mut c_void,
            format_description: *const c_void,
            num_samples: isize,
            num_sample_timing_entries: isize,
            sample_timing_array: *const CMSampleTimingInfo,
            num_sample_size_entries: isize,
            sample_size_array: *const usize,
            sample_buffer_out: *mut *mut c_void,
        ) -> i32;
        pub fn CMSampleBufferGetSampleAttachmentsArray(
            sbuf: *mut c_void,
            create_if_necessary: u8,
        ) -> *const c_void;

        // VideoToolbox capability probes and supplemental decoder registration.
        pub fn VTRegisterSupplementalVideoDecoderIfAvailable(codec_type: u32);
        pub fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;

        // VideoToolbox `VTDecompressionSession`.
        pub fn VTDecompressionSessionCreate(
            allocator: *const c_void,
            video_format_description: *const c_void,
            video_decoder_specification: *const c_void,
            destination_image_buffer_attributes: *const c_void,
            output_callback: *const VTDecompressionOutputCallbackRecord,
            decompression_session_out: *mut *mut c_void,
        ) -> i32;
        pub fn VTDecompressionSessionDecodeFrame(
            session: *mut c_void,
            sample_buffer: *mut c_void,
            decode_flags: u32,
            source_frame_ref_con: *mut c_void,
            info_flags_out: *mut u32,
        ) -> i32;
        pub fn VTDecompressionSessionFinishDelayedFrames(session: *mut c_void) -> i32;
        pub fn VTDecompressionSessionWaitForAsynchronousFrames(session: *mut c_void) -> i32;
        pub fn VTDecompressionSessionInvalidate(session: *mut c_void);

        // CoreVideo `CVPixelBuffer` accessors.
        pub fn CVPixelBufferLockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
        pub fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
        pub fn CVPixelBufferGetBaseAddress(pixel_buffer: *mut c_void) -> *mut c_void;
        pub fn CVPixelBufferGetBytesPerRow(pixel_buffer: *mut c_void) -> usize;
        pub fn CVPixelBufferGetWidth(pixel_buffer: *mut c_void) -> usize;
        pub fn CVPixelBufferGetHeight(pixel_buffer: *mut c_void) -> usize;
        pub fn CVPixelBufferGetPixelFormatType(pixel_buffer: *mut c_void) -> u32;
    }
}

/// Decoder implementation (macOS only).
#[cfg(target_os = "macos")]
mod imp {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{Arc, Mutex, MutexGuard, Once};

    use log::debug;

    use super::config_validation::{AvcConfig, parse_avc_config, validate_video_codec_config};
    use super::{CODEC_TYPE_AV1, CODEC_TYPE_VP9, DecodedFrame, VideoCodecConfig, sys};

    /// `kVTDecodeInfo_FrameDropped`.
    const INFO_FLAG_FRAME_DROPPED: u32 = 1 << 1;
    /// Bytes per pixel in a packed BGRA buffer.
    const BYTES_PER_PIXEL: usize = 4;
    /// Upper bound on decoded frame pixels (~256 MP, ~1 GiB BGRA) matching
    /// `av1_decoder.rs` so hostile dimensions cannot trigger OOM allocations.
    const MAX_PIXELS: u64 = 1 << 28;
    /// NAL length prefix size the legacy `H264Decoder` format description is
    /// created with; samples whose avcC record declares another size are
    /// rewritten to this one.
    const NAL_LENGTH_FIELD_SIZE: usize = 4;

    /// `kCVPixelBufferPixelFormatTypeKey` (CoreVideo) string contents.
    const PIXEL_FORMAT_TYPE_KEY: &str = "PixelFormatType";
    /// `kCVPixelBufferIOSurfacePropertiesKey` (CoreVideo) string contents.
    const IOSURFACE_PROPERTIES_KEY: &str = "IOSurfaceProperties";

    /// RAII owner for a +1 CoreFoundation / CoreMedia object (`CFRelease` on
    /// drop).
    pub(super) struct CfOwned(*const c_void);

    impl CfOwned {
        /// Takes ownership of a non-null +1 CoreFoundation pointer.
        ///
        /// # Safety
        /// If `ptr` is non-null, it must be an owned (+1 retain count)
        /// CoreFoundation object valid to pass to `CFRelease`.
        unsafe fn from_raw(ptr: *const c_void) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }

        fn as_mut_ptr(&self) -> *mut c_void {
            self.0 as *mut c_void
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a non-null +1 CoreFoundation object.
            unsafe { sys::CFRelease(self.0) };
        }
    }

    /// RAII owner for a `VTDecompressionSessionRef`.
    ///
    /// `Drop` waits for any outstanding callback and invalidates the session
    /// before calling `CFRelease`, ensuring no callback can execute after
    /// `VtSession` is dropped.
    struct VtSession(*mut c_void);

    impl VtSession {
        /// Takes ownership of a non-null +1 `VTDecompressionSessionRef`.
        ///
        /// # Safety
        /// `ptr`, if non-null, must be a live `VTDecompressionSessionRef`
        /// returned by `VTDecompressionSessionCreate`.
        unsafe fn from_raw(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        fn as_ptr(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for VtSession {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a live +1 `VTDecompressionSessionRef`.
            unsafe {
                let _ = sys::VTDecompressionSessionWaitForAsynchronousFrames(self.0);
                sys::VTDecompressionSessionInvalidate(self.0);
                sys::CFRelease(self.0);
            }
        }
    }

    fn create_cf_string(text: &str) -> Result<CfOwned, String> {
        let len = isize::try_from(text.len())
            .map_err(|_| "CFString byte length overflows CFIndex".to_owned())?;
        // SAFETY: `text` is valid UTF-8 for `len` bytes; `CFStringCreateWithBytes`
        // returns a +1 CFStringRef or NULL on allocation failure.
        let raw = unsafe {
            sys::CFStringCreateWithBytes(
                ptr::null(),
                text.as_ptr(),
                len,
                sys::CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        // SAFETY: `raw` is a newly created +1 CFStringRef (or NULL).
        unsafe { CfOwned::from_raw(raw) }
            .ok_or_else(|| format!("CFStringCreateWithBytes failed for \"{text}\""))
    }

    fn create_cf_data(bytes: &[u8]) -> Result<CfOwned, String> {
        let len = isize::try_from(bytes.len())
            .map_err(|_| "CFData byte length overflows CFIndex".to_owned())?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes (`CFDataCreate`
        // copies the bytes) and returns a +1 CFDataRef or NULL.
        let raw = unsafe { sys::CFDataCreate(ptr::null(), bytes.as_ptr(), len) };
        // SAFETY: `raw` is a newly created +1 CFDataRef (or NULL).
        unsafe { CfOwned::from_raw(raw) }.ok_or_else(|| "CFDataCreate failed".to_owned())
    }

    /// Creates a 1-entry `CFDictionary` retaining both `key` and `value`.
    ///
    /// # Safety
    /// Both `key` and `value` must be valid non-null `CFTypeRef` pointers.
    unsafe fn create_single_entry_cf_dictionary(
        key: *const c_void,
        value: *const c_void,
    ) -> Result<CfOwned, String> {
        if key.is_null() || value.is_null() {
            return Err("CFDictionary entry key or value was null".to_owned());
        }
        let keys = [key];
        let values = [value];
        // SAFETY: `keys` and `values` hold 1 live `CFTypeRef` each; the
        // callback table pointers are CoreFoundation's exported globals.
        let raw = unsafe {
            sys::CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const sys::kCFTypeDictionaryKeyCallBacks as *const c_void,
                &raw const sys::kCFTypeDictionaryValueCallBacks as *const c_void,
            )
        };
        // SAFETY: `raw` is a newly created +1 CFDictionaryRef (or NULL).
        unsafe { CfOwned::from_raw(raw) }.ok_or_else(|| "CFDictionaryCreate failed".to_owned())
    }

    /// Opts into macOS supplemental decoders (VP9 / AV1) at most once per
    /// codec.
    pub(super) fn register_supplemental_decoder(codec_type: u32) {
        static REGISTER_VP9: Once = Once::new();
        static REGISTER_AV1: Once = Once::new();
        match codec_type {
            CODEC_TYPE_VP9 => REGISTER_VP9.call_once(|| {
                // SAFETY: `VTRegisterSupplementalVideoDecoderIfAvailable` is
                // thread-safe and idempotent for any FourCC codec type.
                unsafe { sys::VTRegisterSupplementalVideoDecoderIfAvailable(CODEC_TYPE_VP9) };
            }),
            CODEC_TYPE_AV1 => REGISTER_AV1.call_once(|| {
                // SAFETY: `VTRegisterSupplementalVideoDecoderIfAvailable` is
                // thread-safe and idempotent for any FourCC codec type.
                unsafe { sys::VTRegisterSupplementalVideoDecoderIfAvailable(CODEC_TYPE_AV1) };
            }),
            _ => {},
        }
    }

    pub(super) fn is_hardware_codec_supported(codec_type: u32) -> bool {
        register_supplemental_decoder(codec_type);
        // SAFETY: `VTIsHardwareDecodeSupported` accepts any `CMVideoCodecType`
        // and returns a macOS `Boolean` (0 = false, non-zero = true).
        unsafe { sys::VTIsHardwareDecodeSupported(codec_type) != 0 }
    }

    /// Creates a `CMVideoFormatDescriptionRef` for any supported
    /// [`VideoCodecConfig`] by embedding its configuration atom (`avcC`,
    /// `hvcC`, `vpcC`, `av1C`) inside
    /// `kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms`.
    pub(super) fn create_format_description(config: &VideoCodecConfig) -> Result<CfOwned, String> {
        let (width_i32, height_i32) = validate_video_codec_config(config)?;
        if config.requires_supplemental_registration() {
            register_supplemental_decoder(config.codec_type());
        }
        let atom_key = create_cf_string(config.atom_name())?;
        let atom_data = create_cf_data(config.extra_data())?;
        // SAFETY: `atom_key` and `atom_data` are live CFTypeRefs.
        let atoms_dict =
            unsafe { create_single_entry_cf_dictionary(atom_key.as_ptr(), atom_data.as_ptr()) }?;
        // SAFETY: CoreMedia exports this CFStringRef constant.
        let ext_key = unsafe { sys::kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms };
        // SAFETY: `ext_key` and `atoms_dict` are live CFTypeRefs.
        let extensions_dict =
            unsafe { create_single_entry_cf_dictionary(ext_key, atoms_dict.as_ptr()) }?;

        let mut format: *mut c_void = ptr::null_mut();
        // SAFETY: `extensions_dict` is a valid CFDictionaryRef alive across
        // the call; `format` receives a +1 CMVideoFormatDescriptionRef on
        // success.
        let status = unsafe {
            sys::CMVideoFormatDescriptionCreate(
                ptr::null(),
                config.codec_type(),
                width_i32,
                height_i32,
                extensions_dict.as_ptr(),
                &mut format,
            )
        };
        if status != sys::NO_ERR {
            if !format.is_null() {
                // SAFETY: non-null out parameter on failure.
                unsafe { sys::CFRelease(format) };
            }
            return Err(format!(
                "CMVideoFormatDescriptionCreate failed for {} (status {status})",
                config.atom_name()
            ));
        }
        // SAFETY: `status == NO_ERR`, so `format` is a +1 CF object.
        unsafe { CfOwned::from_raw(format as *const c_void) }.ok_or_else(|| {
            format!(
                "CMVideoFormatDescriptionCreate returned null for {}",
                config.atom_name()
            )
        })
    }

    /// Rewrites the NAL length prefixes of an AVCC sample to 4-byte
    /// big-endian when the avcC record declared a smaller field.
    /// Returns `Ok(None)` when nothing needs converting (the sample
    /// bytes can then be handed to the block buffer as they are).
    fn normalize_sample(sample: &[u8], length_size: usize) -> Result<Option<Vec<u8>>, String> {
        if length_size == NAL_LENGTH_FIELD_SIZE {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(sample.len() + 2 * NAL_LENGTH_FIELD_SIZE);
        let mut rest = sample;
        while !rest.is_empty() {
            if rest.len() < length_size {
                return Err(format!(
                    "AVCC sample is truncated in a NAL length field ({} trailing bytes)",
                    rest.len()
                ));
            }
            let mut len: usize = 0;
            for &byte in &rest[..length_size] {
                len = (len << 8) | usize::from(byte);
            }
            rest = &rest[length_size..];
            if rest.len() < len {
                return Err(format!(
                    "AVCC NAL length {len} exceeds the {} remaining sample bytes",
                    rest.len()
                ));
            }
            let nal_len = u32::try_from(len)
                .map_err(|_| format!("AVCC NAL length {len} does not fit in u32"))?;
            out.extend_from_slice(&nal_len.to_be_bytes());
            out.extend_from_slice(&rest[..len]);
            rest = &rest[len..];
        }
        Ok(Some(out))
    }

    /// State shared with the VideoToolbox output callback.
    #[derive(Default)]
    struct SinkState {
        frames: Vec<DecodedFrame>,
        error: Option<String>,
    }

    /// Output callback context. The callback may run on a VideoToolbox
    /// thread, so the only thing it touches is this mutex-protected
    /// state; the `Arc<DecodeSink>` lives in the decoder and stays valid
    /// until after the `VtSession` has been invalidated and released.
    #[derive(Default)]
    struct DecodeSink {
        state: Mutex<SinkState>,
    }

    impl DecodeSink {
        fn lock(&self) -> MutexGuard<'_, SinkState> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn record_error(&self, error: String) {
            let mut state = self.lock();
            if state.error.is_none() {
                state.error = Some(error);
            }
        }
    }

    /// `VTDecompressionOutputCallback`: runs on VideoToolbox's callback
    /// thread (or synchronously inside `VTDecompressionSessionDecodeFrame`
    /// when decode flags are clear). It must not unwind: every fallible
    /// operation goes through `Result`/`Option` and no `unwrap` is used.
    unsafe extern "C" fn decompression_output_callback(
        refcon: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: i32,
        info_flags: u32,
        image_buffer: *mut c_void,
        presentation_time_stamp: sys::CMTime,
        _presentation_duration: sys::CMTime,
    ) {
        // SAFETY: `refcon` is the pointer stored in the session's
        // callback record: an `Arc<DecodeSink>` owned by the decoder
        // until after `VtSession::drop` has invalidated and released
        // the session.
        let Some(sink) = (unsafe { (refcon as *const DecodeSink).as_ref() }) else {
            return;
        };
        if status != sys::NO_ERR {
            sink.record_error(format!(
                "VideoToolbox frame decode failed (status {status})"
            ));
            return;
        }
        if info_flags & INFO_FLAG_FRAME_DROPPED != 0 || image_buffer.is_null() {
            // The decoder dropped this frame on purpose (for instance a
            // non-reference frame it skipped); nothing to deliver.
            return;
        }
        // `sourceFrameRefCon` carries the `pts_us` passed to `decode()`;
        // the sample buffer timing carries the same value. Prefer the
        // timestamp VideoToolbox reports for the emitted frame and fall
        // back to the refcon when it is missing.
        let fallback_pts_us = source_frame_ref_con as isize as i64;
        let pts_us = presentation_time_stamp
            .to_micros()
            .unwrap_or(fallback_pts_us);
        // SAFETY: `image_buffer` is a `CVImageBufferRef` valid for the
        // duration of this callback; `copy_pixel_buffer` copies the
        // pixels out before returning.
        match unsafe { copy_pixel_buffer(image_buffer, pts_us) } {
            Ok(Some(frame)) => sink.lock().frames.push(frame),
            Ok(None) => {},
            Err(error) => sink.record_error(error),
        }
    }

    /// Copies a decoded `CVPixelBufferRef` into a packed top-down BGRA
    /// `DecodedFrame`. Returns `Ok(None)` for an empty buffer.
    ///
    /// # Safety
    /// `pixel_buffer` must be a valid, non-null `CVImageBufferRef` that
    /// stays alive for the duration of the call (guaranteed inside the
    /// VideoToolbox output callback).
    unsafe fn copy_pixel_buffer(
        pixel_buffer: *mut c_void,
        pts_us: i64,
    ) -> Result<Option<DecodedFrame>, String> {
        // The session asks for 32BGRA; anything else means the bytes are
        // not what `DecodedFrame::data` promises, so refuse them instead
        // of reinterpreting them.
        let pixel_format = unsafe { sys::CVPixelBufferGetPixelFormatType(pixel_buffer) };
        if pixel_format != sys::PIXEL_FORMAT_32BGRA {
            return Err(format!(
                "VideoToolbox returned pixel format {pixel_format:#x}, expected BGRA ({:#x})",
                sys::PIXEL_FORMAT_32BGRA
            ));
        }
        let lock_status = unsafe {
            sys::CVPixelBufferLockBaseAddress(pixel_buffer, sys::PIXEL_BUFFER_LOCK_READ_ONLY)
        };
        if lock_status != sys::NO_ERR {
            return Err(format!(
                "CVPixelBufferLockBaseAddress failed (status {lock_status})"
            ));
        }
        let result = unsafe { copy_locked_pixel_buffer(pixel_buffer, pts_us) };
        unsafe {
            sys::CVPixelBufferUnlockBaseAddress(pixel_buffer, sys::PIXEL_BUFFER_LOCK_READ_ONLY);
        }
        result
    }

    /// # Safety
    /// `pixel_buffer` must be locked for reading by the caller.
    unsafe fn copy_locked_pixel_buffer(
        pixel_buffer: *mut c_void,
        pts_us: i64,
    ) -> Result<Option<DecodedFrame>, String> {
        let base = unsafe { sys::CVPixelBufferGetBaseAddress(pixel_buffer) };
        let width = unsafe { sys::CVPixelBufferGetWidth(pixel_buffer) };
        let height = unsafe { sys::CVPixelBufferGetHeight(pixel_buffer) };
        let bytes_per_row = unsafe { sys::CVPixelBufferGetBytesPerRow(pixel_buffer) };
        if base.is_null() || width == 0 || height == 0 {
            return Ok(None);
        }
        let width_u32 =
            u32::try_from(width).map_err(|_| "decoded frame width overflows u32".to_owned())?;
        let height_u32 =
            u32::try_from(height).map_err(|_| "decoded frame height overflows u32".to_owned())?;
        let pixels = u64::from(width_u32).saturating_mul(u64::from(height_u32));
        if pixels > MAX_PIXELS {
            return Err(format!(
                "decoded frame {width_u32}x{height_u32} exceeds maximum pixel limit ({MAX_PIXELS})"
            ));
        }
        let row_bytes = width
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or_else(|| "decoded frame row size overflows usize".to_owned())?;
        if bytes_per_row < row_bytes {
            return Err(format!(
                "CVPixelBuffer row stride {bytes_per_row} is smaller than the {row_bytes}-byte row"
            ));
        }
        let total_bytes = row_bytes
            .checked_mul(height)
            .ok_or_else(|| "decoded frame size overflows usize".to_owned())?;
        // CVPixelBuffer rows are top-down (row 0 is the top of the
        // image) and may be padded to `bytesPerRow`. When unpadded
        // (`bytes_per_row == row_bytes`), copy the whole frame in a
        // single `memcpy`; otherwise copy each row directly into the
        // uninitialized output capacity without zero-filling first.
        let mut data = Vec::with_capacity(total_bytes);
        let dst = data.spare_capacity_mut().as_mut_ptr() as *mut u8;
        if bytes_per_row == row_bytes {
            unsafe {
                ptr::copy_nonoverlapping(base as *const u8, dst, total_bytes);
                data.set_len(total_bytes);
            }
        } else {
            for row in 0..height_u32 as usize {
                let offset = row
                    .checked_mul(bytes_per_row)
                    .ok_or_else(|| "CVPixelBuffer row offset overflows usize".to_owned())?;
                unsafe {
                    ptr::copy_nonoverlapping(
                        (base as *const u8).add(offset),
                        dst.add(row * row_bytes),
                        row_bytes,
                    );
                }
            }
            unsafe {
                data.set_len(total_bytes);
            }
        }
        Ok(Some(DecodedFrame {
            data,
            width: width_u32,
            height: height_u32,
            pts_us,
        }))
    }

    /// Builds the `destinationImageBufferAttributes` dictionary for
    /// `VTDecompressionSessionCreate` using pure CoreFoundation (+1 RAII
    /// `CFDictionaryRef`, zero Objective-C message sends or autoreleased
    /// objects on worker threads): asks for packed 32BGRA frames
    /// (`kCVPixelBufferPixelFormatTypeKey`) backed by IOSurfaces
    /// (`kCVPixelBufferIOSurfacePropertiesKey`), enabling hardware decode.
    fn destination_image_buffer_attributes() -> Result<CfOwned, String> {
        let format_key = create_cf_string(PIXEL_FORMAT_TYPE_KEY)?;
        let iosurface_key = create_cf_string(IOSURFACE_PROPERTIES_KEY)?;
        let pixel_format_i32 = sys::PIXEL_FORMAT_32BGRA as i32;
        // SAFETY: `pixel_format_i32` points to a valid 32-bit integer for
        // `kCFNumberSInt32Type`, and `CFNumberCreate` returns a +1 CFNumberRef.
        let format_number = unsafe {
            let raw = sys::CFNumberCreate(
                ptr::null(),
                sys::CF_NUMBER_SINT32_TYPE,
                &raw const pixel_format_i32 as *const c_void,
            );
            CfOwned::from_raw(raw)
        }
        .ok_or_else(|| "CFNumberCreate failed for pixel format".to_owned())?;

        // SAFETY: 0 entries with standard CFType callbacks creates a +1 empty
        // CFDictionaryRef for `kCVPixelBufferIOSurfacePropertiesKey`.
        let iosurface_properties = unsafe {
            let raw = sys::CFDictionaryCreate(
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
                &raw const sys::kCFTypeDictionaryKeyCallBacks as *const c_void,
                &raw const sys::kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CfOwned::from_raw(raw)
        }
        .ok_or_else(|| "CFDictionaryCreate failed for IOSurfaceProperties".to_owned())?;

        let keys = [format_key.as_ptr(), iosurface_key.as_ptr()];
        let values = [format_number.as_ptr(), iosurface_properties.as_ptr()];
        // SAFETY: `keys` and `values` hold 2 live CFTypeRefs each, retained by
        // the new +1 CFDictionaryRef.
        unsafe {
            let raw = sys::CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                2,
                &raw const sys::kCFTypeDictionaryKeyCallBacks as *const c_void,
                &raw const sys::kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CfOwned::from_raw(raw)
        }
        .ok_or_else(|| "CFDictionaryCreate failed for destination attributes".to_owned())
    }

    /// Builds the `videoDecoderSpecification` dictionary requesting hardware
    /// acceleration when available (falling back cleanly inside VideoToolbox
    /// if a codec only has a software decoder on the host).
    fn decoder_specification() -> Result<CfOwned, String> {
        // SAFETY: VideoToolbox and CoreFoundation export these CFTypeRef
        // constants.
        let key =
            unsafe { sys::kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder };
        let value = unsafe { sys::kCFBooleanTrue };
        // SAFETY: both `key` and `value` are live CFTypeRefs.
        unsafe { create_single_entry_cf_dictionary(key, value) }
    }

    /// Creates a `VTDecompressionSession` for `format`, wired to `sink`.
    fn create_vt_session(
        format: &CfOwned,
        sink: &Arc<DecodeSink>,
        enable_hw_spec: bool,
    ) -> Result<VtSession, String> {
        let attributes = destination_image_buffer_attributes()?;
        let decoder_spec = if enable_hw_spec {
            Some(decoder_specification()?)
        } else {
            None
        };
        let callback_record = sys::VTDecompressionOutputCallbackRecord {
            decompression_output_callback: Some(decompression_output_callback),
            decompression_output_ref_con: Arc::as_ptr(sink) as *mut c_void,
        };
        let mut session: *mut c_void = ptr::null_mut();
        // SAFETY: `format` is a live CMVideoFormatDescriptionRef,
        // `decoder_spec` (if present) and `attributes` are valid
        // CFDictionaryRefs alive across the call, `callback_record` names a
        // function and refcon that stay valid for the whole session lifetime,
        // and `session` receives a +1 CF object on success.
        let status = unsafe {
            sys::VTDecompressionSessionCreate(
                ptr::null(),
                format.as_ptr(),
                decoder_spec.as_ref().map_or(ptr::null(), CfOwned::as_ptr),
                attributes.as_ptr(),
                &callback_record,
                &mut session,
            )
        };
        drop(decoder_spec);
        drop(attributes);
        if status != sys::NO_ERR {
            if !session.is_null() {
                // SAFETY: non-null out parameter on failure.
                unsafe { sys::CFRelease(session) };
            }
            return Err(format!(
                "VTDecompressionSessionCreate failed (status {status})"
            ));
        }
        // SAFETY: `status == NO_ERR`, so `session` is a live +1 session ref.
        unsafe { VtSession::from_raw(session) }
            .ok_or_else(|| "VTDecompressionSessionCreate returned null".to_owned())
    }

    /// Builds a one-sample `CMSampleBufferRef` around `data` with presentation
    /// time `pts_us`. When `is_keyframe` is `false`, attaches
    /// `kCMSampleAttachmentKey_NotSync = kCFBooleanTrue`.
    ///
    /// # Safety
    /// `format` must be a valid `CMFormatDescriptionRef` alive for the call.
    unsafe fn create_sample_buffer(
        format: *const c_void,
        data: &[u8],
        pts_us: i64,
        is_keyframe: bool,
    ) -> Result<CfOwned, String> {
        // Callers filter out empty samples: `blockLength` must not be 0.
        let mut raw_block_buffer: *mut c_void = ptr::null_mut();
        // SAFETY: a NULL memory block with a non-zero length and the
        // default block allocator asks CoreMedia to allocate `data.len()`
        // bytes now; `raw_block_buffer` receives a +1 CF object on success.
        let status = unsafe {
            sys::CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                data.len(),
                ptr::null(),
                ptr::null(),
                0,
                data.len(),
                sys::BLOCK_BUFFER_ASSURE_MEMORY_NOW,
                &mut raw_block_buffer,
            )
        };
        if status != sys::NO_ERR {
            if !raw_block_buffer.is_null() {
                unsafe { sys::CFRelease(raw_block_buffer) };
            }
            return Err(format!(
                "CMBlockBufferCreateWithMemoryBlock failed (status {status})"
            ));
        }
        // SAFETY: `status == NO_ERR`; RAII releases the block buffer on all
        // exit paths (including after `CMSampleBufferCreateReady` retains it).
        let block_buffer = unsafe { CfOwned::from_raw(raw_block_buffer as *const c_void) }
            .ok_or_else(|| "CMBlockBufferCreateWithMemoryBlock returned null".to_owned())?;
        // SAFETY: `block_buffer` backs at least `data.len()` bytes of
        // replaceable memory and `data` is a valid source for that size.
        let status = unsafe {
            sys::CMBlockBufferReplaceDataBytes(
                data.as_ptr() as *const c_void,
                block_buffer.as_mut_ptr(),
                0,
                data.len(),
            )
        };
        if status != sys::NO_ERR {
            return Err(format!(
                "CMBlockBufferReplaceDataBytes failed (status {status})"
            ));
        }
        // The decoder API does not carry a frame duration; give the
        // sample a valid nominal one (1/30 s) rather than an invalid
        // CMTime so the sample buffer passes CoreMedia's timing checks.
        // Decoding itself does not use it.
        let timing = sys::CMSampleTimingInfo {
            duration: sys::CMTime::new(1, 30),
            presentation_time_stamp: sys::CMTime::new(pts_us, 1_000_000),
            decode_time_stamp: sys::CMTime::INVALID,
        };
        let size = data.len();
        let mut raw_sample_buffer: *mut c_void = ptr::null_mut();
        // SAFETY: `block_buffer` is a valid data buffer, `format` is a
        // live video format description, the timing/size arrays hold one
        // entry each matching one sample, and `raw_sample_buffer` receives a
        // +1 CF object on success (retaining the block buffer).
        let status = unsafe {
            sys::CMSampleBufferCreateReady(
                ptr::null(),
                block_buffer.as_mut_ptr(),
                format,
                1,
                1,
                &timing,
                1,
                &size,
                &mut raw_sample_buffer,
            )
        };
        drop(block_buffer);
        if status != sys::NO_ERR {
            if !raw_sample_buffer.is_null() {
                unsafe { sys::CFRelease(raw_sample_buffer) };
            }
            return Err(format!(
                "CMSampleBufferCreateReady failed (status {status})"
            ));
        }
        // SAFETY: `status == NO_ERR`, so `raw_sample_buffer` is a +1 CF object.
        let sample_buffer = unsafe { CfOwned::from_raw(raw_sample_buffer as *const c_void) }
            .ok_or_else(|| "CMSampleBufferCreateReady returned null".to_owned())?;
        if !is_keyframe {
            // SAFETY: `sample_buffer` is a valid CMSampleBufferRef; the
            // returned array is borrowed (not owned, must not be CFReleased)
            // and holds one mutable attachment dictionary per sample.
            unsafe {
                let attachments =
                    sys::CMSampleBufferGetSampleAttachmentsArray(sample_buffer.as_mut_ptr(), 1);
                if !attachments.is_null() && sys::CFArrayGetCount(attachments) > 0 {
                    let dict = sys::CFArrayGetValueAtIndex(attachments, 0) as *mut c_void;
                    if !dict.is_null() {
                        sys::CFDictionarySetValue(
                            dict,
                            sys::kCMSampleAttachmentKey_NotSync,
                            sys::kCFBooleanTrue,
                        );
                    }
                }
            }
        }
        Ok(sample_buffer)
    }

    /// Multi-codec `VTDecompressionSession` supporting H.264, HEVC, VP9, and
    /// AV1.
    pub(super) struct VtHardwareDecoder {
        /// Declared first so `Drop` waits for callbacks and invalidates the
        /// session before `format` and `sink` are released.
        session: VtSession,
        format: CfOwned,
        sink: Arc<DecodeSink>,
        codec_type: u32,
        container_width: u32,
        container_height: u32,
    }

    // SAFETY: `VtHardwareDecoder` only exposes `&mut self` methods, so a
    // session is never called concurrently. The output callback can run on a
    // VideoToolbox thread and only touches `sink` (`Arc<Mutex<..>>`).
    // VideoToolbox sessions have no thread affinity, so moving the decoder to
    // a worker thread between calls is sound.
    unsafe impl Send for VtHardwareDecoder {}

    impl VtHardwareDecoder {
        pub fn new(config: &VideoCodecConfig) -> Result<Self, String> {
            let (width, height) = config.dimensions();
            let format = create_format_description(config)?;
            let sink = Arc::new(DecodeSink::default());
            let session = create_vt_session(&format, &sink, true)?;
            Ok(Self {
                session,
                format,
                sink,
                codec_type: config.codec_type(),
                container_width: width,
                container_height: height,
            })
        }

        pub fn codec_type(&self) -> u32 {
            self.codec_type
        }

        pub fn decode(
            &mut self,
            data: &[u8],
            pts_us: i64,
            is_keyframe: bool,
        ) -> Result<Vec<DecodedFrame>, String> {
            if data.is_empty() {
                return Ok(Vec::new());
            }
            // SAFETY: `self.format` is alive for the entire lifetime of `self`.
            let sample_buffer =
                unsafe { create_sample_buffer(self.format.as_ptr(), data, pts_us, is_keyframe) }?;
            let mut info_flags: u32 = 0;
            // SAFETY: `self.session` is a live session, `sample_buffer` is a
            // valid one-sample CMSampleBufferRef, `decode_flags` is 0
            // (synchronous callback), and the refcon round-trips `pts_us`.
            let status = unsafe {
                sys::VTDecompressionSessionDecodeFrame(
                    self.session.as_ptr(),
                    sample_buffer.as_mut_ptr(),
                    0,
                    pts_us as usize as *mut c_void,
                    &mut info_flags,
                )
            };
            drop(sample_buffer);
            if status != sys::NO_ERR {
                let _ = unsafe {
                    sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
                };
                self.clear_sink();
                return Err(format!(
                    "VTDecompressionSessionDecodeFrame failed (codec {:#010x}, status {status})",
                    self.codec_type
                ));
            }
            // Ensure no callback is still executing while draining `self.sink`.
            let _ = unsafe {
                sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
            };
            let frames = self.drain_sink()?;
            for frame in &frames {
                if frame.width != self.container_width || frame.height != self.container_height {
                    debug!(
                        "HardwareVideoDecoder ({:#010x}): VideoToolbox produced {}x{} frames for a {}x{} container",
                        self.codec_type,
                        frame.width,
                        frame.height,
                        self.container_width,
                        self.container_height
                    );
                }
            }
            Ok(frames)
        }

        pub fn flush(&mut self) -> Result<Vec<DecodedFrame>, String> {
            let finish_status =
                unsafe { sys::VTDecompressionSessionFinishDelayedFrames(self.session.as_ptr()) };
            let wait_status = unsafe {
                sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
            };
            if finish_status != sys::NO_ERR {
                self.clear_sink();
                return Err(format!(
                    "VTDecompressionSessionFinishDelayedFrames failed (status {finish_status})"
                ));
            }
            if wait_status != sys::NO_ERR {
                self.clear_sink();
                return Err(format!(
                    "VTDecompressionSessionWaitForAsynchronousFrames failed (status {wait_status})"
                ));
            }
            self.drain_sink()
        }

        pub fn reset(&mut self) -> Result<(), String> {
            let finish_status =
                unsafe { sys::VTDecompressionSessionFinishDelayedFrames(self.session.as_ptr()) };
            let wait_status = unsafe {
                sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
            };
            self.clear_sink();
            if finish_status != sys::NO_ERR {
                return Err(format!(
                    "VTDecompressionSessionFinishDelayedFrames failed on reset (status {finish_status})"
                ));
            }
            if wait_status != sys::NO_ERR {
                return Err(format!(
                    "VTDecompressionSessionWaitForAsynchronousFrames failed on reset (status {wait_status})"
                ));
            }
            Ok(())
        }

        fn clear_sink(&mut self) {
            let mut state = self.sink.lock();
            state.frames.clear();
            state.error = None;
        }

        fn drain_sink(&mut self) -> Result<Vec<DecodedFrame>, String> {
            let (frames, error) = {
                let mut state = self.sink.lock();
                let frames: Vec<DecodedFrame> = state.frames.drain(..).collect();
                (frames, state.error.take())
            };
            match error {
                Some(error) => Err(error),
                None => Ok(frames),
            }
        }
    }

    /// Legacy `VTDecompressionSession` for one H.264 stream (backing
    /// [`super::H264Decoder`]).
    pub(super) struct VtDecoder {
        /// Declared first so `Drop` waits for callbacks and invalidates the
        /// session before `format` and `sink` are released.
        session: VtSession,
        format: CfOwned,
        /// Callback context; its address is the callback refcon.
        sink: Arc<DecodeSink>,
        /// NAL length prefix size declared by the avcC record.
        length_size: usize,
        /// Frames the session emitted but that `decode` has not returned
        /// yet (each call normally produces at most one).
        pending: VecDeque<DecodedFrame>,
        /// Container dimensions passed to `new`; VideoToolbox takes the
        /// coded size from the SPS, so these are only used to log
        /// mismatches at debug level.
        container_width: u32,
        container_height: u32,
    }

    // SAFETY: `VtDecoder` only exposes `&mut self` methods, so a session
    // is never called concurrently. The output callback can run on a
    // VideoToolbox thread and only touches `sink`, which is an
    // `Arc<Mutex<..>>`. VideoToolbox sessions have no thread affinity,
    // so moving the decoder to a worker thread between calls is sound.
    unsafe impl Send for VtDecoder {}

    impl VtDecoder {
        pub fn new(avcc: &[u8], width: u32, height: u32) -> Result<Self, String> {
            let config = parse_avc_config(avcc)?;
            Self::create_session(&config, width, height)
        }

        fn create_session(config: &AvcConfig, width: u32, height: u32) -> Result<Self, String> {
            let mut raw_format: *mut c_void = ptr::null_mut();
            let parameter_set_pointers: Vec<*const u8> =
                config.parameter_sets.iter().map(Vec::as_ptr).collect();
            let parameter_set_sizes: Vec<usize> =
                config.parameter_sets.iter().map(Vec::len).collect();
            // SAFETY: every pointer in `parameter_set_pointers` points
            // into a live `Vec<u8>` inside `config`, the sizes array has
            // one entry per pointer, and `raw_format` receives a +1 CF
            // object on success.
            let status = unsafe {
                sys::CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    ptr::null(),
                    parameter_set_pointers.len(),
                    parameter_set_pointers.as_ptr(),
                    parameter_set_sizes.as_ptr(),
                    NAL_LENGTH_FIELD_SIZE as i32,
                    &mut raw_format,
                )
            };
            if status != sys::NO_ERR {
                if !raw_format.is_null() {
                    unsafe { sys::CFRelease(raw_format) };
                }
                return Err(format!(
                    "CMVideoFormatDescriptionCreateFromH264ParameterSets failed (status {status})"
                ));
            }
            // SAFETY: `status == NO_ERR`, so `raw_format` is a +1 CF object.
            let format =
                unsafe { CfOwned::from_raw(raw_format as *const c_void) }.ok_or_else(|| {
                    "CMVideoFormatDescriptionCreateFromH264ParameterSets returned null".to_owned()
                })?;
            let sink = Arc::new(DecodeSink::default());
            let session = create_vt_session(&format, &sink, false)?;
            Ok(Self {
                session,
                format,
                sink,
                length_size: config.length_size,
                pending: VecDeque::new(),
                container_width: width,
                container_height: height,
            })
        }

        pub fn decode(
            &mut self,
            sample: &[u8],
            pts_us: i64,
        ) -> Result<Option<DecodedFrame>, String> {
            if sample.is_empty() {
                return Ok(self.pending.pop_front());
            }
            // Samples carry the NAL length prefix the avcC record
            // declares; the format description is built for 4-byte
            // prefixes, so rewrite the lengths when the record says 1 or 2.
            let normalized = normalize_sample(sample, self.length_size)?;
            let data: &[u8] = normalized.as_deref().unwrap_or(sample);
            if data.is_empty() {
                return Ok(self.pending.pop_front());
            }
            let sample_buffer =
                unsafe { create_sample_buffer(self.format.as_ptr(), data, pts_us, true) }?;
            let mut info_flags: u32 = 0;
            // SAFETY: `self.session` is a live session, `sample_buffer`
            // is a valid one-sample CMSampleBufferRef, `decode_flags` is
            // 0 (synchronous callback, no temporal processing) and the
            // refcon is just `pts_us` round-tripped through a pointer.
            let status = unsafe {
                sys::VTDecompressionSessionDecodeFrame(
                    self.session.as_ptr(),
                    sample_buffer.as_mut_ptr(),
                    0,
                    pts_us as usize as *mut c_void,
                    &mut info_flags,
                )
            };
            drop(sample_buffer);
            if status != sys::NO_ERR {
                let _ = unsafe {
                    sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
                };
                self.clear_sink();
                return Err(format!(
                    "VTDecompressionSessionDecodeFrame failed (status {status})"
                ));
            }
            // With decode flags clear the output callback already ran.
            // Waiting is a cheap safety net that also guarantees nothing
            // is still executing on a VideoToolbox thread while the sink
            // is drained.
            let _ = unsafe {
                sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
            };
            self.collect_sink()?;
            let frame = self.pending.pop_front();
            if let Some(frame) = &frame
                && (frame.width != self.container_width || frame.height != self.container_height)
            {
                debug!(
                    "H264Decoder: VideoToolbox produced {}x{} frames for a {}x{} container",
                    frame.width, frame.height, self.container_width, self.container_height
                );
            }
            Ok(frame)
        }

        pub fn flush(&mut self) -> Result<Vec<DecodedFrame>, String> {
            // Ask the decoder to emit any frames it still holds, then
            // wait for every callback to finish (the wait also calls
            // FinishDelayedFrames, the explicit call keeps the intent
            // obvious and reports its status).
            let finish_status =
                unsafe { sys::VTDecompressionSessionFinishDelayedFrames(self.session.as_ptr()) };
            let wait_status = unsafe {
                sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr())
            };
            if finish_status != sys::NO_ERR {
                self.clear_sink();
                return Err(format!(
                    "VTDecompressionSessionFinishDelayedFrames failed (status {finish_status})"
                ));
            }
            if wait_status != sys::NO_ERR {
                self.clear_sink();
                return Err(format!(
                    "VTDecompressionSessionWaitForAsynchronousFrames failed (status {wait_status})"
                ));
            }
            self.collect_sink()?;
            Ok(self.pending.drain(..).collect())
        }

        fn clear_sink(&mut self) {
            let mut state = self.sink.lock();
            state.frames.clear();
            state.error = None;
        }

        /// Moves whatever the callback produced into `self.pending`;
        /// surfaces the first callback error.
        fn collect_sink(&mut self) -> Result<(), String> {
            let error = {
                let mut state = self.sink.lock();
                self.pending.extend(state.frames.drain(..));
                state.error.take()
            };
            match error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }
}

/// Multi-codec hardware video decoder backed by Apple's VideoToolbox (macOS).
///
/// Supports H.264 (`avc1`), HEVC (`hvc1`), VP9 (`vp09`), and AV1 (`av01`),
/// emitting packed top-down BGRA [`DecodedFrame`]s.
pub struct HardwareVideoDecoder {
    #[cfg(target_os = "macos")]
    inner: imp::VtHardwareDecoder,
    #[cfg(not(target_os = "macos"))]
    codec_type: u32,
}

impl HardwareVideoDecoder {
    /// Creates a VideoToolbox decompression session for `config`.
    ///
    /// Automatically registers supplemental decoders (`VTRegisterSupplementalVideoDecoderIfAvailable`)
    /// for VP9 and AV1 before constructing the format description and session.
    pub fn new(config: &VideoCodecConfig) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: imp::VtHardwareDecoder::new(config)?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = config;
            Err(UNSUPPORTED.to_owned())
        }
    }

    /// Returns the CoreMedia `CMVideoCodecType` FourCC for this decoder.
    pub fn codec_type(&self) -> u32 {
        #[cfg(target_os = "macos")]
        {
            self.inner.codec_type()
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.codec_type
        }
    }

    /// Decodes one compressed video sample (AVCC for H.264, HVCC for HEVC,
    /// raw VP9 frame/superframe for VP9, or AV1 OBU temporal unit for AV1).
    ///
    /// `pts_us` is the presentation timestamp in microseconds and round-trips
    /// onto each emitted [`DecodedFrame`]. `is_keyframe` indicates whether the
    /// sample is a sync/random-access frame; non-keyframes are tagged with
    /// `kCMSampleAttachmentKey_NotSync`.
    pub fn decode(
        &mut self,
        data: &[u8],
        pts_us: i64,
        is_keyframe: bool,
    ) -> Result<Vec<DecodedFrame>, String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.decode(data, pts_us, is_keyframe)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (data, pts_us, is_keyframe);
            Err(UNSUPPORTED.to_owned())
        }
    }

    /// Finishes any delayed frames still buffered inside VideoToolbox and
    /// returns them in output order. The decoder stays usable afterwards.
    pub fn flush(&mut self) -> Result<Vec<DecodedFrame>, String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.flush()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(UNSUPPORTED.to_owned())
        }
    }

    /// Flushes and discards any delayed frames buffered inside the session (for
    /// example on seek) without destroying or recreating the underlying
    /// `VTDecompressionSession`.
    pub fn reset(&mut self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.reset()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(UNSUPPORTED.to_owned())
        }
    }
}

/// H.264 decoder backed by Apple's VideoToolbox (macOS).
pub struct H264Decoder {
    #[cfg(target_os = "macos")]
    inner: imp::VtDecoder,
    #[cfg(not(target_os = "macos"))]
    _unsupported: (),
}

impl H264Decoder {
    /// Creates a decoder for the H.264 stream described by `avcc`, a
    /// complete `AVCDecoderConfigurationRecord` (version 1, profile /
    /// compatibility / level, `lengthSizeMinusOne`, SPS NAL units and
    /// PPS NAL units).
    ///
    /// `width` and `height` are the container's display dimensions;
    /// VideoToolbox takes the coded size from the SPS, so they are only
    /// used for diagnostics.
    pub fn new(avcc: &[u8], width: u32, height: u32) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: imp::VtDecoder::new(avcc, width, height)?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (avcc, width, height);
            Err(UNSUPPORTED.to_owned())
        }
    }

    /// Decodes one AVCC sample: NAL units whose length prefix is
    /// `lengthSizeMinusOne + 1` bytes as declared by the avcC record
    /// (normally 4). A sample with a smaller prefix is converted to
    /// 4-byte big-endian prefixes internally.
    ///
    /// `pts_us` is the presentation timestamp in microseconds and is
    /// returned verbatim in the `DecodedFrame` of the same sample.
    /// Returns `Ok(None)` when the decoder has not produced a frame for
    /// this sample yet (for instance while it is still accumulating);
    /// it never panics on malformed input.
    pub fn decode(&mut self, sample: &[u8], pts_us: i64) -> Result<Option<DecodedFrame>, String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.decode(sample, pts_us)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (sample, pts_us);
            Err(UNSUPPORTED.to_owned())
        }
    }

    /// Ends the stream and returns the frames the decoder still held
    /// back (possibly none). The decoder stays usable afterwards.
    pub fn flush(&mut self) -> Result<Vec<DecodedFrame>, String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.flush()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(UNSUPPORTED.to_owned())
        }
    }
}

#[cfg(test)]
mod common_tests {
    use super::config_validation::{parse_avc_config, validate_video_codec_config};
    use super::{
        CODEC_TYPE_AV1, CODEC_TYPE_H264, CODEC_TYPE_HEVC, CODEC_TYPE_VP9, VideoCodecConfig,
        is_hardware_codec_supported,
    };

    #[test]
    fn parse_avc_config_extracts_parameter_sets_and_length_size() {
        // Minimal valid avcC: version=1, profile=0x64, compat=0x00, level=0x1f,
        // lengthSizeMinusOne=3 (4 bytes), 1 SPS (2 bytes), 1 PPS (2 bytes).
        let avcc = [
            1, 0x64, 0x00, 0x1f, 0xff, 0xe1, 0x00, 0x02, 0x67, 0x64, 0x01, 0x00, 0x02, 0x68, 0xee,
        ];
        let parsed = parse_avc_config(&avcc).expect("valid avcC parses");
        assert_eq!(parsed.length_size, 4);
        assert_eq!(parsed.parameter_sets.len(), 2);
        assert_eq!(parsed.parameter_sets[0], &[0x67, 0x64]);
        assert_eq!(parsed.parameter_sets[1], &[0x68, 0xee]);
    }

    #[test]
    fn codec_fourcc_constants_match_coremedia() {
        assert_eq!(CODEC_TYPE_H264, u32::from_be_bytes(*b"avc1"));
        assert_eq!(CODEC_TYPE_HEVC, u32::from_be_bytes(*b"hvc1"));
        assert_eq!(CODEC_TYPE_VP9, u32::from_be_bytes(*b"vp09"));
        assert_eq!(CODEC_TYPE_AV1, u32::from_be_bytes(*b"av01"));
    }

    #[test]
    fn video_codec_config_metadata_matches_variants() {
        let h264 = VideoCodecConfig::H264 {
            avcc: vec![1, 2],
            width: 640,
            height: 360,
        };
        assert_eq!(h264.codec_type(), CODEC_TYPE_H264);
        assert_eq!(h264.atom_name(), "avcC");
        assert_eq!(h264.dimensions(), (640, 360));
        assert_eq!(h264.extra_data(), &[1, 2]);
        assert!(!h264.requires_supplemental_registration());

        let hevc = VideoCodecConfig::Hevc {
            hvcc: vec![3, 4],
            width: 1280,
            height: 720,
        };
        assert_eq!(hevc.codec_type(), CODEC_TYPE_HEVC);
        assert_eq!(hevc.atom_name(), "hvcC");
        assert_eq!(hevc.dimensions(), (1280, 720));
        assert_eq!(hevc.extra_data(), &[3, 4]);
        assert!(!hevc.requires_supplemental_registration());

        let vp9 = VideoCodecConfig::Vp9 {
            vpcc: vec![5, 6],
            width: 1920,
            height: 1080,
        };
        assert_eq!(vp9.codec_type(), CODEC_TYPE_VP9);
        assert_eq!(vp9.atom_name(), "vpcC");
        assert_eq!(vp9.dimensions(), (1920, 1080));
        assert_eq!(vp9.extra_data(), &[5, 6]);
        assert!(vp9.requires_supplemental_registration());

        let av1 = VideoCodecConfig::Av1 {
            av1c: vec![7, 8],
            width: 3840,
            height: 2160,
        };
        assert_eq!(av1.codec_type(), CODEC_TYPE_AV1);
        assert_eq!(av1.atom_name(), "av1C");
        assert_eq!(av1.dimensions(), (3840, 2160));
        assert_eq!(av1.extra_data(), &[7, 8]);
        assert!(av1.requires_supplemental_registration());
    }

    #[test]
    fn rejects_invalid_codec_configs_without_panicking() {
        // Zero dimensions.
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Av1 {
                av1c: vec![0x81, 0x00, 0x0c, 0x00],
                width: 0,
                height: 240,
            })
            .is_err()
        );
        // Truncated / bad-version hvcC.
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Hevc {
                hvcc: vec![1; 10],
                width: 320,
                height: 240,
            })
            .is_err()
        );
        let mut bad_hvcc = vec![0u8; 23];
        bad_hvcc[0] = 2; // wrong configurationVersion
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Hevc {
                hvcc: bad_hvcc,
                width: 320,
                height: 240,
            })
            .is_err()
        );
        // Truncated / bad-version vpcC.
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Vp9 {
                vpcc: vec![1, 0, 0, 0],
                width: 320,
                height: 240,
            })
            .is_err()
        );
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Vp9 {
                vpcc: vec![9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                width: 320,
                height: 240,
            })
            .is_err()
        );
        // Truncated / bad-marker av1C.
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Av1 {
                av1c: vec![0x81, 0x00, 0x0c],
                width: 320,
                height: 240,
            })
            .is_err()
        );
        assert!(
            validate_video_codec_config(&VideoCodecConfig::Av1 {
                av1c: vec![0x01, 0x00, 0x0c, 0x00],
                width: 320,
                height: 240,
            })
            .is_err()
        );
    }

    #[test]
    fn hardware_codec_probe_rejects_unknown_fourcc() {
        assert!(!is_hardware_codec_supported(0));
        assert!(!is_hardware_codec_supported(u32::from_be_bytes(*b"xxxx")));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use servo_media_demux::{Mp4Demuxer, TrackKind};

    use super::{
        CODEC_TYPE_AV1, CODEC_TYPE_H264, CODEC_TYPE_HEVC, CODEC_TYPE_VP9, DecodedFrame,
        H264Decoder, HardwareVideoDecoder, VideoCodecConfig, imp, is_hardware_codec_supported,
    };

    /// 9.8 KB progressive MP4: one H.264 High (`avc1`) track at 320x240,
    /// 10 frames at 10 fps, avcC with 4-byte NAL length prefixes, no
    /// composition offsets (no B-frames), 10.24 kHz timescale.
    const H264_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/h264.mp4");
    /// 8.5 KB progressive MP4: HEVC (`hvc1` / `hvcC`) at 320x240.
    const H265_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/h265.mp4");
    /// 6.1 KB progressive MP4: VP9 (`vp09` / `vpcC`) at 320x240.
    const VP9_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/vp9.mp4");
    /// 4.0 KB progressive MP4: AV1 (`av01` / `av1C`) at 320x240.
    const AV1_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/av1.mp4");
    /// 13.9 KB progressive MP4: H.264 High at 320x240 plus AAC, 31
    /// frames with `ctts` composition offsets (B-frames), 10 kHz
    /// timescale.
    const TEST_1S_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/media/test-1s.mp4");
    /// 31 KB progressive MP4: H.264 Constrained Baseline at 320x240 plus
    /// AAC, 120 frames at 24 fps.
    const MOVIE_5_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/media/movie_5.mp4");

    /// Walks an ISO BMFF box path to extract a codec configuration atom
    /// (`avcC`, `hvcC`, `vpcC`, `av1C`) and the VisualSampleEntry dimensions.
    fn extract_mp4_codec_atom(
        mp4: &[u8],
        sample_entry: [u8; 4],
        atom: [u8; 4],
    ) -> (Vec<u8>, u32, u32) {
        fn find_child<'a>(mut data: &'a [u8], target: [u8; 4]) -> Option<&'a [u8]> {
            while data.len() >= 8 {
                let raw_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
                let kind = [data[4], data[5], data[6], data[7]];
                let (header_len, box_size) = if raw_size == 0 {
                    (8, data.len())
                } else if raw_size == 1 {
                    if data.len() < 16 {
                        return None;
                    }
                    let ext = u64::from_be_bytes([
                        data[8], data[9], data[10], data[11], data[12], data[13], data[14],
                        data[15],
                    ]);
                    (16, usize::try_from(ext).ok()?)
                } else {
                    (8, raw_size)
                };
                if box_size < header_len || box_size > data.len() {
                    return None;
                }
                if kind == target {
                    return Some(&data[header_len..box_size]);
                }
                data = &data[box_size..];
            }
            None
        }

        let moov = find_child(mp4, *b"moov").expect("moov box");
        let trak = find_child(moov, *b"trak").expect("trak box");
        let mdia = find_child(trak, *b"mdia").expect("mdia box");
        let minf = find_child(mdia, *b"minf").expect("minf box");
        let stbl = find_child(minf, *b"stbl").expect("stbl box");
        let stsd = find_child(stbl, *b"stsd").expect("stsd box");
        // stsd FullBox header (4 bytes) + entry_count (4 bytes).
        let entries = stsd.get(8..).expect("stsd entries");
        let entry = find_child(entries, sample_entry).expect("visual sample entry");
        // VisualSampleEntry: reserved(6) + data_reference_index(2) +
        // pre_defined/reserved(16) + width(2) + height(2) => bytes 24..28.
        let width = u32::from(u16::from_be_bytes([entry[24], entry[25]]));
        let height = u32::from(u16::from_be_bytes([entry[26], entry[27]]));
        // VisualSampleEntry fixed fields are 78 bytes before child boxes.
        let child_boxes = entry.get(78..).expect("sample entry child boxes");
        let payload = find_child(child_boxes, atom).expect("codec config atom");
        (payload.to_vec(), width, height)
    }

    /// Pulls the `avcC` record and the sample-entry dimensions out of
    /// the `mp4parse` context `Mp4Demuxer` keeps for its consumers.
    fn avc_config(demuxer: &Mp4Demuxer) -> (Vec<u8>, u32, u32) {
        let context = demuxer.context().expect("demuxer parsed the fixture");
        let track = context
            .tracks
            .iter()
            .find(|track| track.track_type == mp4parse::TrackType::Video)
            .expect("fixture has a video track");
        let entry = track
            .stsd
            .as_ref()
            .and_then(|stsd| stsd.descriptions.iter().next())
            .expect("video track has a sample entry");
        let mp4parse::SampleEntry::Video(video) = entry else {
            panic!("video track's sample entry is not a video entry");
        };
        let mp4parse::VideoCodecSpecific::AVCConfig(avcc) = &video.codec_specific else {
            panic!("video track's sample entry has no avcC record");
        };
        let avcc_bytes: &[u8] = avcc.as_ref();
        (
            avcc_bytes.to_vec(),
            u32::from(video.width),
            u32::from(video.height),
        )
    }

    /// Decodes every video sample of `bytes` through `H264Decoder`,
    /// returning the frames, the presentation timestamps that were fed
    /// to the decoder and the container dimensions.
    fn decode_all(bytes: &[u8]) -> (Vec<DecodedFrame>, Vec<i64>, u32, u32) {
        let demuxer = Mp4Demuxer::from_bytes(bytes).expect("fixture demuxes");
        let tracks = demuxer.tracks().expect("demuxer lists tracks");
        let video_index = tracks
            .iter()
            .position(|track| track.kind == TrackKind::Video)
            .expect("fixture has a video track");
        let timescale = tracks[video_index].timescale;
        assert!(timescale > 0, "video track needs a timescale");
        let (avcc, width, height) = avc_config(&demuxer);
        assert!(!avcc.is_empty(), "avcC record must not be empty");
        let mut decoder = H264Decoder::new(&avcc, width, height).expect("VideoToolbox decoder");
        let mut frames = Vec::new();
        let mut sample_pts_us = Vec::new();
        let mut index = 0;
        while let Some(sample) = demuxer
            .sample_at(video_index, index)
            .expect("sample access")
        {
            // `cts` is the presentation timestamp in media timescale
            // units; the player feeds it to the decoder in microseconds.
            let pts_us = sample.info.cts * 1_000_000 / timescale as i64;
            sample_pts_us.push(pts_us);
            if let Some(frame) = decoder.decode(sample.data, pts_us).expect("sample decodes") {
                frames.push(frame);
            }
            index += 1;
        }
        assert!(index > 0, "fixture has video samples");
        frames.extend(decoder.flush().expect("flush succeeds"));
        (frames, sample_pts_us, width, height)
    }

    fn assert_packed_bgra(frame: &DecodedFrame, width: u32, height: u32) {
        assert_eq!(frame.width, width, "decoded frame width");
        assert_eq!(frame.height, height, "decoded frame height");
        assert_eq!(
            frame.data.len(),
            width as usize * height as usize * 4,
            "BGRA frame must be tightly packed"
        );
    }

    #[test]
    fn creates_format_descriptions_for_all_four_codecs() {
        let (avcc, w, h) = extract_mp4_codec_atom(H264_MP4, *b"avc1", *b"avcC");
        assert_eq!((w, h), (320, 240));
        let h264_cfg = VideoCodecConfig::H264 {
            avcc,
            width: w,
            height: h,
        };
        imp::create_format_description(&h264_cfg).expect("H.264 format description");

        let (hvcc, w, h) = extract_mp4_codec_atom(H265_MP4, *b"hvc1", *b"hvcC");
        assert_eq!((w, h), (320, 240));
        let hevc_cfg = VideoCodecConfig::Hevc {
            hvcc,
            width: w,
            height: h,
        };
        imp::create_format_description(&hevc_cfg).expect("HEVC format description");

        let (vpcc, w, h) = extract_mp4_codec_atom(VP9_MP4, *b"vp09", *b"vpcC");
        assert_eq!((w, h), (320, 240));
        let vp9_cfg = VideoCodecConfig::Vp9 {
            vpcc,
            width: w,
            height: h,
        };
        imp::create_format_description(&vp9_cfg).expect("VP9 format description");

        let (av1c, w, h) = extract_mp4_codec_atom(AV1_MP4, *b"av01", *b"av1C");
        assert_eq!((w, h), (320, 240));
        let av1_cfg = VideoCodecConfig::Av1 {
            av1c,
            width: w,
            height: h,
        };
        imp::create_format_description(&av1_cfg).expect("AV1 format description");
    }

    #[test]
    fn probes_hardware_codec_support_cleanly() {
        // Probing each codec must register supplemental decoders as needed and
        // return a deterministic boolean without panicking (hardware support
        // itself varies by Mac generation and virtualized CI runners).
        let _h264 = is_hardware_codec_supported(CODEC_TYPE_H264);
        let _hevc = is_hardware_codec_supported(CODEC_TYPE_HEVC);
        let _vp9 = is_hardware_codec_supported(CODEC_TYPE_VP9);
        let _av1 = is_hardware_codec_supported(CODEC_TYPE_AV1);
        assert!(!is_hardware_codec_supported(0));
    }

    #[test]
    fn hardware_video_decoder_decodes_h264_fixture() {
        let demuxer = Mp4Demuxer::from_bytes(H264_MP4).expect("fixture demuxes");
        let tracks = demuxer.tracks().expect("demuxer lists tracks");
        let video_index = tracks
            .iter()
            .position(|track| track.kind == TrackKind::Video)
            .expect("fixture has a video track");
        let timescale = tracks[video_index].timescale;
        let (avcc, width, height) = avc_config(&demuxer);
        let config = VideoCodecConfig::H264 {
            avcc,
            width,
            height,
        };
        let mut decoder = HardwareVideoDecoder::new(&config).expect("H.264 HardwareVideoDecoder");
        assert_eq!(decoder.codec_type(), CODEC_TYPE_H264);
        assert!(
            decoder
                .decode(&[], 0, true)
                .expect("empty sample is ok")
                .is_empty()
        );
        let mut frames = Vec::new();
        let mut index = 0;
        while let Some(sample) = demuxer
            .sample_at(video_index, index)
            .expect("sample access")
        {
            let pts_us = sample.info.cts * 1_000_000 / timescale as i64;
            let decoded = decoder
                .decode(sample.data, pts_us, sample.info.is_sync)
                .expect("sample decodes");
            frames.extend(decoded);
            index += 1;
        }
        frames.extend(decoder.flush().expect("flush succeeds"));
        assert!(!frames.is_empty(), "must decode at least one H.264 frame");
        for frame in &frames {
            assert_packed_bgra(frame, width, height);
        }
    }

    #[test]
    fn hardware_video_decoder_opens_hevc_and_probes_vp9_av1_sessions() {
        let (hvcc, w, h) = extract_mp4_codec_atom(H265_MP4, *b"hvc1", *b"hvcC");
        let mut hevc = HardwareVideoDecoder::new(&VideoCodecConfig::Hevc {
            hvcc,
            width: w,
            height: h,
        })
        .expect("HEVC HardwareVideoDecoder");
        assert_eq!(hevc.codec_type(), CODEC_TYPE_HEVC);
        assert!(hevc.flush().expect("fresh HEVC flush").is_empty());

        let (vpcc, w, h) = extract_mp4_codec_atom(VP9_MP4, *b"vp09", *b"vpcC");
        let vp9_res = HardwareVideoDecoder::new(&VideoCodecConfig::Vp9 {
            vpcc,
            width: w,
            height: h,
        });
        if is_hardware_codec_supported(CODEC_TYPE_VP9) {
            let mut vp9 = vp9_res.expect("VP9 session when HW decode supported");
            assert_eq!(vp9.codec_type(), CODEC_TYPE_VP9);
            assert!(vp9.flush().expect("fresh VP9 flush").is_empty());
        }

        let (av1c, w, h) = extract_mp4_codec_atom(AV1_MP4, *b"av01", *b"av1C");
        let av1_res = HardwareVideoDecoder::new(&VideoCodecConfig::Av1 {
            av1c,
            width: w,
            height: h,
        });
        if is_hardware_codec_supported(CODEC_TYPE_AV1) {
            let mut av1 = av1_res.expect("AV1 session when HW decode supported");
            assert_eq!(av1.codec_type(), CODEC_TYPE_AV1);
            assert!(av1.flush().expect("fresh AV1 flush").is_empty());
        }
    }

    #[test]
    fn decodes_h264_high_profile_fixture() {
        let (frames, sample_pts_us, width, height) = decode_all(H264_MP4);
        assert_eq!((width, height), (320, 240));
        assert!(
            !frames.is_empty(),
            "the fixture must decode at least one frame"
        );
        assert!(frames.len() <= sample_pts_us.len());
        for frame in &frames {
            assert_packed_bgra(frame, width, height);
        }
        // Check the colour channels (ignoring the alpha byte, which is
        // opaque even for a black frame): the first frame must have
        // real pixels, not zeroed memory.
        assert!(
            frames[0]
                .data
                .chunks_exact(4)
                .any(|pixel| pixel[0] != 0 || pixel[1] != 0 || pixel[2] != 0),
            "the first decoded frame is all zero"
        );
        // No B-frames in this fixture: frames come out in presentation
        // order with the timestamps fed to the decoder.
        let decoded_pts: Vec<i64> = frames.iter().map(|frame| frame.pts_us).collect();
        assert!(
            decoded_pts.windows(2).all(|pair| pair[0] < pair[1]),
            "timestamps must increase: {decoded_pts:?}"
        );
        assert!(
            decoded_pts.iter().all(|pts| sample_pts_us.contains(pts)),
            "decoded timestamps {decoded_pts:?} must come from the samples"
        );
        assert!(
            decoded_pts.contains(&0),
            "the first sample's timestamp (0) must be decoded: {decoded_pts:?}"
        );
    }

    #[test]
    fn decodes_high_profile_with_b_frames_preserving_pts() {
        let (frames, sample_pts_us, width, height) = decode_all(TEST_1S_MP4);
        assert_eq!((width, height), (320, 240));
        assert!(
            !frames.is_empty(),
            "the fixture must decode at least one frame"
        );
        for frame in &frames {
            assert_packed_bgra(frame, width, height);
            assert!(
                sample_pts_us.contains(&frame.pts_us),
                "frame pts_us {} is not one of the sample timestamps",
                frame.pts_us
            );
        }
        // The fixture's `ctts` really does reorder presentation times;
        // this guards against a future fixture change silently removing
        // the property under test.
        assert!(
            sample_pts_us.windows(2).any(|pair| pair[0] > pair[1]),
            "fixture should present samples out of decode order"
        );
    }

    #[test]
    fn decodes_constrained_baseline_fixture() {
        let (frames, sample_pts_us, width, height) = decode_all(MOVIE_5_MP4);
        assert_eq!((width, height), (320, 240));
        assert!(
            !frames.is_empty(),
            "the fixture must decode at least one frame"
        );
        for frame in &frames {
            assert_packed_bgra(frame, width, height);
            assert!(
                sample_pts_us.contains(&frame.pts_us),
                "frame pts_us {} is not one of the sample timestamps",
                frame.pts_us
            );
        }
    }

    #[test]
    fn empty_sample_is_not_an_error() {
        let demuxer = Mp4Demuxer::from_bytes(H264_MP4).expect("fixture demuxes");
        let (avcc, width, height) = avc_config(&demuxer);
        let mut decoder = H264Decoder::new(&avcc, width, height).expect("VideoToolbox decoder");
        assert!(
            decoder
                .decode(&[], 1234)
                .expect("empty sample is ok")
                .is_none()
        );
        assert!(
            decoder
                .flush()
                .expect("flush on a fresh decoder")
                .is_empty()
        );
    }

    #[test]
    fn rejects_malformed_avc_configuration() {
        // Empty record, truncated SPS length, bad configurationVersion
        // and the reserved `lengthSizeMinusOne == 2` value.
        assert!(H264Decoder::new(&[], 320, 240).is_err());
        assert!(H264Decoder::new(&[1, 0x64, 0x00, 0x0b, 0xff, 0xe1, 0x00], 320, 240).is_err());
        assert!(
            H264Decoder::new(
                &[2, 0x64, 0x00, 0x0b, 0xff, 0xe1, 0x00, 0x01, 0x67],
                320,
                240
            )
            .is_err()
        );
        assert!(
            H264Decoder::new(
                &[1, 0x64, 0x00, 0x0b, 0xfe, 0xe1, 0x00, 0x01, 0x67],
                320,
                240
            )
            .is_err()
        );
    }
}
