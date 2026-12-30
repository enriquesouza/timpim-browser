/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fuzzes the decision: for any kind of request and any origin, a navigation
//! goes through, every other kind goes through exactly when the origin is
//! local, and the answer never depends on which of the other kinds it is.

#![no_main]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use lan_guard::{Host, Mode, Origin, is_local_domain, may_reach_local_network, rules_table};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let byte = |index: usize| data.get(index).copied().unwrap_or(0);
    let modes = [Mode::Navigate, Mode::SameOrigin, Mode::NoCors, Mode::Cors, Mode::WebSocket];
    let mode = modes[(byte(0) % 5) as usize];
    let file = byte(1) & 1 == 1;
    let mut bytes = [0u8; 16];
    let used = data.len().min(16);
    bytes[..used].copy_from_slice(&data[..used]);
    let name = String::from_utf8_lossy(data);

    let local = |host: &Host| match host {
        Host::Domain(name) => is_local_domain(name),
        Host::Ipv4(address) => rules_table::ipv4(address.octets()),
        Host::Ipv6(address) => rules_table::ipv6(address.octets()),
    };
    let origins = [
        Origin::Client,
        Origin::Opaque { file },
        Origin::Tuple {
            host: Host::Domain("example.com"),
        },
        Origin::Tuple {
            host: Host::Domain(&name),
        },
        Origin::Tuple {
            host: Host::Ipv4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])),
        },
        Origin::Tuple {
            host: Host::Ipv6(Ipv6Addr::from(bytes)),
        },
    ];

    for origin in &origins {
        let expected = match origin {
            Origin::Client => true,
            Origin::Opaque { file } => *file,
            Origin::Tuple { host } => local(host),
        };
        // A navigation always goes through; anything else goes through exactly
        // when the origin is local.
        assert!(may_reach_local_network(Mode::Navigate, origin));
        if let Origin::Tuple { host } = origin {
            // The address rules agree with the crate's second statement of them.
            match host {
                Host::Ipv4(address) => assert_eq!(
                    lan_guard::is_blocked_address(IpAddr::V4(*address)),
                    expected
                ),
                Host::Ipv6(address) => assert_eq!(
                    lan_guard::is_blocked_address(IpAddr::V6(*address)),
                    expected
                ),
                Host::Domain(_) => {},
            }
        }
        if mode == Mode::Navigate {
            continue;
        }
        assert_eq!(may_reach_local_network(mode, origin), expected);
        // And among the other kinds of request the answer is the same.
        assert_eq!(may_reach_local_network(Mode::Cors, origin), expected);
        assert_eq!(may_reach_local_network(Mode::WebSocket, origin), expected);
    }
});
