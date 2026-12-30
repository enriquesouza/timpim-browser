/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The examples pin the guard to the documents its rules come from. The
//! properties check it against a second, independent statement of the same
//! rules, `crate::rules_table`: the ranges written as bytes rather than masks.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use quickcheck::quickcheck;

use super::{
    Host, Mode, Origin, OriginKind, decide, is_blocked_address, is_local_domain, is_local_host,
    is_local_name, may_reach_local_network,
};
use crate::rules_table as table;

fn blocked(address: &str) -> bool {
    let parsed = address
        .parse()
        .unwrap_or_else(|_| panic!("{address} should be an IP address"));
    is_blocked_address(parsed)
}

#[test]
fn ipv4_blocked_ranges() {
    // Loopback.
    assert!(blocked("127.0.0.1"));
    assert!(blocked("127.255.255.255"));
    assert!(!blocked("128.0.0.1"));
    // "This network" (including the unspecified address).
    assert!(blocked("0.0.0.0"));
    assert!(blocked("0.1.2.3"));
    // RFC 1918.
    assert!(blocked("10.0.0.1"));
    // 172.16.0.0/12 boundary.
    assert!(!blocked("172.15.255.255"));
    assert!(blocked("172.16.0.0"));
    assert!(blocked("172.31.255.255"));
    assert!(!blocked("172.32.0.0"));
    assert!(blocked("192.168.1.1"));
    assert!(!blocked("192.169.0.0"));
    // Link-local, which includes cloud metadata endpoints.
    assert!(blocked("169.254.1.1"));
    assert!(blocked("169.254.169.254"));
    assert!(!blocked("169.255.0.0"));
    // Shared address space (RFC 6598).
    assert!(!blocked("100.63.255.255"));
    assert!(blocked("100.64.0.0"));
    assert!(blocked("100.127.255.255"));
    assert!(!blocked("100.128.0.0"));
    // IETF protocol assignments and benchmarking.
    assert!(blocked("192.0.0.170"));
    assert!(!blocked("192.0.1.0"));
    assert!(blocked("198.18.0.0"));
    assert!(blocked("198.19.255.255"));
    assert!(!blocked("198.20.0.0"));
    // Multicast and reserved, including broadcast.
    assert!(blocked("224.0.0.1"));
    assert!(blocked("255.255.255.255"));
    assert!(!blocked("223.255.255.255"));
    // Documentation ranges (TEST-NET-1/2/3).
    assert!(blocked("192.0.2.1"));
    assert!(blocked("198.51.100.1"));
    assert!(blocked("203.0.113.1"));
    // Public addresses must not be blocked.
    assert!(!blocked("8.8.8.8"));
    assert!(!blocked("1.1.1.1"));
}

#[test]
fn ipv6_blocked_ranges() {
    // The unspecified address and loopback.
    assert!(blocked("::"));
    assert!(blocked("::1"));
    // Link-local: fe80::/10, which runs from fe80 to febf. Site-local: fec0::/10,
    // which runs from fec0 up to feff. Below fe80 an address is an ordinary one.
    assert!(blocked("fe80::1"));
    assert!(blocked("febf::1"));
    assert!(blocked("fec0::1"));
    assert!(blocked("feff::1"));
    // Unique-local: fc00::/7.
    assert!(blocked("fc00::1"));
    assert!(blocked("fd12:3456::1"));
    assert!(!blocked("fbff::1"));
    assert!(!blocked("fe00::1"));
    // Multicast.
    assert!(blocked("ff02::1"));
    // Documentation: 2001:db8::/32. Benchmarking: 2001:2::/48.
    assert!(blocked("2001:db8::1"));
    assert!(blocked("2001:2::1"));
    // The first address beyond the protocol assignments of 2001::/23.
    assert!(!blocked("2001:200::1"));
    // Local-use NAT64: the whole 64:ff9b:1::/48.
    assert!(blocked("64:ff9b:1::1"));
    assert!(!blocked("64:ff9b:2::1"));
    // Public addresses must not be blocked.
    assert!(!blocked("2606:2800:220:1:248:1893:25c8:1946"));
    assert!(!blocked("2001:4860:4860::8888"));
}

#[test]
fn the_reserved_ipv6_ranges_of_the_registry_are_blocked() {
    // IETF protocol assignments, 2001::/23: Teredo, 2001::/32, whose client
    // address no rule about an embedded address reaches, is the reason to take
    // the whole block; the eight sub-ranges marked as globally reachable go
    // with it.
    assert!(blocked("2001::1"));
    assert!(blocked("2001:1::1"));
    assert!(blocked("2001:3::1"));
    assert!(blocked("2001:20::1"));
    assert!(blocked("2001:1ff:ffff::1"));
    assert!(!blocked("2001:200::"));
    assert!(!blocked("2001:ffff::1"));
    // Documentation, 3fff::/20 (RFC 9637).
    assert!(!blocked("3eff::1"));
    assert!(blocked("3fff::1"));
    assert!(blocked("3fff:fff::1"));
    assert!(!blocked("3fff:1000::1"));
    // Segment routing identifiers, 5f00::/16 (RFC 9602).
    assert!(!blocked("5eff::1"));
    assert!(blocked("5f00::1"));
    assert!(blocked("5f00:ffff::1"));
    assert!(!blocked("5f01::1"));
    // Discard-only, 100::/64 (RFC 6666), and the dummy prefix, 100:0:0:1::/64
    // (RFC 9780): the first sixty-four bits decide, the rest is free.
    assert!(!blocked("ff:ffff:ffff:ffff::1"));
    assert!(blocked("100::"));
    assert!(blocked("100::ffff:ffff:ffff:ffff"));
    assert!(blocked("100:0:0:1::"));
    assert!(blocked("100:0:0:1:ffff:ffff:ffff:ffff"));
    assert!(!blocked("100:0:0:2::1"));
}

#[test]
fn unique_local_addresses_are_blocked() {
    // Regression: the test for fc00::/7 looked at the last byte of the first
    // segment instead of at its first seven bits, so no unique-local address was
    // blocked, while any address whose first segment ends in `fc` or `fd` was.
    for address in ["fc00::", "fc00::1", "fdff:ffff::1", "fd12:3456:789a::1"] {
        assert!(blocked(address), "{address} is unique-local");
    }
    for address in ["44fc::1", "2606:fd00::1", "2a00:fc::1"] {
        assert!(!blocked(address), "{address} is an ordinary public address");
    }
}

#[test]
fn ipv6_addresses_that_carry_an_ipv4_address_follow_it() {
    // IPv4-mapped: what a dual-stack socket reports for an IPv4 peer.
    assert!(blocked("::ffff:192.168.1.1"));
    assert!(blocked("::ffff:127.0.0.1"));
    assert!(!blocked("::ffff:8.8.8.8"));
    // Every octet is read where it is: 192.0.1.1 is public, while 192.0.0.1,
    // which differs in the third octet, is in the range of protocol assignments.
    assert!(!blocked("::ffff:192.0.1.1"));
    assert!(!blocked("64:ff9b::192.0.1.1"));
    assert!(!blocked("2002:c000:0101::"));
    assert!(blocked("::ffff:192.0.0.1"));
    // IPv4-translated (RFC 2765) and the deprecated IPv4-compatible form.
    assert!(blocked("::ffff:0:192.168.1.1"));
    assert!(blocked("::192.168.1.1"));
    assert!(!blocked("::8.8.8.8"));
    // 6to4 (RFC 3056): 2002:a.b.c.d::/48.
    assert!(blocked("2002:c0a8:0101::"));
    assert!(blocked("2002:7f00:0001::1"));
    assert!(!blocked("2002:0808:0808::"));
}

#[test]
fn the_well_known_nat64_prefix_follows_the_embedded_address() {
    // Regression: the rule used to read the embedded address from the wrong
    // half of the address, saw 0.0.0.0 every time and blocked the whole prefix,
    // which cuts an IPv6-only network off from every public IPv4 site.
    assert!(blocked("64:ff9b::c0a8:101"), "192.168.1.1 through NAT64");
    assert!(blocked("64:ff9b::7f00:1"), "127.0.0.1 through NAT64");
    assert!(blocked("64:ff9b::a00:1"), "10.0.0.1 through NAT64");
    assert!(
        !blocked("64:ff9b::808:808"),
        "8.8.8.8 through NAT64 is public"
    );
}

#[test]
fn names_reserved_for_local_use() {
    assert!(is_local_domain("localhost"));
    assert!(is_local_domain("LOCALHOST"));
    assert!(is_local_domain("api.localhost"));
    assert!(is_local_domain("printer.local"));
    assert!(!is_local_domain("example.com"));
    assert!(!is_local_domain("notlocalhost.com"));
    assert!(!is_local_domain("localhost.example.com"));
    assert!(!is_local_domain(""));
    assert!(!is_local_domain("local"));
    // The same names as fully qualified, with the dot of the root.
    assert!(is_local_domain("localhost."));
    assert!(is_local_domain("api.localhost."));
    assert!(is_local_domain("printer.local."));
    assert!(!is_local_domain("example.com."));
    assert!(!is_local_domain("."));
    // A multi-byte character right before a suffix must not trip the comparison.
    assert!(is_local_domain("impressora-日本.local"));
    assert!(!is_local_domain("日本.example.com"));
}

#[test]
fn an_ip_literal_is_judged_by_address_not_by_name() {
    assert!(is_local_host(&Host::Domain("localhost")));
    assert!(!is_local_host(&Host::Domain("example.com")));
    assert!(is_local_host(&Host::Ipv4(Ipv4Addr::LOCALHOST)));
    assert!(is_local_host(&Host::Ipv6(Ipv6Addr::LOCALHOST)));
    assert!(!is_local_host(&Host::Ipv4(Ipv4Addr::new(1, 1, 1, 1))));
    assert!(!is_local_host(&Host::Ipv6(Ipv6Addr::new(
        0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888
    ))));
}

#[test]
fn a_navigation_is_never_a_local_network_request() {
    // The address bar, a bookmark and WebDriver all navigate with an opaque origin.
    for origin in [
        Origin::Opaque { file: false },
        Origin::Client,
        Origin::Tuple {
            host: Host::Ipv4(Ipv4Addr::new(1, 1, 1, 1)),
        },
    ] {
        assert!(may_reach_local_network(Mode::Navigate, &origin));
    }
}

#[test]
fn only_local_pages_fetch_from_local_addresses() {
    let opaque = Origin::Opaque { file: false };
    for mode in [Mode::SameOrigin, Mode::NoCors, Mode::Cors, Mode::WebSocket] {
        assert!(!may_reach_local_network(mode, &opaque));
        assert!(!may_reach_local_network(
            mode,
            &Origin::Tuple {
                host: Host::Domain("example.com")
            }
        ));
        assert!(may_reach_local_network(
            mode,
            &Origin::Tuple {
                host: Host::Domain("localhost")
            }
        ));
        assert!(may_reach_local_network(mode, &Origin::Client));
    }
    // A local file is the one opaque origin that may connect.
    assert!(may_reach_local_network(
        Mode::Cors,
        &Origin::Opaque { file: true }
    ));
}

// The properties compare the predicate with the crate's second statement of its
// own rules, `rules_table`, which the fuzz targets and the Kani harnesses use
// as well. They are written as calls rather than as `#[quickcheck]` on the
// test, because the version of quickcheck in this workspace has no attribute.

#[test]
fn every_ipv4_address_matches_the_range_table() {
    fn property(address: u32) -> bool {
        is_blocked_address(IpAddr::V4(Ipv4Addr::from(address))) ==
            table::ipv4(address.to_be_bytes())
    }
    quickcheck(property as fn(u32) -> bool);
}

#[test]
fn every_ipv6_address_matches_the_range_table() {
    fn property(high: u64, low: u64) -> bool {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&high.to_be_bytes());
        bytes[8..].copy_from_slice(&low.to_be_bytes());
        is_blocked_address(IpAddr::V6(Ipv6Addr::from(bytes))) == table::ipv6(bytes)
    }
    quickcheck(property as fn(u64, u64) -> bool);
}

#[test]
fn an_embedded_ipv4_address_is_judged_like_the_address_itself() {
    fn property(address: u32) -> bool {
        let ipv4 = Ipv4Addr::from(address);
        let [a, b, c, d] = ipv4.octets();
        let (high, low) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
        let forms = [
            // IPv4-compatible, IPv4-mapped, IPv4-translated, well-known NAT64, 6to4.
            Ipv6Addr::from([0, 0, 0, 0, 0, 0, high, low]),
            Ipv6Addr::from([0, 0, 0, 0, 0, 0xffff, high, low]),
            Ipv6Addr::from([0, 0, 0, 0, 0xffff, 0, high, low]),
            Ipv6Addr::from([0x64, 0xff9b, 0, 0, 0, 0, high, low]),
            Ipv6Addr::from([0x2002, high, low, 0, 0, 0, 0, 0]),
        ];
        forms.iter().all(|form| {
            is_blocked_address(IpAddr::V6(*form)) == is_blocked_address(IpAddr::V4(ipv4))
        })
    }
    quickcheck(property as fn(u32) -> bool);
}

#[test]
fn a_local_name_stays_local_in_any_case() {
    fn property(name: Vec<u8>) -> bool {
        let Ok(name) = String::from_utf8(name) else {
            return true;
        };
        is_local_domain(&name) == is_local_domain(&name.to_ascii_uppercase())
    }
    quickcheck(property as fn(Vec<u8>) -> bool);
}

#[test]
fn a_fully_qualified_name_is_judged_like_the_name_itself() {
    fn property(name: Vec<u8>) -> bool {
        let Ok(name) = String::from_utf8(name) else {
            return true;
        };
        // A name that already ends in the dot of the root cannot be qualified
        // by adding another: that is not a name.
        name.ends_with('.') || is_local_domain(&name) == is_local_domain(&format!("{name}."))
    }
    quickcheck(property as fn(Vec<u8>) -> bool);
}

#[test]
fn the_dot_of_the_root_is_ignored_once() {
    // The dot of the root is dropped before the name is looked at, and only
    // one: `printer.local..` is not a name, and is not local.
    assert!(is_local_domain("printer.local."));
    assert!(!is_local_domain("printer.local.."));
    fn property(name: Vec<u8>) -> bool {
        let Ok(name) = String::from_utf8(name) else {
            return true;
        };
        if name.ends_with("..") {
            // One dot is dropped and the name is left ending in a dot, which
            // no reserved name does.
            !is_local_domain(&name)
        } else {
            let stripped = name.strip_suffix('.').unwrap_or(&name);
            is_local_domain(&name) == is_local_domain(stripped)
        }
    }
    quickcheck(property as fn(Vec<u8>) -> bool);
}

#[test]
fn a_subdomain_of_a_local_name_is_local() {
    // Whatever is put in front of a reserved name, the result is still a
    // subdomain of it, in the case of `localhost`, or a name of mDNS, in the
    // case of `.local`.
    fn property(name: Vec<u8>, label: Vec<u8>) -> bool {
        let (Ok(name), Ok(label)) = (String::from_utf8(name), String::from_utf8(label)) else {
            return true;
        };
        if name.is_empty() {
            return true;
        }
        !is_local_domain(&name) || is_local_domain(&format!("{label}.{name}"))
    }
    quickcheck(property as fn(Vec<u8>, Vec<u8>) -> bool);
}

#[test]
fn the_decision_follows_the_table() {
    fn property(file: bool, address: u32, mode: u8) -> bool {
        use Mode::*;
        let mode = [Navigate, SameOrigin, NoCors, Cors, WebSocket][(mode % 5) as usize];
        let origins = [
            Origin::Client,
            Origin::Opaque { file },
            Origin::Tuple {
                host: Host::Ipv4(Ipv4Addr::from(address)),
            },
            Origin::Tuple {
                host: Host::Domain("example.com"),
            },
        ];
        let expected = |origin: &Origin| match origin {
            Origin::Client => true,
            Origin::Opaque { file } => *file,
            Origin::Tuple { host } => is_local_host(host),
        };
        origins.iter().all(|origin| {
            may_reach_local_network(mode, origin) == (mode == Navigate || expected(origin))
        })
    }
    quickcheck(property as fn(bool, u32, u8) -> bool);
}

// A wrong mask shows at the edge of a range, so the edges are compared with the
// table one by one: the properties above sample, and a sample rarely lands on
// an edge.

#[test]
fn every_ipv4_range_starts_and_ends_where_both_statements_say() {
    // Fourteen ranges, five addresses each: the one before, the first, one in
    // the middle, the last and the one after.
    let boundaries: Vec<Ipv4Addr> = table::ipv4_boundaries().collect();
    assert_eq!(boundaries.len(), 70);
    assert!(boundaries.contains(&Ipv4Addr::new(9, 255, 255, 255)));
    assert!(boundaries.contains(&Ipv4Addr::new(10, 127, 255, 255)));
    assert!(boundaries.contains(&Ipv4Addr::new(11, 0, 0, 0)));

    for address in boundaries {
        assert_eq!(
            is_blocked_address(IpAddr::V4(address)),
            table::ipv4(address.octets()),
            "{address}"
        );
    }
}

#[test]
fn every_ipv6_range_starts_and_ends_where_both_statements_say() {
    // The first and the last address of every range, and the address just
    // before and the one just after it.
    let edges = [
        // The forms that carry an IPv4 address in their last 32 bits.
        "::",
        "::1",
        "::ffff:ffff",
        "::1:0:0:0",
        "::ffff:0:0",
        "::ffff:0:ffff:ffff",
        "::ffff:ffff:ffff",
        // The two NAT64 prefixes.
        "64:ff9b::",
        "64:ff9b::ffff:ffff",
        "64:ff9b:0:1::",
        "64:ff9b:1::",
        "64:ff9b:1:ffff:ffff::",
        "64:ff9b:2::",
        // Discard-only and the dummy prefix.
        "ff:ffff:ffff:ffff::",
        "100::",
        "100::ffff:ffff:ffff:ffff",
        "100:0:0:0:1::",
        "100:0:0:1::",
        "100:0:0:1:ffff:ffff:ffff:ffff",
        "100:0:0:2::",
        // Segment routing identifiers.
        "5eff::",
        "5f00::",
        "5f00:ffff::",
        "5f01::",
        // Protocol assignments, documentation and 6to4.
        "2000::",
        "2001::",
        "2001:1ff:ffff::",
        "2001:200::",
        "2001:db7:ffff::",
        "2001:db8::",
        "2001:db8:ffff::",
        "2001:db9::",
        "2001:ffff::",
        "2002::",
        "2002:ffff:ffff::",
        "2002:0808:0808::",
        "2003::",
        "3eff::",
        "3fff::",
        "3fff:fff::",
        "3fff:1000::",
        // Unique-local, link-local, site-local and multicast.
        "fbff::",
        "fc00::",
        "fdff:ffff::",
        "fe00::",
        "fe7f::",
        "fe80::",
        "febf:ffff::",
        "fec0::",
        "feff:ffff::",
        "ff00::",
        "ffff::",
    ];
    for edge in edges {
        let address: Ipv6Addr = edge.parse().expect("test address should parse");
        assert_eq!(
            is_blocked_address(IpAddr::V6(address)),
            table::ipv6(address.octets()),
            "{edge}"
        );
    }
}

#[test]
fn the_decision_is_the_same_whatever_the_kind_of_request() {
    // Every kind of request, every kind of origin and both answers about the
    // host: all forty cases.
    for mode in [
        Mode::Navigate,
        Mode::SameOrigin,
        Mode::NoCors,
        Mode::Cors,
        Mode::WebSocket,
    ] {
        for kind in [
            OriginKind::Client,
            OriginKind::Opaque { file: true },
            OriginKind::Opaque { file: false },
            OriginKind::Tuple,
        ] {
            for host_is_local in [false, true] {
                let expected = match kind {
                    OriginKind::Client => true,
                    OriginKind::Opaque { file } => file,
                    OriginKind::Tuple => host_is_local,
                };
                assert_eq!(
                    decide(mode, kind, host_is_local),
                    mode == Mode::Navigate || expected,
                    "{mode:?} {kind:?} {host_is_local}"
                );
            }
        }
    }
}

#[test]
fn the_bytes_and_the_text_of_a_name_agree() {
    fn property(name: Vec<u8>) -> bool {
        let Ok(text) = String::from_utf8(name.clone()) else {
            return true;
        };
        is_local_domain(&text) == is_local_name(&name) &&
            is_local_host(&Host::Domain(&text)) == is_local_name(&name)
    }
    quickcheck(property as fn(Vec<u8>) -> bool);
}
