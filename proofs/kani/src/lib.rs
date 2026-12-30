/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Kani harnesses for the rules of the Local Network Access guard. Each one
//! states a property for *every* value of its inputs, which the checker proves
//! by symbolic execution, where the properties in the crate only sample.
//!
//! On the crate's real code, exhaustively:
//!
//! - the decision, over every kind of request, every kind of origin and both
//!   answers about the host: a navigation always goes through, a public page
//!   never reaches the local network, a local page always does, an opaque
//!   origin does exactly when it is a local file's, and the answer does not
//!   depend on which of the other kinds of request is made. It is stated over
//!   an origin without its host, `decide`, which has no name and no address in
//!   it; what the host is worth is judged apart, below;
//! - the IPv4 rules, for all 2^32 addresses, against `rules_table`;
//! - the five IPv6 forms that carry an IPv4 address, for all 2^32 of them;
//! - unique-local addresses (fc00::/7) and the local-use NAT64 prefix
//!   (64:ff9b:1::/48), for every value of the bits after the prefix;
//! - the IPv6 rules over every address, against `rules_table` as well.
//!
//! What is left out on purpose: `may_reach_local_network`, which joins the two
//! (`decide` over `is_local_host`) in one line. Stated over a symbolic address
//! and a symbolic kind of request, the checker did not converge on it — more
//! than three minutes and a gigabyte, against five seconds for the address
//! rule on its own — and what it would prove is that the line says what it
//! says. The examples in the crate and the mutation runs cover that line.
//!
//! The name rule is in `names.rs`, behind the `names` feature. It is sampled
//! (quickcheck) and fuzzed too.

#[cfg(kani)]
mod proofs {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use lan_guard::{OriginKind, decide, is_blocked_address, rules_table, Mode};

    fn any_mode() -> Mode {
        match kani::any::<u8>() % 5 {
            0 => Mode::Navigate,
            1 => Mode::SameOrigin,
            2 => Mode::NoCors,
            3 => Mode::Cors,
            _ => Mode::WebSocket,
        }
    }

    fn any_origin_kind() -> OriginKind {
        match kani::any::<u8>() % 4 {
            0 => OriginKind::Client,
            1 => OriginKind::Opaque { file: true },
            2 => OriginKind::Opaque { file: false },
            _ => OriginKind::Tuple,
        }
    }

    fn any_address() -> Ipv6Addr {
        Ipv6Addr::from(kani::any::<u128>())
    }

    // ─── The decision ─────────────────────────────────────────────────────────

    #[kani::proof]
    pub fn a_navigation_always_reaches_the_local_network() {
        let mode = any_mode();
        kani::assume(mode == Mode::Navigate);
        let origin = any_origin_kind();
        let host_is_local: bool = kani::any();
        kani::assert(
            decide(mode, origin, host_is_local),
            "a navigation is never held back",
        );
    }

    #[kani::proof]
    pub fn a_public_page_never_reaches_the_local_network() {
        let mode = any_mode();
        kani::assume(mode != Mode::Navigate);
        kani::assert(
            !decide(mode, OriginKind::Tuple, false),
            "a page on a host that is not local is refused",
        );
        kani::assert(
            !decide(mode, OriginKind::Opaque { file: false }, false),
            "an opaque origin that is not a local file is refused",
        );
    }

    #[kani::proof]
    pub fn a_local_page_always_reaches_the_local_network() {
        let mode = any_mode();
        kani::assert(
            decide(mode, OriginKind::Tuple, true),
            "a page on a local host may connect",
        );
        kani::assert(
            decide(mode, OriginKind::Client, false),
            "a context without an origin may connect",
        );
    }

    #[kani::proof]
    pub fn an_opaque_origin_reaches_the_local_network_exactly_when_it_is_a_file() {
        let mode = any_mode();
        kani::assume(mode != Mode::Navigate);
        let file: bool = kani::any();
        kani::assert(
            decide(mode, OriginKind::Opaque { file }, false) == file,
            "among opaque origins only a local file's may connect, and it always may",
        );
    }

    #[kani::proof]
    pub fn the_answer_does_not_depend_on_the_kind_of_request() {
        let (first, second) = (any_mode(), any_mode());
        kani::assume(first != Mode::Navigate && second != Mode::Navigate);
        let origin = any_origin_kind();
        let host_is_local: bool = kani::any();
        kani::assert(
            decide(first, origin, host_is_local) == decide(second, origin, host_is_local),
            "every kind of request other than a navigation gets the same answer",
        );
    }

    // ─── The address rules, against the crate's second statement of them ──────

    #[kani::proof]
    pub fn every_ipv4_address_matches_the_range_table() {
        let number = kani::any::<u32>();
        kani::assert(
            is_blocked_address(IpAddr::V4(Ipv4Addr::from(number))) ==
                rules_table::ipv4(number.to_be_bytes()),
            "an IPv4 address is blocked exactly when it falls into one of the ranges",
        );
    }

    #[kani::proof]
    pub fn every_carried_ipv4_address_is_judged_like_the_address_itself() {
        let number = kani::any::<u32>();
        let carried = Ipv4Addr::from(number);
        let [a, b, c, d] = carried.octets();
        let (high, low) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
        let forms = [
            // IPv4-compatible, IPv4-mapped, IPv4-translated, well-known NAT64, 6to4.
            Ipv6Addr::from([0, 0, 0, 0, 0, 0, high, low]),
            Ipv6Addr::from([0, 0, 0, 0, 0, 0xffff, high, low]),
            Ipv6Addr::from([0, 0, 0, 0, 0xffff, 0, high, low]),
            Ipv6Addr::from([0x64, 0xff9b, 0, 0, 0, 0, high, low]),
            Ipv6Addr::from([0x2002, high, low, 0, 0, 0, 0, 0]),
        ];
        for form in forms {
            kani::assert(
                is_blocked_address(IpAddr::V6(form)) == is_blocked_address(IpAddr::V4(carried)),
                "an IPv6 address that carries an IPv4 address is judged like it",
            );
        }
    }

    #[kani::proof]
    pub fn every_unique_local_address_is_blocked() {
        // Regression: the test for fc00::/7 used to look at the last byte of the
        // first segment, so no unique-local address was blocked at all.
        let first: u16 = kani::any();
        kani::assume(first & 0xfe00 == 0xfc00);
        let mut bytes = [0u8; 16];
        bytes[..2].copy_from_slice(&first.to_be_bytes());
        bytes[2..].copy_from_slice(&kani::any::<u128>().to_be_bytes()[..14]);
        kani::assert(
            is_blocked_address(IpAddr::V6(Ipv6Addr::from(bytes))),
            "every fc00::/7 address is blocked, whatever follows the prefix",
        );
    }

    #[kani::proof]
    pub fn the_local_use_nat64_prefix_is_blocked_whatever_follows_it() {
        let mut bytes = [0x00, 0x64, 0xff, 0x9b, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        bytes[6..].copy_from_slice(&kani::any::<u128>().to_be_bytes()[..10]);
        kani::assert(
            is_blocked_address(IpAddr::V6(Ipv6Addr::from(bytes))),
            "every 64:ff9b:1::/48 address is blocked",
        );
    }

    #[kani::proof]
    pub fn every_ipv6_address_matches_the_range_table() {
        // All 128 bits are left to the checker.
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&kani::any::<u64>().to_be_bytes());
        bytes[8..].copy_from_slice(&kani::any::<u64>().to_be_bytes());
        kani::assert(
            is_blocked_address(IpAddr::V6(Ipv6Addr::from(bytes))) == rules_table::ipv6(bytes),
            "the IPv6 rules and the table agree on every address",
        );
    }
}

#[cfg(all(kani, feature = "names"))]
mod names;
