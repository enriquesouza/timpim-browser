/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A server that speaks HTTP/2 by hand, to refuse a request the way a server
//! that is shutting down does.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use http::Method;
use net::async_runtime::spawn_task;
use net::connector::CACertificates;
use net::fetch::methods::FetchContext;
use net::filemanager_thread::FileManager;
use net::protocols::ProtocolRegistry;
use net::request_interceptor::RequestInterceptor;
use net_traits::blob_url_store::{BlobTokenCommunicator, UrlWithBlobClaim};
use net_traits::filemanager_thread::FileTokenCheck;
use net_traits::request::{Destination, Referrer, RequestBuilder};
use net_traits::response::ResponseBody;
use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
use servo_url::ServoUrl;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex as TokioMutex;
use tokio::time::sleep;
use tokio_rustls::server::TlsStream;

use crate::{
    DEFAULT_USER_AGENT, create_generic_embedder_proxy, create_http_state, fetch_with_context,
    make_http2_tls_listener,
};

const DATA: u8 = 0x0;
const HEADERS: u8 = 0x1;
const SETTINGS: u8 = 0x4;
const GOAWAY: u8 = 0x7;

const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const ACK: u8 = 0x1;

/// One HTTP/2 frame, as <https://www.rfc-editor.org/rfc/rfc9113#frame-format> carries it.
struct Frame {
    kind: u8,
    flags: u8,
    stream_id: u32,
}

async fn read_frame(stream: &mut TlsStream<TcpStream>) -> Option<Frame> {
    let mut header = [0; 9];
    stream.read_exact(&mut header).await.ok()?;
    let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await.ok()?;
    Some(Frame {
        kind: header[3],
        flags: header[4],
        stream_id: u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff,
    })
}

async fn write_frame(
    stream: &mut TlsStream<TcpStream>,
    kind: u8,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
) -> bool {
    let length = payload.len() as u32;
    let mut bytes = vec![
        (length >> 16) as u8,
        (length >> 8) as u8,
        length as u8,
        kind,
        flags,
    ];
    bytes.extend_from_slice(&stream_id.to_be_bytes());
    bytes.extend_from_slice(payload);
    stream.write_all(&bytes).await.is_ok()
}

/// Serves one connection. The first request the server ever sees is refused with
/// a GOAWAY that names stream 0 as the last one it will process, so the request
/// was not read (<https://www.rfc-editor.org/rfc/rfc9113#section-5.4.1>).
/// Every request after that is answered with "200 OK" and "sent again".
async fn serve_connection(mut stream: TlsStream<TcpStream>, requests_seen: Arc<AtomicUsize>) {
    let mut preface = [0; 24];
    if stream.read_exact(&mut preface).await.is_err() {
        return;
    }

    // Our settings are empty: the client's defaults will do.
    if !write_frame(&mut stream, SETTINGS, 0, 0, &[]).await {
        return;
    }

    while let Some(frame) = read_frame(&mut stream).await {
        match frame.kind {
            SETTINGS if frame.flags & ACK == 0 => {
                if !write_frame(&mut stream, SETTINGS, ACK, 0, &[]).await {
                    return;
                }
            },
            HEADERS if frame.stream_id != 0 => {
                if requests_seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    let mut payload = 0u32.to_be_bytes().to_vec();
                    payload.extend_from_slice(&0u32.to_be_bytes());
                    write_frame(&mut stream, GOAWAY, 0, 0, &payload).await;
                    // Leave the frame the time to reach the client before the
                    // connection goes away.
                    sleep(Duration::from_millis(200)).await;
                    return;
                }

                // A literal header field, never indexed, with a new name.
                let mut headers = vec![0, 7];
                headers.extend_from_slice(b":status");
                headers.push(3);
                headers.extend_from_slice(b"200");
                if !write_frame(&mut stream, HEADERS, END_HEADERS, frame.stream_id, &headers).await
                {
                    return;
                }
                if !write_frame(
                    &mut stream,
                    DATA,
                    END_STREAM,
                    frame.stream_id,
                    b"sent again",
                )
                .await
                {
                    return;
                }

                // The answer is complete; the connection stays until the client drops it.
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest).await;
                return;
            },
            _ => {},
        }
    }
}

#[test]
fn test_fetch_sends_again_a_request_refused_by_goaway() {
    let (listener, certificates, acceptor) = make_http2_tls_listener();
    let url_string = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let url = UrlWithBlobClaim::new(ServoUrl::parse(&url_string).unwrap(), None);

    let requests_seen = Arc::new(AtomicUsize::new(0));
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let seen = requests_seen.clone();
    let server = async move {
        loop {
            let stream = tokio::select! {
                stream = listener.accept() => match stream {
                    Ok((stream, _)) => stream,
                    Err(_) => break,
                },
                _ = &mut rx => break,
            };
            let Ok(stream) = acceptor.accept(stream).await else {
                continue;
            };
            spawn_task(serve_connection(stream, seen.clone()));
        }
    };
    let _ = spawn_task(server);

    let embedder_proxy = create_generic_embedder_proxy();
    let mut context = FetchContext {
        state: Arc::new(create_http_state(None, None)),
        user_agent: DEFAULT_USER_AGENT.into(),
        devtools_chan: None,
        filemanager: FileManager::new(
            embedder_proxy.clone(),
            BlobTokenCommunicator::stub_for_testing(),
        ),
        file_token: FileTokenCheck::NotRequired,
        request_interceptor: Arc::new(TokioMutex::new(RequestInterceptor::new(embedder_proxy))),
        cancellation_listener: Arc::new(Default::default()),
        backpressure_listener: Default::default(),
        protocols: Arc::new(ProtocolRegistry::default()),
        websocket_chan: None,
        ca_certificates: CACertificates::Default,
        ignore_certificate_errors: false,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
        sw_mediator_sender: None,
    };

    // The server certificate is self-signed, so it needs an override for the
    // connection to be accepted.
    for certificate in certificates.iter() {
        context.state.override_manager.add_override(certificate);
    }

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(url.origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch_with_context(request, &mut context);
    let _ = tx.send(());

    assert!(
        !response.is_network_error(),
        "the request was not sent again: {:?}",
        response.get_network_error()
    );
    assert_eq!(requests_seen.load(Ordering::SeqCst), 2);
    assert_eq!(response.internal_response.unwrap().status.code(), 200);
    match *response.body.lock() {
        ResponseBody::Done(ref body) => assert_eq!(&**body, b"sent again"),
        _ => panic!("the body did not arrive"),
    }
}
