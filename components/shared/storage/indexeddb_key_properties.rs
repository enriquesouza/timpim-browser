/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Property-based tests for the IndexedDB key type and its ordering.
//
// Every property is derived from the IndexedDB specification:
// <https://w3c.github.io/IndexedDB/#key-construct> (the key types and the
// "compare two keys" algorithm) and
// <https://w3c.github.io/IndexedDB/#valid-key> (which values are valid
// keys). The generators below only produce *valid* keys — numbers and dates
// that are not NaN, arbitrary strings, arbitrary binary and arrays built
// from valid keys — because the comparisons in `indexeddb.rs` are only
// specified for valid keys.

use std::cmp::Ordering;

use quickcheck::{Arbitrary, Gen, QuickCheck, quickcheck};

use crate::indexeddb::IndexedDBKeyType;

const SIGN_BIT: u64 = 1 << 63;
const INFINITY_BITS: u64 = 0x7FF0_0000_0000_0000;

/// How many levels of arrays generated keys may nest.
const MAX_ARRAY_DEPTH: u8 = 3;

/// Moves a finite value `units` places in the last place. An accidental NaN
/// (only reachable near the extremes of the exponent range) falls back to
/// the base value, so the result is always a valid key value.
fn ulp_shift(base: f64, units: i64) -> f64 {
    let shifted = f64::from_bits(base.to_bits().wrapping_add(units as u64));
    if shifted.is_nan() { base } else { shifted }
}

/// A number key: any f64 except NaN (±Infinity is a valid key; the
/// specification excludes only NaN from number keys).
#[derive(Clone, Debug)]
struct ValidNumber(f64);

impl Arbitrary for ValidNumber {
    fn arbitrary(g: &mut Gen) -> Self {
        // A mix of random bit patterns (extremes, subnormals, infinities),
        // human-scale values, and neighbouring doubles (a few units in the
        // last place apart) so off-by-one-ULP bugs are reachable.
        let value = match u8::arbitrary(g) % 8 {
            0 | 1 => {
                let bits = u64::arbitrary(g);
                let value = f64::from_bits(bits);
                // NaN is not a valid key: keep the sign bit and make the
                // value an infinity instead.
                if value.is_nan() {
                    f64::from_bits((bits & SIGN_BIT) | INFINITY_BITS)
                } else {
                    value
                }
            },
            2 => f64::from(i32::arbitrary(g)),
            3 => f64::from(i32::arbitrary(g)) / f64::from(u16::arbitrary(g) | 1),
            4 => ulp_shift(f64::from(i32::arbitrary(g)), (i8::arbitrary(g) % 8) as i64),
            5 => 10f64.powi((i8::arbitrary(g) % 24) as i32) * (u16::arbitrary(g) as f64 + 1.0),
            6 => (2f64).powi((i8::arbitrary(g) % 64) as i32),
            _ => match u8::arbitrary(g) % 6 {
                0 => 0.0,
                1 => -0.0,
                2 => f64::INFINITY,
                3 => f64::NEG_INFINITY,
                4 => f64::MIN_POSITIVE,
                _ => -f64::MIN_POSITIVE,
            },
        };
        debug_assert!(!value.is_nan());
        ValidNumber(value)
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        let value = self.0;
        let candidates = [0.0, value / 2.0, value.trunc(), value.floor(), value.ceil()];
        Box::new(
            candidates
                .into_iter()
                .filter(move |&candidate| !candidate.is_nan() && candidate != value)
                .map(ValidNumber),
        )
    }
}

/// A date key: the time value of an ECMAScript `Date` — finite, in
/// milliseconds, within ±8.64e15 (outside that range `TimeClip` yields NaN,
/// and a `Date` whose time value is NaN is not a valid key).
#[derive(Clone, Debug)]
struct ValidDate(f64);

impl Arbitrary for ValidDate {
    fn arbitrary(g: &mut Gen) -> Self {
        let value = match u8::arbitrary(g) % 5 {
            0 => f64::from(i32::arbitrary(g)),
            1 => f64::from(i32::arbitrary(g)) * 1e3,
            2 => f64::from(i32::arbitrary(g)) * 1e6,
            3 => ulp_shift(
                f64::from(i32::arbitrary(g)) * 1e6,
                (i8::arbitrary(g) % 8) as i64,
            ),
            _ => f64::from(u16::arbitrary(g)) * 1e9,
        };
        debug_assert!(value.is_finite());
        ValidDate(value)
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        let value = self.0;
        let candidates = [0.0, value / 2.0, value.trunc(), value.floor(), value.ceil()];
        Box::new(
            candidates
                .into_iter()
                .filter(move |&candidate| candidate.is_finite() && candidate != value)
                .map(ValidDate),
        )
    }
}

/// A random Unicode scalar value, biased toward the ranges where UTF-16
/// code-unit order and UTF-8 byte order disagree: astral characters
/// (U+10000..) and BMP characters above the surrogate gap (U+E000..).
fn arbitrary_char(g: &mut Gen) -> char {
    let scalar = match u8::arbitrary(g) % 10 {
        // ASCII, including NUL and DEL.
        0 | 1 => u32::arbitrary(g) % 0x80,
        // U+0080..U+D7FF: UTF-8 and UTF-16 agree on the order here.
        2 | 3 => 0x80 + u32::arbitrary(g) % (0xD800 - 0x80),
        // U+E000..U+FFFF: in UTF-16 these code units sort after every
        // astral character (high surrogates are 0xD800..0xDBFF), but their
        // UTF-8 bytes (0xEE..0xEF) sort before astral bytes (0xF0..0xF4).
        4..=6 => 0xE000 + u32::arbitrary(g) % (0x10000 - 0xE000),
        // U+10000..U+10FFFF.
        _ => 0x10000 + u32::arbitrary(g) % (0x110000 - 0x10000),
    };
    // Only the surrogate range is rejected by `from_u32` and it is never
    // produced above.
    char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// A string key: every `String` is a valid key.
#[derive(Clone, Debug)]
struct ValidString(String);

impl Arbitrary for ValidString {
    fn arbitrary(g: &mut Gen) -> Self {
        // Short strings keep prefix and single-character cases frequent.
        let length = usize::arbitrary(g) % 4;
        let mut string = String::new();
        for _ in 0..length {
            string.push(arbitrary_char(g));
        }
        ValidString(string)
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        Box::new(self.0.shrink().map(ValidString))
    }
}

/// A binary key: every byte sequence is a valid key.
#[derive(Clone, Debug)]
struct ValidBinary(Vec<u8>);

impl Arbitrary for ValidBinary {
    fn arbitrary(g: &mut Gen) -> Self {
        let length = usize::arbitrary(g) % 6;
        ValidBinary((0..length).map(|_| u8::arbitrary(g)).collect())
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        Box::new(self.0.shrink().map(ValidBinary))
    }
}

/// Builds one valid key; `budget` bounds the nesting of arrays so that
/// generation terminates.
fn arbitrary_key(g: &mut Gen, budget: u8) -> IndexedDBKeyType {
    let variant = u8::arbitrary(g) % (if budget == 0 { 4 } else { 5 });
    match variant {
        0 => IndexedDBKeyType::Number(ValidNumber::arbitrary(g).0),
        1 => IndexedDBKeyType::Date(ValidDate::arbitrary(g).0),
        2 => IndexedDBKeyType::String(ValidString::arbitrary(g).0),
        3 => IndexedDBKeyType::Binary(ValidBinary::arbitrary(g).0),
        _ => IndexedDBKeyType::Array(arbitrary_array_items(g, budget - 1)),
    }
}

fn arbitrary_array_items(g: &mut Gen, budget: u8) -> Vec<IndexedDBKeyType> {
    let length = usize::arbitrary(g) % 4;
    (0..length).map(|_| arbitrary_key(g, budget)).collect()
}

/// A valid key of any type.
#[derive(Clone, Debug)]
struct ValidKey(IndexedDBKeyType);

impl Arbitrary for ValidKey {
    fn arbitrary(g: &mut Gen) -> Self {
        ValidKey(arbitrary_key(g, MAX_ARRAY_DEPTH))
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        let key = self.0.clone();
        match key {
            IndexedDBKeyType::Number(value) => Box::new(
                ValidNumber(value)
                    .shrink()
                    .map(|number| ValidKey(IndexedDBKeyType::Number(number.0))),
            ),
            IndexedDBKeyType::Date(value) => Box::new(
                ValidDate(value)
                    .shrink()
                    .map(|date| ValidKey(IndexedDBKeyType::Date(date.0))),
            ),
            IndexedDBKeyType::String(value) => Box::new(
                ValidString(value)
                    .shrink()
                    .map(|string| ValidKey(IndexedDBKeyType::String(string.0))),
            ),
            IndexedDBKeyType::Binary(value) => Box::new(
                ValidBinary(value)
                    .shrink()
                    .map(|binary| ValidKey(IndexedDBKeyType::Binary(binary.0))),
            ),
            IndexedDBKeyType::Array(items) => {
                let length = items.len();
                Box::new((0..length).map(move |index| {
                    let mut shorter = items.clone();
                    shorter.remove(index);
                    ValidKey(IndexedDBKeyType::Array(shorter))
                }))
            },
        }
    }
}

/// An array key (its items are generated with a nesting budget).
#[derive(Clone, Debug)]
struct ValidArray(Vec<IndexedDBKeyType>);

impl Arbitrary for ValidArray {
    fn arbitrary(g: &mut Gen) -> Self {
        ValidArray(arbitrary_array_items(g, MAX_ARRAY_DEPTH - 1))
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        let items = self.0.clone();
        let length = items.len();
        Box::new((0..length).map(move |index| {
            let mut shorter = items.clone();
            shorter.remove(index);
            ValidArray(shorter)
        }))
    }
}

/// The order of two strings per the specification: lexicographic over the
/// UTF-16 code units, because a JS string is a sequence of UTF-16 code
/// units. This is NOT the order of the UTF-8 bytes.
fn utf16_code_unit_compare(a: &str, b: &str) -> Ordering {
    let mut a_units = a.encode_utf16();
    let mut b_units = b.encode_utf16();
    loop {
        match (a_units.next(), b_units.next()) {
            (Some(x), Some(y)) if x != y => return x.cmp(&y),
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), Some(_)) => {},
            (None, None) => return Ordering::Equal,
        }
    }
}

/// The complete "compare two keys" algorithm of
/// <https://w3c.github.io/IndexedDB/#compare-two-keys>, written as an oracle
/// that is independent of the production `PartialOrd`.
fn spec_compare(a: &IndexedDBKeyType, b: &IndexedDBKeyType) -> Ordering {
    // Steps 3-10: array > binary > string > date > number.
    fn type_rank(key: &IndexedDBKeyType) -> u8 {
        match key {
            IndexedDBKeyType::Number(_) => 0,
            IndexedDBKeyType::Date(_) => 1,
            IndexedDBKeyType::String(_) => 2,
            IndexedDBKeyType::Binary(_) => 3,
            IndexedDBKeyType::Array(_) => 4,
        }
    }

    match (a, b) {
        (IndexedDBKeyType::Number(x), IndexedDBKeyType::Number(y)) |
        (IndexedDBKeyType::Date(x), IndexedDBKeyType::Date(y)) => {
            x.partial_cmp(y).expect("valid keys are never NaN")
        },
        (IndexedDBKeyType::String(x), IndexedDBKeyType::String(y)) => utf16_code_unit_compare(x, y),
        // Binary keys compare byte-wise.
        (IndexedDBKeyType::Binary(x), IndexedDBKeyType::Binary(y)) => x.cmp(y),
        // Arrays compare element by element, then shorter before longer.
        (IndexedDBKeyType::Array(x), IndexedDBKeyType::Array(y)) => x
            .iter()
            .zip(y.iter())
            .map(|(left, right)| spec_compare(left, right))
            .find(|order| *order != Ordering::Equal)
            .unwrap_or_else(|| x.len().cmp(&y.len())),
        _ => type_rank(a).cmp(&type_rank(b)),
    }
}

/// For a total order the comparison of the endpoints of a triple follows
/// from the comparisons of the adjacent pairs — except when the middle
/// element is the extreme one (`Less, Greater` or `Greater, Less`), where
/// the endpoints are unconstrained. Asserting this on every permutation of
/// a triple checks transitivity of `<`, of `>` and of equality
/// (incomparability), which together make a strict weak order.
fn merge_holds(x: &IndexedDBKeyType, y: &IndexedDBKeyType, z: &IndexedDBKeyType) -> bool {
    let (xy, yz, xz) = (
        x.partial_cmp(y).unwrap(),
        y.partial_cmp(z).unwrap(),
        x.partial_cmp(z).unwrap(),
    );
    match (xy, yz) {
        (Ordering::Equal, endpoint) => xz == endpoint,
        (adjacent, Ordering::Equal) => xz == adjacent,
        (adjacent, other) if adjacent == other => xz == adjacent,
        _ => true,
    }
}

/// A basket of valid keys covering every type and the interesting edge
/// values (±0.0, ±Infinity, the smallest positive double and its ULP
/// neighbour, the UTF-8/UTF-16 divergent character ranges, prefixes and
/// nesting).
fn sample_keys() -> Vec<IndexedDBKeyType> {
    let number = |value: f64| IndexedDBKeyType::Number(value);
    let string = |value: &str| IndexedDBKeyType::String(value.to_string());
    vec![
        number(f64::NEG_INFINITY),
        number(f64::MIN),
        number(-1.0),
        number(-f64::MIN_POSITIVE),
        number(-0.0),
        number(f64::MIN_POSITIVE),
        number(f64::from_bits(1.0f64.to_bits() + 1)),
        number(1.0),
        number(f64::MAX),
        number(f64::INFINITY),
        IndexedDBKeyType::Date(-8.64e15),
        IndexedDBKeyType::Date(0.0),
        IndexedDBKeyType::Date(1_700_000_000_000.0),
        IndexedDBKeyType::Date(8.64e15),
        IndexedDBKeyType::String(String::new()),
        string("\u{0000}"),
        string("a"),
        string("ab"),
        string("b"),
        string("\u{D7FF}"),
        string("\u{E000}"),
        string("\u{FFFF}"),
        string("\u{10000}"),
        string("\u{1F600}"),
        IndexedDBKeyType::Binary(Vec::new()),
        IndexedDBKeyType::Binary(vec![0]),
        IndexedDBKeyType::Binary(vec![1]),
        IndexedDBKeyType::Binary(vec![1, 0]),
        IndexedDBKeyType::Binary(vec![1, 1]),
        IndexedDBKeyType::Binary(vec![255]),
        IndexedDBKeyType::Array(Vec::new()),
        IndexedDBKeyType::Array(vec![number(0.0)]),
        IndexedDBKeyType::Array(vec![number(1.0)]),
        IndexedDBKeyType::Array(vec![number(1.0), number(2.0)]),
        IndexedDBKeyType::Array(vec![string("a")]),
        IndexedDBKeyType::Array(vec![IndexedDBKeyType::Array(vec![number(0.0)])]),
    ]
}

// (a) `partial_cmp` on valid keys must be a strict weak order: reflexive
// equivalence, antisymmetric, and transitive in `<`, `>` and equality
// (incomparability). Exhaustively over a basket of interesting keys:
#[test]
fn the_sample_basket_is_a_strict_weak_order() {
    let keys = sample_keys();
    for key in &keys {
        assert_eq!(
            key.partial_cmp(key),
            Some(Ordering::Equal),
            "{key:?} equals itself"
        );
    }
    for a in &keys {
        for b in &keys {
            assert_eq!(
                a.partial_cmp(b).unwrap().reverse(),
                b.partial_cmp(a).unwrap(),
                "antisymmetry of {a:?} and {b:?}"
            );
        }
    }
    for a in &keys {
        for b in &keys {
            for c in &keys {
                assert!(merge_holds(a, b, c), "triple {a:?}, {b:?}, {c:?}");
            }
        }
    }
}

// (a) The same property over randomly generated keys (every permutation of
// a triple is sampled over time).
#[test]
fn random_keys_form_a_strict_weak_order() {
    fn property(a: ValidKey, b: ValidKey, c: ValidKey) -> bool {
        let (ka, kb, kc) = (&a.0, &b.0, &c.0);
        ka.partial_cmp(ka) == Some(Ordering::Equal) &&
            kb.partial_cmp(kb) == Some(Ordering::Equal) &&
            kc.partial_cmp(kc) == Some(Ordering::Equal) &&
            ka.partial_cmp(kb).unwrap().reverse() == kb.partial_cmp(ka).unwrap() &&
            ka.partial_cmp(kc).unwrap().reverse() == kc.partial_cmp(ka).unwrap() &&
            kb.partial_cmp(kc).unwrap().reverse() == kc.partial_cmp(kb).unwrap() &&
            merge_holds(ka, kb, kc) &&
            merge_holds(kb, kc, ka) &&
            merge_holds(kc, ka, kb) &&
            merge_holds(ka, kc, kb) &&
            merge_holds(kc, kb, ka) &&
            merge_holds(kb, ka, kc)
    }
    quickcheck(property as fn(ValidKey, ValidKey, ValidKey) -> bool);
}

// (h) The comparison is total on valid keys: NaN — the only value that
// makes `partial_cmp` return `None` — is not a valid key.
#[test]
fn comparison_of_valid_keys_is_total() {
    fn property(a: ValidKey, b: ValidKey) -> bool {
        a.0.partial_cmp(&b.0).is_some()
    }
    quickcheck(property as fn(ValidKey, ValidKey) -> bool);
}

// (b) Steps 3-10 of "compare two keys": any number < any date < any string
// < any binary < any array, regardless of the values inside.
#[test]
fn the_type_order_is_number_date_string_binary_array() {
    let number = IndexedDBKeyType::Number(0.0);
    let date = IndexedDBKeyType::Date(0.0);
    let string = IndexedDBKeyType::String(String::new());
    let binary = IndexedDBKeyType::Binary(Vec::new());
    let array = IndexedDBKeyType::Array(Vec::new());
    let pairs = [
        (&number, &date),
        (&number, &string),
        (&number, &binary),
        (&number, &array),
        (&date, &string),
        (&date, &binary),
        (&date, &array),
        (&string, &binary),
        (&string, &array),
        (&binary, &array),
    ];
    for (lower, higher) in pairs {
        assert_eq!(
            lower.partial_cmp(higher),
            Some(Ordering::Less),
            "{lower:?} < {higher:?}"
        );
        assert_eq!(higher.partial_cmp(lower), Some(Ordering::Greater));
    }
}

// (b) The same over random keys of any type: the type rank alone decides
// cross-type comparisons.
#[test]
fn cross_type_comparisons_follow_the_type_order() {
    fn property(a: ValidKey, b: ValidKey) -> bool {
        let rank = |key: &IndexedDBKeyType| match key {
            IndexedDBKeyType::Number(_) => 0,
            IndexedDBKeyType::Date(_) => 1,
            IndexedDBKeyType::String(_) => 2,
            IndexedDBKeyType::Binary(_) => 3,
            IndexedDBKeyType::Array(_) => 4,
        };
        match rank(&a.0).cmp(&rank(&b.0)) {
            Ordering::Equal => true,
            Ordering::Less => a.0.partial_cmp(&b.0) == Some(Ordering::Less),
            Ordering::Greater => a.0.partial_cmp(&b.0) == Some(Ordering::Greater),
        }
    }
    quickcheck(property as fn(ValidKey, ValidKey) -> bool);
}

// (c) Number keys order by numeric value (including -0.0 vs 0.0, which are
// the same key because ECMAScript relational comparison treats them as
// equal, and ±Infinity, which bounds the range).
#[test]
fn numbers_order_by_numeric_value() {
    fn property(a: ValidNumber, b: ValidNumber) -> bool {
        IndexedDBKeyType::Number(a.0).partial_cmp(&IndexedDBKeyType::Number(b.0)) ==
            Some(a.0.partial_cmp(&b.0).expect("valid numbers are never NaN"))
    }
    quickcheck(property as fn(ValidNumber, ValidNumber) -> bool);
}

// (c) The same for dates: they order by their time value.
#[test]
fn dates_order_by_time_value() {
    fn property(a: ValidDate, b: ValidDate) -> bool {
        IndexedDBKeyType::Date(a.0).partial_cmp(&IndexedDBKeyType::Date(b.0)) ==
            Some(a.0.partial_cmp(&b.0).expect("valid dates are never NaN"))
    }
    quickcheck(property as fn(ValidDate, ValidDate) -> bool);
}

// (c) Edge values: -0.0/+0.0 are equal, ±Infinity bound the range, and
// adjacent doubles (one ULP apart) still order by value.
#[test]
fn number_edge_values_order_by_value() {
    assert_eq!(
        IndexedDBKeyType::Number(-0.0).partial_cmp(&IndexedDBKeyType::Number(0.0)),
        Some(Ordering::Equal)
    );
    assert!(IndexedDBKeyType::Number(-0.0) == IndexedDBKeyType::Number(0.0));
    let ascending = [
        f64::NEG_INFINITY,
        f64::MIN,
        -1.0,
        -f64::MIN_POSITIVE,
        -0.0,
        f64::MIN_POSITIVE,
        1.0,
        f64::from_bits(1.0f64.to_bits() + 1),
        2.0,
        f64::MAX,
        f64::INFINITY,
    ];
    for pair in ascending.windows(2) {
        assert_eq!(
            pair[0].partial_cmp(&pair[1]),
            Some(Ordering::Less),
            "{} < {}",
            pair[0],
            pair[1]
        );
        assert!(IndexedDBKeyType::Number(pair[0]) < IndexedDBKeyType::Number(pair[1]));
    }
}

// (d) Strings order by their UTF-16 code units, NOT by UTF-8 bytes: a JS
// string is a sequence of UTF-16 code units, and an astral character (which
// starts with a surrogate below U+E000 in UTF-16) sorts BEFORE every BMP
// character above U+E000, while its UTF-8 bytes sort AFTER theirs.
//
// Regression: the String arm of `PartialOrd` used to be `a.partial_cmp(b)`,
// which compares UTF-8 bytes; quickcheck found the pair below.
#[test]
fn strings_order_by_utf16_code_units() {
    fn property(a: ValidString, b: ValidString) -> bool {
        IndexedDBKeyType::String(a.0.clone()).partial_cmp(&IndexedDBKeyType::String(b.0.clone())) ==
            Some(utf16_code_unit_compare(&a.0, &b.0))
    }
    quickcheck(property as fn(ValidString, ValidString) -> bool);
}

// (d) The smallest cases, found by quickcheck: U+10000 is the UTF-16 pair
// [0xD800, 0xDC00] and sorts before U+E000 = [0xE000] because 0xD800 <
// 0xE000; in UTF-8 their bytes are F0 90 80 80 vs EE 80 80 and 0xF0 >
// 0xEE, so a byte-wise comparison of the strings returns the opposite
// order. The same divergence holds for U+1F600 (😀) vs U+FF21 (Ａ) —
// [0xD83D, 0xDE00] vs [0xFF21] — and for U+10000 vs U+FFFF.
#[test]
fn astral_characters_sort_before_the_top_of_the_basic_plane() {
    let astral_first = IndexedDBKeyType::String("\u{10000}".to_string());
    let private_use_start = IndexedDBKeyType::String("\u{E000}".to_string());
    assert_eq!(
        astral_first.partial_cmp(&private_use_start),
        Some(Ordering::Less)
    );

    let emoji = IndexedDBKeyType::String("\u{1F600}".to_string());
    let fullwidth_a = IndexedDBKeyType::String("\u{FF21}".to_string());
    assert_eq!(emoji.partial_cmp(&fullwidth_a), Some(Ordering::Less));

    let bmp_last = IndexedDBKeyType::String("\u{FFFF}".to_string());
    let astral_first_again = IndexedDBKeyType::String("\u{10000}".to_string());
    assert_eq!(
        astral_first_again.partial_cmp(&bmp_last),
        Some(Ordering::Less)
    );
}

// (e) Binary keys order byte-wise, and a proper prefix sorts first.
#[test]
fn binary_keys_order_bytewise() {
    fn property(a: ValidBinary, b: ValidBinary) -> bool {
        IndexedDBKeyType::Binary(a.0.clone()).partial_cmp(&IndexedDBKeyType::Binary(b.0.clone())) ==
            Some(a.0.cmp(&b.0))
    }
    quickcheck(property as fn(ValidBinary, ValidBinary) -> bool);

    let cases: [(Vec<u8>, Vec<u8>); 4] = [
        (Vec::new(), vec![0]),
        (vec![1], vec![1, 0]),
        (vec![1], vec![1, 255]),
        (vec![2], vec![1, 255]),
    ];
    for (shorter, longer) in cases {
        assert_eq!(
            IndexedDBKeyType::Binary(shorter.clone())
                .partial_cmp(&IndexedDBKeyType::Binary(longer.clone())),
            Some(shorter.cmp(&longer))
        );
    }
    assert!(IndexedDBKeyType::Binary(vec![1]) < IndexedDBKeyType::Binary(vec![1, 0]));
}

// (f) Arrays order element by element (with the key order itself) and then
// shorter before longer.
#[test]
fn arrays_order_element_wise_then_by_length() {
    fn property(a: ValidArray, b: ValidArray) -> bool {
        let expected =
            a.0.iter()
                .zip(b.0.iter())
                .map(|(x, y)| x.partial_cmp(y).expect("valid keys are never NaN"))
                .find(|order| *order != Ordering::Equal)
                .unwrap_or_else(|| a.0.len().cmp(&b.0.len()));
        IndexedDBKeyType::Array(a.0.clone()).partial_cmp(&IndexedDBKeyType::Array(b.0.clone())) ==
            Some(expected)
    }
    quickcheck(property as fn(ValidArray, ValidArray) -> bool);
}

// (f) The empty array is the smallest array, and a proper prefix sorts
// before its extensions.
#[test]
fn the_empty_array_is_the_smallest_array() {
    let empty = IndexedDBKeyType::Array(Vec::new());
    assert!(empty == IndexedDBKeyType::Array(Vec::new()));
    assert!(empty < IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(0.0)]));
    assert!(
        IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(1.0)]) <
            IndexedDBKeyType::Array(vec![
                IndexedDBKeyType::Number(1.0),
                IndexedDBKeyType::Number(2.0)
            ])
    );
}

// (g) Equality agrees exactly with the comparison: `a == b` if and only if
// `a.partial_cmp(b)` is `Equal`. (This fork has no `Hash`/`Eq`
// implementation for `IndexedDBKeyType`, so hash consistency cannot be
// checked here.)
#[test]
fn equality_agrees_with_comparison() {
    fn property(a: ValidKey, b: ValidKey) -> bool {
        (a.0 == b.0) == (a.0.partial_cmp(&b.0) == Some(Ordering::Equal))
    }
    quickcheck(property as fn(ValidKey, ValidKey) -> bool);
}

// The full "compare two keys" algorithm against the independent oracle.
// More tests than the default 100, because a random pair of *arbitrary*
// keys rarely lands on the pair of strings that a comparison by bytes gets
// wrong: ValidKey(String("\u{E000}")) vs ValidKey(String("\u{10000}")).
#[test]
fn all_keys_match_the_spec_oracle() {
    fn property(a: ValidKey, b: ValidKey) -> bool {
        a.0.partial_cmp(&b.0) == Some(spec_compare(&a.0, &b.0))
    }
    QuickCheck::new()
        .tests(1000)
        .quickcheck(property as fn(ValidKey, ValidKey) -> bool);
}
