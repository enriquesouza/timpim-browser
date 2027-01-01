/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Adapted from an implementation in reqwest.

/*!
A non-blocking response decoder.

The decoder wraps a stream of bytes and produces a new stream of decompressed bytes.
The decompressed bytes aren't guaranteed to align to the compressed ones.

If the response is plaintext then no additional work is carried out.
Bytes are just passed along.

If the response is gzip, deflate, brotli or zstd then the bytes are decompressed.
*/

use std::error::Error;
use std::fmt;
use std::io::{self};
use std::pin::Pin;

use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder};
use bytes::Bytes;
use futures::stream::Peekable;
use futures::task::{Context, Poll};
use futures::{Future, Stream};
use futures_util::StreamExt;
use headers::{ContentLength, HeaderMapExt};
use http_body_util::BodyExt;
use hyper::Response;
use hyper::body::Body;
use hyper::header::{CONTENT_ENCODING, HeaderValue, TRANSFER_ENCODING};
use ruzstd::decoding::FrameDecoder;
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::codec::{BytesCodec, FramedRead};
use tokio_util::io::StreamReader;

use crate::connector::BoxedBody;

pub const DECODER_BUFFER_SIZE: usize = 8192;

/// Marker wrapper for errors that originate from the network body stream
#[derive(Debug)]
pub struct BodyStreamError(pub Box<dyn Error + Send + Sync>);

impl fmt::Display for BodyStreamError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Error for BodyStreamError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Normalize errors produced by the decompressors to `ErrorKind::InvalidData`
/// so that `http_loader` reports them as `NetworkError::DecompressionError`.
pub fn map_decode_error(err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::InvalidData {
        return err;
    }

    let mut source: Option<&(dyn Error + 'static)> = err.get_ref().map(|e| e as _);
    while let Some(e) = source {
        if e.is::<BodyStreamError>() {
            return err;
        }

        source = match e.downcast_ref::<io::Error>() {
            Some(io_error) => io_error.get_ref().map(|e| e as _),
            None => e.source(),
        };
    }
    io::Error::new(io::ErrorKind::InvalidData, err)
}

/// A response decompressor over a non-blocking stream of bytes.
///
/// The inner decoder may be constructed asynchronously.
pub struct Decoder {
    inner: Inner,
}

#[derive(PartialEq)]
enum DecoderType {
    Gzip,
    Brotli,
    Deflate,
    Zstd,
}

enum Inner {
    /// A `PlainText` decoder just returns the response content as is.
    PlainText(BodyStream),
    /// A `Gzip` decoder will uncompress the gzipped response content before returning it.
    Gzip(FramedRead<GzipDecoder<StreamReader<Peekable<BodyStream>, Bytes>>, BytesCodec>),
    /// A `Delfate` decoder will uncompress the inflated response content before returning it.
    Deflate(FramedRead<ZlibDecoder<StreamReader<Peekable<BodyStream>, Bytes>>, BytesCodec>),
    /// A `Brotli` decoder will uncompress the brotli-encoded response content before returning it.
    Brotli(FramedRead<BrotliDecoder<StreamReader<Peekable<BodyStream>, Bytes>>, BytesCodec>),
    /// A `Zstd` decoder will uncompress the zstd-encoded response content before returning it.
    Zstd(FramedRead<RuzstdDecoder<StreamReader<Peekable<BodyStream>, Bytes>>, BytesCodec>),
    /// A decoder that doesn't have a value yet.
    Pending(Pending),
}

/// A future attempt to poll the response body for EOF so we know whether to use gzip or not.
struct Pending {
    body: Peekable<BodyStream>,
    type_: DecoderType,
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Decoder").finish()
    }
}

impl Decoder {
    /// A plain text decoder.
    ///
    /// This decoder will emit the underlying bytes as-is.
    #[inline]
    fn plain_text(
        body: BoxedBody,
        is_secure_scheme: bool,
        content_length: Option<ContentLength>,
    ) -> Decoder {
        Decoder {
            inner: Inner::PlainText(BodyStream::new(body, is_secure_scheme, content_length)),
        }
    }

    /// A pending decoder.
    ///
    /// This decoder will buffer and decompress bytes that are encoded in the expected format.
    #[inline]
    fn pending(
        body: BoxedBody,
        type_: DecoderType,
        is_secure_scheme: bool,
        content_length: Option<ContentLength>,
    ) -> Decoder {
        Decoder {
            inner: Inner::Pending(Pending {
                body: BodyStream::new(body, is_secure_scheme, content_length).peekable(),
                type_,
            }),
        }
    }

    /// Returns true if the content is encoded
    pub fn is_encoded(&self) -> bool {
        !matches!(self.inner, Inner::PlainText(_))
    }

    /// Constructs a Decoder from a hyper response.
    ///
    /// A decoder is just a wrapper around the hyper response that knows
    /// how to decode the content body of the response.
    ///
    /// Uses the correct variant by inspecting the Content-Encoding header.
    pub fn detect(response: Response<BoxedBody>, is_secure_scheme: bool) -> Response<Decoder> {
        let values = response
            .headers()
            .get_all(CONTENT_ENCODING)
            .iter()
            .chain(response.headers().get_all(TRANSFER_ENCODING).iter());
        let decoder = values.fold(None, |acc, enc| {
            acc.or_else(|| {
                if enc == HeaderValue::from_static("gzip") {
                    Some(DecoderType::Gzip)
                } else if enc == HeaderValue::from_static("br") {
                    Some(DecoderType::Brotli)
                } else if enc == HeaderValue::from_static("deflate") {
                    Some(DecoderType::Deflate)
                } else if enc == HeaderValue::from_static("zstd") {
                    Some(DecoderType::Zstd)
                } else {
                    None
                }
            })
        });
        let content_length = response.headers().typed_get::<ContentLength>();
        match decoder {
            Some(type_) => {
                response.map(|r| Decoder::pending(r, type_, is_secure_scheme, content_length))
            },
            None => response.map(|r| Decoder::plain_text(r, is_secure_scheme, content_length)),
        }
    }
}

impl Stream for Decoder {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Do a read or poll for a pending decoder value.
        match self.inner {
            Inner::Pending(ref mut future) => match futures_core::ready!(Pin::new(future).poll(cx))
            {
                Ok(inner) => {
                    self.inner = inner;
                    self.poll_next(cx)
                },
                Err(e) => Poll::Ready(Some(Err(e))),
            },
            Inner::PlainText(ref mut body) => Pin::new(body).poll_next(cx),
            Inner::Gzip(ref mut decoder) => {
                match futures_core::ready!(Pin::new(decoder).poll_next(cx)) {
                    Some(Ok(bytes)) => Poll::Ready(Some(Ok(bytes.freeze()))),
                    Some(Err(err)) => Poll::Ready(Some(Err(map_decode_error(err)))),
                    None => Poll::Ready(None),
                }
            },
            Inner::Brotli(ref mut decoder) => {
                match futures_core::ready!(Pin::new(decoder).poll_next(cx)) {
                    Some(Ok(bytes)) => Poll::Ready(Some(Ok(bytes.freeze()))),
                    Some(Err(err)) => Poll::Ready(Some(Err(map_decode_error(err)))),
                    None => Poll::Ready(None),
                }
            },
            Inner::Deflate(ref mut decoder) => {
                match futures_core::ready!(Pin::new(decoder).poll_next(cx)) {
                    Some(Ok(bytes)) => Poll::Ready(Some(Ok(bytes.freeze()))),
                    Some(Err(err)) => Poll::Ready(Some(Err(map_decode_error(err)))),
                    None => Poll::Ready(None),
                }
            },
            Inner::Zstd(ref mut decoder) => {
                match futures_core::ready!(Pin::new(decoder).poll_next(cx)) {
                    Some(Ok(bytes)) => Poll::Ready(Some(Ok(bytes.freeze()))),
                    Some(Err(err)) => Poll::Ready(Some(Err(map_decode_error(err)))),
                    None => Poll::Ready(None),
                }
            },
        }
    }
}

impl Future for Pending {
    type Output = Result<Inner, io::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match futures_core::ready!(Pin::new(&mut self.body).poll_peek(cx)) {
            Some(Ok(_)) => {
                // fallthrough
            },
            Some(Err(_e)) => {
                // error was just a ref, so we need to really poll to move it
                return Poll::Ready(Err(futures_core::ready!(
                    Pin::new(&mut self.body).poll_next(cx)
                )
                .expect("just peeked Some")
                .unwrap_err()));
            },
            None => return Poll::Ready(Ok(Inner::PlainText(BodyStream::empty()))),
        };

        let body = std::mem::replace(&mut self.body, BodyStream::empty().peekable());

        match self.type_ {
            DecoderType::Brotli => Poll::Ready(Ok(Inner::Brotli(FramedRead::with_capacity(
                BrotliDecoder::new(StreamReader::new(body)),
                BytesCodec::new(),
                DECODER_BUFFER_SIZE,
            )))),
            DecoderType::Gzip => Poll::Ready(Ok(Inner::Gzip(FramedRead::with_capacity(
                GzipDecoder::new(StreamReader::new(body)),
                BytesCodec::new(),
                DECODER_BUFFER_SIZE,
            )))),
            DecoderType::Deflate => Poll::Ready(Ok(Inner::Deflate(FramedRead::with_capacity(
                ZlibDecoder::new(StreamReader::new(body)),
                BytesCodec::new(),
                DECODER_BUFFER_SIZE,
            )))),
            DecoderType::Zstd => Poll::Ready(Ok(Inner::Zstd(FramedRead::with_capacity(
                RuzstdDecoder::new(StreamReader::new(body)),
                BytesCodec::new(),
                DECODER_BUFFER_SIZE,
            )))),
        }
    }
}

/// A streaming zstd decoder built on ruzstd's low-level `FrameDecoder`.
///
/// `FrameDecoder::decode_from_to` decodes complete blocks from a slice and leaves the bytes of
/// an incomplete block unconsumed, so this adapter keeps the compressed bytes that were not
/// consumed yet, pulls more from the inner async reader when needed and drains decoded bytes
/// incrementally. Like the previous single-member `async-compression` decoder, it stops after
/// the first frame and ignores any trailing bytes.
struct RuzstdDecoder<R> {
    inner: R,
    decoder: Option<FrameDecoder>,
    /// Compressed bytes received from `inner`, with bytes before `input_pos` already consumed.
    input: Vec<u8>,
    input_pos: usize,
    /// Decoded bytes waiting to be handed to the caller.
    output: Vec<u8>,
    output_pos: usize,
    /// Buffer passed as the output slice to `FrameDecoder::decode_from_to`.
    scratch: Vec<u8>,
    /// Payload bytes of a skippable frame that still have to be discarded.
    skip_remaining: usize,
    /// `inner` reached EOF.
    eof: bool,
    /// The zstd frame finished and everything was drained.
    done: bool,
}

impl<R> RuzstdDecoder<R> {
    fn new(inner: R) -> Self {
        RuzstdDecoder {
            inner,
            decoder: None,
            input: Vec::new(),
            input_pos: 0,
            output: Vec::new(),
            output_pos: 0,
            scratch: vec![0; DECODER_BUFFER_SIZE * 4],
            skip_remaining: 0,
            eof: false,
            done: false,
        }
    }

    /// Drops the compressed bytes that were already consumed.
    fn compact_input(&mut self) {
        if self.input_pos == self.input.len() {
            self.input.clear();
            self.input_pos = 0;
        } else if self.input_pos >= DECODER_BUFFER_SIZE {
            self.input.drain(..self.input_pos);
            self.input_pos = 0;
        }
    }
}

impl<R: AsyncRead + Unpin> RuzstdDecoder<R> {
    /// Polls the inner reader for more compressed bytes, appending them to `input`.
    fn poll_more(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let start = self.input.len();
        self.input.resize(start + DECODER_BUFFER_SIZE, 0);
        let mut read_buf = ReadBuf::new(&mut self.input[start..]);
        let poll = Pin::new(&mut self.inner).poll_read(cx, &mut read_buf);
        let filled = read_buf.filled().len();
        drop(read_buf);
        self.input.truncate(start + filled);
        match poll {
            Poll::Ready(Ok(())) => {
                if filled == 0 {
                    self.eof = true;
                }
                Poll::Ready(Ok(()))
            },
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn zstd_truncated_error() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "zstd stream did not finish")
}

impl<R: AsyncRead + Unpin> AsyncRead for RuzstdDecoder<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        loop {
            // Deliver already decoded bytes first.
            if me.output_pos < me.output.len() {
                let n = buf.remaining().min(me.output.len() - me.output_pos);
                buf.put_slice(&me.output[me.output_pos..me.output_pos + n]);
                me.output_pos += n;
                if me.output_pos == me.output.len() {
                    me.output.clear();
                    me.output_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }

            if me.done {
                return Poll::Ready(Ok(()));
            }

            // Discard the payload of a skippable frame, if any.
            if me.skip_remaining > 0 {
                let avail = me.input.len() - me.input_pos;
                let take = avail.min(me.skip_remaining);
                me.input_pos += take;
                me.skip_remaining -= take;
                me.compact_input();
                if me.skip_remaining == 0 {
                    continue;
                }
                if me.eof {
                    return Poll::Ready(Err(zstd_truncated_error()));
                }
                match me.poll_more(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => continue,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                }
            }

            // Initialize the frame decoder once there are bytes to parse a frame header from.
            if me.decoder.is_none() {
                let avail = me.input.len() - me.input_pos;
                if avail == 0 {
                    if me.eof {
                        me.done = true;
                        continue;
                    }
                    match me.poll_more(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Ok(())) => continue,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    }
                }

                let mut decoder = FrameDecoder::new();
                let mut slice: &[u8] = &me.input[me.input_pos..];
                let init = decoder.init(&mut slice);
                let consumed = avail - slice.len();
                match init {
                    Ok(()) => {
                        me.input_pos += consumed;
                        me.compact_input();
                        me.decoder = Some(decoder);
                        continue;
                    },
                    Err(FrameDecoderError::ReadFrameHeaderError(
                        ReadFrameHeaderError::SkipFrame { length, .. },
                    )) => {
                        // `consumed` is the skippable frame header; `length` is its payload size.
                        me.input_pos += consumed;
                        me.compact_input();
                        me.skip_remaining = length as usize;
                        continue;
                    },
                    Err(err) => {
                        // If the slice could still be an incomplete frame header, wait for more
                        // bytes; report the error once the header could not have been shorter.
                        if !me.eof && avail < 18 {
                            match me.poll_more(cx) {
                                Poll::Pending => return Poll::Pending,
                                Poll::Ready(Ok(())) => continue,
                                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                            }
                        }
                        return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                    },
                }
            }

            // Decode from the buffered compressed bytes.
            let (consumed, written) = {
                let decoder = me.decoder.as_mut().expect("decoder initialized above");
                let before = decoder.bytes_read_from_source();
                let result = decoder.decode_from_to(&me.input[me.input_pos..], &mut me.scratch);
                match result {
                    Ok((_, written)) => {
                        let consumed = decoder.bytes_read_from_source() - before;
                        (consumed as usize, written)
                    },
                    Err(err) => {
                        return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                    },
                }
            };

            if consumed > 0 {
                me.input_pos = (me.input_pos + consumed).min(me.input.len());
                me.compact_input();
            }

            if written > 0 {
                me.output.extend_from_slice(&me.scratch[..written]);
                me.output_pos = 0;
                continue;
            }

            let decoder = me.decoder.as_ref().expect("decoder initialized above");
            if decoder.is_finished() && decoder.can_collect() == 0 {
                // ruzstd does not verify the content checksum itself; do it before reporting EOF.
                if let Some(expected) = decoder.get_checksum_from_data() {
                    if let Some(calculated) = decoder.get_calculated_checksum() {
                        if expected != calculated {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "zstd checksum mismatch",
                            )));
                        }
                    }
                }
                me.done = true;
                continue;
            }

            if consumed == 0 {
                if me.eof {
                    return Poll::Ready(Err(zstd_truncated_error()));
                }
                match me.poll_more(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => continue,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                }
            }
        }
    }
}

struct BodyStream {
    body: BoxedBody,
    is_secure_scheme: bool,
    content_length: Option<ContentLength>,
    total_read: u64,
}

impl BodyStream {
    fn empty() -> Self {
        BodyStream {
            body: http_body_util::Empty::new()
                .map_err(|_| unreachable!())
                .boxed(),
            is_secure_scheme: false,
            content_length: None,
            total_read: 0,
        }
    }

    fn new(body: BoxedBody, is_secure_scheme: bool, content_length: Option<ContentLength>) -> Self {
        BodyStream {
            body,
            is_secure_scheme,
            content_length,
            total_read: 0,
        }
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        match futures_core::ready!(Pin::new(&mut self.body).poll_frame(cx)) {
            Some(Ok(bytes)) => {
                let Ok(bytes) = bytes.into_data() else {
                    return Poll::Ready(None);
                };
                self.total_read += bytes.len() as u64;
                Poll::Ready(Some(Ok(bytes)))
            },
            Some(Err(err)) => {
                // To prevent truncation attacks rustls treats close connection without a close_notify as
                // an error of type std::io::Error with ErrorKind::UnexpectedEof.
                // https://docs.rs/rustls/latest/rustls/manual/_03_howto/index.html#unexpected-eof
                //
                // The error can be safely ignored if we known that all content was received or is explicitly
                // set in preferences.
                let all_content_read = self.content_length.is_some_and(|c| c.0 == self.total_read);
                if self.is_secure_scheme && all_content_read {
                    let source = err.source();
                    let is_unexpected_eof = source
                        .and_then(|e| e.downcast_ref::<io::Error>())
                        .is_some_and(|e| e.kind() == io::ErrorKind::UnexpectedEof);
                    if is_unexpected_eof {
                        return Poll::Ready(None);
                    }
                }
                Poll::Ready(Some(Err(io::Error::other(BodyStreamError(err.into())))))
            },
            None => Poll::Ready(None),
        }
    }
}
