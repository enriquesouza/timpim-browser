/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Who may reach the local network: the half of the Local Network Access guard
//! that needs nothing but `std`.
//!
//! Fork (timpim). The guard works in two places, both in `servo-net`: when a
//! request is about to connect, to decide whether it may connect to a local
//! address at all, and at the socket, where the address of the peer is checked.
//! Both come down to the same two judgements — "is this address local, private
//! or reserved?" and "is this request from somewhere that is allowed to go
//! there?" — and those live here. Keeping them free of the rest of the engine
//! is what lets them be tested with generated inputs, fuzzed, mutated and
//! proven (Kani and Lean, under `proofs/`) in seconds rather than hours.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// What a request is for. Only a navigation is exempt from the guard, so every
/// other variant only has to be distinct from [`Mode::Navigate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Navigate,
    SameOrigin,
    NoCors,
    Cors,
    WebSocket,
}

/// The part of an origin the guard looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin<'a> {
    /// A context that has no script global of its own.
    Client,
    /// An opaque origin; `file` tells whether it is a local file's.
    Opaque { file: bool },
    /// A scheme, host and port tuple. The scheme and the port play no part.
    Tuple { host: Host<'a> },
}

/// The host of an origin, as the URL parser normalised it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Host<'a> {
    /// A name that is not an IP literal.
    Domain(&'a str),
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
}

/// An origin without its host: what the decision needs to know about the host
/// is one answer, given to [`decide`] as `host_is_local`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OriginKind {
    /// A context that has no script global of its own.
    Client,
    /// An opaque origin; `file` tells whether it is a local file's.
    Opaque { file: bool },
    /// A scheme, host and port tuple.
    Tuple,
}

/// Whether a request comes from somewhere that is allowed to connect to a
/// local address: the whole of the decision, stated over the kind of request,
/// the kind of its origin and whether the origin's own host is local. There is
/// no name and no address in it, which is what lets it be proven for every
/// input; the host is judged apart, by [`is_local_host`].
///
/// A navigation is never held back: it is not a local network request. What it
/// loads is shown to the user rather than read by the page that asked for it,
/// and every browser lets a public page link to a development server, or send
/// a sign-in back to one. The address bar, a bookmark and WebDriver navigate
/// with an opaque origin, which by origin alone cannot be told from a `data:`
/// document of a public site; among opaque origins only a local file's is
/// let through.
pub fn decide(mode: Mode, origin: OriginKind, host_is_local: bool) -> bool {
    match mode {
        Mode::Navigate => true,
        _ => match origin {
            OriginKind::Client => true,
            OriginKind::Opaque { file } => file,
            OriginKind::Tuple => host_is_local,
        },
    }
}

/// Whether the request comes from somewhere that is allowed to connect to a
/// local address; see [`decide`] for the rule.
pub fn may_reach_local_network(mode: Mode, origin: &Origin) -> bool {
    let (kind, host_is_local) = match origin {
        Origin::Client => (OriginKind::Client, false),
        Origin::Opaque { file } => (OriginKind::Opaque { file: *file }, false),
        Origin::Tuple { host } => (OriginKind::Tuple, is_local_host(host)),
    };
    decide(mode, kind, host_is_local)
}

/// Whether the host of an origin is itself local, judged by name for the names
/// reserved for that purpose and by address otherwise, with the same ranges
/// that [`is_blocked_address`] refuses to public pages.
pub fn is_local_host(host: &Host) -> bool {
    match host {
        Host::Domain(name) => is_local_domain(name),
        Host::Ipv4(address) => is_blocked_address(IpAddr::V4(*address)),
        Host::Ipv6(address) => is_blocked_address(IpAddr::V6(*address)),
    }
}

/// Whether a name is reserved for the local machine or the local network:
/// `localhost` and its subdomains (RFC 6761, section 6.3) and the names of
/// mDNS (RFC 6762), which end in `.local`. A name written as fully qualified,
/// with the dot of the root at the end, is the same name.
pub fn is_local_domain(name: &str) -> bool {
    is_local_name(name.as_bytes())
}

/// Whether a name, given as the bytes it is written with, is reserved for the
/// local machine or the local network; see [`is_local_domain`]. A name as the
/// URL parser normalised it is ASCII.
pub fn is_local_name(name: &[u8]) -> bool {
    // Only the dot of the root is dropped, so `printer.local..` is not local.
    let name = name.strip_suffix(b".").unwrap_or(name);
    name.eq_ignore_ascii_case(b"localhost") ||
        ends_with_ignore_ascii_case(name, b".localhost") ||
        ends_with_ignore_ascii_case(name, b".local")
}

fn ends_with_ignore_ascii_case(name: &[u8], suffix: &[u8]) -> bool {
    name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Whether an address falls into a local, private or reserved range that web
/// content must not connect to: where routers, intranet services and cloud
/// metadata endpoints live. Port of Lightpanda's `network::IpFilter`.
pub fn is_blocked_address(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(address) => is_blocked_ipv4(address),
        IpAddr::V6(address) => is_blocked_ipv6(address),
    }
}

fn is_blocked_ipv4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    address.is_loopback() ||
        // RFC 1918 private ranges: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16.
        address.is_private() ||
        // 169.254.0.0/16, where cloud metadata endpoints also live.
        address.is_link_local() ||
        // 0.0.0.0/8 "this network", including the unspecified address.
        octets[0] == 0 ||
        // Shared address space (RFC 6598, CGNAT): 100.64.0.0/10.
        (octets[0] == 100 && (octets[1] & 0xC0) == 64) ||
        // IETF protocol assignments (RFC 6890): 192.0.0.0/24.
        (octets[0] == 192 && octets[1] == 0 && octets[2] == 0) ||
        // Benchmarking (RFC 2544): 198.18.0.0/15.
        (octets[0] == 198 && (octets[1] & 0xFE) == 18) ||
        // Multicast: 224.0.0.0/4.
        address.is_multicast() ||
        // Reserved, including 255.255.255.255 broadcast: 240.0.0.0/4.
        // (std `is_reserved` is unstable; manual bit test is stable.)
        (octets[0] & 0xF0) == 240 ||
        // Documentation ranges (RFC 5737): TEST-NET-1/2/3.
        address.is_documentation()
}

fn is_blocked_ipv6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    // Addresses that carry an IPv4 address in their last 32 bits are classified
    // by that address, since that is where the traffic ends up. `::` and `::1`
    // are among them, as 0.0.0.0 and 0.0.0.1.
    if let Some(embedded) = embedded_ipv4(&segments) {
        return is_blocked_ipv4(embedded);
    }
    // Link-local: fe80::/10. (std `is_unicast_link_local` is unstable; manual
    // bit test is stable.)
    (segments[0] & 0xffc0) == 0xfe80 ||
        // Multicast: ff00::/8.
        address.is_multicast() ||
        // Unique-local addresses (RFC 4193): fc00::/7. The mask is twelve bits
        // wide, since a segment holds sixteen: with a mask of eight bits the test
        // looked only at the last byte, let every unique-local address through
        // and caught `44fc::` instead.
        (segments[0] & 0xfe00) == 0xfc00 ||
        // Site-local addresses (deprecated by RFC 3879): fec0::/10.
        (segments[0] & 0xffc0) == 0xfec0 ||
        // Discard-only addresses (RFC 6666), 100::/64, and the dummy prefix
        // (RFC 9780), 100:0:0:1::/64: nothing is reached at either.
        (segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 &&
            (segments[3] == 0 || segments[3] == 1)) ||
        // Segment routing identifiers, SRv6 SIDs (RFC 9602): 5f00::/16.
        segments[0] == 0x5f00 ||
        // IETF protocol assignments (RFC 2928): 2001::/23, which holds the
        // benchmarking range 2001:2::/48 (RFC 5180), Teredo, 2001::/32, and
        // ORCHID, 2001:10::/28. Teredo is the reason to take the whole block:
        // the IPv4 address of the client sits in its bits 64..96, not in the
        // last 32, so no rule about an embedded address reaches it. Eight
        // sub-ranges that the registry marks as globally reachable are blocked
        // with it, as 192.0.0.0/24 is above: anycast addresses of protocols,
        // AMT, ORCHIDv2 and drone tags, where no web site lives.
        (segments[0] == 0x2001 && (segments[1] & 0xfe00) == 0) ||
        // Documentation (RFC 3849): 2001:db8::/32; and (RFC 9637): 3fff::/20,
        // whose last four bits of decision are the first four of the second
        // segment.
        (segments[0] == 0x2001 && segments[1] == 0x0db8) ||
        (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0) ||
        // Local-use NAT64 (RFC 8215): 64:ff9b:1::/48. Blocked entirely, since the
        // offset of the embedded IPv4 address depends on the network's prefix
        // length (RFC 6052).
        (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001) ||
        // 6to4 (RFC 3056): 2002:a.b.c.d::/48, delivered through a relay to the
        // embedded IPv4 address. Only the embedded address decides: the rest of
        // 2002::/16 is not reserved.
        (segments[0] == 0x2002 && is_blocked_ipv4(embed(segments[1], segments[2])))
}

/// The IPv4 address that an IPv6 address carries in its last 32 bits, when its
/// prefix says that the traffic ends up there:
///
/// - the lower 96 bits of `::/8` ([RFC 4291, section 2.5.5]): the IPv4-compatible
///   form `::a.b.c.d`, the IPv4-mapped form `::ffff:a.b.c.d` that a dual-stack
///   socket hands back for every IPv4 peer, and the IPv4-translated form
///   `::ffff:0:a.b.c.d` ([RFC 2765]). `::` and `::1` are of this form too, and
///   are blocked as 0.0.0.0 and 0.0.0.1 are;
/// - the well-known NAT64 prefix (RFC 6052), `64:ff9b::/96`, which a NAT64
///   gateway translates to the embedded address.
///
/// [RFC 4291, section 2.5.5]: https://www.rfc-editor.org/rfc/rfc4291#section-2.5.5
/// [RFC 2765]: https://www.rfc-editor.org/rfc/rfc2765
fn embedded_ipv4(segments: &[u16; 8]) -> Option<Ipv4Addr> {
    let first_four_are_zero =
        segments[0] == 0 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
    let carried_in_the_last_bits = first_four_are_zero &&
        matches!(
            (segments[4], segments[5]),
            (0, 0) | (0, 0xffff) | (0xffff, 0)
        );
    let well_known_nat64 = segments[0] == 0x0064 &&
        segments[1] == 0xff9b &&
        segments[2] == 0 &&
        segments[3] == 0 &&
        segments[4] == 0 &&
        segments[5] == 0;
    (carried_in_the_last_bits || well_known_nat64).then(|| embed(segments[6], segments[7]))
}

fn embed(high: u16, low: u16) -> Ipv4Addr {
    Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8)
}

#[cfg(any(test, feature = "rules-table"))]
pub mod rules_table;

#[cfg(test)]
mod tests;
