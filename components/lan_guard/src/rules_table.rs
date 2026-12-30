/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The same rules as [`is_blocked_address`], stated a second time: as tables of
//! inclusive ranges over the address's bytes.
//!
//! The predicate in the library works with the masks of the RFCs; this one
//! works with the first and the last address of each range. They come from the
//! same documents, but a mistake in one would have to be repeated in the other
//! to go unnoticed. The tests, the fuzz targets and the Kani harnesses compare
//! the two, so they share this file instead of keeping a copy each.

/// Inclusive `(low, high)` bounds, in bytes, of every blocked IPv4 range:
/// "this network", RFC 1918, shared address space, loopback, link-local, IETF
/// protocol assignments, TEST-NET-1, RFC 1918 again, benchmarking, TEST-NET-2,
/// TEST-NET-3, multicast and reserved.
const IPV4_RANGES: [([u8; 4], [u8; 4]); 14] = [
    ([0, 0, 0, 0], [0, 255, 255, 255]),
    ([10, 0, 0, 0], [10, 255, 255, 255]),
    ([100, 64, 0, 0], [100, 127, 255, 255]),
    ([127, 0, 0, 0], [127, 255, 255, 255]),
    ([169, 254, 0, 0], [169, 254, 255, 255]),
    ([172, 16, 0, 0], [172, 31, 255, 255]),
    ([192, 0, 0, 0], [192, 0, 0, 255]),
    ([192, 0, 2, 0], [192, 0, 2, 255]),
    ([192, 168, 0, 0], [192, 168, 255, 255]),
    ([198, 18, 0, 0], [198, 19, 255, 255]),
    ([198, 51, 100, 0], [198, 51, 100, 255]),
    ([203, 0, 113, 0], [203, 0, 113, 255]),
    ([224, 0, 0, 0], [239, 255, 255, 255]),
    ([240, 0, 0, 0], [255, 255, 255, 255]),
];

/// Whether an IPv4 address falls into one of the ranges that web content must
/// not connect to.
pub fn ipv4(address: [u8; 4]) -> bool {
    IPV4_RANGES
        .iter()
        .any(|&(low, high)| low <= address && address <= high)
}

/// Whether an IPv6 address does, judged from its sixteen bytes.
pub fn ipv6(bytes: [u8; 16]) -> bool {
    let embedded = [bytes[12], bytes[13], bytes[14], bytes[15]];
    if bytes[..8] == [0; 8] {
        match (bytes[8], bytes[9], bytes[10], bytes[11]) {
            // The unspecified address and loopback, then `::a.b.c.d`.
            (0, 0, 0, 0) if embedded == [0, 0, 0, 0] || embedded == [0, 0, 0, 1] => return true,
            // IPv4-compatible, IPv4-mapped and IPv4-translated addresses.
            (0, 0, 0, 0) | (0, 0, 0xff, 0xff) | (0xff, 0xff, 0, 0) => {
                return ipv4(embedded);
            },
            _ => {},
        }
    }
    match bytes[..4] {
        // The well-known NAT64 prefix, 64:ff9b::/96, which carries an IPv4 address.
        [0x00, 0x64, 0xff, 0x9b] if bytes[4..12] == [0; 8] => return ipv4(embedded),
        // The local-use NAT64 prefix, 64:ff9b:1::/48.
        [0x00, 0x64, 0xff, 0x9b] if bytes[4..6] == [0x00, 0x01] => return true,
        // Benchmarking: 2001:2::/48.
        [0x20, 0x01, 0x00, 0x02] if bytes[4..6] == [0, 0] => return true,
        // Documentation: 2001:db8::/32.
        [0x20, 0x01, 0x0d, 0xb8] => return true,
        // 6to4: 2002:a.b.c.d::/48, which carries an IPv4 address in bytes 2..6.
        [0x20, 0x02, _, _] => return ipv4([bytes[2], bytes[3], bytes[4], bytes[5]]),
        _ => {},
    }
    // Link-local fe80::/10, site-local fec0::/10, unique-local fc00::/7 and
    // multicast ff00::/8.
    (bytes[0] == 0xfe && bytes[1] & 0xc0 == 0x80) ||
        (bytes[0] == 0xfe && bytes[1] & 0xc0 == 0xc0) ||
        bytes[0] & 0xfe == 0xfc ||
        bytes[0] == 0xff
}
