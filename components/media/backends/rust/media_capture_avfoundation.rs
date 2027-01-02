/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native macOS camera and microphone capture through Apple's `AVFoundation`
//! with **zero** GStreamer or GLib dependencies.
//!
//! Captured video frames (packed top-down 32-bit BGRA) feed a bounded
//! [`VideoFrameRing`] and captured interleaved LPCM audio feeds a bounded
//! [`AudioRingBuffer`] on a [`RustMediaStream`]. The `AVCaptureSession` is
//! owned as the stream's RAII keepalive and calls `stopRunning` automatically
//! when the stream is dropped.
//!
//! AVFoundation, CoreMedia, CoreVideo, and CoreFoundation are driven through
//! the `objc2` runtime directly plus stable C FFI declarations so no extra
//! generated binding crates are required.
//!
//! When camera/microphone authorization has not been granted yet (`status !=
//! AVAuthorizationStatusAuthorized`), capture returns `None` without blocking
//! the synchronous `Backend` call on an asynchronous TCC prompt.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use log::warn;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSDictionary, NSNumber, NSString};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::registry::MediaStreamId;

use crate::lock_or_recover;
use crate::streams::{AudioRingBuffer, CapturedVideoFrame, RustMediaStream, VideoFrameRing};

// `AVMediaType` values (`AVMediaTypeVideo` / `AVMediaTypeAudio` are
// `NSString` constants with these exact contents).
const MEDIA_TYPE_VIDEO: &str = "vide";
const MEDIA_TYPE_AUDIO: &str = "soun";

// `AVAuthorizationStatusAuthorized`.
const AUTHORIZATION_STATUS_AUTHORIZED: isize = 3;

// FourCC `kCVPixelFormatType_32BGRA`.
const PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
// `kCVPixelBufferPixelFormatTypeKey` is a `CFString` with this content.
const PIXEL_FORMAT_TYPE_KEY: &str = "PixelFormatType";

// `AudioStreamBasicDescription` format ID and flags (CoreAudio types).
const AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
const AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
const AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

// `AVAudioSettings.h` keys for configuring interleaved F32 LPCM output.
const AV_FORMAT_ID_KEY: &str = "AVFormatIDKey";
const AV_LINEAR_PCM_BIT_DEPTH_KEY: &str = "AVLinearPCMBitDepthKey";
const AV_LINEAR_PCM_IS_FLOAT_KEY: &str = "AVLinearPCMIsFloatKey";
const AV_LINEAR_PCM_IS_BIG_ENDIAN_KEY: &str = "AVLinearPCMIsBigEndianKey";
const AV_LINEAR_PCM_IS_NON_INTERLEAVED_KEY: &str = "AVLinearPCMIsNonInterleaved";

// Hard cap on queried `AudioBufferList` byte size.
const MAX_AUDIO_BUFFER_LIST_BYTES: usize = 64 * 1024;

// Bind the frameworks so runtime class lookups and the C functions below
// resolve without generated binding crates.
#[link(name = "AVFoundation", kind = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
#[link(name = "CoreMedia", kind = "framework")]
#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {}

/// `CMTime` (`CoreMedia/CMTime.h`).
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code, reason = "C ABI layout; not every field is read")]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    // `kCMTimeFlags_Valid`.
    fn is_valid(self) -> bool {
        self.flags & 1 != 0
    }

    fn to_nanos(self) -> Option<u64> {
        if !self.is_valid() || self.timescale <= 0 || self.value < 0 {
            return None;
        }
        let nanos = i128::from(self.value) * 1_000_000_000i128 / i128::from(self.timescale);
        u64::try_from(nanos).ok()
    }
}

/// `AudioBuffer` / `AudioBufferList` (`CoreAudio/CoreAudioTypes.h`),
/// truncated to the first buffer, which is all an interleaved stream has.
#[repr(C)]
#[allow(dead_code, reason = "C ABI layout; not every field is read")]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    number_buffers: u32,
    buffers: [AudioBuffer; 1],
}

/// `AudioStreamBasicDescription` (`CoreAudio/CoreAudioTypes.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code, reason = "C ABI layout; not every field is read")]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

unsafe extern "C" {
    // CoreMedia `CMSampleBuffer` accessors. The sample buffer is an opaque
    // `CFType`; it is only valid for the duration of the delegate callback,
    // so every buffer is copied out before returning.
    fn CMSampleBufferGetPresentationTimeStamp(sample: *const c_void) -> CMTime;
    fn CMSampleBufferGetImageBuffer(sample: *const c_void) -> *mut c_void;
    fn CMSampleBufferGetFormatDescription(sample: *const c_void) -> *const c_void;
    fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample: *const c_void,
        buffer_list_size_needed_out: *mut usize,
        buffer_list_out: *mut AudioBufferList,
        buffer_list_size: usize,
        block_buffer_structure_allocator: *const c_void,
        block_buffer_block_allocator: *const c_void,
        flags: u32,
        block_buffer_out: *mut *mut c_void,
    ) -> i32;
    fn CMAudioFormatDescriptionGetStreamBasicDescription(
        description: *const c_void,
    ) -> *const AudioStreamBasicDescription;

    // CoreVideo `CVPixelBuffer` accessors.
    fn CVPixelBufferLockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: *mut c_void) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetWidth(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetPixelFormatType(pixel_buffer: *mut c_void) -> u32;

    // CoreFoundation, for the retained block buffer above.
    fn CFRelease(cf: *const c_void);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureKind {
    Audio,
    Video,
}

/// Interleaved CoreAudio LPCM sample layouts converted to normalized `f32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoreAudioPcmFormat {
    F32Le,
    F32Be,
    F64Le,
    F64Be,
    S16Le,
    S16Be,
    S32Le,
    S32Be,
}

/// Decoded CoreAudio LPCM sample layout (interleaved or planar).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoreAudioPcmLayout {
    format: CoreAudioPcmFormat,
    non_interleaved: bool,
}

/// Classify a CoreAudio LPCM description; returns `None` for non-LPCM or
/// unsupported sample formats.
fn core_audio_pcm_format(asbd: &AudioStreamBasicDescription) -> Option<CoreAudioPcmLayout> {
    if asbd.format_id != AUDIO_FORMAT_LINEAR_PCM {
        return None;
    }
    if asbd.sample_rate <= 0.0 || !asbd.sample_rate.is_finite() || asbd.channels_per_frame == 0 {
        return None;
    }
    let non_interleaved = asbd.format_flags & AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED != 0;
    let big_endian = asbd.format_flags & AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN != 0;
    let format = if asbd.format_flags & AUDIO_FORMAT_FLAG_IS_FLOAT != 0 {
        match (asbd.bits_per_channel, big_endian) {
            (32, false) => CoreAudioPcmFormat::F32Le,
            (32, true) => CoreAudioPcmFormat::F32Be,
            (64, false) => CoreAudioPcmFormat::F64Le,
            (64, true) => CoreAudioPcmFormat::F64Be,
            _ => return None,
        }
    } else if asbd.format_flags & AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER != 0 {
        match (asbd.bits_per_channel, big_endian) {
            (16, false) => CoreAudioPcmFormat::S16Le,
            (16, true) => CoreAudioPcmFormat::S16Be,
            (32, false) => CoreAudioPcmFormat::S32Le,
            (32, true) => CoreAudioPcmFormat::S32Be,
            _ => return None,
        }
    } else {
        return None;
    };
    Some(CoreAudioPcmLayout {
        format,
        non_interleaved,
    })
}

/// Interleave per-channel `f32` planes into packed interleaved PCM samples.
#[cfg(test)]
fn interleave_planar(planes: &[Vec<f32>]) -> Vec<f32> {
    let mut out = Vec::new();
    interleave_planar_into(planes, &mut out);
    out
}

/// Decode raw interleaved CoreAudio LPCM bytes into normalized `f32` samples,
/// reusing `out`'s allocation.
fn pcm_bytes_to_f32_into(format: CoreAudioPcmFormat, bytes: &[u8], out: &mut Vec<f32>) {
    const INV_I16_SCALE: f32 = 1.0 / 32_768.0;
    const INV_I32_SCALE: f64 = 1.0 / 2_147_483_648.0;

    out.clear();
    match format {
        CoreAudioPcmFormat::F32Le => {
            let count = bytes.len() / 4;
            if count == 0 {
                return;
            }
            if out.capacity() < count {
                out.reserve(count - out.len());
            }
            #[cfg(target_endian = "little")]
            if (bytes.as_ptr() as usize) % std::mem::align_of::<f32>() == 0 {
                // SAFETY: `bytes` is 4-byte aligned and holds at least
                // `count * 4` readable bytes; `f32` accepts any bit pattern.
                let slice =
                    unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const f32, count) };
                out.extend_from_slice(slice);
                return;
            }
            out.extend(
                bytes
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
            );
        },
        CoreAudioPcmFormat::F32Be => {
            out.reserve(bytes.len() / 4);
            out.extend(
                bytes
                    .chunks_exact(4)
                    .map(|c| f32::from_be_bytes([c[0], c[1], c[2], c[3]])),
            );
        },
        CoreAudioPcmFormat::F64Le => {
            out.reserve(bytes.len() / 8);
            out.extend(bytes.chunks_exact(8).map(|c| {
                f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32
            }));
        },
        CoreAudioPcmFormat::F64Be => {
            out.reserve(bytes.len() / 8);
            out.extend(bytes.chunks_exact(8).map(|c| {
                f64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32
            }));
        },
        CoreAudioPcmFormat::S16Le => {
            out.reserve(bytes.len() / 2);
            out.extend(
                bytes
                    .chunks_exact(2)
                    .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) * INV_I16_SCALE),
            );
        },
        CoreAudioPcmFormat::S16Be => {
            out.reserve(bytes.len() / 2);
            out.extend(
                bytes
                    .chunks_exact(2)
                    .map(|c| f32::from(i16::from_be_bytes([c[0], c[1]])) * INV_I16_SCALE),
            );
        },
        CoreAudioPcmFormat::S32Le => {
            out.reserve(bytes.len() / 4);
            out.extend(bytes.chunks_exact(4).map(|c| {
                (f64::from(i32::from_le_bytes([c[0], c[1], c[2], c[3]])) * INV_I32_SCALE) as f32
            }));
        },
        CoreAudioPcmFormat::S32Be => {
            out.reserve(bytes.len() / 4);
            out.extend(bytes.chunks_exact(4).map(|c| {
                (f64::from(i32::from_be_bytes([c[0], c[1], c[2], c[3]])) * INV_I32_SCALE) as f32
            }));
        },
    }
}

/// Decode raw interleaved CoreAudio LPCM bytes into normalized `f32` samples.
#[cfg(test)]
fn pcm_bytes_to_f32(format: CoreAudioPcmFormat, bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::new();
    pcm_bytes_to_f32_into(format, bytes, &mut out);
    out
}

/// Interleave per-channel `f32` planes into `out`, reusing its allocation.
fn interleave_planar_into(planes: &[Vec<f32>], out: &mut Vec<f32>) {
    out.clear();
    let channels = planes.len();
    let frames = planes.iter().map(Vec::len).min().unwrap_or(0);
    if channels == 0 || frames == 0 {
        return;
    }
    let needed = frames.saturating_mul(channels);
    if out.capacity() < needed {
        out.reserve(needed - out.len());
    }
    for frame in 0..frames {
        for plane in planes {
            out.push(plane[frame]);
        }
    }
}

#[derive(Default)]
struct DelegateState {
    first_pts_nanos: Option<u64>,
    audio_format: Option<(usize, u32)>,
    audio_scratch: Vec<f32>,
    planar_scratch: Vec<Vec<f32>>,
}

enum CaptureTarget {
    Audio(Arc<Mutex<AudioRingBuffer>>),
    Video(Arc<Mutex<VideoFrameRing>>),
}

struct DelegateIvars {
    target: CaptureTarget,
    state: Mutex<DelegateState>,
}

impl DelegateIvars {
    fn rebase_pts(&self, pts: CMTime) -> Option<u64> {
        let pts_nanos = pts.to_nanos()?;
        let mut state = lock_or_recover(&self.state);
        let first = *state.first_pts_nanos.get_or_insert(pts_nanos);
        Some(pts_nanos.saturating_sub(first))
    }

    /// Copy one video `CMSampleBuffer` into the stream's [`VideoFrameRing`].
    ///
    /// # Safety
    /// `sample` must be a valid `CMSampleBufferRef` alive for the call.
    unsafe fn push_video_sample(&self, sample: *const c_void, ring: &Arc<Mutex<VideoFrameRing>>) {
        let pixel_buffer = unsafe { CMSampleBufferGetImageBuffer(sample) };
        if pixel_buffer.is_null() {
            return;
        }
        if unsafe { CVPixelBufferGetPixelFormatType(pixel_buffer) } != PIXEL_FORMAT_32BGRA {
            return;
        }
        if unsafe { CVPixelBufferLockBaseAddress(pixel_buffer, 1) } != 0 {
            return;
        }
        let base = unsafe { CVPixelBufferGetBaseAddress(pixel_buffer) };
        let width = unsafe { CVPixelBufferGetWidth(pixel_buffer) };
        let height = unsafe { CVPixelBufferGetHeight(pixel_buffer) };
        let bytes_per_row = unsafe { CVPixelBufferGetBytesPerRow(pixel_buffer) };
        let packed = (|| -> Option<(u32, u32, Vec<u8>)> {
            if base.is_null() || width == 0 || height == 0 {
                return None;
            }
            let width_u32 = u32::try_from(width).ok()?;
            let height_u32 = u32::try_from(height).ok()?;
            let row_bytes = width.checked_mul(4)?;
            if bytes_per_row < row_bytes {
                return None;
            }
            let total_bytes = row_bytes.checked_mul(height)?;
            let mut packed = lock_or_recover(ring).take_reusable_buffer(total_bytes);
            if packed.capacity() < total_bytes {
                packed.reserve(total_bytes - packed.len());
            }
            let dst = packed.spare_capacity_mut().as_mut_ptr() as *mut u8;
            if bytes_per_row == row_bytes {
                // Unpadded CVPixelBuffer: copy the entire frame in one memcpy.
                unsafe {
                    std::ptr::copy_nonoverlapping(base as *const u8, dst, total_bytes);
                    packed.set_len(total_bytes);
                }
            } else {
                for row in 0..height {
                    let src_offset = row.checked_mul(bytes_per_row)?;
                    let dst_offset = row * row_bytes;
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            (base as *const u8).add(src_offset),
                            dst.add(dst_offset),
                            row_bytes,
                        );
                    }
                }
                unsafe {
                    packed.set_len(total_bytes);
                }
            }
            Some((width_u32, height_u32, packed))
        })();
        unsafe { CVPixelBufferUnlockBaseAddress(pixel_buffer, 1) };
        let Some((width, height, data)) = packed else {
            return;
        };
        let pts_ns = self
            .rebase_pts(unsafe { CMSampleBufferGetPresentationTimeStamp(sample) })
            .unwrap_or(0);
        lock_or_recover(ring).push_frame(CapturedVideoFrame {
            width,
            height,
            data,
            pts_ns,
        });
    }

    /// Copy one interleaved or planar audio `CMSampleBuffer` into the stream's
    /// [`AudioRingBuffer`], converting CoreAudio LPCM to normalized `f32`.
    ///
    /// # Safety
    /// Same contract as [`Self::push_video_sample`].
    unsafe fn push_audio_sample(&self, sample: *const c_void, ring: &Arc<Mutex<AudioRingBuffer>>) {
        let description = unsafe { CMSampleBufferGetFormatDescription(sample) };
        if description.is_null() {
            return;
        }
        let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(description) };
        if asbd.is_null() {
            return;
        }
        let asbd = unsafe { *asbd };
        let Some(layout) = core_audio_pcm_format(&asbd) else {
            return;
        };

        let mut needed_size: usize = 0;
        let query_status = unsafe {
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sample,
                &mut needed_size,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
            )
        };
        if query_status != 0
            || needed_size < std::mem::size_of::<AudioBufferList>()
            || needed_size > MAX_AUDIO_BUFFER_LIST_BYTES
        {
            return;
        }

        let words = needed_size.div_ceil(std::mem::size_of::<u64>());
        let mut stack_storage = [0u64; 64];
        let mut heap_storage: Vec<u64>;
        let storage: &mut [u64] = if words <= stack_storage.len() {
            &mut stack_storage[..words]
        } else {
            heap_storage = vec![0u64; words];
            heap_storage.as_mut_slice()
        };
        let storage_bytes = words * std::mem::size_of::<u64>();
        let mut block_buffer: *mut c_void = std::ptr::null_mut();
        let status = unsafe {
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sample,
                std::ptr::null_mut(),
                storage.as_mut_ptr() as *mut AudioBufferList,
                storage_bytes,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut block_buffer,
            )
        };

        let mut state = lock_or_recover(&self.state);
        let decoded_channels: Option<usize> = if status == 0 {
            let list = unsafe { &*(storage.as_ptr() as *const AudioBufferList) };
            let num_buffers = list.number_buffers as usize;
            let header_bytes = std::mem::offset_of!(AudioBufferList, buffers);
            let required_bytes = num_buffers
                .checked_mul(std::mem::size_of::<AudioBuffer>())
                .and_then(|n| n.checked_add(header_bytes));
            if num_buffers > 0 && required_bytes.is_some_and(|req| req <= storage_bytes) {
                let buffers =
                    unsafe { std::slice::from_raw_parts(list.buffers.as_ptr(), num_buffers) };
                if buffers.iter().all(|buf| !buf.data.is_null()) {
                    let DelegateState {
                        audio_scratch,
                        planar_scratch,
                        ..
                    } = &mut *state;
                    if layout.non_interleaved {
                        planar_scratch.resize_with(num_buffers, Vec::new);
                        for (plane, buf) in planar_scratch.iter_mut().zip(buffers.iter()) {
                            let bytes = unsafe {
                                std::slice::from_raw_parts(
                                    buf.data as *const u8,
                                    buf.data_byte_size as usize,
                                )
                            };
                            pcm_bytes_to_f32_into(layout.format, bytes, plane);
                        }
                        interleave_planar_into(&planar_scratch[..num_buffers], audio_scratch);
                        Some(num_buffers.max(1))
                    } else {
                        let first = &buffers[0];
                        let bytes = unsafe {
                            std::slice::from_raw_parts(
                                first.data as *const u8,
                                first.data_byte_size as usize,
                            )
                        };
                        pcm_bytes_to_f32_into(layout.format, bytes, audio_scratch);
                        Some((asbd.channels_per_frame as usize).max(1))
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if !block_buffer.is_null() {
            unsafe { CFRelease(block_buffer) };
        }
        let Some(channels) = decoded_channels else {
            return;
        };
        if state.audio_scratch.is_empty() {
            return;
        }
        let sr_key = asbd.sample_rate.round().max(1.0) as u32;
        let needs_config = if state.audio_format != Some((channels, sr_key)) {
            state.audio_format = Some((channels, sr_key));
            true
        } else {
            false
        };
        let mut guard = lock_or_recover(ring);
        if needs_config {
            guard.configure(channels, asbd.sample_rate as f32);
        }
        guard.push_interleaved(&state.audio_scratch);
    }
}

define_class!(
    // SAFETY:
    // - The superclass `NSObject` has no subclassing requirements.
    // - `CaptureDelegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = DelegateIvars]
    struct CaptureDelegate;

    impl CaptureDelegate {
        // SAFETY: Signature matches
        // `-[AVCaptureVideoDataOutputSampleBufferDelegate
        //  captureOutput:didOutputSampleBuffer:fromConnection:]` (and the
        // identical audio output delegate selector).
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn capture_output(
            &self,
            _output: &AnyObject,
            sample_buffer: *const c_void,
            _connection: &AnyObject,
        ) {
            if sample_buffer.is_null() {
                return;
            }
            let ivars = self.ivars();
            // SAFETY: AVFoundation keeps `sample_buffer` valid for this
            // callback and both helpers copy out all bytes before returning.
            unsafe {
                match &ivars.target {
                    CaptureTarget::Video(ring) => ivars.push_video_sample(sample_buffer, ring),
                    CaptureTarget::Audio(ring) => ivars.push_audio_sample(sample_buffer, ring),
                }
            }
        }
    }

    unsafe impl NSObjectProtocol for CaptureDelegate {}
);

impl CaptureDelegate {
    fn new(target: CaptureTarget) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            target,
            state: Mutex::new(DelegateState::default()),
        });
        unsafe { msg_send![super(this), init] }
    }
}

/// RAII owner for a running `AVCaptureSession`. Stored as the stream's
/// keepalive so dropping the [`RustMediaStream`] cleanly stops hardware
/// capture, clears the output delegate, and drains the serial capture queue.
struct AvfCaptureSession {
    session: Retained<AnyObject>,
    output: Retained<AnyObject>,
    _delegate: Retained<CaptureDelegate>,
    queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: `AvfCaptureSession` is moved into the stream keepalive once; the
// session and output are only messaged from `Drop`, the delegate's mutable
// state sits behind `Mutex`es on its serial dispatch queue, and AVFoundation
// sessions may be started and stopped from any thread.
unsafe impl Send for AvfCaptureSession {}

impl Drop for AvfCaptureSession {
    fn drop(&mut self) {
        autoreleasepool(|_| unsafe {
            let _: () = msg_send![&*self.session, stopRunning];
            let _: () = msg_send![
                &*self.output,
                setSampleBufferDelegate: None::<&CaptureDelegate>,
                queue: None::<&DispatchQueue>
            ];
        });
        // Drain any callback already queued on the serial capture queue before
        // releasing `_delegate` and `queue`.
        self.queue.barrier_sync(|| {});
    }
}

fn any_class(name: &std::ffi::CStr) -> Option<&'static AnyClass> {
    let cls = AnyClass::get(name);
    if cls.is_none() {
        warn!("AVFoundation capture: class {name:?} not available");
    }
    cls
}

/// `+[AVCaptureDevice authorizationStatusForMediaType:]`.
fn authorization_status(media_type: &NSString) -> Option<isize> {
    let cls = any_class(c"AVCaptureDevice")?;
    Some(unsafe { msg_send![cls, authorizationStatusForMediaType: media_type] })
}

fn start_capture(kind: CaptureKind, target: CaptureTarget) -> Option<AvfCaptureSession> {
    autoreleasepool(|_| start_capture_inner(kind, target))
}

fn start_capture_inner(kind: CaptureKind, target: CaptureTarget) -> Option<AvfCaptureSession> {
    let media_type = NSString::from_str(match kind {
        CaptureKind::Video => MEDIA_TYPE_VIDEO,
        CaptureKind::Audio => MEDIA_TYPE_AUDIO,
    });
    if authorization_status(&media_type)? != AUTHORIZATION_STATUS_AUTHORIZED {
        return None;
    }

    let device_cls = any_class(c"AVCaptureDevice")?;
    let device: Option<Retained<AnyObject>> =
        unsafe { msg_send![device_cls, defaultDeviceWithMediaType: &*media_type] };
    let device = device?;

    let input_cls = any_class(c"AVCaptureDeviceInput")?;
    let input: Option<Retained<AnyObject>> = unsafe {
        msg_send![input_cls, deviceInputWithDevice: &*device, error: std::ptr::null_mut::<*mut AnyObject>()]
    };
    let input = input?;

    let output_cls = any_class(match kind {
        CaptureKind::Video => c"AVCaptureVideoDataOutput",
        CaptureKind::Audio => c"AVCaptureAudioDataOutput",
    })?;
    let output: Retained<AnyObject> = unsafe { msg_send![output_cls, new] };

    let queue = DispatchQueue::new("app.timpim.capture", DispatchQueueAttr::SERIAL);
    let delegate = CaptureDelegate::new(target);
    unsafe {
        let _: () = msg_send![
            &*output,
            setSampleBufferDelegate: &*delegate,
            queue: &*queue
        ];
    }

    match kind {
        CaptureKind::Video => {
            let k_pixel_fmt = NSString::from_str(PIXEL_FORMAT_TYPE_KEY);
            let v_pixel_fmt = NSNumber::new_u32(PIXEL_FORMAT_32BGRA);
            let settings = NSDictionary::from_slices(&[&*k_pixel_fmt], &[&*v_pixel_fmt]);
            unsafe {
                let _: () = msg_send![&*output, setVideoSettings: &*settings];
                let _: () = msg_send![&*output, setAlwaysDiscardsLateVideoFrames: Bool::YES];
            }
        },
        CaptureKind::Audio => {
            let k_format = NSString::from_str(AV_FORMAT_ID_KEY);
            let k_bit_depth = NSString::from_str(AV_LINEAR_PCM_BIT_DEPTH_KEY);
            let k_is_float = NSString::from_str(AV_LINEAR_PCM_IS_FLOAT_KEY);
            let k_is_big_endian = NSString::from_str(AV_LINEAR_PCM_IS_BIG_ENDIAN_KEY);
            let k_is_non_interleaved = NSString::from_str(AV_LINEAR_PCM_IS_NON_INTERLEAVED_KEY);
            let v_format = NSNumber::new_u32(AUDIO_FORMAT_LINEAR_PCM);
            let v_bit_depth = NSNumber::new_u32(32);
            let v_is_float = NSNumber::new_bool(true);
            let v_is_big_endian = NSNumber::new_bool(false);
            let v_is_non_interleaved = NSNumber::new_bool(false);
            let settings = NSDictionary::from_slices(
                &[
                    &*k_format,
                    &*k_bit_depth,
                    &*k_is_float,
                    &*k_is_big_endian,
                    &*k_is_non_interleaved,
                ],
                &[
                    &*v_format,
                    &*v_bit_depth,
                    &*v_is_float,
                    &*v_is_big_endian,
                    &*v_is_non_interleaved,
                ],
            );
            unsafe {
                let _: () = msg_send![&*output, setAudioSettings: &*settings];
            }
        },
    }

    let detach_delegate = |output: &AnyObject, queue: &DispatchQueue| {
        unsafe {
            let _: () = msg_send![
                output,
                setSampleBufferDelegate: None::<&CaptureDelegate>,
                queue: None::<&DispatchQueue>
            ];
        }
        queue.barrier_sync(|| {});
    };

    let Some(session_cls) = any_class(c"AVCaptureSession") else {
        detach_delegate(&output, &queue);
        return None;
    };
    let session: Retained<AnyObject> = unsafe { msg_send![session_cls, new] };
    unsafe {
        let _: () = msg_send![&*session, beginConfiguration];
        let can_add_input: Bool = msg_send![&*session, canAddInput: &*input];
        let can_add_output: Bool = msg_send![&*session, canAddOutput: &*output];
        if !can_add_input.as_bool() || !can_add_output.as_bool() {
            let _: () = msg_send![&*session, commitConfiguration];
            detach_delegate(&output, &queue);
            warn!("AVFoundation capture: session rejected input or output");
            return None;
        }
        let _: () = msg_send![&*session, addInput: &*input];
        let _: () = msg_send![&*session, addOutput: &*output];
        let _: () = msg_send![&*session, commitConfiguration];
        let _: () = msg_send![&*session, startRunning];
        let running: Bool = msg_send![&*session, isRunning];
        if !running.as_bool() {
            detach_delegate(&output, &queue);
            warn!("AVFoundation capture: session did not start");
            return None;
        }
    }

    Some(AvfCaptureSession {
        session,
        output,
        _delegate: delegate,
        queue,
    })
}

/// Open a native macOS `AVFoundation` microphone capture stream backed by a
/// pure-Rust [`AudioRingBuffer`] (zero GStreamer).
pub fn create_audioinput_stream(_set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    let audio_ring = Arc::new(Mutex::new(AudioRingBuffer::new(1, 48_000.0)));
    let capture = start_capture(CaptureKind::Audio, CaptureTarget::Audio(audio_ring.clone()))?;
    Some(RustMediaStream::create_audio_with_keepalive(
        audio_ring,
        Box::new(capture),
    ))
}

/// Open a native macOS `AVFoundation` camera capture stream backed by a
/// pure-Rust [`VideoFrameRing`] (zero GStreamer).
pub fn create_videoinput_stream(_set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    let video_ring = Arc::new(Mutex::new(VideoFrameRing::new()));
    let capture = start_capture(CaptureKind::Video, CaptureTarget::Video(video_ring.clone()))?;
    Some(RustMediaStream::create_video_with_keepalive(
        video_ring,
        Box::new(capture),
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN, AUDIO_FORMAT_FLAG_IS_FLOAT,
        AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED, AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER,
        AUDIO_FORMAT_LINEAR_PCM, AudioStreamBasicDescription, CMTime, CoreAudioPcmFormat,
        CoreAudioPcmLayout, core_audio_pcm_format, interleave_planar, pcm_bytes_to_f32,
    };

    fn asbd(format_flags: u32, bits_per_channel: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            sample_rate: 48_000.0,
            format_id: AUDIO_FORMAT_LINEAR_PCM,
            format_flags,
            channels_per_frame: 1,
            bits_per_channel,
            ..Default::default()
        }
    }

    #[test]
    fn cm_time_converts_to_nanos() {
        let time = CMTime {
            value: 90_000,
            timescale: 90_000,
            flags: 1,
            epoch: 0,
        };
        assert_eq!(time.to_nanos(), Some(1_000_000_000));
    }

    #[test]
    fn invalid_cm_time_has_no_nanos() {
        let time = CMTime {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        };
        assert_eq!(time.to_nanos(), None);
    }

    #[test]
    fn core_audio_pcm_format_and_conversion_work() {
        assert_eq!(
            core_audio_pcm_format(&asbd(AUDIO_FORMAT_FLAG_IS_FLOAT, 32)),
            Some(CoreAudioPcmLayout {
                format: CoreAudioPcmFormat::F32Le,
                non_interleaved: false,
            })
        );
        assert_eq!(
            core_audio_pcm_format(&asbd(
                AUDIO_FORMAT_FLAG_IS_FLOAT | AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN,
                64
            )),
            Some(CoreAudioPcmLayout {
                format: CoreAudioPcmFormat::F64Be,
                non_interleaved: false,
            })
        );
        assert_eq!(
            core_audio_pcm_format(&asbd(AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, 16)),
            Some(CoreAudioPcmLayout {
                format: CoreAudioPcmFormat::S16Le,
                non_interleaved: false,
            })
        );
        assert_eq!(
            core_audio_pcm_format(&asbd(AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, 24)),
            None
        );
        assert_eq!(
            core_audio_pcm_format(&asbd(
                AUDIO_FORMAT_FLAG_IS_FLOAT | AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED,
                32
            )),
            Some(CoreAudioPcmLayout {
                format: CoreAudioPcmFormat::F32Le,
                non_interleaved: true,
            })
        );

        let mut non_lpcm = asbd(AUDIO_FORMAT_FLAG_IS_FLOAT, 32);
        non_lpcm.format_id = u32::from_be_bytes(*b"aac ");
        assert_eq!(core_audio_pcm_format(&non_lpcm), None);

        let mut bad = asbd(AUDIO_FORMAT_FLAG_IS_FLOAT, 32);
        bad.channels_per_frame = 0;
        assert_eq!(core_audio_pcm_format(&bad), None);

        assert_eq!(
            interleave_planar(&[vec![1.0, 2.0], vec![-1.0, -2.0]]),
            vec![1.0, -1.0, 2.0, -2.0]
        );

        let mut s16_bytes = Vec::new();
        s16_bytes.extend_from_slice(&16_384i16.to_le_bytes());
        s16_bytes.extend_from_slice(&(-16_384i16).to_le_bytes());
        let samples = pcm_bytes_to_f32(CoreAudioPcmFormat::S16Le, &s16_bytes);
        assert_eq!(samples, vec![0.5, -0.5]);

        let mut f32_bytes = Vec::new();
        f32_bytes.extend_from_slice(&0.25f32.to_be_bytes());
        assert_eq!(
            pcm_bytes_to_f32(CoreAudioPcmFormat::F32Be, &f32_bytes),
            vec![0.25]
        );
    }
}
