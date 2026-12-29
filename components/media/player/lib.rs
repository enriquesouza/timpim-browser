/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;
use std::time::Duration;

extern crate servo_media_streams as streams;
extern crate servo_media_traits;

pub mod audio;
pub mod context;
pub mod metadata;
pub mod video;

use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericSender};
use servo_media_traits::MediaInstance;
use streams::registry::MediaStreamId;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PlaybackState {
    Stopped,
    Buffering,
    Paused,
    Playing,
}

#[derive(Debug, PartialEq)]
pub enum PlayerError {
    /// Backend specific error.
    Backend(String),
    /// Could not push buffer contents to the player.
    BufferPushFailed,
    /// The player cannot consume more data.
    EnoughData,
    /// Setting End Of Stream failed.
    EOSFailed,
    /// The media stream is not seekable.
    NonSeekableStream,
    /// Tried to seek out of range.
    SeekOutOfRange,
    /// Setting an audio or video stream failed.
    /// Possibly because the type of source is not PlayerSource::Stream.
    SetStreamFailed,
    // Setting an audio or video track failed.
    SetTrackFailed,
}

pub type SeekLockMsg = (bool, GenericSender<()>);

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct SeekLock {
    pub lock_channel: GenericSender<SeekLockMsg>,
}

impl SeekLock {
    pub fn unlock(&self, result: bool) {
        let (ack_sender, ack_recv) =
            generic_channel::channel::<()>().expect("Could not create IPC channel");
        self.lock_channel.send((result, ack_sender)).unwrap();
        ack_recv.recv().unwrap()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PlayerEvent {
    EndOfStream,
    /// The player has enough data. The client should stop pushing data into.
    EnoughData,
    Error(String),
    VideoFrameUpdated,
    MetadataUpdated(metadata::Metadata),
    // The `None` value means the duration is unknown, in which case this is likely a live stream.
    DurationChanged(Option<Duration>),
    /// The internal player queue is running out of data. The client should start
    /// pushing more data.
    NeedData,
    /// Like [`PlayerEvent::NeedData`], for the `MediaSource` byte stream with
    /// the given id (see [`Player::add_stream`]).
    StreamNeedData(u64),
    /// Like [`PlayerEvent::EnoughData`], for the `MediaSource` byte stream with
    /// the given id (see [`Player::add_stream`]).
    StreamEnoughData(u64),
    /// A seek asked for the data that plays at the given time, in seconds, of the
    /// `MediaSource` byte stream with the given id. Whatever is pushed into that
    /// stream next has to start there (or at the segment containing it); the
    /// player waits for it before finishing the seek.
    StreamSeekData(u64, f64),
    PositionChanged(f64),
    /// The player needs the data to perform a seek to the given offset in bytes.
    /// The next push_data should get the buffers from the new offset.
    /// The player will be blocked until the user unlocks it through
    /// the given SeekLock instance.
    /// This event is only received for seekable stream types.
    SeekData(u64, SeekLock),
    /// The player has performed a seek to the given time offset in seconds.
    SeekDone(f64),
    StateChanged(PlaybackState),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, MallocSizeOf)]
pub enum StreamType {
    /// No seeking is supported in the stream, such as a live stream.
    Stream,
    /// The stream is seekable.
    Seekable,
    /// The stream is fed incrementally by a `MediaSource` through
    /// [`Player::push_stream_data`]. Each `SourceBuffer` is an independent byte
    /// stream (audio and video usually arrive in separate ones). The sources are
    /// seekable in time: a seek is answered with [`PlayerEvent::StreamSeekData`]
    /// and script feeds the data of the new position again.
    MediaSource,
}

/// Upper bound on the byte streams of one `MediaSource` player. Browsers
/// allow a handful of `SourceBuffer`s; anything beyond this is a runaway page.
pub const MAX_MEDIA_SOURCE_STREAMS: usize = 16;

pub trait Player: Send + MediaInstance + MallocSizeOf {
    fn play(&self) -> Result<(), PlayerError>;
    fn pause(&self) -> Result<(), PlayerError>;
    fn paused(&self) -> bool;
    fn can_resume(&self) -> bool;
    fn stop(&self) -> Result<(), PlayerError>;
    fn seek(&self, time: f64) -> Result<(), PlayerError>;
    fn seekable(&self) -> Vec<Range<f64>>;
    fn set_mute(&self, muted: bool) -> Result<(), PlayerError>;
    fn muted(&self) -> bool;
    fn set_volume(&self, volume: f64) -> Result<(), PlayerError>;
    fn volume(&self) -> f64;
    fn set_input_size(&self, size: u64) -> Result<(), PlayerError>;
    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError>;
    fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError>;
    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError>;
    fn playback_rate(&self) -> f64;
    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError>;
    fn end_of_stream(&self) -> Result<(), PlayerError>;
    /// Registers an independent byte stream of a `MediaSource` player, fed
    /// through [`Player::push_stream_data`]. `mime` is the `SourceBuffer`
    /// content type, e.g. `audio/webm; codecs="opus"`. Only meaningful for
    /// players constructed with [`StreamType::MediaSource`].
    fn add_stream(&self, id: u64, mime: &str) -> Result<(), PlayerError> {
        let _ = (id, mime);
        Err(PlayerError::Backend(
            "media source streams are not supported".to_owned(),
        ))
    }
    /// Pushes a chunk of media data into the byte stream registered as `id`. The
    /// chunk stays with the caller, which keeps holding it while the stream
    /// reports [`PlayerError::EnoughData`].
    fn push_stream_data(&self, id: u64, data: &[u8]) -> Result<(), PlayerError> {
        let _ = (id, data);
        Err(PlayerError::Backend(
            "media source streams are not supported".to_owned(),
        ))
    }
    /// Drops the byte stream registered as `id`, e.g. because its
    /// `SourceBuffer` was removed from the `MediaSource`.
    fn remove_stream(&self, id: u64) -> Result<(), PlayerError> {
        let _ = id;
        Err(PlayerError::Backend(
            "media source streams are not supported".to_owned(),
        ))
    }
    /// Get the list of time ranges in seconds that have been buffered.
    fn buffered(&self) -> Vec<Range<f64>>;
    /// Set the stream to be played by the player.
    /// Only a single stream of the same type (audio or video) can be set.
    /// Subsequent calls with a stream of the same type will override the previously
    /// set stream.
    /// This method requires the player to be constructed with StreamType::Stream.
    /// It is important to give the correct value of `only_stream` indicating
    /// that the audio or video stream being set is the only one expected.
    /// Subsequent calls to `set_stream` after the `only_stream` flag has been
    /// set to true will fail.
    fn set_stream(&self, stream: &MediaStreamId, only_stream: bool) -> Result<(), PlayerError>;
    /// If player's rendering draws using GL textures
    fn render_use_gl(&self) -> bool;
    fn set_audio_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError>;
    fn set_video_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError>;
}
