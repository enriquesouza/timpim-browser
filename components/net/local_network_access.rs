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
//!
//! The rules themselves — the address ranges, the reserved names, and the
//! decision for a mode and an origin — are in the `lan_guard` crate, which
//! depends on nothing else in the engine and is tested, fuzzed, mutated and
//! proven there. This module only translates a request into the crate's terms.

use lan_guard::{Host as GuardHost, Mode, Origin as GuardOrigin};
use net_traits::request::{Origin, Request, RequestMode};
use servo_url::{Host, ImmutableOrigin};

/// Whether the request comes from somewhere that is allowed to connect to a
/// local address.
pub fn may_reach_local_network(request: &Request) -> bool {
    origin_may_reach_local_network(&request.mode, &request.origin)
}

/// Whether a request mode and origin are allowed to connect to a local address.
///
/// A navigation is never held back: it is not a local network request. What it
/// loads is shown to the user rather than read by the page that asked for it,
/// and every browser lets a public page link to a development server, or send
/// a sign-in back to one. The address bar, a bookmark and WebDriver navigate
/// with an opaque origin, which origin alone cannot tell from a `data:`
/// document.
pub fn origin_may_reach_local_network(mode: &RequestMode, origin: &Origin) -> bool {
    lan_guard::may_reach_local_network(request_mode(mode), &request_origin(origin))
}

/// Whether a host is itself local, judged by name for the names reserved for
/// that purpose and by address otherwise, with the same ranges the connector's
/// guard refuses to public pages. It is the host of an origin or of a URL.
pub fn is_local_host<T: AsRef<str>>(host: &Host<T>) -> bool {
    match host {
        Host::Domain(name) => lan_guard::is_local_domain(name.as_ref()),
        Host::Ipv4(address) => lan_guard::is_local_host(&GuardHost::Ipv4(*address)),
        Host::Ipv6(address) => lan_guard::is_local_host(&GuardHost::Ipv6(*address)),
    }
}

fn request_mode(mode: &RequestMode) -> Mode {
    match mode {
        RequestMode::Navigate => Mode::Navigate,
        RequestMode::SameOrigin => Mode::SameOrigin,
        RequestMode::NoCors => Mode::NoCors,
        RequestMode::CorsMode => Mode::Cors,
        RequestMode::WebSocket { .. } => Mode::WebSocket,
    }
}

fn request_origin(origin: &Origin) -> GuardOrigin<'_> {
    match origin {
        // No origin at all: a context that has no script global of its own.
        Origin::Client => GuardOrigin::Client,
        // An opaque origin is a local file as often as a sandboxed frame or a
        // `data:` document of a public site; only the file may connect.
        Origin::Origin(immutable_origin @ ImmutableOrigin::Opaque(_)) => GuardOrigin::Opaque {
            file: immutable_origin.is_file_origin(),
        },
        Origin::Origin(ImmutableOrigin::Tuple(_, host, _)) => GuardOrigin::Tuple {
            host: match host {
                Host::Domain(name) => GuardHost::Domain(name),
                Host::Ipv4(address) => GuardHost::Ipv4(*address),
                Host::Ipv6(address) => GuardHost::Ipv6(*address),
            },
        },
    }
}
