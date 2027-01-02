/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim) spike: a pure-Rust WebRTC backend behind the existing
//! `WebRtcControllerBackend` trait, roadmap item 6 in
//! `docs/timpim-rust-gpu-roadmap.md`.
//!
//! Stack choice: str0m (sans-IO, synchronous) over webrtc-rs. The trait
//! is driven synchronously from the single blocking mpsc thread in
//! `servo_media_webrtc::thread`, so str0m's `handle_input`/`poll_output`
//! loop maps onto it without a new async runtime; webrtc-rs is
//! tokio-coupled and would need a dedicated runtime plus a
//! sync-callback bridge, with a much larger dependency tree to clear
//! `deny.toml`'s multiple-versions rule.
//!
//! Mapping (trait -> str0m):
//! - `create_offer`/`create_answer`: `Rtc::sdp_api()`
//!   `add_channel_with_config` + apply / accept_answer, answer from
//!   `accept_offer`. DTLS is invisible at this layer: str0m generates a
//!   self-signed cert and the fingerprint rides inside the SDP it
//!   produces. Only the first ever data channel produces an SdpOffer
//!   (str0m 0.24.1, `SdpApi::apply`); later channels open without a
//!   negotiation and `apply()` returns `None`, which the engine answers
//!   with the current offer instead of failing.
//! - `set_remote_description`: `accept_offer`/`accept_answer` on the
//!   parsed SDP; the completion callback fires after a successful apply
//!   (the stub this replaces dropped it).
//! - `set_local_description`: validated against the pending local
//!   description (JSEP state is implicit in str0m); pranswer/rollback
//!   return `WebRtcError::Backend` in this spike.
//! - `add_ice_candidate`: parsed here, then `add_remote_candidate`.
//!   Local candidates and state changes come back out through the
//!   existing `InternalEvent` variants and `WebRtcSignaller`, exactly
//!   like the retired GStreamer controller did.
//! - Data channels: servo-side ids are allocated monotonically here
//!   (the stub returned `Ok(0)` for every channel) and mapped to str0m
//!   `ChannelId`s inside the engine; `create_data_channel` never errors
//!   because script `expect()`s it. The full `DataChannelInit` (ordered,
//!   reliability, protocol, out-of-band negotiated id) rides along and
//!   is applied through str0m's `SdpApi::add_channel_with_config`.
//!   str0m 0.24.1 exposes no local channel-close API, so a local close
//!   only forgets the mapping and reports `Close` to script, while
//!   remote-initiated closes arrive as `Event::ChannelClose`.
//! - Connection teardown: str0m's `Event::Closed` (remote DTLS/SCTP
//!   shutdown) maps to servo's terminal `IceConnectionState::Closed`;
//!   str0m 0.24.1 has no `Failed` ICE state, so that servo state stays
//!   unreachable until phase 2 adds its own failure policy.
//! - `add_stream` stays `Ok(())`: phase 1 is datachannel-only, and
//!   `servo-media-streams` exposes no encoded packets to feed RTP yet.
//!
//! The engine runs on its own UDP pump thread because the closed
//! `InternalEvent` enum has no packet or timer variant; the trait
//! methods below only exchange commands/replies with that thread. The
//! real str0m engine sits behind the `str0m` cargo feature so the
//! default build is unchanged; without it a placeholder engine still
//! exercises the full plumbing (SDP/ICE parsing, callbacks, signaling
//! states, channel registry) but has no DTLS/SCTP transport, so its SDP
//! carries a zeroed fingerprint and channel writes are dropped.

#[cfg(feature = "str0m")]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(any(test, not(feature = "str0m")))]
use std::collections::VecDeque;
use std::hash::{BuildHasherDefault, Hasher};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Minimal zero-dependency FxHasher so `servo-webrtc` avoids SipHash overhead
/// on internal integer channel IDs without modifying `Cargo.toml` / `Cargo.lock`.
#[derive(Default)]
struct FxHasher(u64);

impl FxHasher {
    const K: u64 = 0x517cc1b727220a95;

    #[inline]
    fn add_to_hash(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            self.add_to_hash(u64::from_ne_bytes(bytes[..8].try_into().unwrap()));
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            self.add_to_hash(u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64);
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            self.add_to_hash(u16::from_ne_bytes(bytes[..2].try_into().unwrap()) as u64);
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_to_hash(b as u64);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }
}

#[cfg(feature = "str0m")]
type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;

use servo_media_streams::registry::MediaStreamId;
use servo_media_webrtc::datachannel::{
    DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage,
};
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    BundlePolicy, GatheringState, IceCandidate, IceConnectionState, SdpType, SessionDescription,
    SignalingState, WebRtcController, WebRtcControllerBackend, WebRtcDataChannelResult,
    WebRtcError, WebRtcResult, WebRtcSignaller,
};

/// The pieces of a remote SDP blob this spike needs. Full SDP semantics
/// belong to str0m; this parser rejects garbage before it reaches the
/// engine and drives signaling bookkeeping. Every build consumes it in
/// `Str0mController::set_description` (validation + diagnostics before
/// the pump roundtrip); the placeholder engine additionally reads
/// `setup` and `candidates` from the parsed result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SdpInfo {
    pub session_id: Option<String>,
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    /// e.g. `sha-256 AA:BB:...` from `a=fingerprint:`.
    pub fingerprint: Option<String>,
    pub setup: Option<String>,
    pub mids: Vec<String>,
    pub has_datachannel: bool,
    pub has_audio: bool,
    pub has_video: bool,
    /// Non-trickle candidates embedded as `a=candidate:` lines.
    pub candidates: Vec<String>,
    pub end_of_candidates: bool,
}

impl SdpInfo {
    pub(crate) fn parse(sdp: &str) -> Result<SdpInfo, String> {
        let mut info = SdpInfo::default();
        let mut saw_version = false;
        for raw_line in sdp.lines() {
            let line = raw_line.trim_end_matches('\r').trim();
            if line.is_empty() {
                continue;
            }
            if !saw_version {
                if line != "v=0" {
                    return Err(format!("SDP does not start with v=0: {line:?}"));
                }
                saw_version = true;
                continue;
            }
            if let Some(origin) = line.strip_prefix("o=") {
                info.session_id = origin.split_whitespace().nth(1).map(str::to_owned);
            } else if let Some(media) = line.strip_prefix("m=") {
                let kind = media.split_whitespace().next().unwrap_or("");
                match kind {
                    "application" => {
                        info.has_datachannel =
                            media.contains("DTLS/SCTP") || media.contains("webrtc-datachannel");
                    },
                    "audio" => info.has_audio = true,
                    "video" => info.has_video = true,
                    _ => {},
                }
            } else if let Some(value) = line.strip_prefix("a=ice-ufrag:") {
                info.ice_ufrag = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("a=ice-pwd:") {
                info.ice_pwd = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("a=fingerprint:") {
                info.fingerprint = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("a=setup:") {
                info.setup = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("a=mid:") {
                info.mids.push(value.to_owned());
            } else if let Some(value) = line.strip_prefix("a=candidate:") {
                info.candidates.push(value.to_owned());
            } else if line == "a=end-of-candidates" {
                info.end_of_candidates = true;
            }
        }
        if !saw_version {
            return Err("empty SDP".to_owned());
        }
        Ok(info)
    }
}

/// One parsed `candidate:` attribute (RFC 8445 section 5.1 grammar,
/// reduced to the fields the WPT `candidate-exchange` checks probe).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedIceCandidate {
    pub foundation: String,
    pub component: u32,
    pub protocol: String,
    pub priority: u32,
    pub address: String,
    pub port: u16,
    pub cand_type: String,
}

fn candidate_field<T: std::str::FromStr>(
    tokens: &[&str],
    index: usize,
    what: &str,
    raw: &str,
) -> Result<T, String> {
    tokens[index]
        .parse::<T>()
        .map_err(|_| format!("bad {what} in ICE candidate: {raw:?}"))
}

pub(crate) fn parse_ice_candidate(raw: &str) -> Result<ParsedIceCandidate, String> {
    let body = raw.trim();
    let body = body.strip_prefix("candidate:").unwrap_or(body);
    let tokens: Vec<&str> = body.split_whitespace().collect();
    if tokens.len() < 8 || tokens[6] != "typ" {
        return Err(format!("malformed ICE candidate: {raw:?}"));
    }
    Ok(ParsedIceCandidate {
        foundation: tokens[0].to_owned(),
        component: candidate_field(&tokens, 1, "component", raw)?,
        protocol: tokens[2].to_lowercase(),
        priority: candidate_field(&tokens, 3, "priority", raw)?,
        address: tokens[4].to_owned(),
        port: candidate_field(&tokens, 5, "port", raw)?,
        cand_type: tokens[7].to_owned(),
    })
}

/// Address to advertise in host candidates. The pump binds the
/// unspecified address, which is not a usable candidate; loopback keeps
/// the spike honest for same-machine peers. Real host candidates also
/// expose local IPs where browsers would use mDNS names — production
/// must revisit this before the pref can default on.
fn candidate_addr(local_addr: SocketAddr) -> SocketAddr {
    if local_addr.ip().is_unspecified() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_addr.port())
    } else {
        local_addr
    }
}

pub(crate) fn host_candidate(addr: SocketAddr) -> String {
    // Type-preference 126 (host) folded into the usual priority shape.
    format!(
        "candidate:1 1 udp 2122260223 {} {} typ host",
        addr.ip(),
        addr.port()
    )
}

fn copy_message(message: &DataChannelMessage) -> DataChannelMessage {
    match message {
        DataChannelMessage::Text(text) => DataChannelMessage::Text(text.clone()),
        DataChannelMessage::Binary(bytes) => DataChannelMessage::Binary(bytes.clone()),
    }
}

/// Snapshot of `DataChannelInit` (not `Clone`) for the pump thread.
/// The str0m engine turns it into a `ChannelConfig` via
/// `SdpApi::add_channel_with_config`; the placeholder engine only logs
/// it (no transport to configure).
#[derive(Clone, Debug)]
struct ChannelParams {
    label: String,
    ordered: bool,
    max_packet_life_time: Option<u16>,
    max_retransmits: Option<u16>,
    protocol: String,
    negotiated: bool,
    id: Option<u16>,
}

impl ChannelParams {
    fn from_init(init: &DataChannelInit) -> ChannelParams {
        ChannelParams {
            label: init.label.clone(),
            ordered: init.ordered,
            max_packet_life_time: init.max_packet_life_time,
            max_retransmits: init.max_retransmits,
            protocol: init.protocol.clone(),
            negotiated: init.negotiated,
            id: init.id,
        }
    }
}

/// States the pump produces and the RTC thread forwards to the
/// signaller when the payload-less `InternalEvent::Update*State`
/// variants arrive — the same re-read-the-source trick the retired
/// GStreamer controller used with pipeline properties.
#[derive(Clone, Copy)]
struct SharedStates {
    signaling: SignalingState,
    gathering: GatheringState,
    ice: IceConnectionState,
}

impl Default for SharedStates {
    fn default() -> SharedStates {
        SharedStates {
            signaling: SignalingState::Stable,
            gathering: GatheringState::New,
            ice: IceConnectionState::New,
        }
    }
}

type Shared = Arc<Mutex<SharedStates>>;

// Without the str0m feature several variants have no producer yet.
#[cfg_attr(not(feature = "str0m"), expect(dead_code))]
enum EngineEvent {
    LocalCandidate(String),
    GatheringComplete,
    IceConnectionState(IceConnectionState),
    RemoteChannel {
        servo_id: DataChannelId,
    },
    ChannelOpen {
        servo_id: DataChannelId,
    },
    ChannelData {
        servo_id: DataChannelId,
        message: DataChannelMessage,
    },
    ChannelClosed {
        servo_id: DataChannelId,
    },
}

/// Sans-IO engine contract, shaped after str0m's
/// mutate-then-drain-`poll_output` loop. Keeping str0m itself behind
/// this trait confines every upstream API change to one impl.
trait Engine: Send {
    fn configure(&mut self, stun_server: &str, policy: BundlePolicy);
    fn create_offer(&mut self) -> Result<String, String>;
    fn create_answer(&mut self) -> Result<String, String>;
    fn set_local(&mut self, type_: SdpType, sdp: &str) -> Result<(), String>;
    fn set_remote(&mut self, type_: SdpType, sdp: &str) -> Result<(), String>;
    fn add_remote_candidate(&mut self, candidate: &str) -> Result<(), String>;
    fn add_channel(&mut self, servo_id: DataChannelId, params: &ChannelParams);
    fn write_channel(
        &mut self,
        servo_id: DataChannelId,
        message: &DataChannelMessage,
    ) -> Result<(), String>;
    fn close_channel(&mut self, servo_id: DataChannelId);
    fn handle_packet(&mut self, source: SocketAddr, data: &[u8], now: Instant);
    fn handle_timeout(&mut self, now: Instant);
    fn poll_transmit(&mut self, out: &mut Vec<(SocketAddr, Vec<u8>)>);
    fn poll_events(&mut self, out: &mut Vec<EngineEvent>);
    fn next_timeout(&self) -> Option<Duration>;
}

/// FNV-1a over time + pid: enough entropy for spike session ids and
/// ICE credentials without a rand dependency. The str0m engine does
/// not use this; its credentials come from str0m itself.
#[cfg(any(test, not(feature = "str0m")))]
fn spike_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut hash = 0xcbf29ce484222325_u64 ^ nanos ^ (std::process::id() as u64);
    for byte in nanos.to_le_bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Placeholder fingerprints must never be mistaken for a real DTLS
/// identity: an all-zero sha-256 makes the WPT
/// `dtls-fingerprint-validation` expectation (connection fails) the
/// honest outcome until the `str0m` feature provides a real cert.
#[cfg(any(test, not(feature = "str0m")))]
const PLACEHOLDER_FINGERPRINT: &str = "sha-256 00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:\
     00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00";

/// Default-feature engine: real SDP/ICE/signaling bookkeeping, no
/// transport. It exists so the controller, pump, and script-facing
/// behavior can be developed and unit-tested before the str0m version
/// is pinned by the integration compile.
#[cfg(any(test, not(feature = "str0m")))]
struct PlaceholderEngine {
    local_addr: SocketAddr,
    session_id: String,
    ice_ufrag: String,
    ice_pwd: String,
    stun_server: String,
    channels: Vec<(DataChannelId, ChannelParams)>,
    pending_local: Option<(SdpType, String)>,
    local_description: Option<(SdpType, String)>,
    remote_description: Option<(SdpType, SdpInfo)>,
    remote_candidates: Vec<ParsedIceCandidate>,
    events: VecDeque<EngineEvent>,
    candidate_emitted: bool,
}

#[cfg(any(test, not(feature = "str0m")))]
impl PlaceholderEngine {
    fn new(local_addr: SocketAddr) -> PlaceholderEngine {
        let seed = spike_seed();
        PlaceholderEngine {
            local_addr,
            // WPT jsep-initial-offer requires sess-id < 2^63-ish range
            // parsable by JS; keep the seed in i64-positive territory.
            session_id: (seed >> 1).to_string(),
            ice_ufrag: format!("{seed:08x}")[..8].to_owned(),
            ice_pwd: format!("{seed:016x}{seed:08x}"),
            stun_server: String::new(),
            channels: Vec::new(),
            pending_local: None,
            local_description: None,
            remote_description: None,
            remote_candidates: Vec::new(),
            events: VecDeque::new(),
            candidate_emitted: false,
        }
    }

    fn build_sdp(&self, setup: &str) -> String {
        // Phase 1 is datachannel-only, so the offer/answer always
        // carries exactly one bundled application m-line.
        let mut sdp = String::new();
        sdp.push_str("v=0\r\n");
        sdp.push_str(&format!("o=- {} 2 IN IP4 127.0.0.1\r\n", self.session_id));
        sdp.push_str("s=-\r\n");
        sdp.push_str("t=0 0\r\n");
        sdp.push_str("a=group:BUNDLE 0\r\n");
        sdp.push_str("a=extmap-allow-mixed\r\n");
        sdp.push_str("m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n");
        sdp.push_str("c=IN IP4 0.0.0.0\r\n");
        sdp.push_str(&format!("a=ice-ufrag:{}\r\n", self.ice_ufrag));
        sdp.push_str(&format!("a=ice-pwd:{}\r\n", self.ice_pwd));
        sdp.push_str("a=ice-options:trickle\r\n");
        sdp.push_str(&format!("a=fingerprint:{PLACEHOLDER_FINGERPRINT}\r\n"));
        sdp.push_str(&format!("a=setup:{setup}\r\n"));
        sdp.push_str("a=mid:0\r\n");
        sdp.push_str("a=sctp-port:5000\r\n");
        sdp.push_str("a=max-message-size:262144\r\n");
        sdp
    }

    fn queue_host_candidate(&mut self) {
        if self.candidate_emitted {
            return;
        }
        self.candidate_emitted = true;
        self.events
            .push_back(EngineEvent::LocalCandidate(host_candidate(candidate_addr(
                self.local_addr,
            ))));
        self.events.push_back(EngineEvent::GatheringComplete);
    }
}

#[cfg(any(test, not(feature = "str0m")))]
impl Engine for PlaceholderEngine {
    fn configure(&mut self, stun_server: &str, _policy: BundlePolicy) {
        // `configure` carries a single STUN URI and no TURN
        // credentials; the placeholder never leaves loopback, so the
        // value is only recorded for the str0m engine to consume.
        self.stun_server = stun_server.to_owned();
        log::debug!(
            "webrtc spike: placeholder configure stun={:?}",
            self.stun_server
        );
    }

    fn create_offer(&mut self) -> Result<String, String> {
        let sdp = self.build_sdp("actpass");
        self.pending_local = Some((SdpType::Offer, sdp.clone()));
        self.queue_host_candidate();
        Ok(sdp)
    }

    fn create_answer(&mut self) -> Result<String, String> {
        let Some((SdpType::Offer, remote)) = &self.remote_description else {
            return Err("create_answer without a remote offer".to_owned());
        };
        let setup = match remote.setup.as_deref() {
            Some("active") => "passive",
            _ => "active",
        };
        let sdp = self.build_sdp(setup);
        self.pending_local = Some((SdpType::Answer, sdp.clone()));
        self.queue_host_candidate();
        Ok(sdp)
    }

    fn set_local(&mut self, type_: SdpType, sdp: &str) -> Result<(), String> {
        match type_ {
            SdpType::Offer | SdpType::Answer => {
                // Lenient spike check: a mismatch with the pending
                // description is logged, not rejected, because script
                // does not validate signaling state yet and rejecting
                // here would regress cases the stub silently accepted.
                if let Some((pending_type, _)) = &self.pending_local {
                    if *pending_type != type_ {
                        log::warn!(
                            "webrtc spike: set_local_description {type_:?} \
                             does not match pending {pending_type:?}"
                        );
                    }
                }
                self.pending_local = None;
                self.local_description = Some((type_, sdp.to_owned()));
                Ok(())
            },
            SdpType::Pranswer | SdpType::Rollback => Err(format!(
                "{} is not supported by the str0m spike yet",
                type_.as_str()
            )),
        }
    }

    fn set_remote(&mut self, type_: SdpType, sdp: &str) -> Result<(), String> {
        match type_ {
            SdpType::Offer | SdpType::Answer => {
                let info = SdpInfo::parse(sdp)?;
                log::debug!("webrtc spike: parsed remote SDP {info:?}");
                for raw in &info.candidates {
                    self.remote_candidates.push(parse_ice_candidate(raw)?);
                }
                log::debug!(
                    "webrtc spike: remote {type_:?} applied ({} candidates known, \
                     local description: {:?})",
                    self.remote_candidates.len(),
                    self.local_description.as_ref().map(|(type_, _)| type_)
                );
                self.remote_description = Some((type_, info));
                Ok(())
            },
            SdpType::Pranswer | SdpType::Rollback => Err(format!(
                "{} is not supported by the str0m spike yet",
                type_.as_str()
            )),
        }
    }

    fn add_remote_candidate(&mut self, candidate: &str) -> Result<(), String> {
        if candidate.trim().is_empty() {
            return Ok(()); // end-of-candidates signal
        }
        let parsed = parse_ice_candidate(candidate)?;
        log::debug!("webrtc spike: remote candidate {parsed:?}");
        self.remote_candidates.push(parsed);
        Ok(())
    }

    fn add_channel(&mut self, servo_id: DataChannelId, params: &ChannelParams) {
        // Log the full init so placeholder debugging shows exactly what
        // the str0m build would configure: this engine carries no
        // transport, so the params exist only for the record here.
        log::debug!(
            "webrtc spike: placeholder channel {servo_id} label={:?} ordered={} \
             max_packet_life_time={:?} max_retransmits={:?} protocol={:?} \
             negotiated={} id={:?}",
            params.label,
            params.ordered,
            params.max_packet_life_time,
            params.max_retransmits,
            params.protocol,
            params.negotiated,
            params.id,
        );
        self.channels.push((servo_id, params.clone()));
    }

    fn write_channel(
        &mut self,
        servo_id: DataChannelId,
        _message: &DataChannelMessage,
    ) -> Result<(), String> {
        if !self.channels.iter().any(|(id, _)| *id == servo_id) {
            return Err(format!("unknown data channel {servo_id}"));
        }
        log::warn!(
            "webrtc spike: dropping data channel message on {servo_id}; \
             no transport without the str0m feature"
        );
        Ok(())
    }

    fn close_channel(&mut self, servo_id: DataChannelId) {
        self.channels.retain(|(id, _)| *id != servo_id);
    }

    fn handle_packet(&mut self, source: SocketAddr, data: &[u8], _now: Instant) {
        log::debug!(
            "webrtc spike: ignoring {} UDP bytes from {source} (no transport)",
            data.len()
        );
    }

    fn handle_timeout(&mut self, _now: Instant) {}

    fn poll_transmit(&mut self, _out: &mut Vec<(SocketAddr, Vec<u8>)>) {}

    fn poll_events(&mut self, out: &mut Vec<EngineEvent>) {
        out.extend(self.events.drain(..));
    }

    fn next_timeout(&self) -> Option<Duration> {
        None
    }
}

/// Real sans-IO engine. Written against the pinned str0m 0.24.1 API
/// (with its `is` 0.11.1 ICE agent), cross-checked against docs.rs and
/// the upstream tag sources. All upstream surface lives in this module
/// alone; a version bump that drifts fails to compile here first.
#[cfg(feature = "str0m")]
mod str0m_engine {
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use servo_media_webrtc::datachannel::{DataChannelId, DataChannelMessage};
    use servo_media_webrtc::{BundlePolicy, IceConnectionState, SdpType};
    use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
    use str0m::channel::{ChannelConfig, ChannelId, Reliability};
    use str0m::net::{Protocol, Receive};
    use str0m::{Candidate, Event, Input, Output, Rtc};

    use super::{ChannelParams, Engine, EngineEvent, FxHashMap, candidate_addr, host_candidate};

    pub(super) struct Str0mEngine {
        rtc: Rtc,
        local_addr: SocketAddr,
        next_servo_id: Arc<AtomicUsize>,
        pending_offer: Option<SdpPendingOffer>,
        pending_answer_sdp: Option<String>,
        /// The most recent SdpOffer this engine produced. str0m only
        /// needs SDP for the first-ever data channel; script still
        /// expects an offer from every createOffer, so later
        /// `apply()` -> `None` rounds replay this blob.
        last_offer_sdp: Option<String>,
        pending_channels: Vec<(DataChannelId, ChannelParams)>,
        servo_to_str0m: FxHashMap<DataChannelId, ChannelId>,
        str0m_to_servo: FxHashMap<ChannelId, DataChannelId>,
        transmits: VecDeque<(SocketAddr, Vec<u8>)>,
        events: VecDeque<EngineEvent>,
        deadline: Option<Instant>,
        candidate_emitted: bool,
    }

    impl Str0mEngine {
        pub(super) fn new(
            local_addr: SocketAddr,
            next_servo_id: Arc<AtomicUsize>,
        ) -> Result<Str0mEngine, String> {
            let mut rtc = Rtc::new(Instant::now());
            let host = Candidate::host(candidate_addr(local_addr), Protocol::Udp)
                .map_err(|e| e.to_string())?;
            rtc.add_local_candidate(host);
            let mut engine = Str0mEngine {
                rtc,
                local_addr,
                next_servo_id,
                pending_offer: None,
                pending_answer_sdp: None,
                last_offer_sdp: None,
                pending_channels: Vec::new(),
                servo_to_str0m: FxHashMap::default(),
                str0m_to_servo: FxHashMap::default(),
                transmits: VecDeque::new(),
                events: VecDeque::new(),
                deadline: None,
                candidate_emitted: false,
            };
            engine.drain();
            Ok(engine)
        }

        fn queue_host_candidate(&mut self) {
            if self.candidate_emitted {
                return;
            }
            self.candidate_emitted = true;
            self.events
                .push_back(EngineEvent::LocalCandidate(host_candidate(candidate_addr(
                    self.local_addr,
                ))));
            self.events.push_back(EngineEvent::GatheringComplete);
        }

        /// Drain `poll_output` until str0m asks to be woken at its
        /// next deadline; the pump thread owns the actual socket.
        fn drain(&mut self) {
            loop {
                match self.rtc.poll_output() {
                    Ok(Output::Timeout(at)) => {
                        self.deadline = Some(at);
                        return;
                    },
                    Ok(Output::Transmit(transmit)) => {
                        self.transmits
                            .push_back((transmit.destination, transmit.contents.to_vec()));
                    },
                    Ok(Output::Event(event)) => self.handle_event(event),
                    Err(error) => {
                        log::warn!("webrtc spike: str0m poll_output failed: {error}");
                        return;
                    },
                }
            }
        }

        fn handle_event(&mut self, event: Event) {
            match event {
                Event::Connected => {
                    self.events.push_back(EngineEvent::IceConnectionState(
                        IceConnectionState::Connected,
                    ));
                },
                Event::IceConnectionStateChange(state) => {
                    use str0m::IceConnectionState as Str0mState;
                    // Every str0m 0.24.1 state (declared by its `is`
                    // 0.11.1 agent) is mapped explicitly: that enum has
                    // exactly these five variants with no Failed/Closed,
                    // so servo's Closed arrives as Event::Closed below
                    // and a new upstream state is a compile error here,
                    // not a silently swallowed Failed.
                    let state = match state {
                        Str0mState::New => IceConnectionState::New,
                        Str0mState::Checking => IceConnectionState::Checking,
                        Str0mState::Connected => IceConnectionState::Connected,
                        Str0mState::Completed => IceConnectionState::Completed,
                        Str0mState::Disconnected => IceConnectionState::Disconnected,
                    };
                    self.events
                        .push_back(EngineEvent::IceConnectionState(state));
                },
                Event::ChannelClose(channel_id) => {
                    // The remote closed the SCTP stream (str0m 0.24.1
                    // has no local close API, so this is the only
                    // source of true channel teardown): forget the
                    // mapping and tell script once.
                    if let Some(servo_id) = self.str0m_to_servo.remove(&channel_id) {
                        self.servo_to_str0m.remove(&servo_id);
                        self.events
                            .push_back(EngineEvent::ChannelClosed { servo_id });
                    }
                },
                Event::Closed => {
                    // Remote DTLS/SCTP shutdown is servo's terminal
                    // ICE/connection state.
                    self.events
                        .push_back(EngineEvent::IceConnectionState(IceConnectionState::Closed));
                },
                Event::ChannelOpen(channel_id, _label) => {
                    let servo_id = match self.str0m_to_servo.get(&channel_id) {
                        Some(id) => *id,
                        None => {
                            let servo_id = self.next_servo_id.fetch_add(1, Ordering::SeqCst);
                            self.str0m_to_servo.insert(channel_id, servo_id);
                            self.servo_to_str0m.insert(servo_id, channel_id);
                            self.events
                                .push_back(EngineEvent::RemoteChannel { servo_id });
                            servo_id
                        },
                    };
                    self.events.push_back(EngineEvent::ChannelOpen { servo_id });
                },
                Event::ChannelData(channel_data) => {
                    if let Some(servo_id) = self.str0m_to_servo.get(&channel_data.id).copied() {
                        let message = if channel_data.binary {
                            DataChannelMessage::Binary(channel_data.data)
                        } else {
                            DataChannelMessage::Text(
                                String::from_utf8_lossy(&channel_data.data).into_owned(),
                            )
                        };
                        self.events
                            .push_back(EngineEvent::ChannelData { servo_id, message });
                    }
                },
                _ => {},
            }
        }
    }

    /// Map a servo `DataChannelInit` snapshot onto str0m's channel
    /// configuration (`SdpApi::add_channel_with_config`, str0m 0.24.1).
    /// W3C's constructDataChannel makes `maxPacketLifeTime` and
    /// `maxRetransmits` mutually exclusive, but Servo's DOM converts
    /// both without checking (`rtcdatachannel.rs`), so a channel asking
    /// for both deterministically gets the retransmit budget.
    fn channel_config(servo_id: DataChannelId, params: &ChannelParams) -> ChannelConfig {
        let reliability = if let Some(retransmits) = params.max_retransmits {
            Reliability::MaxRetransmits { retransmits }
        } else if let Some(lifetime) = params.max_packet_life_time {
            Reliability::MaxPacketLifetime { lifetime }
        } else {
            Reliability::Reliable
        };
        let negotiated = if params.negotiated {
            match params.id {
                // Out-of-band negotiation rides on the explicit SCTP
                // stream id; str0m stores it as `negotiated`.
                Some(stream_id) => Some(stream_id),
                None => {
                    log::warn!(
                        "webrtc spike: channel {servo_id} negotiated out-of-band without an \
                         id; falling back to in-band DCEP"
                    );
                    None
                },
            }
        } else {
            None
        };
        ChannelConfig {
            label: params.label.clone(),
            ordered: params.ordered,
            reliability,
            negotiated,
            protocol: params.protocol.clone(),
        }
    }

    impl Engine for Str0mEngine {
        fn configure(&mut self, stun_server: &str, _policy: BundlePolicy) {
            // TODO(integration): srflx gathering needs a STUN binding
            // exchange over the pump socket (str0m accepts the
            // resulting candidate via add_local_candidate); a single
            // credential-less URI from `configure` is all the trait
            // provides, so TURN stays out of the spike.
            log::debug!("webrtc spike: str0m configure stun={stun_server:?} (not yet used)");
        }

        fn create_offer(&mut self) -> Result<String, String> {
            let pending = std::mem::take(&mut self.pending_channels);
            let mut api = self.rtc.sdp_api();
            for (servo_id, params) in &pending {
                let channel_id = api.add_channel_with_config(channel_config(*servo_id, params));
                self.servo_to_str0m.insert(*servo_id, channel_id);
                self.str0m_to_servo.insert(channel_id, *servo_id);
            }
            match api.apply() {
                Some((offer, pending_offer)) => {
                    self.pending_offer = Some(pending_offer);
                    let sdp = offer.to_sdp_string();
                    self.last_offer_sdp = Some(sdp.clone());
                    self.queue_host_candidate();
                    self.drain();
                    Ok(sdp)
                },
                // Only the first-ever data channel needs a negotiation
                // (str0m `SdpApi::apply`): later channels are created
                // immediately and an empty change set also yields None.
                // Both are success for JSEP — hand script the current
                // offer rather than failing createOffer.
                None => {
                    self.drain();
                    self.last_offer_sdp
                        .clone()
                        .ok_or_else(|| "create_offer before any negotiable change".to_owned())
                },
            }
        }

        fn create_answer(&mut self) -> Result<String, String> {
            // JSEP order is setRemote(offer) then createAnswer, but
            // str0m produces the answer inside accept_offer; hand
            // back the SDP recorded there.
            self.pending_answer_sdp
                .clone()
                .ok_or_else(|| "create_answer without an accepted remote offer".to_owned())
        }

        fn set_local(&mut self, type_: SdpType, _sdp: &str) -> Result<(), String> {
            // str0m commits the local description when the offer is
            // created / the remote offer is accepted; there is no
            // separate set-local step to replay.
            match type_ {
                SdpType::Offer | SdpType::Answer => Ok(()),
                SdpType::Pranswer | SdpType::Rollback => Err(format!(
                    "{} is not supported by the str0m spike yet",
                    type_.as_str()
                )),
            }
        }

        fn set_remote(&mut self, type_: SdpType, sdp: &str) -> Result<(), String> {
            match type_ {
                SdpType::Offer => {
                    let offer = SdpOffer::from_sdp_string(sdp).map_err(|e| e.to_string())?;
                    let answer = self
                        .rtc
                        .sdp_api()
                        .accept_offer(offer)
                        .map_err(|e| e.to_string())?;
                    // Handed to script by the create_answer call
                    // that follows in the JSEP flow.
                    self.pending_answer_sdp = Some(answer.to_sdp_string());
                    self.queue_host_candidate();
                    self.drain();
                    Ok(())
                },
                SdpType::Answer => {
                    let pending = self
                        .pending_offer
                        .take()
                        .ok_or_else(|| "remote answer without a pending local offer".to_owned())?;
                    let answer = SdpAnswer::from_sdp_string(sdp).map_err(|e| e.to_string())?;
                    self.rtc
                        .sdp_api()
                        .accept_answer(pending, answer)
                        .map_err(|e| e.to_string())?;
                    self.drain();
                    Ok(())
                },
                SdpType::Pranswer | SdpType::Rollback => Err(format!(
                    "{} is not supported by the str0m spike yet",
                    type_.as_str()
                )),
            }
        }

        fn add_remote_candidate(&mut self, candidate: &str) -> Result<(), String> {
            if candidate.trim().is_empty() {
                return Ok(());
            }
            let parsed = Candidate::from_sdp_string(candidate).map_err(|e| e.to_string())?;
            self.rtc.add_remote_candidate(parsed);
            self.drain();
            Ok(())
        }

        fn add_channel(&mut self, servo_id: DataChannelId, params: &ChannelParams) {
            // Channels materialize on the next create_offer apply;
            // negotiated channels with an explicit id likewise wait
            // for the pinned str0m channel-config surface.
            self.pending_channels.push((servo_id, params.clone()));
        }

        fn write_channel(
            &mut self,
            servo_id: DataChannelId,
            message: &DataChannelMessage,
        ) -> Result<(), String> {
            let channel_id = self
                .servo_to_str0m
                .get(&servo_id)
                .copied()
                .ok_or_else(|| format!("unknown data channel {servo_id}"))?;
            let (binary, data): (bool, &[u8]) = match message {
                DataChannelMessage::Text(text) => (false, text.as_bytes()),
                DataChannelMessage::Binary(bytes) => (true, bytes),
            };
            let mut channel = self
                .rtc
                .channel(channel_id)
                .ok_or_else(|| format!("data channel {servo_id} is not open yet"))?;
            channel.write(binary, data).map_err(|e| e.to_string())?;
            self.drain();
            Ok(())
        }

        fn close_channel(&mut self, servo_id: DataChannelId) {
            if let Some(channel_id) = self.servo_to_str0m.remove(&servo_id) {
                self.str0m_to_servo.remove(&channel_id);
                // str0m 0.24.1 exposes no channel-close API (`Channel`
                // is write/buffered_amount/threshold/config only), so
                // the local side just forgets the mapping and reports
                // the close to script; teardown the remote initiates
                // arrives via Event::ChannelClose (handled above).
                self.events
                    .push_back(EngineEvent::ChannelClosed { servo_id });
            }
        }

        fn handle_packet(&mut self, source: SocketAddr, data: &[u8], now: Instant) {
            let Ok(contents) = data.try_into() else {
                log::debug!("webrtc spike: oversized datagram from {source} dropped");
                return;
            };
            let receive = Receive {
                proto: Protocol::Udp,
                source,
                destination: self.local_addr,
                contents,
            };
            if let Err(error) = self.rtc.handle_input(Input::Receive(now, receive)) {
                log::debug!("webrtc spike: str0m rejected packet from {source}: {error}");
                return;
            }
            self.drain();
        }

        fn handle_timeout(&mut self, now: Instant) {
            if self.deadline.is_some_and(|deadline| now < deadline) {
                return;
            }
            if let Err(error) = self.rtc.handle_input(Input::Timeout(now)) {
                log::debug!("webrtc spike: str0m timeout failed: {error}");
                return;
            }
            self.drain();
        }

        fn poll_transmit(&mut self, out: &mut Vec<(SocketAddr, Vec<u8>)>) {
            out.extend(self.transmits.drain(..));
        }

        fn poll_events(&mut self, out: &mut Vec<EngineEvent>) {
            out.extend(self.events.drain(..));
        }

        fn next_timeout(&self) -> Option<Duration> {
            self.deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        }
    }
}

fn make_engine(
    local_addr: SocketAddr,
    next_servo_id: Arc<AtomicUsize>,
) -> Result<Box<dyn Engine>, String> {
    #[cfg(feature = "str0m")]
    return Ok(Box::new(str0m_engine::Str0mEngine::new(
        local_addr,
        next_servo_id,
    )?));

    #[cfg(not(feature = "str0m"))]
    {
        let _ = next_servo_id;
        Ok(Box::new(PlaceholderEngine::new(local_addr)))
    }
}

enum Command {
    Configure {
        stun_server: String,
        policy: BundlePolicy,
    },
    CreateOffer {
        reply: Sender<Result<SessionDescription, String>>,
    },
    CreateAnswer {
        reply: Sender<Result<SessionDescription, String>>,
    },
    SetLocal {
        description: SessionDescription,
        reply: Sender<Result<(), String>>,
    },
    SetRemote {
        description: SessionDescription,
        reply: Sender<Result<(), String>>,
    },
    AddIceCandidate {
        candidate: String,
    },
    AddChannel {
        servo_id: DataChannelId,
        params: ChannelParams,
    },
    SendMessage {
        servo_id: DataChannelId,
        message: DataChannelMessage,
    },
    CloseChannel {
        servo_id: DataChannelId,
    },
    Shutdown,
}

/// Update the shared signaling state after a successful description
/// change and tell the RTC thread to forward it to script.
fn note_signaling(shared: &Shared, controller: &WebRtcController, type_: SdpType, local: bool) {
    let state = match (local, type_) {
        (true, SdpType::Offer) => SignalingState::HaveLocalOffer,
        (false, SdpType::Offer) => SignalingState::HaveRemoteOffer,
        (_, SdpType::Answer) => SignalingState::Stable,
        (true, SdpType::Pranswer) => SignalingState::HaveLocalPranswer,
        (false, SdpType::Pranswer) => SignalingState::HaveRemotePranswer,
        (_, SdpType::Rollback) => SignalingState::Stable,
    };
    shared.lock().unwrap().signaling = state;
    controller.internal_event(InternalEvent::UpdateSignalingState);
}

/// Returns false when the pump should exit. Replies are plain
/// `Result<_, String>`; the RTC side maps them to `WebRtcError`.
fn handle_command(
    engine: &mut dyn Engine,
    shared: &Shared,
    controller: &WebRtcController,
    command: Command,
) -> bool {
    match command {
        Command::Configure {
            stun_server,
            policy,
        } => engine.configure(&stun_server, policy),
        Command::CreateOffer { reply } => {
            let _ = reply.send(engine.create_offer().map(|sdp| SessionDescription {
                type_: SdpType::Offer,
                sdp,
            }));
        },
        Command::CreateAnswer { reply } => {
            let _ = reply.send(engine.create_answer().map(|sdp| SessionDescription {
                type_: SdpType::Answer,
                sdp,
            }));
        },
        Command::SetLocal { description, reply } => {
            let type_ = description.type_;
            let result = engine.set_local(type_, &description.sdp);
            if result.is_ok() {
                note_signaling(shared, controller, type_, true);
            }
            let _ = reply.send(result);
        },
        Command::SetRemote { description, reply } => {
            let type_ = description.type_;
            let result = engine.set_remote(type_, &description.sdp);
            if result.is_ok() {
                note_signaling(shared, controller, type_, false);
            }
            let _ = reply.send(result);
        },
        Command::AddIceCandidate { candidate } => {
            if let Err(error) = engine.add_remote_candidate(&candidate) {
                log::warn!("webrtc spike: add_ice_candidate failed: {error}");
            }
        },
        Command::AddChannel { servo_id, params } => {
            log::debug!("webrtc spike: add_channel {servo_id} {params:?}");
            engine.add_channel(servo_id, &params);
            controller.internal_event(InternalEvent::OnNegotiationNeeded);
        },
        Command::SendMessage { servo_id, message } => {
            if let Err(error) = engine.write_channel(servo_id, &message) {
                log::warn!("webrtc spike: data channel write failed: {error}");
            }
        },
        Command::CloseChannel { servo_id } => engine.close_channel(servo_id),
        Command::Shutdown => return false,
    }
    true
}

fn forward_engine_events(
    engine: &mut dyn Engine,
    shared: &Shared,
    controller: &WebRtcController,
    socket: &UdpSocket,
    transmits: &mut Vec<(SocketAddr, Vec<u8>)>,
    events: &mut Vec<EngineEvent>,
) {
    transmits.clear();
    engine.poll_transmit(transmits);
    for (destination, bytes) in transmits.drain(..) {
        if let Err(error) = socket.send_to(&bytes, destination) {
            log::debug!("webrtc spike: UDP send to {destination} failed: {error}");
        }
    }
    events.clear();
    engine.poll_events(events);
    for event in events.drain(..) {
        match event {
            EngineEvent::LocalCandidate(candidate) => {
                {
                    let mut states = shared.lock().unwrap();
                    if states.gathering == GatheringState::New {
                        states.gathering = GatheringState::Gathering;
                    }
                }
                controller.internal_event(InternalEvent::UpdateGatheringState);
                controller.internal_event(InternalEvent::OnIceCandidate(IceCandidate {
                    sdp_mline_index: 0,
                    candidate,
                }));
            },
            EngineEvent::GatheringComplete => {
                shared.lock().unwrap().gathering = GatheringState::Complete;
                controller.internal_event(InternalEvent::UpdateGatheringState);
                // Script also expects a null-candidate icecandidate
                // event here, but `IceCandidate` cannot express null;
                // that gap predates this spike (same in the retired
                // GStreamer backend).
            },
            EngineEvent::IceConnectionState(state) => {
                shared.lock().unwrap().ice = state;
                controller.internal_event(InternalEvent::UpdateIceConnectionState);
            },
            EngineEvent::RemoteChannel { servo_id } => {
                controller.internal_event(InternalEvent::OnDataChannelEvent(
                    servo_id,
                    DataChannelEvent::NewChannel,
                ));
            },
            EngineEvent::ChannelOpen { servo_id } => {
                controller.internal_event(InternalEvent::OnDataChannelEvent(
                    servo_id,
                    DataChannelEvent::Open,
                ));
            },
            EngineEvent::ChannelData { servo_id, message } => {
                controller.internal_event(InternalEvent::OnDataChannelEvent(
                    servo_id,
                    DataChannelEvent::OnMessage(message),
                ));
            },
            EngineEvent::ChannelClosed { servo_id } => {
                controller.internal_event(InternalEvent::OnDataChannelEvent(
                    servo_id,
                    DataChannelEvent::Close,
                ));
            },
        }
    }
}

/// Pump loop: commands first, then one bounded socket wait, mirroring
/// str0m's recommended poll/timeout cadence. Runs until `Shutdown` or
/// every command sender is gone, so the socket never outlives its
/// `RTCPeerConnection`.
fn run_pump(
    mut engine: Box<dyn Engine>,
    socket: UdpSocket,
    commands: Receiver<Command>,
    controller: WebRtcController,
    shared: Shared,
) {
    let mut buffer = vec![0u8; 2000];
    let mut transmits = Vec::new();
    let mut events = Vec::new();
    let mut current_timeout: Option<Duration> = None;
    'pump: loop {
        loop {
            match commands.try_recv() {
                Ok(command) => {
                    if !handle_command(&mut *engine, &shared, &controller, command) {
                        break 'pump;
                    }
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break 'pump,
            }
        }
        forward_engine_events(
            &mut *engine,
            &shared,
            &controller,
            &socket,
            &mut transmits,
            &mut events,
        );

        let wait = engine
            .next_timeout()
            .unwrap_or(Duration::from_millis(50))
            .clamp(Duration::from_millis(1), Duration::from_millis(50));
        if current_timeout != Some(wait) {
            if socket.set_read_timeout(Some(wait)).is_err() {
                break;
            }
            current_timeout = Some(wait);
        }
        match socket.recv_from(&mut buffer) {
            Ok((len, source)) => {
                engine.handle_packet(source, &buffer[..len], Instant::now());
            },
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                engine.handle_timeout(Instant::now());
            },
            Err(error) => {
                log::warn!("webrtc spike: UDP receive failed: {error}");
                break;
            },
        }
        forward_engine_events(
            &mut *engine,
            &shared,
            &controller,
            &socket,
            &mut transmits,
            &mut events,
        );
    }
    shared.lock().unwrap().ice = IceConnectionState::Closed;
}

pub struct Str0mController {
    signaller: Box<dyn WebRtcSignaller>,
    controller: WebRtcController,
    commands: Sender<Command>,
    pump: Option<JoinHandle<()>>,
    shared: Shared,
    next_channel_id: Arc<AtomicUsize>,
    channels: FxHashSet<DataChannelId>,
}

/// On failure the caller gets its signaller/controller back so
/// `construct` can fall back to the stub with nothing lost.
pub(crate) type ConstructError = (WebRtcError, Box<dyn WebRtcSignaller>, WebRtcController);

impl Str0mController {
    pub(crate) fn try_new(
        signaller: Box<dyn WebRtcSignaller>,
        controller: WebRtcController,
    ) -> Result<Str0mController, ConstructError> {
        let socket = match UdpSocket::bind("[::]:0").or_else(|_| UdpSocket::bind("0.0.0.0:0")) {
            Ok(socket) => socket,
            Err(error) => {
                return Err((
                    WebRtcError::Backend(format!("webrtc spike: UDP bind failed: {error}")),
                    signaller,
                    controller,
                ));
            },
        };
        let local_addr = socket
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        let next_channel_id = Arc::new(AtomicUsize::new(0));
        let engine = match make_engine(local_addr, next_channel_id.clone()) {
            Ok(engine) => engine,
            Err(error) => {
                return Err((WebRtcError::Backend(error), signaller, controller));
            },
        };
        let (sender, receiver) = channel();
        let shared: Shared = Arc::new(Mutex::new(SharedStates::default()));
        let pump = {
            let pump_controller = controller.clone();
            let pump_shared = shared.clone();
            match thread::Builder::new()
                .name("servo-webrtc-str0m".to_owned())
                .spawn(move || run_pump(engine, socket, receiver, pump_controller, pump_shared))
            {
                Ok(handle) => handle,
                Err(error) => {
                    return Err((
                        WebRtcError::Backend(format!(
                            "webrtc spike: pump thread spawn failed: {error}"
                        )),
                        signaller,
                        controller,
                    ));
                },
            }
        };
        Ok(Str0mController {
            signaller,
            controller,
            commands: sender,
            pump: Some(pump),
            shared,
            next_channel_id,
            channels: FxHashSet::default(),
        })
    }

    /// Synchronous request/reply with the pump, like
    /// `WebRtcController::create_data_channel` blocks on its receiver.
    /// Safe from deadlock: the pump never calls back into this thread
    /// synchronously (`InternalEvent`s are queued, not delivered).
    fn roundtrip<T>(
        &self,
        make_command: impl FnOnce(Sender<Result<T, String>>) -> Command,
    ) -> Result<T, WebRtcError> {
        let (reply_sender, reply_receiver) = channel();
        self.commands
            .send(make_command(reply_sender))
            .map_err(|_| WebRtcError::Backend("webrtc spike: pump thread is gone".to_owned()))?;
        reply_receiver
            .recv()
            .map_err(|_| {
                WebRtcError::Backend("webrtc spike: pump thread dropped reply".to_owned())
            })?
            .map_err(WebRtcError::Backend)
    }

    fn send_command(&self, command: Command) -> WebRtcResult {
        self.commands
            .send(command)
            .map_err(|_| WebRtcError::Backend("webrtc spike: pump thread is gone".to_owned()))
    }

    fn set_description(
        &mut self,
        description: SessionDescription,
        callback: Box<dyn FnOnce() + Send + 'static>,
        local: bool,
    ) -> WebRtcResult {
        // Parse on this thread, before the pump roundtrip: malformed
        // SDP fails here with a precise error instead of inside the
        // engine, the ICE credentials and DTLS fingerprint WebRTC
        // mandates (RFC 8829 section 5.1, RFC 8122) are checked, and
        // media sections this datachannel-only spike cannot carry are
        // surfaced in the log.
        let info = SdpInfo::parse(&description.sdp).map_err(WebRtcError::Backend)?;
        if info.ice_ufrag.is_none() || info.ice_pwd.is_none() {
            return Err(WebRtcError::Backend(
                "webrtc spike: description without a=ice-ufrag/a=ice-pwd".to_owned(),
            ));
        }
        if info.fingerprint.is_none() {
            return Err(WebRtcError::Backend(
                "webrtc spike: description without a=fingerprint (DTLS is mandatory)".to_owned(),
            ));
        }
        if info.has_audio || info.has_video {
            log::warn!(
                "webrtc spike: {} description carries audio/video m-lines; this backend \
                 negotiates data channels only and drops RTP media",
                if local { "local" } else { "remote" }
            );
        }
        log::debug!(
            "webrtc spike: set_{}_description {:?}: session {:?}, {} mids, {} embedded \
             candidates, end_of_candidates={}, datachannel={}, setup={:?}",
            if local { "local" } else { "remote" },
            description.type_,
            info.session_id,
            info.mids.len(),
            info.candidates.len(),
            info.end_of_candidates,
            info.has_datachannel,
            info.setup,
        );
        let result = self.roundtrip(move |reply| {
            if local {
                Command::SetLocal { description, reply }
            } else {
                Command::SetRemote { description, reply }
            }
        });
        match result {
            Ok(()) => {
                callback();
                Ok(())
            },
            // On error the callback is dropped uncalled, matching
            // the stub; script currently rejects these operations
            // with NotSupported either way (phase 2 wires it up).
            Err(error) => Err(error),
        }
    }

    fn shutdown_pump(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}

impl Drop for Str0mController {
    fn drop(&mut self) {
        // `quit` is the normal path; this keeps a leaked controller
        // from leaking a UDP socket per RTCPeerConnection with it.
        self.shutdown_pump();
    }
}

impl WebRtcControllerBackend for Str0mController {
    fn configure(&mut self, stun_server: &str, policy: BundlePolicy) -> WebRtcResult {
        self.send_command(Command::Configure {
            stun_server: stun_server.to_owned(),
            policy,
        })
    }

    fn set_remote_description(
        &mut self,
        description: SessionDescription,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.set_description(description, callback, false)
    }

    fn set_local_description(
        &mut self,
        description: SessionDescription,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.set_description(description, callback, true)
    }

    fn add_ice_candidate(&mut self, candidate: IceCandidate) -> WebRtcResult {
        // Validate synchronously so malformed input still errors on
        // the calling thread; the engine re-parses for its own use.
        if !candidate.candidate.trim().is_empty() {
            parse_ice_candidate(&candidate.candidate).map_err(WebRtcError::Backend)?;
        }
        self.send_command(Command::AddIceCandidate {
            candidate: candidate.candidate,
        })
    }

    fn create_offer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        let description = self.roundtrip(|reply| Command::CreateOffer { reply })?;
        callback(description);
        Ok(())
    }

    fn create_answer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        let description = self.roundtrip(|reply| Command::CreateAnswer { reply })?;
        callback(description);
        Ok(())
    }

    fn add_stream(&mut self, _stream: &MediaStreamId) -> WebRtcResult {
        // Phase 1 is datachannel-only; accepting (and ignoring) the
        // stream preserves the stub's behavior until an RTP bridge
        // exists. Never error here: script paths do not expect it.
        log::debug!("webrtc spike: add_stream ignored (no RTP bridge yet)");
        Ok(())
    }

    fn create_data_channel(&mut self, init: &DataChannelInit) -> WebRtcDataChannelResult {
        // Script `expect()`s this call, so it must never fail: the id
        // is allocated locally and engine problems are only logged.
        let servo_id = self.next_channel_id.fetch_add(1, Ordering::SeqCst);
        self.channels.insert(servo_id);
        if let Err(error) = self.send_command(Command::AddChannel {
            servo_id,
            params: ChannelParams::from_init(init),
        }) {
            log::warn!("webrtc spike: create_data_channel pump error: {error:?}");
        }
        Ok(servo_id)
    }

    fn close_data_channel(&mut self, channel: &DataChannelId) -> WebRtcResult {
        self.channels.remove(channel);
        self.send_command(Command::CloseChannel { servo_id: *channel })
    }

    fn send_data_channel_message(
        &mut self,
        channel: &DataChannelId,
        message: &DataChannelMessage,
    ) -> WebRtcResult {
        if !self.channels.contains(channel) {
            log::debug!("webrtc spike: send on unknown data channel {channel} dropped");
            return Ok(());
        }
        self.send_command(Command::SendMessage {
            servo_id: *channel,
            message: copy_message(message),
        })
    }

    fn internal_event(&mut self, event: InternalEvent) -> WebRtcResult {
        match event {
            InternalEvent::OnNegotiationNeeded => {
                self.signaller.on_negotiation_needed(&self.controller);
            },
            InternalEvent::OnIceCandidate(candidate) => {
                self.signaller.on_ice_candidate(&self.controller, candidate);
            },
            InternalEvent::OnAddStream(stream, type_) => {
                self.signaller.on_add_stream(&stream, type_);
            },
            InternalEvent::OnDataChannelEvent(channel_id, event) => {
                if !self.channels.contains(&channel_id) {
                    if let DataChannelEvent::NewChannel = event {
                        // Remote channel: announce it so script creates its object.
                        self.channels.insert(channel_id);
                        self.signaller.on_data_channel_event(
                            channel_id,
                            DataChannelEvent::NewChannel,
                            &self.controller,
                        );
                    } else {
                        // Drop late or raced events for closed/unknown channels
                        // instead of leaking them in an undrained buffer.
                        log::debug!(
                            "webrtc spike: dropping event for unknown/closed data channel {channel_id}"
                        );
                    }
                    return Ok(());
                }
                let is_close = matches!(event, DataChannelEvent::Close);
                self.signaller
                    .on_data_channel_event(channel_id, event, &self.controller);
                if is_close {
                    self.channels.remove(&channel_id);
                }
            },
            InternalEvent::DescriptionAdded(callback, _, _, _) => {
                callback();
            },
            InternalEvent::UpdateSignalingState => {
                let state = self.shared.lock().unwrap().signaling;
                self.signaller.update_signaling_state(state);
            },
            InternalEvent::UpdateGatheringState => {
                let state = self.shared.lock().unwrap().gathering;
                self.signaller.update_gathering_state(state);
            },
            InternalEvent::UpdateIceConnectionState => {
                let state = self.shared.lock().unwrap().ice;
                self.signaller.update_ice_connection_state(state);
            },
        }
        Ok(())
    }

    fn quit(&mut self) {
        self.shutdown_pump();
        self.signaller.close();
    }
}

#[cfg(test)]
mod test {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use servo_media_webrtc::SdpType;
    use servo_media_webrtc::datachannel::DataChannelInit;

    use super::{
        ChannelParams, Engine, EngineEvent, PlaceholderEngine, SdpInfo, parse_ice_candidate,
    };

    const CHROME_LIKE_OFFER: &str = "v=0\r\n\
         o=- 4611733050430601532 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0\r\n\
         m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=candidate:1 1 udp 2122260223 192.168.1.10 54321 typ host generation 0\r\n\
         a=ice-ufrag:abcd\r\n\
         a=ice-pwd:abcdefghijklmnopqrstuv\r\n\
         a=fingerprint:sha-256 AA:BB:CC\r\n\
         a=setup:actpass\r\n\
         a=mid:0\r\n\
         a=sctp-port:5000\r\n";

    fn loopback_engine() -> PlaceholderEngine {
        PlaceholderEngine::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9))
    }

    #[test]
    fn parse_sdp_extracts_signaling_fields() {
        let info = SdpInfo::parse(CHROME_LIKE_OFFER).expect("offer parses");
        assert_eq!(info.session_id.as_deref(), Some("4611733050430601532"));
        assert_eq!(info.ice_ufrag.as_deref(), Some("abcd"));
        assert_eq!(info.fingerprint.as_deref(), Some("sha-256 AA:BB:CC"));
        assert_eq!(info.setup.as_deref(), Some("actpass"));
        assert_eq!(info.mids, ["0"]);
        assert!(info.has_datachannel);
        assert!(!info.has_audio && !info.has_video);
        assert_eq!(info.candidates.len(), 1);
    }

    #[test]
    fn parse_sdp_rejects_garbage() {
        assert!(SdpInfo::parse("").is_err());
        assert!(SdpInfo::parse("not sdp at all").is_err());
        assert!(SdpInfo::parse("o=- 1 2 IN IP4 127.0.0.1\r\n").is_err());
    }

    #[test]
    fn parse_candidate_fields() {
        let parsed =
            parse_ice_candidate("candidate:1 1 udp 2122260223 192.168.1.10 54321 typ host")
                .expect("candidate parses");
        assert_eq!(parsed.foundation, "1");
        assert_eq!(parsed.component, 1);
        assert_eq!(parsed.protocol, "udp");
        assert_eq!(parsed.priority, 2122260223);
        assert_eq!(parsed.address, "192.168.1.10");
        assert_eq!(parsed.port, 54321);
        assert_eq!(parsed.cand_type, "host");
        // Bare attribute values (a=candidate: already stripped) work too.
        assert!(
            parse_ice_candidate("2 1 tcp 1518280447 10.0.0.2 9 typ host tcptype active").is_ok()
        );
        assert!(parse_ice_candidate("candidate:1 1 udp").is_err());
        assert!(parse_ice_candidate("candidate:1 1 udp 1 10.0.0.2 notaport typ host").is_err());
    }

    #[test]
    fn placeholder_offer_is_parseable_sdp() {
        let mut engine = loopback_engine();
        engine.add_channel(
            0,
            &ChannelParams::from_init(&DataChannelInit {
                label: "chat".to_owned(),
                ..Default::default()
            }),
        );
        let offer = engine.create_offer().expect("offer created");
        let info = SdpInfo::parse(&offer).expect("own offer parses");
        assert!(info.has_datachannel);
        assert!(info.ice_ufrag.is_some() && info.ice_pwd.is_some());
        assert!(info.fingerprint.is_some());
        assert_eq!(info.setup.as_deref(), Some("actpass"));
    }

    #[test]
    fn placeholder_loopback_offer_answer_exchange() {
        let mut alice = loopback_engine();
        let mut bob = loopback_engine();

        let offer = alice.create_offer().expect("alice offers");
        alice
            .set_local(SdpType::Offer, &offer)
            .expect("alice set_local");
        bob.set_remote(SdpType::Offer, &offer)
            .expect("bob set_remote");
        let answer = bob.create_answer().expect("bob answers");
        assert_eq!(
            SdpInfo::parse(&answer)
                .expect("answer parses")
                .setup
                .as_deref(),
            Some("active")
        );
        bob.set_local(SdpType::Answer, &answer)
            .expect("bob set_local");
        alice
            .set_remote(SdpType::Answer, &answer)
            .expect("alice accepts answer");

        // Alice's local candidate must be a valid remote candidate for Bob.
        let mut events = Vec::new();
        alice.poll_events(&mut events);
        let candidate = events
            .iter()
            .find_map(|event| match event {
                EngineEvent::LocalCandidate(candidate) => Some(candidate.clone()),
                _ => None,
            })
            .expect("alice emitted a host candidate");
        bob.add_remote_candidate(&candidate)
            .expect("bob accepts alice's candidate");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, EngineEvent::GatheringComplete))
        );
    }

    #[test]
    fn placeholder_rejects_pranswer_and_rollback() {
        let mut engine = loopback_engine();
        assert!(engine.set_local(SdpType::Rollback, "").is_err());
        assert!(engine.set_local(SdpType::Pranswer, "").is_err());
        assert!(engine.set_remote(SdpType::Rollback, "").is_err());
        // Answering without a remote offer is an error, not a panic.
        assert!(engine.create_answer().is_err());
        // Malformed trickle input errors; empty means end-of-candidates.
        assert!(engine.add_remote_candidate("candidate:nope").is_err());
        assert!(engine.add_remote_candidate("").is_ok());
    }
}
