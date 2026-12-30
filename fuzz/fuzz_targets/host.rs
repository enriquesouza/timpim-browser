/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fuzzes the names reserved for the local network, given as bytes: whatever
//! is thrown at them, upper-case, the dot of the root and extra labels in
//! front never change whether a name is local.

#![no_main]

use lan_guard::{Host, is_local_domain, is_local_host, is_local_name};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // A name means the same as its upper-case spelling.
    assert_eq!(is_local_name(data), is_local_name(&data.to_ascii_uppercase()));
    // The dot of the root is dropped, once: a name that ends in it means the
    // same without it, and a name that ends in two dots is left ending in one,
    // which no reserved name does, so it is not local.
    let stripped = data.strip_suffix(b".").unwrap_or(data);
    if stripped.ends_with(b".") {
        assert!(!is_local_name(data));
    } else {
        assert_eq!(is_local_name(data), is_local_name(stripped));
    }

    // A name that does not already end in that dot means the same when it is
    // qualified by adding it.
    if !data.ends_with(b".") {
        let mut qualified = data.to_vec();
        qualified.push(b'.');
        assert_eq!(is_local_name(data), is_local_name(&qualified));
    }

    // Whatever is put in front of a local name leaves it local.
    if is_local_name(data) {
        let mut subdomain = b"printer.".to_vec();
        subdomain.extend_from_slice(data);
        assert!(is_local_name(&subdomain));
        let mut dotted = b".".to_vec();
        dotted.extend_from_slice(data);
        assert!(is_local_name(&dotted));
    }

    // The text and the bytes agree, and a host that is a name is judged by it.
    if let Ok(text) = std::str::from_utf8(data) {
        assert_eq!(is_local_domain(text), is_local_name(data));
        assert_eq!(is_local_host(&Host::Domain(text)), is_local_name(data));
    }
});
