/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::io;

use futures::StreamExt;
use hyper::Response;
use hyper::header::{CONTENT_ENCODING, HeaderValue};
use net::test::{BodyStreamError, Decoder, map_decode_error};
use net::test_util::make_body;

const YAY_ZST: &[u8] = include_bytes!("zstd-yay.zst");
const BIG_ZST: &[u8] = include_bytes!("zstd-big.zst");
const RANDOM_ZST: &[u8] = include_bytes!("zstd-random.zst");

async fn decode_zstd(encoded: &[u8]) -> Result<Vec<u8>, io::Error> {
    let response = Response::builder()
        .header(CONTENT_ENCODING, HeaderValue::from_static("zstd"))
        .body(make_body(encoded.to_vec()))
        .unwrap();
    let mut decoder = Box::pin(Decoder::detect(response, false).into_body());
    let mut decoded = Vec::new();
    while let Some(chunk) = decoder.next().await {
        decoded.extend_from_slice(&chunk?);
    }
    Ok(decoded)
}

/// The same byte sequence the `zstd-random.zst` fixture was compressed from.
fn xorshift_bytes(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[tokio::test]
async fn test_zstd_response_is_decoded() {
    assert_eq!(decode_zstd(YAY_ZST).await.unwrap(), b"Yay!");
}

#[tokio::test]
async fn test_zstd_empty_body_stays_empty() {
    assert_eq!(decode_zstd(&[]).await.unwrap(), b"");
}

#[tokio::test]
async fn test_zstd_stream_larger_than_the_decoder_buffers() {
    let expected = b"the quick brown fox jumps over the lazy dog 0123456789\n".repeat(3000);
    assert_eq!(decode_zstd(BIG_ZST).await.unwrap(), expected);
}

#[tokio::test]
async fn test_zstd_compressed_input_spanning_several_reads() {
    assert_eq!(
        decode_zstd(RANDOM_ZST).await.unwrap(),
        xorshift_bytes(20_000)
    );
}

#[tokio::test]
async fn test_zstd_checksum_is_verified() {
    let mut corrupted = YAY_ZST.to_vec();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0xff;

    let err = decode_zstd(&corrupted).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("checksum"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_zstd_truncated_stream_is_an_invalid_data_error() {
    let err = decode_zstd(&BIG_ZST[..BIG_ZST.len() / 2])
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn test_zstd_trailing_bytes_after_the_frame_are_ignored() {
    let mut with_trailer = YAY_ZST.to_vec();
    with_trailer.extend_from_slice(b"trailing garbage");
    assert_eq!(decode_zstd(&with_trailer).await.unwrap(), b"Yay!");
}

#[tokio::test]
async fn test_zstd_skippable_frame_is_ignored() {
    let mut with_skippable = Vec::new();
    with_skippable.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    with_skippable.extend_from_slice(&4u32.to_le_bytes());
    with_skippable.extend_from_slice(b"skip");
    with_skippable.extend_from_slice(YAY_ZST);
    assert_eq!(decode_zstd(&with_skippable).await.unwrap(), b"Yay!");
}

#[test]
fn test_map_decode_error_wraps_decoder_errors_as_invalid_data() {
    for err in [
        io::Error::other("Unknown frame"),
        io::Error::new(io::ErrorKind::UnexpectedEof, "zstd stream did not finish"),
    ] {
        assert_eq!(
            map_decode_error(err).kind(),
            io::ErrorKind::InvalidData,
            "decoder errors should be normalized to InvalidData"
        );
    }
}

#[test]
fn test_map_decode_error_passes_network_errors_through() {
    let network_error = io::Error::other(BodyStreamError("connection reset".into()));
    let mapped = map_decode_error(network_error);
    assert_eq!(mapped.kind(), io::ErrorKind::Other);
    assert!(
        mapped
            .get_ref()
            .is_some_and(|inner| inner.is::<BodyStreamError>())
    );
}

#[test]
fn test_map_decode_error_passes_nested_network_errors_through() {
    let network_error = io::Error::other(BodyStreamError("connection reset".into()));
    let wrapped = io::Error::new(io::ErrorKind::BrokenPipe, network_error);
    let mapped = map_decode_error(wrapped);
    assert_eq!(mapped.kind(), io::ErrorKind::BrokenPipe);
}
