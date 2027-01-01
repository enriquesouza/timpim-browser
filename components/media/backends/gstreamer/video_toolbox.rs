/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): H.264 decoding through Apple's VideoToolbox on macOS
//! (part of the plan to retire GStreamer).
//!
//! [`H264Decoder`] turns AVCC samples (the length-prefixed NAL units an
//! MP4 `avc1` track stores) into packed top-down BGRA frames using
//! `VTDecompressionSession` directly. It is the decoder the Rust
//! progressive-MP4 player pairs with `servo-media-demux`; the existing
//! GStreamer player is untouched and stays the fallback.
//!
//! Design notes:
//!
//! * Decoding is synchronous per sample. `VTDecompressionSessionDecodeFrame`
//!   is called with no decode flags, so VideoToolbox runs the output
//!   callback (possibly on its own thread) before the call returns. The
//!   callback only appends to an `Arc<Mutex<..>>` sink; `decode()` drains
//!   that sink and returns the frame produced for the sample that was
//!   just submitted. It returns `Ok(None)` when the decoder produced no
//!   frame for that sample (for instance while it is still accumulating
//!   data) and never invents a frame.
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
//! * Every CoreFoundation object is released on every path: error paths
//!   in `new` release what was already created, and `Drop` releases the
//!   format description and the session after waiting for outstanding
//!   callbacks and invalidating the session, so no callback can run
//!   after the callback context is freed.
//! * The sample bytes are copied into the `CMBlockBuffer` (through
//!   `CMBlockBufferReplaceDataBytes`): the session may keep references
//!   to compressed data past the decode call, so a zero-copy buffer
//!   over the caller's slice would not be sound.
//!
//! On non-macOS platforms the same API exists and every entry point
//! returns `Err("VideoToolbox is only available on macOS")`, so callers
//! can keep the file in the tree and fall back to GStreamer.
//!
//! v1 limits (matching the player's H.264 progressive slice): only the
//! `avc1`/AVCC form is accepted (no Annex-B), there is no property
//! tuning, and a stream whose SPS/PPS changes needs a new `H264Decoder`.

/// One decoded video frame.
///
/// `data` is packed BGRA (`[B, G, R, A]` per pixel), rows top-down,
/// exactly `width * height * 4` bytes long.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The `pts_us` that was passed to [`H264Decoder::decode`] for the
    /// sample this frame belongs to.
    pub pts_us: i64,
}

#[cfg(not(target_os = "macos"))]
const UNSUPPORTED: &str = "VideoToolbox is only available on macOS";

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
        // CoreFoundation.
        pub fn CFRelease(cf: *const c_void);

        // CoreMedia `CMFormatDescription`.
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
    use std::sync::{Arc, Mutex, MutexGuard};

    use log::debug;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::{NSNumber, NSString};

    use super::DecodedFrame;
    use super::sys;

    /// `kVTDecodeInfo_FrameDropped`.
    const INFO_FLAG_FRAME_DROPPED: u32 = 1 << 1;
    /// Bytes per pixel in a packed BGRA buffer.
    const BYTES_PER_PIXEL: usize = 4;
    /// NAL length prefix size the format description is created with;
    /// samples whose avcC record declares another size are rewritten to
    /// this one.
    const NAL_LENGTH_FIELD_SIZE: usize = 4;

    /// `kCVPixelBufferPixelFormatTypeKey` (CoreVideo) string contents.
    const PIXEL_FORMAT_TYPE_KEY: &str = "PixelFormatType";
    /// `kCVPixelBufferIOSurfacePropertiesKey` (CoreVideo) string contents.
    const IOSURFACE_PROPERTIES_KEY: &str = "IOSurfaceProperties";

    /// Parsed `AVCDecoderConfigurationRecord` (`avcC` box).
    struct AvcConfig {
        /// SPS NAL units followed by PPS NAL units, as stored in the
        /// record (each including its NAL header byte).
        parameter_sets: Vec<Vec<u8>>,
        /// Size in bytes of the NAL length prefix in samples (1, 2 or 4).
        length_size: usize,
    }

    fn read_u16_be(avcc: &[u8], cursor: &mut usize, what: &str) -> Result<usize, String> {
        let bytes = avcc
            .get(*cursor..)
            .and_then(|rest| rest.get(..2))
            .ok_or_else(|| format!("avcC record is truncated before the {what} length"))?;
        *cursor += 2;
        Ok(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
    }

    fn read_parameter_set(avcc: &[u8], cursor: &mut usize, what: &str) -> Result<Vec<u8>, String> {
        let len = read_u16_be(avcc, cursor, what)?;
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
    fn parse_avc_config(avcc: &[u8]) -> Result<AvcConfig, String> {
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
    /// state; the `Arc<DecodeSink>` lives in `VtDecoder` and stays valid
    /// until after the session has been invalidated and released.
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
        // until after the session is invalidated and released in
        // `VtDecoder::drop`.
        let Some(sink) = (unsafe { (refcon as *const DecodeSink).as_ref() }) else {
            return;
        };
        if status != sys::NO_ERR {
            sink.record_error(format!("VideoToolbox frame decode failed (status {status})"));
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
        let width_u32 =
            u32::try_from(width).map_err(|_| "decoded frame width overflows u32".to_owned())?;
        let height_u32 =
            u32::try_from(height).map_err(|_| "decoded frame height overflows u32".to_owned())?;
        // CVPixelBuffer rows are top-down (row 0 is the top of the
        // image) and may be padded to `bytesPerRow`; copy row by row
        // into a tightly packed buffer. `0 <= row < height` and
        // `row * bytes_per_row + row_bytes <= height * bytes_per_row`,
        // so every source range stays inside the locked buffer.
        let mut data = Vec::with_capacity(total_bytes);
        for row in 0..height_u32 as usize {
            let src = unsafe { (base as *const u8).add(row * bytes_per_row) };
            let slice = unsafe { std::slice::from_raw_parts(src, row_bytes) };
            data.extend_from_slice(slice);
        }
        Ok(Some(DecodedFrame {
            data,
            width: width_u32,
            height: height_u32,
            pts_us,
        }))
    }

    /// Builds the `destinationImageBufferAttributes` dictionary for
    /// `VTDecompressionSessionCreate`: asks for packed 32BGRA frames
    /// (`kCVPixelBufferPixelFormatTypeKey`) backed by IOSurfaces
    /// (`kCVPixelBufferIOSurfacePropertiesKey`), which is what enables
    /// the hardware decoder path.
    fn destination_image_buffer_attributes() -> Result<Retained<AnyObject>, String> {
        let cls = AnyClass::get(c"NSMutableDictionary")
            .ok_or_else(|| "NSMutableDictionary class is not available".to_owned())?;
        // SAFETY: `+new` on NSMutableDictionary returns an empty mutable
        // dictionary, and every object passed to `setObject:forKey:`
        // below is a live string/number/dictionary object.
        unsafe {
            let attributes: Retained<AnyObject> = msg_send![cls, new];
            let format_key = NSString::from_str(PIXEL_FORMAT_TYPE_KEY);
            let iosurface_key = NSString::from_str(IOSURFACE_PROPERTIES_KEY);
            let format_number = NSNumber::new_u32(sys::PIXEL_FORMAT_32BGRA);
            let iosurface_properties: Retained<AnyObject> = msg_send![cls, new];
            let _: () =
                msg_send![&*attributes, setObject: &*format_number, forKey: &*format_key];
            let _: () = msg_send![
                &*attributes,
                setObject: &*iosurface_properties,
                forKey: &*iosurface_key
            ];
            Ok(attributes)
        }
    }

    /// Builds a one-sample `CMSampleBufferRef` around `data` (already in
    /// 4-byte NAL length-prefixed AVCC form) with presentation time
    /// `pts_us`. The caller owns the returned sample buffer and must
    /// `CFRelease` it.
    ///
    /// # Safety
    /// `format` must be a valid `CMFormatDescriptionRef` created from
    /// the matching avcC record and kept alive for the call.
    unsafe fn create_sample_buffer(
        format: *const c_void,
        data: &[u8],
        pts_us: i64,
    ) -> Result<*mut c_void, String> {
        // Callers filter out empty samples: `blockLength` must not be 0.
        let mut block_buffer: *mut c_void = ptr::null_mut();
        // SAFETY: a NULL memory block with a non-zero length and the
        // default block allocator asks CoreMedia to allocate `data.len()`
        // bytes now; `block_buffer` receives a +1 CF object on success.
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
                &mut block_buffer,
            )
        };
        if status != sys::NO_ERR || block_buffer.is_null() {
            if !block_buffer.is_null() {
                unsafe { sys::CFRelease(block_buffer) };
            }
            return Err(format!(
                "CMBlockBufferCreateWithMemoryBlock failed (status {status})"
            ));
        }
        // SAFETY: `block_buffer` backs at least `data.len()` bytes of
        // replaceable memory and `data` is a valid source for that size.
        let status = unsafe {
            sys::CMBlockBufferReplaceDataBytes(
                data.as_ptr() as *const c_void,
                block_buffer,
                0,
                data.len(),
            )
        };
        if status != sys::NO_ERR {
            unsafe { sys::CFRelease(block_buffer) };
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
        let mut sample_buffer: *mut c_void = ptr::null_mut();
        // SAFETY: `block_buffer` is a valid data buffer, `format` is a
        // live video format description, the timing/size arrays hold one
        // entry each matching one sample, and `sample_buffer` receives a
        // +1 CF object on success (retaining the block buffer).
        let status = unsafe {
            sys::CMSampleBufferCreateReady(
                ptr::null(),
                block_buffer,
                format,
                1,
                1,
                &timing,
                1,
                &size,
                &mut sample_buffer,
            )
        };
        // The sample buffer retained the block buffer (on success).
        unsafe { sys::CFRelease(block_buffer) };
        if status != sys::NO_ERR || sample_buffer.is_null() {
            if !sample_buffer.is_null() {
                unsafe { sys::CFRelease(sample_buffer) };
            }
            return Err(format!(
                "CMSampleBufferCreateReady failed (status {status})"
            ));
        }
        Ok(sample_buffer)
    }

    /// A `VTDecompressionSession` for one H.264 stream.
    pub(super) struct VtDecoder {
        /// `VTDecompressionSessionRef` (+1 CF object, released in `Drop`).
        session: *mut c_void,
        /// `CMFormatDescriptionRef` (+1 CF object, released in `Drop`).
        format: *const c_void,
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
            let mut format: *mut c_void = ptr::null_mut();
            let parameter_set_pointers: Vec<*const u8> =
                config.parameter_sets.iter().map(Vec::as_ptr).collect();
            let parameter_set_sizes: Vec<usize> =
                config.parameter_sets.iter().map(Vec::len).collect();
            // SAFETY: every pointer in `parameter_set_pointers` points
            // into a live `Vec<u8>` inside `config`, the sizes array has
            // one entry per pointer, and `format` receives a +1 CF
            // object on success.
            let status = unsafe {
                sys::CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    ptr::null(),
                    parameter_set_pointers.len(),
                    parameter_set_pointers.as_ptr(),
                    parameter_set_sizes.as_ptr(),
                    NAL_LENGTH_FIELD_SIZE as i32,
                    &mut format,
                )
            };
            if status != sys::NO_ERR || format.is_null() {
                if !format.is_null() {
                    unsafe { sys::CFRelease(format) };
                }
                return Err(format!(
                    "CMVideoFormatDescriptionCreateFromH264ParameterSets failed (status {status})"
                ));
            }
            let attributes = match destination_image_buffer_attributes() {
                Ok(attributes) => attributes,
                Err(error) => {
                    // SAFETY: `format` is a +1 CF object.
                    unsafe { sys::CFRelease(format) };
                    return Err(error);
                },
            };
            let sink: Arc<DecodeSink> = Arc::new(DecodeSink::default());
            let callback_record = sys::VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(decompression_output_callback),
                decompression_output_ref_con: Arc::as_ptr(&sink) as *mut c_void,
            };
            let mut session: *mut c_void = ptr::null_mut();
            // SAFETY: `format` is a valid format description, `attributes`
            // is an NSMutableDictionary (toll-free bridged to
            // CFDictionary) alive across the call, `callback_record`
            // names a function and refcon that stay valid for the whole
            // session lifetime, and `session` receives a +1 CF object on
            // success.
            let status = unsafe {
                sys::VTDecompressionSessionCreate(
                    ptr::null(),
                    format,
                    ptr::null(),
                    &*attributes as *const AnyObject as *const c_void,
                    &callback_record,
                    &mut session,
                )
            };
            drop(attributes);
            if status != sys::NO_ERR || session.is_null() {
                if !session.is_null() {
                    unsafe { sys::CFRelease(session) };
                }
                unsafe { sys::CFRelease(format) };
                return Err(format!(
                    "VTDecompressionSessionCreate failed (status {status})"
                ));
            }
            Ok(Self {
                session,
                format: format as *const c_void,
                sink,
                length_size: config.length_size,
                pending: VecDeque::new(),
                container_width: width,
                container_height: height,
            })
        }

        pub fn decode(&mut self, sample: &[u8], pts_us: i64) -> Result<Option<DecodedFrame>, String> {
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
            let sample_buffer = unsafe { create_sample_buffer(self.format, data, pts_us) }?;
            let mut info_flags: u32 = 0;
            // SAFETY: `self.session` is a live session, `sample_buffer`
            // is a valid one-sample CMSampleBufferRef, `decode_flags` is
            // 0 (synchronous callback, no temporal processing) and the
            // refcon is just `pts_us` round-tripped through a pointer.
            let status = unsafe {
                sys::VTDecompressionSessionDecodeFrame(
                    self.session,
                    sample_buffer,
                    0,
                    pts_us as usize as *mut c_void,
                    &mut info_flags,
                )
            };
            // SAFETY: `sample_buffer` is our +1 CF object; VideoToolbox
            // retains anything it keeps past the call.
            unsafe { sys::CFRelease(sample_buffer) };
            if status != sys::NO_ERR {
                // The header documents that no callback runs when
                // `DecodeFrame` itself fails.
                return Err(format!(
                    "VTDecompressionSessionDecodeFrame failed (status {status})"
                ));
            }
            // With decode flags clear the output callback already ran.
            // Waiting is a cheap safety net that also guarantees nothing
            // is still executing on a VideoToolbox thread while the sink
            // is drained.
            let _ = unsafe { sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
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
                unsafe { sys::VTDecompressionSessionFinishDelayedFrames(self.session) };
            let wait_status =
                unsafe { sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
            if finish_status != sys::NO_ERR {
                return Err(format!(
                    "VTDecompressionSessionFinishDelayedFrames failed (status {finish_status})"
                ));
            }
            if wait_status != sys::NO_ERR {
                return Err(format!(
                    "VTDecompressionSessionWaitForAsynchronousFrames failed (status {wait_status})"
                ));
            }
            self.collect_sink()?;
            Ok(self.pending.drain(..).collect())
        }

        /// Moves whatever the callback produced into `self.pending`;
        /// surfaces the first callback error.
        fn collect_sink(&mut self) -> Result<(), String> {
            let (frames, error) = {
                let mut state = self.sink.lock();
                (std::mem::take(&mut state.frames), state.error.take())
            };
            self.pending.extend(frames);
            match error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    impl Drop for VtDecoder {
        fn drop(&mut self) {
            // Wait for any outstanding callback, invalidate the session
            // so no more callbacks can run, then release the session and
            // the format description. `self.sink` (field) is still alive
            // while this runs and is released afterwards by the
            // compiler-generated field drop, so the callback refcon is
            // never dangling.
            unsafe {
                let _ = sys::VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                sys::VTDecompressionSessionInvalidate(self.session);
                sys::CFRelease(self.session);
                sys::CFRelease(self.format);
            }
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use servo_media_demux::{Mp4Demuxer, TrackKind};

    use super::{DecodedFrame, H264Decoder};

    /// 9.8 KB progressive MP4: one H.264 High (`avc1`) track at 320x240,
    /// 10 frames at 10 fps, avcC with 4-byte NAL length prefixes, no
    /// composition offsets (no B-frames), 10.24 kHz timescale.
    const H264_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/webcodecs/h264.mp4");
    /// 13.9 KB progressive MP4: H.264 High at 320x240 plus AAC, 31
    /// frames with `ctts` composition offsets (B-frames), 10 kHz
    /// timescale.
    const TEST_1S_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/media/test-1s.mp4");
    /// 31 KB progressive MP4: H.264 Constrained Baseline at 320x240 plus
    /// AAC, 120 frames at 24 fps.
    const MOVIE_5_MP4: &[u8] = include_bytes!("../../../../tests/wpt/tests/media/movie_5.mp4");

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
        while let Some(sample) = demuxer.sample_at(video_index, index).expect("sample access") {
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
            decoded_pts
                .iter()
                .all(|pts| sample_pts_us.contains(pts)),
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
        assert!(decoder.decode(&[], 1234).expect("empty sample is ok").is_none());
        assert!(decoder.flush().expect("flush on a fresh decoder").is_empty());
    }

    #[test]
    fn rejects_malformed_avc_configuration() {
        // Empty record, truncated SPS length, bad configurationVersion
        // and the reserved `lengthSizeMinusOne == 2` value.
        assert!(H264Decoder::new(&[], 320, 240).is_err());
        assert!(
            H264Decoder::new(&[1, 0x64, 0x00, 0x0b, 0xff, 0xe1, 0x00], 320, 240).is_err()
        );
        assert!(
            H264Decoder::new(&[2, 0x64, 0x00, 0x0b, 0xff, 0xe1, 0x00, 0x01, 0x67], 320, 240)
                .is_err()
        );
        assert!(
            H264Decoder::new(&[1, 0x64, 0x00, 0x0b, 0xfe, 0xe1, 0x00, 0x01, 0x67], 320, 240)
                .is_err()
        );
    }
}
