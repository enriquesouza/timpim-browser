/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): camera and microphone capture through AVFoundation on
//! macOS, behind the same `create_audioinput_stream` /
//! `create_videoinput_stream` signatures as [`crate::media_capture`].
//!
//! The AVFoundation session feeds a live GStreamer `appsrc`, and the
//! stream is then built with the existing
//! `GStreamerMediaStream::create_*_from_with_keepalive` helpers, so
//! every downstream consumer (registry, WebRTC, srcObject playback,
//! WebAudio's stream reader) keeps seeing a plain
//! `GStreamerMediaStream` exactly as with the GStreamer device
//! monitor path. The `AVCaptureSession` is stored as the stream's
//! keepalive and is stopped when the stream is dropped.
//!
//! AVFoundation and CoreMedia/CoreVideo are driven through the objc2
//! runtime directly (`msg_send!` on dynamically looked-up classes,
//! plus a handful of stable C functions declared below), because the
//! workspace does not vendor the generated `objc2-av-foundation` /
//! `objc2-core-media` bindings.
//!
//! Every failure returns `None`; the caller in `crate::lib` falls back
//! to the GStreamer capture path, so current behaviour is preserved.
//! In particular, when camera/microphone authorization has not been
//! determined yet this returns `None` without requesting access: the
//! synchronous `Backend` contract cannot wait for the asynchronous
//! TCC prompt, and the GStreamer fallback (`avfvideosrc` /
//! `osxaudiosrc`) triggers that prompt exactly as it does today. Once
//! permission has been granted, later calls take the AVFoundation
//! path.
//!
//! v1 limitations (documented, fallback-safe):
//! - The default device is always used (`MediaTrackConstraintSet`
//!   carries no `deviceId`, matching the GStreamer path which picks
//!   `devices().front()`).
//! - `width` / `height` / `aspect` / `frame_rate` / `sample_rate`
//!   constraints are not applied to the device format yet; frames are
//!   delivered in the device's default format and `videoconvert` /
//!   `audioconvert` adapt downstream.
//! - Only interleaved audio sample buffers are forwarded.

use std::ffi::c_void;
use std::sync::Mutex;

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use gstreamer::prelude::*;
use log::warn;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSDictionary, NSNumber, NSString};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::registry::MediaStreamId;

use crate::media_stream::GStreamerMediaStream;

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

// `AudioStreamBasicDescription` format flags (CoreAudio types).
const AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
const AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
const AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

// Bind the frameworks so the runtime class lookups and the C functions
// below resolve without generated binding crates.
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
/// truncated to the first buffer, which is all an interleaved stream
/// has.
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
    // CoreMedia `CMSampleBuffer` accessors. The sample buffer is an
    // opaque `CFType`; it is only valid for the duration of the
    // delegate callback, which is why every buffer is copied out.
    fn CMSampleBufferGetPresentationTimeStamp(sample: *const c_void) -> CMTime;
    fn CMSampleBufferGetDuration(sample: *const c_void) -> CMTime;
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

    // CoreFoundation, for the block buffer retained above.
    fn CFRelease(cf: *const c_void);
}

#[derive(Clone, Copy, PartialEq)]
enum CaptureKind {
    Audio,
    Video,
}

#[derive(Default)]
struct DelegateState {
    /// Host-clock timestamp (ns) of the first sample, used to rebase
    /// later timestamps to a zero-based live timeline. The pipeline
    /// adds its `BACKEND_BASE_TIME` base time on top of this.
    first_pts_nanos: Option<u64>,
    caps_set: bool,
}

struct DelegateIvars {
    appsrc: gstreamer_app::AppSrc,
    kind: CaptureKind,
    state: Mutex<DelegateState>,
}

impl DelegateIvars {
    /// Rebase `pts` against the first sample and wrap `data` in a
    /// `gst::Buffer`. Returns `None` if the sample has no usable
    /// timestamp.
    fn make_buffer(
        &self,
        data: Vec<u8>,
        pts: CMTime,
        duration: CMTime,
    ) -> Option<gstreamer::Buffer> {
        let pts_nanos = pts.to_nanos()?;
        let rebased = {
            let mut state = self.state.lock().unwrap();
            let first = *state.first_pts_nanos.get_or_insert(pts_nanos);
            pts_nanos.saturating_sub(first)
        };
        let mut buffer = gstreamer::Buffer::from_slice(data);
        {
            let buffer = buffer.get_mut()?;
            buffer.set_pts(gstreamer::ClockTime::from_nseconds(rebased));
            if let Some(duration_nanos) = duration.to_nanos() {
                buffer.set_duration(gstreamer::ClockTime::from_nseconds(duration_nanos));
            }
        }
        Some(buffer)
    }

    fn set_caps_once(&self, caps: gstreamer::Caps) {
        let mut state = self.state.lock().unwrap();
        if !state.caps_set {
            state.caps_set = true;
            drop(state);
            self.appsrc.set_caps(Some(&caps));
        }
    }

    /// Copy one video `CMSampleBuffer` into the `appsrc`. Only packed
    /// 32BGRA frames are forwarded (that is what the output is
    /// configured to deliver); anything else is dropped, never
    /// guessed at.
    ///
    /// # Safety
    /// `sample` must be a valid `CMSampleBufferRef` that stays alive
    /// for the call (true inside the delegate callback).
    unsafe fn push_video_sample(&self, sample: *const c_void) {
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
        let packed = if base.is_null() || width == 0 || height == 0 {
            None
        } else {
            // Repack row by row: device strides are padded, GStreamer
            // expects the tightly packed layout its caps describe.
            let row_bytes = width * 4;
            let mut packed = Vec::with_capacity(row_bytes * height);
            for row in 0..height {
                let src = unsafe { (base as *const u8).add(row * bytes_per_row) };
                packed.extend_from_slice(unsafe { std::slice::from_raw_parts(src, row_bytes) });
            }
            Some(packed)
        };
        unsafe { CVPixelBufferUnlockBaseAddress(pixel_buffer, 1) };
        let Some(packed) = packed else {
            return;
        };
        self.set_caps_once(
            gstreamer::Caps::builder("video/x-raw")
                .field("format", "BGRA")
                .field("width", width as i32)
                .field("height", height as i32)
                .build(),
        );
        let pts = unsafe { CMSampleBufferGetPresentationTimeStamp(sample) };
        let duration = unsafe { CMSampleBufferGetDuration(sample) };
        if let Some(buffer) = self.make_buffer(packed, pts, duration) {
            let _ = self.appsrc.push_buffer(buffer);
        }
    }

    /// Copy one audio `CMSampleBuffer` into the `appsrc`. The caps are
    /// derived from the sample's own format description on the first
    /// buffer, so no output settings have to be imposed on the
    /// device (an unsupported settings dictionary would raise).
    /// Non-interleaved buffers are dropped (see module docs).
    ///
    /// # Safety
    /// Same contract as [`Self::push_video_sample`].
    unsafe fn push_audio_sample(&self, sample: *const c_void) {
        let description = unsafe { CMSampleBufferGetFormatDescription(sample) };
        if description.is_null() {
            return;
        }
        let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(description) };
        if asbd.is_null() {
            return;
        }
        let asbd = unsafe { *asbd };
        if asbd.format_flags & AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED != 0 {
            return;
        }
        let Some(format) = gstreamer_audio_format(&asbd) else {
            return;
        };
        let mut buffer_list = AudioBufferList {
            number_buffers: 1,
            buffers: [AudioBuffer {
                number_channels: 0,
                data_byte_size: 0,
                data: std::ptr::null_mut(),
            }],
        };
        let mut block_buffer: *mut c_void = std::ptr::null_mut();
        let status = unsafe {
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sample,
                std::ptr::null_mut(),
                &mut buffer_list,
                std::mem::size_of::<AudioBufferList>(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut block_buffer,
            )
        };
        let audio_buffer = &buffer_list.buffers[0];
        let data = if status == 0 && buffer_list.number_buffers == 1 && !audio_buffer.data.is_null()
        {
            Some(unsafe {
                std::slice::from_raw_parts(
                    audio_buffer.data as *const u8,
                    audio_buffer.data_byte_size as usize,
                )
                .to_vec()
            })
        } else {
            None
        };
        if !block_buffer.is_null() {
            unsafe { CFRelease(block_buffer) };
        }
        let Some(data) = data else {
            return;
        };
        self.set_caps_once(
            gstreamer::Caps::builder("audio/x-raw")
                .field("format", format)
                .field("layout", "interleaved")
                .field("rate", asbd.sample_rate as i32)
                .field("channels", asbd.channels_per_frame as i32)
                .build(),
        );
        let pts = unsafe { CMSampleBufferGetPresentationTimeStamp(sample) };
        let duration = unsafe { CMSampleBufferGetDuration(sample) };
        if let Some(buffer) = self.make_buffer(data, pts, duration) {
            let _ = self.appsrc.push_buffer(buffer);
        }
    }
}

/// Map an interleaved CoreAudio LPCM description to the `audio/x-raw`
/// format name GStreamer uses. `None` for shapes v1 does not forward.
fn gstreamer_audio_format(asbd: &AudioStreamBasicDescription) -> Option<&'static str> {
    if asbd.sample_rate <= 0.0 || asbd.channels_per_frame == 0 {
        return None;
    }
    let big_endian = asbd.format_flags & AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN != 0;
    if asbd.format_flags & AUDIO_FORMAT_FLAG_IS_FLOAT != 0 {
        return Some(match (asbd.bits_per_channel, big_endian) {
            (32, false) => "F32LE",
            (32, true) => "F32BE",
            (64, false) => "F64LE",
            (64, true) => "F64BE",
            _ => return None,
        });
    }
    if asbd.format_flags & AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER != 0 {
        return Some(match (asbd.bits_per_channel, big_endian) {
            (16, false) => "S16LE",
            (16, true) => "S16BE",
            (32, false) => "S32LE",
            (32, true) => "S32BE",
            _ => return None,
        });
    }
    None
}

define_class!(
    // SAFETY:
    // - The superclass `NSObject` has no subclassing requirements.
    // - `CaptureDelegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = DelegateIvars]
    struct CaptureDelegate;

    impl CaptureDelegate {
        // `-[AVCaptureVideoDataOutputSampleBufferDelegate
        //  captureOutput:didOutputSampleBuffer:fromConnection:]`, also
        // used by `AVCaptureAudioDataOutput`. The protocol itself is
        // declared informally: AVFoundation only ever messages this
        // selector (guarded by `respondsToSelector:`), so there is no
        // generated protocol type to implement. The sample buffer is
        // an opaque CoreMedia pointer (`CMSampleBufferRef`).
        //
        // SAFETY: The signature matches the one AVFoundation calls
        // with: two object arguments around the sample buffer.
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
            // SAFETY: AVFoundation keeps the sample buffer alive for
            // the duration of this callback, and both helpers copy
            // the payload out before returning.
            unsafe {
                match ivars.kind {
                    CaptureKind::Video => ivars.push_video_sample(sample_buffer),
                    CaptureKind::Audio => ivars.push_audio_sample(sample_buffer),
                }
            }
        }
    }

    unsafe impl NSObjectProtocol for CaptureDelegate {}
);

impl CaptureDelegate {
    fn new(appsrc: gstreamer_app::AppSrc, kind: CaptureKind) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            appsrc,
            kind,
            state: Mutex::new(DelegateState::default()),
        });
        unsafe { msg_send![super(this), init] }
    }
}

/// Everything that must outlive the `appsrc` for samples to keep
/// flowing. Stored as the stream keepalive; dropping it stops the
/// hardware (mirroring how a GStreamer capture element stops when
/// its pipeline does).
struct AvfCaptureSession {
    session: Retained<AnyObject>,
    _delegate: Retained<CaptureDelegate>,
    _queue: DispatchRetained<DispatchQueue>,
    appsrc: gstreamer_app::AppSrc,
}

// SAFETY: `AvfCaptureSession` is only moved into the stream
// keepalive once; afterwards the session is messaged solely with
// `stopRunning` from `Drop`, the delegate's mutable state sits
// behind a `Mutex` and its callbacks run on the serial dispatch
// queue, and `AppSrc` is itself thread-safe. AVFoundation sessions
// may be started and stopped from any thread.
unsafe impl Send for AvfCaptureSession {}

impl Drop for AvfCaptureSession {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![&*self.session, stopRunning];
        }
        let _ = self.appsrc.end_of_stream();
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

/// Build a running capture session feeding a fresh live `appsrc`.
/// `None` on any failure; the caller falls back to GStreamer.
fn start_capture(kind: CaptureKind) -> Option<(gstreamer_app::AppSrc, AvfCaptureSession)> {
    let media_type = NSString::from_str(match kind {
        CaptureKind::Video => MEDIA_TYPE_VIDEO,
        CaptureKind::Audio => MEDIA_TYPE_AUDIO,
    });
    // Only proceed when access is already granted. Every other
    // status (including not-yet-determined) returns `None` so the
    // GStreamer fallback runs and triggers/denies the TCC prompt
    // exactly as it does today; see the module docs.
    if authorization_status(&media_type)? != AUTHORIZATION_STATUS_AUTHORIZED {
        return None;
    }

    let device_cls = any_class(c"AVCaptureDevice")?;
    let device: Option<Retained<AnyObject>> =
        unsafe { msg_send![device_cls, defaultDeviceWithMediaType: &*media_type] };
    let device = device?;

    let input_cls = any_class(c"AVCaptureDeviceInput")?;
    // The `NSError` out-parameter is not inspected: a `None` input is
    // enough to fall back to the GStreamer path.
    let input: Option<Retained<AnyObject>> = unsafe {
        msg_send![input_cls, deviceInputWithDevice: &*device, error: std::ptr::null_mut::<*mut AnyObject>()]
    };
    let input = input?;

    let output_cls = any_class(match kind {
        CaptureKind::Video => c"AVCaptureVideoDataOutput",
        CaptureKind::Audio => c"AVCaptureAudioDataOutput",
    })?;
    let output: Retained<AnyObject> = unsafe { msg_send![output_cls, new] };

    let appsrc = gstreamer::ElementFactory::make("appsrc")
        .build()
        .ok()?
        .downcast::<gstreamer_app::AppSrc>()
        .ok()?;
    appsrc.set_is_live(true);
    appsrc.set_format(gstreamer::Format::Time);
    appsrc.set_stream_type(gstreamer_app::AppStreamType::Stream);
    // The delegate stamps rebased presentation timestamps itself.
    appsrc.set_do_timestamp(false);

    let queue = DispatchQueue::new("app.timpim.capture", DispatchQueueAttr::SERIAL);
    let delegate = CaptureDelegate::new(appsrc.clone(), kind);
    unsafe {
        let _: () = msg_send![
            &*output,
            setSampleBufferDelegate: &*delegate,
            queue: &*queue
        ];
    }

    if kind == CaptureKind::Video {
        // Deliver packed BGRA, the one layout this module forwards.
        let settings = NSDictionary::from_slices(
            &[&*NSString::from_str(PIXEL_FORMAT_TYPE_KEY)],
            &[&*NSNumber::new_u32(PIXEL_FORMAT_32BGRA)],
        );
        unsafe {
            let _: () = msg_send![&*output, setVideoSettings: &*settings];
            let _: () = msg_send![&*output, setAlwaysDiscardsLateVideoFrames: Bool::YES];
        }
    }

    let session_cls = any_class(c"AVCaptureSession")?;
    let session: Retained<AnyObject> = unsafe { msg_send![session_cls, new] };
    unsafe {
        let _: () = msg_send![&*session, beginConfiguration];
        let can_add_input: Bool = msg_send![&*session, canAddInput: &*input];
        let can_add_output: Bool = msg_send![&*session, canAddOutput: &*output];
        if !can_add_input.as_bool() || !can_add_output.as_bool() {
            let _: () = msg_send![&*session, commitConfiguration];
            warn!("AVFoundation capture: session rejected input or output");
            return None;
        }
        let _: () = msg_send![&*session, addInput: &*input];
        let _: () = msg_send![&*session, addOutput: &*output];
        let _: () = msg_send![&*session, commitConfiguration];
        // `startRunning` may block briefly while the device powers
        // up; it is no worse than the synchronous GStreamer device
        // creation it replaces, and it runs on the calling (script)
        // thread, never on the delegate queue.
        let _: () = msg_send![&*session, startRunning];
        let running: Bool = msg_send![&*session, isRunning];
        if !running.as_bool() {
            warn!("AVFoundation capture: session did not start");
            return None;
        }
    }

    Some((
        appsrc.clone(),
        AvfCaptureSession {
            session,
            _delegate: delegate,
            _queue: queue,
            appsrc,
        },
    ))
}

fn create_input_stream(kind: CaptureKind) -> Option<MediaStreamId> {
    let (appsrc, capture) = start_capture(kind)?;
    let keepalive = Some(Box::new(capture) as Box<dyn std::any::Any + Send>);
    Some(match kind {
        CaptureKind::Video => GStreamerMediaStream::create_video_from_with_keepalive(
            appsrc.upcast::<gstreamer::Element>(),
            keepalive,
        ),
        CaptureKind::Audio => GStreamerMediaStream::create_audio_from_with_keepalive(
            appsrc.upcast::<gstreamer::Element>(),
            keepalive,
        ),
    })
}

/// Constraint-free entry point used by the backend dispatch in
/// `crate::lib`, so a failed AVFoundation attempt still has the
/// original constraint set available for the GStreamer fallback.
pub(crate) fn create_audioinput_stream_unconstrained() -> Option<MediaStreamId> {
    create_input_stream(CaptureKind::Audio)
}

/// Constraint-free entry point used by the backend dispatch in
/// `crate::lib`; see [`create_audioinput_stream_unconstrained`].
pub(crate) fn create_videoinput_stream_unconstrained() -> Option<MediaStreamId> {
    create_input_stream(CaptureKind::Video)
}

/// Same signature as [`crate::media_capture::create_audioinput_stream`];
/// the constraint set is accepted but not applied yet (see module
/// docs).
pub fn create_audioinput_stream(_set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    create_audioinput_stream_unconstrained()
}

/// Same signature as [`crate::media_capture::create_videoinput_stream`];
/// the constraint set is accepted but not applied yet (see module
/// docs).
pub fn create_videoinput_stream(_set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    create_videoinput_stream_unconstrained()
}

#[cfg(test)]
mod test {
    use super::{
        AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN, AUDIO_FORMAT_FLAG_IS_FLOAT,
        AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, AudioStreamBasicDescription, CMTime,
        gstreamer_audio_format,
    };

    fn asbd(format_flags: u32, bits_per_channel: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            sample_rate: 48_000.0,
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
    fn float_audio_maps_to_gstreamer_format() {
        assert_eq!(
            gstreamer_audio_format(&asbd(AUDIO_FORMAT_FLAG_IS_FLOAT, 32)),
            Some("F32LE")
        );
        assert_eq!(
            gstreamer_audio_format(&asbd(
                AUDIO_FORMAT_FLAG_IS_FLOAT | AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN,
                64
            )),
            Some("F64BE")
        );
    }

    #[test]
    fn signed_integer_audio_maps_to_gstreamer_format() {
        assert_eq!(
            gstreamer_audio_format(&asbd(AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, 16)),
            Some("S16LE")
        );
        assert_eq!(
            gstreamer_audio_format(&asbd(AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER, 24)),
            None
        );
    }

    #[test]
    fn unusable_audio_description_maps_to_none() {
        let mut description = asbd(AUDIO_FORMAT_FLAG_IS_FLOAT, 32);
        description.channels_per_frame = 0;
        assert_eq!(gstreamer_audio_format(&description), None);
    }
}
