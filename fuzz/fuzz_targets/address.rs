/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fuzzes the address rules against `rules_table`, the crate's second
//! statement of them, and against the crate itself: an IPv6 address that
//! carries an IPv4 address must be judged exactly like that address.

#![no_main]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use lan_guard::{is_blocked_address, rules_table};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // The input is read twice: its first four bytes as an IPv4 address, and up
    // to sixteen of them as an IPv6 address, the rest being zero.
    let mut bytes = [0u8; 16];
    let used = data.len().min(16);
    bytes[..used].copy_from_slice(&data[..used]);
    let first_four = [bytes[0], bytes[1], bytes[2], bytes[3]];

    assert_eq!(
        is_blocked_address(IpAddr::V4(Ipv4Addr::from(first_four))),
        rules_table::ipv4(first_four)
    );
    assert_eq!(
        is_blocked_address(IpAddr::V6(Ipv6Addr::from(bytes))),
        rules_table::ipv6(bytes)
    );

    // The five forms that carry an IPv4 address: IPv4-compatible, IPv4-mapped,
    // IPv4-translated and well-known NAT64 carry the last 32 bits, and 6to4
    // carries them in bytes 2..6.
    let carried = [bytes[12], bytes[13], bytes[14], bytes[15]];
    let judged = is_blocked_address(IpAddr::V4(Ipv4Addr::from(carried)));
    let [high, low] = [u16::from_be_bytes([carried[0], carried[1]]), u16::from_be_bytes([carried[2], carried[3]])];
    for form in [
        Ipv6Addr::from([0, 0, 0, 0, 0, 0, high, low]),
        Ipv6Addr::from([0, 0, 0, 0, 0, 0xffff, high, low]),
        Ipv6Addr::from([0, 0, 0, 0, 0xffff, 0, high, low]),
        Ipv6Addr::from([0x64, 0xff9b, 0, 0, 0, 0, high, low]),
        Ipv6Addr::from([0x2002, high, low, 0, 0, 0, 0, 0]),
    ] {
        assert_eq!(is_blocked_address(IpAddr::V6(form)), judged);
    }
});
