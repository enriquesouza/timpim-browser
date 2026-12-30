/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A file name is the one value of a directory listing that comes from disk and
//! reaches the page. It is written into an inline script, so it has to be a
//! string literal that cannot close that script.
//!
//! These tests used to sit next to the function; the library target of this
//! crate does not build its unit tests, so they never ran.

use net::test::script_string_literal;

#[test]
fn script_string_literal_neutralises_script_close() {
    let literal = script_string_literal("a</script><img src=x onerror=alert(1)>b");
    assert!(!literal.contains('<'));
    assert!(!literal.to_lowercase().contains("</script"));
}

#[test]
fn script_string_literal_keeps_debug_escaping() {
    // Quotes and backslashes from the input stay escaped so the result is
    // still a valid JavaScript string literal.
    assert_eq!(script_string_literal("a\"b\\c"), r#""a\"b\\c""#);
    assert_eq!(script_string_literal("plain"), r#""plain""#);
}

/// Reads back the literal the listing writes, the way JavaScript does: the
/// escapes that `{:?}` of a `str` produces, in braces, and the escape of four
/// digits that the listing writes in place of `<`.
fn javascript_string_value(literal: &str) -> String {
    let body = literal
        .strip_prefix('"')
        .and_then(|literal| literal.strip_suffix('"'))
        .expect("a double-quoted literal");
    let mut characters = body.chars();
    let mut value = String::new();
    while let Some(character) = characters.next() {
        if character != '\\' {
            value.push(character);
            continue;
        }
        match characters.next().expect("an escape after the backslash") {
            '\\' => value.push('\\'),
            '"' => value.push('"'),
            'n' => value.push('\n'),
            'r' => value.push('\r'),
            't' => value.push('\t'),
            '0' => value.push('\0'),
            'u' => {
                let mut digits = String::new();
                match characters.next().expect("an escape after \\u") {
                    '{' => loop {
                        match characters.next() {
                            Some('}') => break,
                            Some(digit) => digits.push(digit),
                            None => panic!("an unclosed code point escape"),
                        }
                    },
                    digit => {
                        digits.push(digit);
                        for _ in 0..3 {
                            digits.push(characters.next().expect("a code unit of four digits"));
                        }
                    },
                }
                let code_point = u32::from_str_radix(&digits, 16).unwrap();
                value.push(char::from_u32(code_point).unwrap());
            },
            other => panic!("an escape JavaScript would not read back: \\{other}"),
        }
    }
    value
}

#[test]
fn script_string_literal_reads_back_as_the_name() {
    // The escape the listing adds is read back by JavaScript as the character
    // it replaced, and so is every escape `{:?}` writes: the name arrives whole.
    let names = [
        "</script><script>alert(1)</script>",
        "a\"b\\c",
        "line\nbreak\tand\0null",
        "\u{7F}\u{9F}\u{2028}\u{2029}",
        "café 😀 ó",
        "'single' quotes",
    ];
    for name in names {
        let literal = script_string_literal(name);
        assert!(!literal.contains('<'), "{literal}");
        assert_eq!(javascript_string_value(&literal), name, "{literal}");
    }
}
