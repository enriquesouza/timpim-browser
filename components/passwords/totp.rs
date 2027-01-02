/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust RFC 6238 TOTP generator and RFC 4648 Base32 / `otpauth://totp/...` parser.
//!
//! Used by `PasswordVault` to compute 6- or 8-digit TOTP verification codes
//! directly inside Rust without exposing TOTP secrets to external callers or
//! logs.

use core::fmt;

use pbkdf2::hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

/// Default TOTP time step in seconds (RFC 6238).
pub const DEFAULT_TOTP_PERIOD_SECS: u64 = 30;
/// Default number of digits in a TOTP code.
pub const DEFAULT_TOTP_DIGITS: u32 = 6;

/// Hash algorithm used by HMAC-based TOTP (RFC 6238).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TotpAlgorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

/// Errors produced when parsing a `otpauth://totp/...` URI or Base32 secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TotpError {
    EmptySecret,
    InvalidBase32,
    InvalidUri,
    UnsupportedScheme,
    UnsupportedType,
    MissingSecret,
    InvalidAlgorithm,
    InvalidDigits,
    InvalidPeriod,
}

impl fmt::Display for TotpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TotpError::EmptySecret => f.write_str("TOTP secret is empty"),
            TotpError::InvalidBase32 => f.write_str("TOTP secret is not valid Base32"),
            TotpError::InvalidUri => f.write_str("TOTP URI is malformed"),
            TotpError::UnsupportedScheme => f.write_str("TOTP URI must use the otpauth scheme"),
            TotpError::UnsupportedType => f.write_str("only otpauth://totp URIs are supported"),
            TotpError::MissingSecret => f.write_str("TOTP URI is missing the secret parameter"),
            TotpError::InvalidAlgorithm => f.write_str("unsupported TOTP HMAC algorithm"),
            TotpError::InvalidDigits => f.write_str("TOTP digits must be 6 or 8"),
            TotpError::InvalidPeriod => f.write_str("TOTP period must be a positive integer"),
        }
    }
}

impl std::error::Error for TotpError {}

/// Parsed TOTP configuration. The decoded secret key is zeroized on drop and
/// redacted in [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq)]
pub struct TotpConfig {
    secret: Zeroizing<Vec<u8>>,
    algorithm: TotpAlgorithm,
    digits: u32,
    period: u64,
}

impl fmt::Debug for TotpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TotpConfig")
            .field("secret", &"[REDACTED]")
            .field("algorithm", &self.algorithm)
            .field("digits", &self.digits)
            .field("period", &self.period)
            .finish()
    }
}

impl TotpConfig {
    /// Construct a [`TotpConfig`] from raw secret bytes.
    pub fn from_raw_secret(
        secret: &[u8],
        algorithm: TotpAlgorithm,
        digits: u32,
        period: u64,
    ) -> Result<Self, TotpError> {
        if secret.is_empty() {
            return Err(TotpError::EmptySecret);
        }
        if !matches!(digits, 6 | 8) {
            return Err(TotpError::InvalidDigits);
        }
        if period == 0 {
            return Err(TotpError::InvalidPeriod);
        }
        Ok(Self {
            secret: Zeroizing::new(secret.to_vec()),
            algorithm,
            digits,
            period,
        })
    }

    pub fn algorithm(&self) -> TotpAlgorithm {
        self.algorithm
    }

    pub fn digits(&self) -> u32 {
        self.digits
    }

    pub fn period(&self) -> u64 {
        self.period
    }
}

/// Decode an RFC 4648 Base32 string (case-insensitive, ignoring ASCII
/// whitespace, hyphens `-`, and optional trailing `=` padding) into a
/// zeroize-on-drop buffer.
pub fn decode_base32(input: &str) -> Result<Zeroizing<Vec<u8>>, TotpError> {
    let mut cleaned = Zeroizing::new(Vec::with_capacity(input.len()));
    let mut saw_padding = false;

    for byte in input.bytes() {
        if byte.is_ascii_whitespace() || byte == b'-' {
            continue;
        }
        if byte == b'=' {
            saw_padding = true;
            continue;
        }
        if saw_padding {
            // Non-padding characters after `=` padding are malformed.
            return Err(TotpError::InvalidBase32);
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return Err(TotpError::InvalidBase32),
        };
        cleaned.push(val);
    }

    if cleaned.is_empty() {
        return Err(TotpError::EmptySecret);
    }

    // Valid unpadded RFC 4648 Base32 symbol counts mod 8 are 0, 2, 4, 5, 7.
    if matches!(cleaned.len() % 8, 1 | 3 | 6) {
        return Err(TotpError::InvalidBase32);
    }

    let mut out = Zeroizing::new(Vec::with_capacity(cleaned.len() * 5 / 8));
    let mut buffer: u32 = 0;
    let mut bits: u8 = 0;

    for &val in cleaned.iter() {
        buffer = (buffer << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
            buffer &= (1u32 << bits) - 1;
        }
    }
    buffer.zeroize();

    if out.is_empty() {
        return Err(TotpError::EmptySecret);
    }

    Ok(out)
}

fn parse_algorithm(raw: &str) -> Result<TotpAlgorithm, TotpError> {
    let mut normalized = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch != '-' && ch != '_' {
            normalized.push(ch.to_ascii_uppercase());
        }
    }
    match normalized.as_str() {
        "SHA1" => Ok(TotpAlgorithm::Sha1),
        "SHA256" => Ok(TotpAlgorithm::Sha256),
        "SHA512" => Ok(TotpAlgorithm::Sha512),
        _ => Err(TotpError::InvalidAlgorithm),
    }
}

/// Parse an `otpauth://totp/...` URI (as exported by Apple Passwords / 1Password
/// / Bitwarden) OR a raw Base32 secret string into a [`TotpConfig`].
pub fn parse_totp_uri(input: &str) -> Result<TotpConfig, TotpError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(TotpError::EmptySecret);
    }

    if !trimmed.contains("://") {
        let secret = decode_base32(trimmed)?;
        return Ok(TotpConfig {
            secret,
            algorithm: TotpAlgorithm::Sha1,
            digits: DEFAULT_TOTP_DIGITS,
            period: DEFAULT_TOTP_PERIOD_SECS,
        });
    }

    let url = Url::parse(trimmed).map_err(|_| TotpError::InvalidUri)?;
    if !url.scheme().eq_ignore_ascii_case("otpauth") {
        return Err(TotpError::UnsupportedScheme);
    }
    match url.host_str() {
        Some(host) if host.eq_ignore_ascii_case("totp") => {},
        _ => return Err(TotpError::UnsupportedType),
    }

    let mut raw_secret: Option<Zeroizing<String>> = None;
    let mut algorithm = TotpAlgorithm::Sha1;
    let mut digits = DEFAULT_TOTP_DIGITS;
    let mut period = DEFAULT_TOTP_PERIOD_SECS;

    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("secret") {
            let trimmed_val = value.trim();
            if !trimmed_val.is_empty() {
                raw_secret = Some(Zeroizing::new(trimmed_val.to_owned()));
            }
        } else if key.eq_ignore_ascii_case("algorithm") {
            let val = value.trim();
            if !val.is_empty() {
                algorithm = parse_algorithm(val)?;
            }
        } else if key.eq_ignore_ascii_case("digits") {
            let val = value.trim();
            if !val.is_empty() {
                digits = val.parse::<u32>().map_err(|_| TotpError::InvalidDigits)?;
                if !matches!(digits, 6 | 8) {
                    return Err(TotpError::InvalidDigits);
                }
            }
        } else if key.eq_ignore_ascii_case("period") {
            let val = value.trim();
            if !val.is_empty() {
                period = val.parse::<u64>().map_err(|_| TotpError::InvalidPeriod)?;
                if period == 0 {
                    return Err(TotpError::InvalidPeriod);
                }
            }
        }
    }

    let raw_secret = raw_secret.ok_or(TotpError::MissingSecret)?;
    let secret = decode_base32(raw_secret.as_str())?;
    Ok(TotpConfig {
        secret,
        algorithm,
        digits,
        period,
    })
}

/// Whether `uri_or_secret` parses cleanly as a `otpauth://totp/...` URI or
/// raw Base32 secret.
pub fn is_valid_totp_input(uri_or_secret: &str) -> bool {
    parse_totp_uri(uri_or_secret).is_ok()
}

fn compute_hmac_digest(
    algorithm: TotpAlgorithm,
    secret: &[u8],
    counter_bytes: &[u8; 8],
) -> Option<Zeroizing<Vec<u8>>> {
    match algorithm {
        TotpAlgorithm::Sha1 => {
            let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(secret).ok()?;
            mac.update(counter_bytes);
            Some(Zeroizing::new(mac.finalize().into_bytes().to_vec()))
        },
        TotpAlgorithm::Sha256 => {
            let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).ok()?;
            mac.update(counter_bytes);
            Some(Zeroizing::new(mac.finalize().into_bytes().to_vec()))
        },
        TotpAlgorithm::Sha512 => {
            let mut mac = <Hmac<Sha512> as KeyInit>::new_from_slice(secret).ok()?;
            mac.update(counter_bytes);
            Some(Zeroizing::new(mac.finalize().into_bytes().to_vec()))
        },
    }
}

/// Compute the RFC 6238 TOTP code from raw secret bytes and explicit parameters.
pub fn generate_totp_raw(
    secret: &[u8],
    now_unix_secs: u64,
    period: u64,
    digits: u32,
    algorithm: TotpAlgorithm,
) -> Option<String> {
    if secret.is_empty() || period == 0 || !matches!(digits, 6 | 8) {
        return None;
    }
    let counter = now_unix_secs / period;
    let counter_bytes = counter.to_be_bytes();
    let digest = compute_hmac_digest(algorithm, secret, &counter_bytes)?;
    if digest.len() < 4 {
        return None;
    }
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    if offset + 4 > digest.len() {
        return None;
    }
    let bin_code: u32 = ((u32::from(digest[offset]) & 0x7f) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    let modulo = 10u32.pow(digits);
    let otp = bin_code % modulo;
    Some(format!("{otp:0width$}", width = digits as usize))
}

/// Compute the RFC 6238 TOTP code for a parsed [`TotpConfig`] at `now_unix_secs`.
pub fn generate_totp(config: &TotpConfig, now_unix_secs: u64) -> String {
    generate_totp_raw(
        config.secret.as_slice(),
        now_unix_secs,
        config.period,
        config.digits,
        config.algorithm,
    )
    .expect("validated TotpConfig invariants guarantee code generation")
}

/// Parse an `otpauth://totp/...` URI or raw Base32 secret and generate the
/// current RFC 6238 TOTP code for `now_unix_secs`. Returns `None` on invalid input.
pub fn generate_totp_from_uri(uri_or_secret: &str, now_unix_secs: u64) -> Option<String> {
    let config = parse_totp_uri(uri_or_secret).ok()?;
    Some(generate_totp(&config, now_unix_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_base32_decode_handles_case_spaces_hyphens_and_padding() {
        assert_eq!(decode_base32("MY======").unwrap().as_slice(), b"f");
        assert_eq!(decode_base32("MZXQ====").unwrap().as_slice(), b"fo");
        assert_eq!(decode_base32("MZXW6===").unwrap().as_slice(), b"foo");
        assert_eq!(decode_base32("MZXW6YQ=").unwrap().as_slice(), b"foob");
        assert_eq!(decode_base32("MZXW6YTB").unwrap().as_slice(), b"fooba");
        assert_eq!(
            decode_base32("MZXW6YTBOI======").unwrap().as_slice(),
            b"foobar"
        );

        // Case-insensitive, spaces/hyphens ignored, padding optional.
        assert_eq!(decode_base32("mzxw-6ytb oi").unwrap().as_slice(), b"foobar",);
        assert_eq!(
            decode_base32("JBSW Y3DP-EHPK-3PXP").unwrap().as_slice(),
            b"Hello!\xde\xad\xbe\xef"
        );

        assert!(decode_base32("").is_err());
        assert!(decode_base32("====").is_err());
        assert!(decode_base32("JBSW=Y3DP").is_err());
        assert!(decode_base32("INVALID1").is_err());
        assert!(decode_base32("A").is_err());
    }

    #[test]
    fn rfc6238_appendix_b_test_vectors() {
        // Official RFC 6238 Appendix B secrets:
        // SHA-1 (20 bytes), SHA-256 (32 bytes), SHA-512 (64 bytes).
        let sha1_secret = b"12345678901234567890";
        let sha256_secret = b"12345678901234567890123456789012";
        let sha512_secret = b"1234567890123456789012345678901234567890123456789012345678901234";

        let vectors = [
            (59u64, "94287082", "46119246", "90693936"),
            (1_111_111_109, "07081804", "68084774", "25091201"),
            (1_111_111_111, "14050471", "67062674", "99943326"),
            (1_234_567_890, "89005924", "91819424", "93441116"),
            (2_000_000_000, "69279037", "90698825", "38618901"),
            (20_000_000_000, "65353130", "77737706", "47863826"),
        ];

        for (time, expected_sha1, expected_sha256, expected_sha512) in vectors {
            assert_eq!(
                generate_totp_raw(sha1_secret, time, 30, 8, TotpAlgorithm::Sha1).as_deref(),
                Some(expected_sha1),
                "SHA1 vector failed at time={time}"
            );
            assert_eq!(
                generate_totp_raw(sha256_secret, time, 30, 8, TotpAlgorithm::Sha256).as_deref(),
                Some(expected_sha256),
                "SHA256 vector failed at time={time}"
            );
            assert_eq!(
                generate_totp_raw(sha512_secret, time, 30, 8, TotpAlgorithm::Sha512).as_deref(),
                Some(expected_sha512),
                "SHA512 vector failed at time={time}"
            );
        }
    }

    #[test]
    fn otpauth_uri_parsing_and_apple_passwords_format() {
        // Base32("12345678901234567890") = GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ
        let uri_sha1 = "otpauth://totp/Example:alice%40example.com?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Example&algorithm=SHA1&digits=8&period=30";
        assert_eq!(
            generate_totp_from_uri(uri_sha1, 59).as_deref(),
            Some("94287082")
        );

        // 6-digit truncation of the same RFC 6238 vector ("94287082" -> "287082").
        let uri_default =
            "otpauth://totp/GitHub:alice?secret=gezdgnbv gy3tqojq gezdgnbv gy3tqojq&issuer=GitHub";
        assert_eq!(
            generate_totp_from_uri(uri_default, 59).as_deref(),
            Some("287082")
        );

        // Raw Base32 secret without otpauth:// prefix.
        assert_eq!(
            generate_totp_from_uri("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", 59).as_deref(),
            Some("287082")
        );

        // Base32("12345678901234567890123456789012")
        let uri_sha256 = "otpauth://totp/Test?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZA&algorithm=SHA-256&digits=8&period=30";
        assert_eq!(
            generate_totp_from_uri(uri_sha256, 59).as_deref(),
            Some("46119246")
        );

        // Custom period (e.g. 60s): time=118 => counter=1 (same as time=59 with period=30).
        let uri_custom_period =
            "otpauth://totp/Test?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&digits=8&period=60";
        assert_eq!(
            generate_totp_from_uri(uri_custom_period, 118).as_deref(),
            Some("94287082")
        );
    }

    #[test]
    fn totp_rejects_invalid_uris_and_redacts_debug() {
        assert_eq!(generate_totp_from_uri("", 59), None);
        assert_eq!(
            generate_totp_from_uri("otpauth://hotp/Test?secret=JBSWY3DPEHPK3PXP&counter=1", 59),
            None
        );
        assert_eq!(
            generate_totp_from_uri("https://example.com/?secret=JBSWY3DPEHPK3PXP", 59),
            None
        );
        assert_eq!(
            generate_totp_from_uri("otpauth://totp/Test?secret=JBSWY3DPEHPK3PXP&digits=7", 59),
            None
        );
        assert_eq!(
            generate_totp_from_uri("otpauth://totp/Test?secret=JBSWY3DPEHPK3PXP&period=0", 59),
            None
        );
        assert_eq!(
            generate_totp_from_uri(
                "otpauth://totp/Test?secret=JBSWY3DPEHPK3PXP&algorithm=MD5",
                59
            ),
            None
        );

        let cfg =
            parse_totp_uri("otpauth://totp/Example:alice?secret=JBSWY3DPEHPK3PXP&algorithm=SHA256")
                .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("JBSWY3DPEHPK3PXP"));
        assert!(!dbg.contains("Hello!"));
    }
}
