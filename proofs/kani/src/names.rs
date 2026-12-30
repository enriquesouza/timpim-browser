/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The name rule. It is left out of a plain `cargo kani` because a name has
//! a length of its own, which the checker has to follow to its end, and is
//! run on request:
//!
//!     cargo kani --features names
//!
//! Every name of up to twelve bytes is covered, which is a byte more than
//! `x.localhost.`. Nothing here allocates: the checker follows a heap
//! allocation one object at a time, and the forms of a name are written into
//! copies of its bytes instead.

#[cfg(kani)]
mod proofs {
    use lan_guard::is_local_name;

    const LONGEST: usize = 12;

    #[kani::proof]
    // The loops run for as many bytes as the name has, twelve at the most, and
    // one turn more; a wider bound only unwinds them further for nothing.
    #[kani::unwind(14)]
    pub fn a_local_name_ignores_case_and_the_dot_of_the_root() {
        let bytes: [u8; LONGEST] = kani::any();
        let length: usize = kani::any();
        kani::assume(length <= bytes.len());
        let name = &bytes[..length];

        let upper = {
            let mut upper = bytes;
            for byte in upper.iter_mut() {
                *byte = byte.to_ascii_uppercase();
            }
            upper
        };
        kani::assert(
            is_local_name(name) == is_local_name(&upper[..length]),
            "the case of a name does not change whether it is local",
        );

        // The dot of the root is dropped before the name is looked at, and only
        // one is: a name that ends in two dots is not a name, and is not local.
        if name.ends_with(b"..") {
            kani::assert(
                !is_local_name(name),
                "a name that ends in two dots is not a name of the local network",
            );
        } else {
            let stripped = name.strip_suffix(b".").unwrap_or(name);
            kani::assert(
                is_local_name(name) == is_local_name(stripped),
                "the dot of the root does not change whether a name is local",
            );
        }

        // A name that does not already end in that dot means the same once it
        // is qualified by adding it.
        if !name.ends_with(b".") && length < bytes.len() {
            let mut qualified = bytes;
            qualified[length] = b'.';
            kani::assert(
                is_local_name(name) == is_local_name(&qualified[..length + 1]),
                "a name and its qualified spelling mean the same",
            );
        }
    }
}
