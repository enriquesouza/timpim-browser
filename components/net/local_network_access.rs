/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which requests may reach the local network: loopback, the LAN, link-local
//! and other reserved addresses. The connector refuses such addresses for every
//! request, which keeps a page from driving the browser at intranet services;
//! this module decides who is exempt from that rule — the user's own
//! navigation (typed into the address bar, a bookmark, a local file) and pages
//! that are themselves local, such as a development server or a router's
//! administration page. A public page stays cut off from the local network,
//! which is what the Local Network Access rules of other browsers do.

use net_traits::request::{Origin, Request};
use servo_url::{Host, ImmutableOrigin};

use crate::connector::IpFilter;

/// Whether the request comes from somewhere that is allowed to connect to a
/// local address.
pub fn may_reach_local_network(request: &Request) -> bool {
    match &request.origin {
        // No origin at all: a navigation the user asked for, or a context that
        // has no script global of its own.
        Origin::Client => true,
        Origin::Origin(immutable_origin @ ImmutableOrigin::Opaque(_)) => {
            // An opaque origin is a local file as often as a sandboxed frame or a
            // `data:` document of a public site; only the file may connect.
            immutable_origin.is_file_origin()
        },
        Origin::Origin(ImmutableOrigin::Tuple(_, host, _)) => is_local_host(host),
    }
}

/// Whether the host of an origin is itself local, judged by name for the names
/// reserved for that purpose and by address otherwise, with the same ranges
/// the connector's guard refuses to public pages.
fn is_local_host(host: &Host<String>) -> bool {
    match host {
        Host::Domain(name) => {
            let name = name.to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost") || name.ends_with(".local")
        },
        Host::Ipv4(address) => IpFilter::is_blocked(std::net::IpAddr::V4(*address)),
        Host::Ipv6(address) => IpFilter::is_blocked(std::net::IpAddr::V6(*address)),
    }
}

#[cfg(test)]
mod tests {
    use super::is_local_host;

    #[test]
    fn names_reserved_for_local_use() {
        assert!(is_local_host(&Host::parse("localhost").unwrap()));
        assert!(is_local_host(&Host::parse("LOCALHOST").unwrap()));
        assert!(is_local_host(&Host::parse("api.localhost").unwrap()));
        assert!(is_local_host(&Host::parse("printer.local").unwrap()));
        assert!(!is_local_host(&Host::parse("example.com").unwrap()));
        assert!(!is_local_host(&Host::parse("notlocalhost.com").unwrap()));
        assert!(!is_local_host(
            &Host::parse("localhost.example.com").unwrap()
        ));
    }

    #[test]
    fn local_addresses_by_range() {
        assert!(is_local_host(&Host::parse("127.0.0.1").unwrap()));
        assert!(is_local_host(&Host::parse("192.168.1.1").unwrap()));
        assert!(is_local_host(&Host::parse("10.0.0.5").unwrap()));
        assert!(is_local_host(&Host::parse("[::1]").unwrap()));
        assert!(is_local_host(&Host::parse("[fe80::1]").unwrap()));
        assert!(!is_local_host(&Host::parse("93.184.216.34").unwrap()));
        assert!(!is_local_host(
            &Host::parse("[2606:2800:220:1:248:1893:25c8:1946]").unwrap()
        ));
    }
}
