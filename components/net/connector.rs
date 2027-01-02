/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::convert::TryFrom;
use std::error::Error;
use std::sync::{Arc, LazyLock};
use std::thread::JoinHandle;
use std::time::Duration;
use std::{fmt, io};

use futures::task::{Context, Poll};
use futures::{Future, TryFutureExt};
use http::uri::{Authority, Uri as Destination};
use http_body_util::combinators::BoxBody;
use hyper::body::Bytes;
use hyper::rt::Executor;
use hyper_rustls::{HttpsConnector as HyperRustlsHttpsConnector, MaybeHttpsStream};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::legacy::connect::{
    Connected, Connection, HttpConnector as HyperHttpConnector,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use lan_guard::is_blocked_address;
use log::warn;
use net_traits::ConnectionTimingInfo;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::{ClientConnection, EchStatus};
use rustls::crypto::CryptoProvider;
use rustls::{CipherSuite, ClientConfig, NamedGroup, ProtocolVersion};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_config::pref;
use tokio::net::TcpStream;
use tower::Service;

use crate::async_runtime::spawn_task;
use crate::hosts::replace_host;

pub const BUF_SIZE: usize = 32768;

/// ALPN identifier for HTTP/2 (RFC 7540 §3.1).
pub const ALPN_H2: &str = "h2";

const HTTP2_MAX_HEADER_LIST_SIZE: u32 = 64 * 1024;

// Fork (LNA/SSRF guard): the address rules — which addresses count as local,
// private or reserved — live in the `lan_guard` crate, together with the
// decision of who may reach them. They are kept free of the rest of the engine
// so that they can be tested with generated inputs, fuzzed, mutated and proven.
// A port of Lightpanda's `network::IpFilter`
// (see `lightpanda-browser/src/network/IpFilter.zig`). Applied in
// [`ServoHttpConnector::call`] at the TCP connection point, after DNS resolution
// and before the TLS handshake, so that web content cannot connect to loopback,
// private, link-local, unique-local, multicast, and other reserved IP ranges
// (where routers, intranet services, or cloud metadata endpoints live).

#[derive(Clone)]
pub struct ServoHttpConnector {
    inner: HyperHttpConnector,
    /// Whether connections to local addresses pass the local-access guard.
    /// The client that serves requests allowed to reach the local network
    /// (see `local_network_access`) sets it; every other client refuses them.
    allow_local: bool,
}

impl ServoHttpConnector {
    fn new(allow_local: bool) -> ServoHttpConnector {
        let mut inner = HyperHttpConnector::new();
        inner.enforce_http(false);
        inner.set_happy_eyeballs_timeout(None);
        inner.set_connect_timeout(Some(Duration::from_secs(pref!(network_connection_timeout))));
        ServoHttpConnector { inner, allow_local }
    }
}

impl Service<Destination> for ServoHttpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn call(&mut self, dest: Destination) -> Self::Future {
        // Fork (LNA/SSRF guard): hosts mapped through Servo's local host table
        // (`hosts::replace_host`, populated by the WPT harness via the `HOST_FILE`
        // environment variable) are trusted machine-local mappings, so the local
        // access check below must not reject them, or WPT's loopback test servers
        // would break.
        let mut is_host_table_mapping = false;

        // Fast-path: 99.99% of connections have no host-table override (`Cow::Borrowed`),
        // so forward `dest` directly without cloning or re-parsing `Authority`/`Destination`.
        let new_dest = if let Some(auth) = dest.authority() &&
            let Cow::Owned(replaced_host) = replace_host(auth.host())
        {
            is_host_table_mapping = true;
            let port_suffix = auth.port().map(|p| p.as_str());
            let mut parts = dest.clone().into_parts();
            let authority = match port_suffix {
                Some(port) => format!("{replaced_host}:{port}"),
                None => replaced_host,
            };
            if let Ok(authority) = Authority::from_maybe_shared(authority) {
                parts.authority = Some(authority);
                Destination::from_parts(parts).unwrap_or(dest)
            } else {
                dest
            }
        } else {
            dest
        };

        let future = self.inner.call(new_dest);
        let allow_local = self.allow_local;
        Box::pin(async move {
            let stream = future
                .await
                .map_err(|error| ConnectionError::HttpError(BoxError::from(error)))?;

            // Fork (LNA/SSRF guard): this sits after DNS resolution (the resolved
            // address is available as the stream's peer address) and before the TLS
            // handshake (hyper-rustls only starts TLS once this connector's future
            // resolves). Note this also covers proxy tunnels: the check then applies
            // to the proxy address that we actually dial, while the tunnel target is
            // resolved by the proxy itself.
            if guard_applies(allow_local, is_host_table_mapping) {
                verify_peer_address_is_public(stream.inner())
                    .map_err(|error| ConnectionError::HttpError(error.into()))?;
            }

            Ok(stream)
        })
    }

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Ok(()).into()
    }
}

/// Fork (LNA/SSRF guard): whether the address of a connection has to be checked
/// at all. The rules are switched off by preference; a host mapped through
/// Servo's local host table is a trusted machine-local mapping, which the WPT
/// harness relies on; and a request allowed to reach the local network is not
/// checked. Every connection the engine makes goes through this, the HTTP
/// connector and the WebSocket loader alike.
#[inline]
pub(crate) fn guard_applies(allow_local: bool, is_host_table_mapping: bool) -> bool {
    pref!(network_enforce_local_access_rules) && !is_host_table_mapping && !allow_local
}

#[cold]
fn blocked_peer_address_error(error: io::Error) -> io::Error {
    error
}

/// Fork (LNA/SSRF guard): verify that the address of an established TCP stream is
/// not a local, private, or reserved address (`lan_guard::is_blocked_address`).
/// Fails closed: an undeterminable peer address is treated as blocked, mirroring
/// Lightpanda's handling of unknown socket families.
///
/// It runs after DNS resolution, so a name that resolves to a local address is
/// caught as well, and before anything is said to the peer. The address is kept
/// to the log and out of the error, which a page can read.
pub(crate) fn verify_peer_address_is_public(stream: &TcpStream) -> io::Result<()> {
    let peer_addr = match stream.peer_addr() {
        Ok(peer_addr) => peer_addr,
        Err(error) => {
            warn!(
                "(LNA/SSRF guard) Could not determine the peer address, blocking connection: {error}"
            );
            return Err(blocked_peer_address_error(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "connection blocked: could not determine peer address",
            )));
        },
    };

    if is_blocked_address(peer_addr.ip()) {
        warn!(
            "(LNA/SSRF guard) Blocking connection to local, private, or reserved address: {peer_addr}"
        );
        return Err(blocked_peer_address_error(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "connection blocked: refusing to connect to a local or reserved address",
        )));
    }

    Ok(())
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone)]
pub struct InstrumentedConnector<T> {
    inner: HyperRustlsHttpsConnector<T>,
}

impl<T> InstrumentedConnector<T> {
    fn new(inner: HyperRustlsHttpsConnector<T>) -> Self {
        Self { inner }
    }
}

impl<T> From<HyperRustlsHttpsConnector<T>> for InstrumentedConnector<T> {
    fn from(inner: HyperRustlsHttpsConnector<T>) -> Self {
        Self::new(inner)
    }
}

pub struct InstrumentedStream<T> {
    inner: MaybeHttpsStream<T>,
    tls_info: RefCell<Option<TlsHandshakeInfo>>,
    connection_timing_info: ConnectionTimingInfo,
}

impl<T: Unpin> Unpin for InstrumentedStream<T> {}

impl<T> fmt::Debug for InstrumentedStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstrumentedStream")
            .field("tls_info", &self.tls_info)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct TlsHandshakeInfo {
    pub protocol_version: Option<ProtocolVersion>,
    pub cipher_suite: Option<CipherSuite>,
    pub kea_group_name: Option<NamedGroup>,
    pub signature_scheme_name: Option<String>,
    pub alpn_protocol: Option<String>,
    pub certificate_chain_der: Arc<[Box<[u8]>]>,
    pub used_ech: bool,
}

impl TlsHandshakeInfo {
    fn from_connection(conn: &ClientConnection) -> Self {
        let protocol_version = conn.protocol_version();
        let cipher_suite = conn.negotiated_cipher_suite().map(|suite| suite.suite());
        let kea_group_name = conn
            .negotiated_key_exchange_group()
            .map(|group| group.name());
        let certificate_chain_der: Arc<[Box<[u8]>]> = conn
            .peer_certificates()
            .map(|certs| {
                certs
                    .iter()
                    .map(|cert| cert.as_ref().to_vec().into_boxed_slice())
                    .collect()
            })
            .unwrap_or_else(|| Arc::from([]));
        let alpn_protocol = conn
            .alpn_protocol()
            .map(|proto| String::from_utf8_lossy(proto).into_owned());
        let used_ech = matches!(conn.ech_status(), EchStatus::Accepted);

        Self {
            protocol_version,
            cipher_suite,
            kea_group_name,
            signature_scheme_name: None,
            alpn_protocol,
            certificate_chain_der,
            used_ech,
        }
    }
}

impl<T> InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn from_maybe_https_stream(
        stream: MaybeHttpsStream<T>,
        connection_timing_info: ConnectionTimingInfo,
    ) -> Self {
        match stream {
            MaybeHttpsStream::Http(inner) => Self {
                inner: MaybeHttpsStream::Http(inner),
                tls_info: RefCell::new(None),
                connection_timing_info,
            },
            MaybeHttpsStream::Https(tls_stream) => {
                let (_tcp, tls) = tls_stream.inner().get_ref();
                let tls_info = TlsHandshakeInfo::from_connection(tls);

                Self {
                    inner: MaybeHttpsStream::Https(tls_stream),
                    tls_info: RefCell::new(Some(tls_info)),
                    connection_timing_info,
                }
            },
        }
    }
}

impl<T> Connection for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn connected(&self) -> Connected {
        let connected = match &self.inner {
            MaybeHttpsStream::Http(stream) => stream.connected(),
            MaybeHttpsStream::Https(stream) => {
                let (tcp, tls) = stream.inner().get_ref();
                if tls.alpn_protocol() == Some(ALPN_H2.as_bytes()) {
                    tcp.inner().connected().negotiated_h2()
                } else {
                    tcp.inner().connected()
                }
            },
        };
        let connected = connected.extra(self.connection_timing_info.clone());
        if let Some(info) = self.tls_info.borrow_mut().take() {
            connected.extra(info)
        } else {
            connected
        }
    }
}

impl<T> hyper::rt::Read for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<T> hyper::rt::Write for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

impl<T> Service<Destination> for InstrumentedConnector<T>
where
    T: Service<Destination>,
    T::Response: Connection + hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    T::Future: Send + 'static,
    T::Error: Into<BoxError>,
{
    type Response = InstrumentedStream<T::Response>;
    type Error = BoxError;
    type Future = std::pin::Pin<
        Box<dyn Future<Output = Result<InstrumentedStream<T::Response>, BoxError>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Destination) -> Self::Future {
        // From: <https://fetch.spec.whatwg.org/#concept-connection-obtain>
        // Step 3. Let timingInfo be a new connection timing info.

        // From: <https://fetch.spec.whatwg.org/#create-a-connection>
        // Step 1. Set timingInfo's connection start time to the unsafe shared current time.
        //
        // TODO: Revisit when domain lookup start and end are implemented. Fetch
        // performs domain lookup before setting the connection start time, but the
        // inner connector performs DNS here, so this timestamp currently includes it.
        let connection_timing_info = ConnectionTimingInfo {
            // Fetch defaults these to 0 until their steps run.
            domain_lookup_start_time: None,
            connection_start_time: Some(CrossProcessInstant::now()),
            connection_end_time: None,
            secure_connection_start_time: None,
        };
        let future = self.inner.call(dst);
        Box::pin(async move {
            let stream = future.await.map_err(|error| -> BoxError { error })?;
            Ok(InstrumentedStream::from_maybe_https_stream(
                stream,
                connection_timing_info,
            ))
        })
    }
}

pub type Connector = InstrumentedConnector<ServoHttpConnector>;
pub type TlsConfig = ClientConfig;

const MAX_FAILING_CERTS: usize = 64;
const MAX_CERT_OVERRIDES: usize = 256;

#[derive(Clone, Debug, Default)]
struct CertificateErrorOverrideManagerInternal {
    /// A mapping of certificates and their hosts, which have seen certificate errors.
    /// Bounded to `MAX_FAILING_CERTS` so failed WS/retry/aborted TLS handshakes cannot
    /// retain certificates unboundedly.
    certificates_failing_to_verify: FxHashMap<ServerName<'static>, CertificateDer<'static>>,
    failing_cert_order: VecDeque<ServerName<'static>>,
    /// A deduplicated set of certificates that should be accepted despite encountering
    /// verification errors.
    overrides: FxHashSet<Box<[u8]>>,
}

/// This data structure is used to track certificate verification errors and overrides.
/// It tracks:
///  - A bounded map of [Certificate]s with verification errors mapped by their [ServerName]
///  - A deduplicated set of [Certificate]s for which to ignore verification errors.
#[derive(Clone, Debug, Default)]
pub struct CertificateErrorOverrideManager(Arc<Mutex<CertificateErrorOverrideManagerInternal>>);

impl CertificateErrorOverrideManager {
    pub fn new() -> Self {
        Self(Default::default())
    }

    /// Add a certificate to this manager's set of certificates for which to ignore
    /// validation errors.
    pub fn add_override(&self, certificate: &CertificateDer<'static>) {
        let mut inner = self.0.lock();
        if inner.overrides.len() >= MAX_CERT_OVERRIDES &&
            !inner.overrides.contains(certificate.as_ref())
        {
            return;
        }
        inner
            .overrides
            .insert(certificate.as_ref().to_vec().into_boxed_slice());
    }

    /// Given the a string representation of a sever host name, remove information about
    /// a [Certificate] with verification errors. If a certificate with
    /// verification errors was found, return it, otherwise None.
    pub(crate) fn remove_certificate_failing_verification(
        &self,
        host: &str,
    ) -> Option<CertificateDer<'static>> {
        let server_name = match ServerName::try_from(host) {
            Ok(name) => name.to_owned(),
            Err(error) => {
                warn!("Could not convert host string into RustTLS ServerName: {error:?}");
                return None;
            },
        };
        let mut inner = self.0.lock();
        let removed = inner.certificates_failing_to_verify.remove(&server_name);
        if removed.is_some() {
            inner.failing_cert_order.retain(|name| name != &server_name);
        }
        removed
    }
}

#[derive(Clone, Debug, Default)]
pub enum CACertificates<'de> {
    #[default]
    Default,
    Override(Vec<CertificateDer<'de>>),
}

/// Create a [TlsConfig] to use for managing a HTTP connection. This currently creates
/// a rustls [ClientConfig].
///
/// When `ignore_certificate_errors` is true, only certificate validation errors are
/// ignored; errors unrelated to certificate validation still fail the connection. This
/// is used when running the WPT tests, because rustls currently rejects the WPT certificiate.
/// See <https://github.com/servo/servo/issues/30080>
#[servo_tracing::instrument(skip_all)]
pub fn create_tls_config(
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
) -> TlsConfig {
    let verifier = CertificateVerificationOverrideVerifier::new(
        ca_certificates,
        ignore_certificate_errors,
        override_manager,
    );
    // TODO: After <https://github.com/rustls/rustls-platform-verifier/pull/204> is merged,
    // `dangerous` can be removed.
    rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth()
}

#[derive(Clone)]
struct TokioExecutor {}

impl<F> Executor<F> for TokioExecutor
where
    F: Future<Output = ()> + 'static + std::marker::Send,
{
    fn execute(&self, fut: F) {
        spawn_task(fut);
    }
}

static CRYPTO_PROVIDER_CACHE: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    CryptoProvider::get_default()
        .cloned()
        // The embedder should have initialized the default crypto provider before
        // initializing servo, so this should never fail.
        .unwrap_or_else(|| {
            #[cfg(feature = "aws-lc-rs")]
            {
                warn!("Default crypto provider not initialized before first access in connector.");
                Arc::new(rustls::crypto::aws_lc_rs::default_provider())
            }
            #[cfg(not(feature = "aws-lc-rs"))]
            {
                panic!("Default crypto provider not initialized before first access in connector.");
            }
        })
});

/// A cache for the default rustls platform verifier.
///
/// Instantiating a new verifier can be expensive, since it can read through all certificates:
/// <https://github.com/rustls/rustls-platform-verifier/blob/996b1c903491641b17b3c9afb65d1352f6fc6b76/rustls-platform-verifier/src/verification/others.rs#L92>
static RUSTLS_PLATFORM_VERIFIER_CACHE: LazyLock<Arc<rustls_platform_verifier::Verifier>> =
    LazyLock::new(|| {
        Arc::new(
            rustls_platform_verifier::Verifier::new(CRYPTO_PROVIDER_CACHE.clone())
                .expect("Could not initialize platform certificate verifier"),
        )
    });

static WEBPKI_VERIFIER_CACHE: LazyLock<Arc<dyn ServerCertVerifier>> = LazyLock::new(|| {
    let root_store =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::client::WebPkiServerVerifier::builder_with_provider(
        root_store.into(),
        CRYPTO_PROVIDER_CACHE.clone(),
    )
    .build()
    .expect("Could not initialize webpki certificate verifier.") as Arc<dyn ServerCertVerifier>
});

/// Prewarm the TLS stack to speed up the first connection
///
/// Currently, this force-seeds the crypto provider (from aws_lc_rs),
/// which on my system takes around 30-50ms according to samply, spent in
/// `tree_jitter_initialize_once`. If we don't call this function, then
/// the initialization will happen much later, on a tokio runtime thread.
/// The returned handle must be joined when servo exits, since aws-lc will abort
/// if the seed happens after it's destructors ran, which can happen in fast runs.
#[inline]
pub fn prewarm_tls() -> Option<JoinHandle<()>> {
    #[servo_tracing::instrument]
    fn prewarm_tls_impl() {
        let mut sink = [0u8; 32];
        // The first access can be slow, if the provider needs to gather entropy.
        let _ = CRYPTO_PROVIDER_CACHE.secure_random.fill(&mut sink);
        // Note: We don't need to explicitly force initialize RUSTLS_PLATFORM_VERIFIER_CACHE,
        // since the resource manager thread will do that during startup.
    }

    match std::thread::Builder::new()
        .name("Net-TLS-prewarm".into())
        .spawn(prewarm_tls_impl)
    {
        Ok(handle) => Some(handle),
        Err(error) => {
            warn!("Failed to spawn thread to prewarm TLS: {error:?}");
            None
        },
    }
}

#[derive(Debug)]
struct CertificateVerificationOverrideVerifier {
    main_verifier: Arc<dyn ServerCertVerifier>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
}

impl CertificateVerificationOverrideVerifier {
    fn new(
        ca_certficates: CACertificates<'static>,
        ignore_certificate_errors: bool,
        override_manager: CertificateErrorOverrideManager,
    ) -> Self {
        // From <https://github.com/rustls/rustls-platform-verifier/blob/main/README.md>:
        // > Some manual setup is required, outside of cargo, to use this crate on
        // > Android. In order to use Android's certificate verifier, the crate needs to
        // > call into the JVM. A small Kotlin component must be included in your app's
        // > build to support rustls-platform-verifier.
        //
        // Since we cannot count on embedders to do this setup, just stick with webpki roots
        // on Android.
        let use_webpki_roots = cfg!(target_os = "android") || pref!(network_use_webpki_roots);
        let main_verifier = if !use_webpki_roots {
            let verifier = match ca_certficates {
                CACertificates::Default => RUSTLS_PLATFORM_VERIFIER_CACHE.clone(),
                // Android doesn't support `Verifier::new_with_extra_roots`, but currently Android
                // never uses the platform verifier at all.
                CACertificates::Override(_certificates) => {
                    #[cfg(target_os = "android")]
                    unreachable!("Android should always use the WebPKI verifier.");
                    #[cfg(not(target_os = "android"))]
                    {
                        let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
                            _certificates,
                            CRYPTO_PROVIDER_CACHE.clone(),
                        )
                        .expect("Could not initialize platform certificate verifier");
                        Arc::new(verifier)
                    }
                },
            };
            verifier as Arc<dyn ServerCertVerifier>
        } else {
            match ca_certficates {
                CACertificates::Default => WEBPKI_VERIFIER_CACHE.clone(),
                CACertificates::Override(certificates) => {
                    let mut root_store = rustls::RootCertStore::from_iter(
                        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                    );
                    for certificate in certificates {
                        if root_store.add(certificate).is_err() {
                            log::error!("Could not add an override certificate.");
                        }
                    }
                    rustls::client::WebPkiServerVerifier::builder_with_provider(
                        root_store.into(),
                        CRYPTO_PROVIDER_CACHE.clone(),
                    )
                    .build()
                    .expect("Could not initialize platform certificate verifier.")
                        as Arc<dyn ServerCertVerifier>
                },
            }
        };

        Self {
            main_verifier,
            ignore_certificate_errors,
            override_manager,
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for CertificateVerificationOverrideVerifier {
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.main_verifier.supported_verify_schemes()
    }

    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let error = match self.main_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };

        // Only ignore errors caused by certificate validation itself. Other errors (e.g.
        // protocol errors, or the peer not presenting any certificate) mean the connection
        // is broken and must not be downgraded to a success.
        if self.ignore_certificate_errors &&
            matches!(
                error,
                rustls::Error::InvalidCertificate(_) | rustls::Error::InvalidCertRevocationList(_)
            )
        {
            warn!("Ignoring certficate error: {error:?}");
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }

        // If there's an override for this certificate, just accept it; otherwise record
        // the failing certificate under the same lock acquisition, bounded to `MAX_FAILING_CERTS`.
        let mut inner = self.override_manager.0.lock();
        if inner.overrides.contains(end_entity.as_ref()) {
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        let owned_name = server_name.to_owned();
        if let Some(existing) = inner.certificates_failing_to_verify.get_mut(&owned_name) {
            *existing = end_entity.clone().into_owned();
        } else {
            while inner.certificates_failing_to_verify.len() >= MAX_FAILING_CERTS {
                if let Some(oldest) = inner.failing_cert_order.pop_front() {
                    inner.certificates_failing_to_verify.remove(&oldest);
                } else {
                    break;
                }
            }
            inner.failing_cert_order.push_back(owned_name.clone());
            inner
                .certificates_failing_to_verify
                .insert(owned_name, end_entity.clone().into_owned());
        }
        Err(error)
    }
}

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;

#[derive(Debug)]
/// The error type for the MaybeProxyConnector
pub enum ConnectionError {
    HttpError(BoxError),
    // It looks like currently the type is not exported.
    ProxyError(BoxError),
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ConnectionError::HttpError(error) => error.source(),
            ConnectionError::ProxyError(error) => error.source(),
        }
    }
}

#[derive(Clone)]
/// A proxy connector. This will automatically open a proxy connection if the uri matches the proxy uri.
/// Also respects 'no_proxy'.
pub struct ProxyConnector {
    /// A client without proxy for `no_proxy` matches.
    client: ServoHttpConnector,
    /// Matcher to see if we should forward to the proxy or not.
    matcher: std::sync::Arc<hyper_util::client::proxy::matcher::Matcher>,
}

impl ProxyConnector {
    fn new(allow_local: bool) -> Self {
        let matcher_builder = hyper_util::client::proxy::matcher::Matcher::builder()
            .http(servo_config::pref!(network_http_proxy_uri))
            .https(servo_config::pref!(network_https_proxy_uri))
            .no(servo_config::pref!(network_http_no_proxy));
        ProxyConnector {
            client: ServoHttpConnector::new(allow_local),
            matcher: std::sync::Arc::new(matcher_builder.build()),
        }
    }
}

// Just forward everything to the inner type except that we modify the errors returned.
impl Service<Destination> for ProxyConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.client
            .poll_ready(cx)
            .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)))
    }

    fn call(&mut self, req: Destination) -> Self::Future {
        match self.matcher.intercept(&req) {
            Some(intercept) => {
                let mut tunnel = Tunnel::new(intercept.uri().clone(), self.client.clone());
                let final_tunnel = if let Some(auth) = intercept.basic_auth() {
                    tunnel.with_auth(auth.clone())
                } else {
                    tunnel
                }
                .call(req)
                .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)));
                Box::pin(final_tunnel)
            },
            None => Box::pin(
                self.client
                    .call(req)
                    .map_err(|error| ConnectionError::ProxyError(BoxError::from(error))),
            ),
        }
    }
}

pub type ServoClient = Client<InstrumentedConnector<ProxyConnector>, BoxedBody>;

pub fn create_http_client(tls_config: TlsConfig) -> ServoClient {
    create_http_client_with_local_access(tls_config, false)
}

/// Like [`create_http_client`], with the local-access guard either kept
/// (`allow_local == false`, the default) or lifted for this client only. The
/// network thread keeps one client of each kind and picks per request, as
/// decided by `local_network_access::may_reach_local_network`.
pub fn create_http_client_with_local_access(
    tls_config: TlsConfig,
    allow_local: bool,
) -> ServoClient {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls_config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(ProxyConnector::new(allow_local));

    Client::builder(TokioExecutor {})
        .http1_title_case_headers(true)
        // The default 16 KiB size is insufficient for certain sites like YouTube
        .http2_max_header_list_size(HTTP2_MAX_HEADER_LIST_SIZE)
        // This is necessary to allow hyper to perform various background tasks for HTTP/2.
        .timer(TokioTimer::new())
        // This is necessary for hyper to reap unused idle keep-alive connections.
        .pool_timer(TokioTimer::new())
        // Other browsers control the maximum connections per host, tyipcally set to 6, but hyper
        // does not allow controlling this directly. Until we have code to manually do that, this
        // limit controls the maximum idle connections per host, which we still don't want to grow
        // without bound.
        .pool_max_idle_per_host(6)
        .build(InstrumentedConnector::from(connector))
}
