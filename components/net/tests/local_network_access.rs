/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `servo-net` side of the Local Network Access guard. The rules are tested
//! in the `lan_guard` crate; what is checked here is the translation of a
//! request's mode and origin, that every way of writing a local address
//! survives the URL parser and still comes out local, and that a WebSocket, which
//! does not go through the HTTP connector, is refused like any other request.
//!
//! These tests live among the integration tests, not next to the module, because
//! the library target of this crate does not build its unit tests.

use std::sync::Arc;

use net::local_network_access::{is_local_host, origin_may_reach_local_network};
use net_traits::request::{Origin, RequestMode};
use net_traits::response::Response;
use servo_url::{Host, ImmutableOrigin, ServoUrl};

fn origin(url: &str) -> Origin {
    Origin::Origin(ServoUrl::parse(url).unwrap().origin())
}

fn host(name: &str) -> Host<String> {
    Host::parse(name).unwrap()
}

#[test]
fn names_reserved_for_local_use() {
    assert!(is_local_host(&host("localhost")));
    assert!(is_local_host(&host("LOCALHOST")));
    assert!(is_local_host(&host("api.localhost")));
    assert!(is_local_host(&host("printer.local")));
    assert!(!is_local_host(&host("example.com")));
    assert!(!is_local_host(&host("notlocalhost.com")));
    assert!(!is_local_host(&host("localhost.example.com")));
    // The same names written as fully qualified, with the root's trailing dot.
    assert!(is_local_host(&host("localhost.")));
    assert!(is_local_host(&host("printer.local.")));
    assert!(!is_local_host(&host("example.com.")));
}

#[test]
fn local_addresses_by_range() {
    assert!(is_local_host(&host("127.0.0.1")));
    assert!(is_local_host(&host("192.168.1.1")));
    assert!(is_local_host(&host("10.0.0.5")));
    assert!(is_local_host(&host("[::1]")));
    assert!(is_local_host(&host("[fe80::1]")));
    assert!(!is_local_host(&host("93.184.216.34")));
    assert!(!is_local_host(&host(
        "[2606:2800:220:1:248:1893:25c8:1946]"
    )));
}

#[test]
fn every_notation_of_a_local_address_is_recognised() {
    // The URL parser accepts IPv4 addresses in more notations than dotted
    // decimal: hexadecimal and octal parts, a single number, and with the
    // trailing parts left out. All of these are 127.0.0.1 or 169.254.169.254
    // (a cloud metadata address), and all must be judged by the address.
    let local = [
        "127.0.0.1",
        "0x7f.0.0.1",
        "0177.0.0.1",
        "127.1",
        "2130706433",
        "0x7f000001",
        "017700000001",
        "0x7f.1",
        "169.254.169.254",
        "0xa9.0xfe.0xa9.0xfe",
        "0251.0376.0251.0376",
        "2852039166",
        "0xa9fea9fe",
    ];
    for name in local {
        let parsed = host(name);
        assert!(
            matches!(parsed, Host::Ipv4(_)),
            "{name} should parse as an IPv4 address, not as a name"
        );
        assert!(is_local_host(&parsed), "{name} should be local");
    }
    // The same notations for public addresses stay public.
    let public = [
        "8.8.8.8",
        "0x8.8.8.8",
        "010.010.010.010",
        "134744072",
        "0x08080808",
        "8.8.8.8.",
    ];
    for name in public {
        let parsed = host(name);
        assert!(
            matches!(parsed, Host::Ipv4(_)),
            "{name} should parse as an IPv4 address, not as a name"
        );
        assert!(!is_local_host(&parsed), "{name} should stay public");
    }
}

#[test]
fn a_navigation_is_never_a_local_network_request() {
    // The address bar, a bookmark and WebDriver all navigate with this origin.
    let opaque = Origin::Origin(ImmutableOrigin::new_opaque());
    assert!(origin_may_reach_local_network(
        &RequestMode::Navigate,
        &opaque
    ));
    // A public page may link to a development server, or send a sign-in back to one.
    assert!(origin_may_reach_local_network(
        &RequestMode::Navigate,
        &origin("http://servo.org")
    ));
    assert!(origin_may_reach_local_network(
        &RequestMode::Navigate,
        &Origin::Client
    ));
}

#[test]
fn only_local_pages_fetch_from_local_addresses() {
    let opaque = Origin::Origin(ImmutableOrigin::new_opaque());
    for mode in [
        RequestMode::SameOrigin,
        RequestMode::NoCors,
        RequestMode::CorsMode,
        RequestMode::WebSocket {
            protocols: vec![],
            original_url: ServoUrl::parse("wss://example.com/").unwrap(),
        },
    ] {
        assert!(!origin_may_reach_local_network(&mode, &opaque));
        assert!(!origin_may_reach_local_network(
            &mode,
            &origin("http://servo.org")
        ));
        assert!(origin_may_reach_local_network(
            &mode,
            &origin("http://localhost:3000")
        ));
        assert!(origin_may_reach_local_network(&mode, &Origin::Client));
    }
}

#[test]
fn a_local_file_may_fetch_from_the_local_network() {
    // Among opaque origins, only a local file's is allowed to connect.
    let file = Origin::Origin(ImmutableOrigin::new_opaque_for_file());
    for mode in [
        RequestMode::SameOrigin,
        RequestMode::NoCors,
        RequestMode::CorsMode,
    ] {
        assert!(origin_may_reach_local_network(&mode, &file));
    }
}

/// A TCP server on loopback that accepts one connection, waits for the client to
/// speak and then goes away without a word: no WebSocket is spoken here, so a
/// connection that gets past the guard fails at the opening handshake.
fn silent_server() -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut heard = [0u8; 1024];
        let _ = std::io::Read::read(&mut socket, &mut heard);
    });
    (address, server)
}

/// Opens a WebSocket from a page at `origin` to a `ws://` address with the
/// engine's fetch, as the resource thread hands it over: with the scheme of the
/// URL changed to `http`, because the opening handshake of a WebSocket is an
/// HTTP request.
fn open_websocket(url: &str, origin: &str) -> Response {
    use net::fetch::methods::WebSocketChannel;
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{
        CacheMode, CredentialsMode, Referrer, RequestBuilder, ServiceWorkersMode,
    };
    use net_traits::{WebSocketDomAction, WebSocketNetworkEvent};
    use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
    use servo_base::generic_channel::lazy_callback;
    use servo_base::id::TEST_WEBVIEW_ID;

    let mut context = super::new_fetch_context(None, None, None);
    let sender = ProfileGenericCallback::new(|_: Result<WebSocketNetworkEvent, _>| {}).unwrap();
    let (_lazy, receiver) = lazy_callback::<WebSocketDomAction>();
    context.websocket_chan = Some(Arc::new(parking_lot::Mutex::new(WebSocketChannel::new(
        sender,
        Some(receiver),
    ))));
    let url = ServoUrl::parse(url).unwrap();
    assert_eq!(url.scheme(), "ws");
    let request_url = ServoUrl::parse(&url.as_str().replacen("ws://", "http://", 1)).unwrap();
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(request_url, None),
        Referrer::NoReferrer,
    )
    .policy_container(Default::default())
    .origin(ServoUrl::parse(origin).unwrap().origin())
    .mode(RequestMode::WebSocket {
        protocols: vec![],
        original_url: url,
    })
    .service_workers_mode(ServiceWorkersMode::None)
    .credentials_mode(CredentialsMode::Include)
    .cache_mode(CacheMode::NoCache)
    .redirect_mode(net_traits::request::RedirectMode::Error)
    .build();
    super::fetch_with_context(request, &mut context)
}

#[test]
fn a_public_page_cannot_open_a_websocket_to_a_local_server() {
    // Regression: a WebSocket does not go through the HTTP connector, and
    // nothing checked where it connected to, so a public page could read from
    // and write to any server on the local network with `new WebSocket`.
    let (address, server) = silent_server();
    let refused = open_websocket(&format!("ws://{address}/"), "http://servo.org");
    server.join().unwrap();
    let error = format!("{:?}", refused.get_network_error());
    assert!(refused.is_network_error());
    assert!(error.contains("connection blocked"), "{error}");

    // A page that is itself local gets past the guard. It fails here only
    // because the server does not speak WebSocket.
    let (address, server) = silent_server();
    let allowed = open_websocket(&format!("ws://{address}/"), "http://localhost:3000");
    server.join().unwrap();
    let error = format!("{:?}", allowed.get_network_error());
    assert!(!error.contains("connection blocked"), "{error}");
}
