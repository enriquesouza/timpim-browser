/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): pure-Rust GitHub Releases update checker, SemVer comparator,
//! and SHA-256 artifact checksum verifier.
//!
//! All network checks enforce strict HTTPS-only URLs (both at validation time
//! and on the `hyper-rustls` connector), a 10-second total timeout, bounded
//! response bodies, and `User-Agent: timpim/<version>`.

use std::cmp::Ordering;
use std::io::{self, Read};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::Duration;

use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, header};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use url::Url;

/// Default GitHub Releases API endpoint for `timpim`.
pub const DEFAULT_UPDATE_URL: &str =
    "https://api.github.com/repos/enriquesouza/timpim/releases/latest";

/// Environment variable that overrides [`DEFAULT_UPDATE_URL`] (must still be HTTPS).
pub const UPDATE_URL_ENV: &str = "TIMPIM_UPDATE_URL";

/// Maximum wall-clock duration allowed for a complete update check request.
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum UTF-8 byte length retained in memory for parsed `release_notes`.
pub const MAX_RELEASE_NOTES_BYTES: usize = 16 * 1024;

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

static UPDATER_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static UPDATER_CANCEL_NOTIFY: OnceLock<Notify> = OnceLock::new();

fn updater_cancel_notify() -> &'static Notify {
    UPDATER_CANCEL_NOTIFY.get_or_init(Notify::new)
}

/// Signal any in-flight background update check to abort immediately on process exit.
pub fn shutdown() {
    UPDATER_SHUTDOWN.store(true, AtomicOrdering::Release);
    updater_cancel_notify().notify_waiters();
}

/// Returns `true` after [`shutdown`] has been called during process teardown.
pub fn is_shutting_down() -> bool {
    UPDATER_SHUTDOWN.load(AtomicOrdering::Acquire)
}

/// Status of an update check for `timpim`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate {
        current: String,
    },
    Available {
        version: String,
        download_url: String,
        release_notes: String,
        sha256: Option<String>,
    },
    Error(String),
}

/// A parsed SemVer 2.0.0 version (`major.minor.patch[-prerelease]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<PreReleaseId>,
}

/// A single dot-separated SemVer 2.0.0 pre-release identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreReleaseId {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreReleaseId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreReleaseId::Numeric(a), PreReleaseId::Numeric(b)) => a.cmp(b),
            (PreReleaseId::Numeric(_), PreReleaseId::AlphaNumeric(_)) => Ordering::Less,
            (PreReleaseId::AlphaNumeric(_), PreReleaseId::Numeric(_)) => Ordering::Greater,
            (PreReleaseId::AlphaNumeric(a), PreReleaseId::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => Ordering::Equal,
                    // Per SemVer 2.0.0 §11.3, a normal release has higher precedence
                    // than a pre-release version with the same major.minor.patch.
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => {
                        for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                            let ord = a.cmp(b);
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        self.prerelease.len().cmp(&other.prerelease.len())
                    },
                },
            )
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parse a SemVer 2.0.0 string, stripping an optional leading `v`/`V` prefix
/// and ignoring `+build` metadata per SemVer 2.0.0 §10.
pub fn parse_semver(input: &str) -> Option<SemVer> {
    let trimmed = input.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);

    // Strip build metadata (`+...`) after validating it is non-empty if present.
    let without_build = match without_v.split_once('+') {
        Some((before, build)) => {
            if build.is_empty() ||
                build.split('.').any(|part| {
                    part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return None;
            }
            before
        },
        None => without_v,
    };

    let (core, pre_str) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };

    let mut parts = core.split('.');
    let major = parse_semver_numeric(parts.next()?)?;
    let minor = parse_semver_numeric(parts.next()?)?;
    let patch = parse_semver_numeric(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }

    let mut prerelease = Vec::new();
    if let Some(pre) = pre_str {
        if pre.is_empty() {
            return None;
        }
        for ident in pre.split('.') {
            if ident.is_empty() ||
                !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return None;
            }
            if ident.bytes().all(|b| b.is_ascii_digit()) {
                let value = parse_semver_numeric(ident)?;
                prerelease.push(PreReleaseId::Numeric(value));
            } else {
                prerelease.push(PreReleaseId::AlphaNumeric(ident.to_owned()));
            }
        }
    }

    Some(SemVer {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn parse_semver_numeric(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // SemVer 2.0.0 forbids leading zeroes on multi-digit numeric identifiers.
    if part.len() > 1 && part.starts_with('0') {
        return None;
    }
    part.parse::<u64>().ok()
}

/// Return `true` if `latest` is a valid SemVer strictly newer than `current`.
///
/// Fails closed (`false`) if either version string is invalid.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let (Some(current_ver), Some(latest_ver)) = (parse_semver(current), parse_semver(latest))
    else {
        return false;
    };
    latest_ver > current_ver
}

/// Compute the lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let digest_bytes: &[u8] = digest.as_ref();
    let mut out = String::with_capacity(64);
    for &byte in digest_bytes {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Verify that `bytes` matches `expected_hex` (SHA-256) in constant time.
///
/// Accepts lowercase or uppercase 64-character hex strings and an optional
/// `sha256:` prefix (as returned by the GitHub Releases API `asset.digest` field).
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let Some(expected_bytes) = decode_sha256_hex(expected_hex) else {
        return false;
    };

    let actual_digest = Sha256::digest(bytes);
    constant_time_eq_32(actual_digest.as_ref(), &expected_bytes)
}

/// Stream-verify a reader (e.g. a 200 MiB `.dmg`/`.AppImage` file) against `expected_hex`
/// in 64 KiB stack chunks without buffering the artifact in RAM.
pub fn verify_sha256_reader<R: Read>(mut reader: R, expected_hex: &str) -> io::Result<bool> {
    let Some(expected_bytes) = decode_sha256_hex(expected_hex) else {
        return Ok(false);
    };

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_digest = hasher.finalize();
    Ok(constant_time_eq_32(actual_digest.as_ref(), &expected_bytes))
}

fn constant_time_eq_32(actual_bytes: &[u8], expected_bytes: &[u8; 32]) -> bool {
    if actual_bytes.len() != expected_bytes.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in actual_bytes.iter().zip(expected_bytes.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn decode_sha256_hex(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    let hex = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sha256:"))
    {
        &trimmed[7..]
    } else if trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sha-256:"))
    {
        &trimmed[8..]
    } else {
        trimmed
    }
    .trim();

    if hex.len() != 64 {
        return None;
    }

    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[2 * i])?;
        let lo = hex_nibble(bytes[2 * i + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Validate that `raw` is a well-formed HTTPS URL without embedded credentials.
pub fn validate_https_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).map_err(|err| format!("invalid update URL: {err}"))?;
    if url.scheme() != "https" {
        return Err(format!(
            "update URL must use https:// (got '{}://')",
            url.scheme()
        ));
    }
    if url.host_str().is_none() {
        return Err("update URL is missing a host".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("update URL must not contain embedded credentials".to_owned());
    }
    Ok(url)
}

/// Resolve the configured update endpoint from `TIMPIM_UPDATE_URL` or
/// [`DEFAULT_UPDATE_URL`], enforcing strict HTTPS-only.
pub fn resolve_update_url() -> Result<Url, String> {
    let override_url = std::env::var(UPDATE_URL_ENV).ok();
    resolve_update_url_from(override_url.as_deref())
}

/// Pure helper backing [`resolve_update_url`] so callers and tests can supply
/// an explicit override without mutating process environment variables.
pub fn resolve_update_url_from(override_url: Option<&str>) -> Result<Url, String> {
    let candidate = override_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_UPDATE_URL);
    validate_https_url(candidate)
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// Parse a GitHub Releases API JSON payload and compare it against
/// `current_version` for the current host platform.
pub fn parse_github_release(json: &str, current_version: &str) -> UpdateStatus {
    parse_github_release_for_platform(
        json,
        current_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn parse_github_release_for_platform(
    json: &str,
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> UpdateStatus {
    let Some(current_semver) = parse_semver(current_version) else {
        return UpdateStatus::Error(format!(
            "current version '{current_version}' is not valid SemVer"
        ));
    };

    let release: GitHubRelease = match serde_json::from_str(json) {
        Ok(parsed) => parsed,
        Err(error) => return UpdateStatus::Error(format!("invalid release JSON: {error}")),
    };

    if release.draft || release.prerelease {
        return UpdateStatus::UpToDate {
            current: current_version.to_owned(),
        };
    }

    let Some(latest_semver) = parse_semver(&release.tag_name) else {
        return UpdateStatus::Error(format!(
            "release tag '{}' is not valid SemVer",
            release.tag_name
        ));
    };

    if latest_semver <= current_semver {
        return UpdateStatus::UpToDate {
            current: current_version.to_owned(),
        };
    }

    let selected_asset = select_platform_asset(&release.assets, target_os, target_arch);
    let raw_download_url = selected_asset
        .map(|asset| asset.browser_download_url.as_str())
        .unwrap_or(release.html_url.as_str());

    let download_url = match validate_https_url(raw_download_url) {
        Ok(url) => url.into(),
        Err(error) => {
            return UpdateStatus::Error(format!("rejected release download URL: {error}"));
        },
    };

    let mut release_notes = release.body.unwrap_or_default();
    let sha256 = selected_asset
        .and_then(|asset| asset.digest.as_deref())
        .and_then(normalize_sha256_hex)
        .or_else(|| {
            extract_sha256_from_notes(
                &release_notes,
                selected_asset.map(|asset| asset.name.as_str()),
                &release.assets,
            )
        });

    truncate_release_notes_in_place(&mut release_notes);

    let normalized_version = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();

    UpdateStatus::Available {
        version: normalized_version,
        download_url,
        release_notes,
        sha256,
    }
}

fn truncate_release_notes_in_place(notes: &mut String) {
    if notes.len() <= MAX_RELEASE_NOTES_BYTES {
        return;
    }
    let mut end = MAX_RELEASE_NOTES_BYTES;
    while end > 0 && !notes.is_char_boundary(end) {
        end -= 1;
    }
    notes.truncate(end);
    notes.shrink_to_fit();
}

fn select_platform_asset<'a>(
    assets: &'a [GitHubAsset],
    target_os: &str,
    target_arch: &str,
) -> Option<&'a GitHubAsset> {
    let mut best: Option<(u8, &'a GitHubAsset)> = None;

    for asset in assets {
        let lower = asset.name.to_ascii_lowercase();
        if is_auxiliary_asset(&lower) {
            continue;
        }

        let mentions_macos = lower.contains("macos") ||
            lower.contains("darwin") ||
            lower.contains("osx") ||
            lower.ends_with(".dmg") ||
            lower.ends_with(".pkg");
        let mentions_linux = lower.contains("linux") ||
            lower.ends_with(".appimage") ||
            lower.ends_with(".deb") ||
            lower.ends_with(".rpm");
        let mentions_windows = lower.contains("windows") ||
            lower.contains("win64") ||
            lower.contains("win32") ||
            lower.ends_with(".msi") ||
            lower.ends_with(".exe");

        let os_match = match target_os {
            "macos" => mentions_macos && !mentions_linux && !mentions_windows,
            "linux" => mentions_linux && !mentions_macos && !mentions_windows,
            "windows" => mentions_windows && !mentions_macos && !mentions_linux,
            _ => false,
        };

        if !os_match {
            continue;
        }

        let mentions_arm64 = lower.contains("arm64") || lower.contains("aarch64");
        let mentions_x86_64 =
            lower.contains("x86_64") || lower.contains("amd64") || lower.contains("x64");
        let mentions_other_arch = lower.contains("i686") ||
            lower.contains("i386") ||
            lower.contains("armv7") ||
            lower.contains("riscv64") ||
            lower.contains("ppc64") ||
            lower.contains("s390x") ||
            (!mentions_x86_64 && lower.contains("x86"));
        let is_universal = lower.contains("universal");

        let (arch_match, conflicting_arch) = match target_arch {
            "aarch64" => (mentions_arm64, mentions_x86_64 || mentions_other_arch),
            "x86_64" => (mentions_x86_64, mentions_arm64 || mentions_other_arch),
            other => {
                let exact = lower.contains(other);
                let other_known = mentions_arm64 || mentions_x86_64 || mentions_other_arch;
                (exact, !exact && other_known)
            },
        };

        if conflicting_arch && !is_universal {
            continue;
        }

        let score = if arch_match {
            3
        } else if is_universal {
            2
        } else {
            1
        };
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, asset));
        }
    }

    best.map(|(_, asset)| asset)
}

fn is_auxiliary_asset(lower_name: &str) -> bool {
    lower_name.ends_with(".sha256") ||
        lower_name.ends_with(".sha256sum") ||
        lower_name.ends_with(".sig") ||
        lower_name.ends_with(".asc") ||
        lower_name.contains("sha256sum") ||
        lower_name.contains("checksums")
}

fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let bytes = decode_sha256_hex(raw)?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Some(out)
}

fn extract_sha256_from_notes(
    notes: &str,
    asset_name: Option<&str>,
    all_assets: &[GitHubAsset],
) -> Option<String> {
    if let Some(name) = asset_name {
        let lower_name = name.to_ascii_lowercase();
        for line in notes.lines() {
            if line.to_ascii_lowercase().contains(&lower_name) &&
                let Some(hex) = find_sha256_token_in_line(line)
            {
                return Some(hex);
            }
        }
        // Skip untargeted fallback when the release has multiple assets so a
        // digest belonging to a different OS/arch is never attached to `name`.
        if all_assets.len() > 1 {
            return None;
        }
    } else if !all_assets.is_empty() {
        // Falling back to `html_url` when assets exist for other platforms:
        // do not attach another platform's digest to the release webpage URL.
        return None;
    }

    let other_asset_names: Vec<String> = all_assets
        .iter()
        .map(|asset| asset.name.to_ascii_lowercase())
        .filter(|name| asset_name.is_none_or(|selected| !selected.eq_ignore_ascii_case(name)))
        .collect();

    let mut candidate: Option<String> = None;
    for line in notes.lines() {
        let lower = line.to_ascii_lowercase();
        if other_asset_names
            .iter()
            .any(|other| !other.is_empty() && lower.contains(other.as_str()))
        {
            continue;
        }
        if (lower.contains("sha256") || lower.contains("sha-256")) &&
            let Some(hex) = find_sha256_token_in_line(line)
        {
            match &candidate {
                None => candidate = Some(hex),
                Some(existing) if existing == &hex => {},
                // Ambiguous: multiple distinct hashes in notes without a matching asset name.
                Some(_) => return None,
            }
        }
    }
    candidate
}

fn find_sha256_token_in_line(line: &str) -> Option<String> {
    for token in line.split_whitespace() {
        let cleaned = token.trim_matches(|ch: char| {
            matches!(
                ch,
                '`' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '*' | ':'
            )
        });
        if let Some(hex) = normalize_sha256_hex(cleaned) {
            return Some(hex);
        }
    }
    None
}

/// Query the configured GitHub Releases endpoint (`TIMPIM_UPDATE_URL` or
/// [`DEFAULT_UPDATE_URL`]) over strict HTTPS with a 10-second timeout.
pub async fn check_for_updates(current_version: &str) -> UpdateStatus {
    let url = match resolve_update_url() {
        Ok(url) => url,
        Err(error) => return UpdateStatus::Error(error),
    };
    check_for_updates_url(url, current_version).await
}

/// Query an explicit update endpoint URL over strict HTTPS with a 10-second timeout.
pub async fn check_for_updates_at(url: &str, current_version: &str) -> UpdateStatus {
    let parsed = match validate_https_url(url) {
        Ok(valid) => valid,
        Err(error) => return UpdateStatus::Error(error),
    };
    check_for_updates_url(parsed, current_version).await
}

fn format_user_agent(current_version: &str) -> Result<String, String> {
    let parsed = parse_semver(current_version)
        .ok_or_else(|| format!("current version '{current_version}' is not valid SemVer"))?;
    Ok(format!(
        "timpim/{}.{}.{}",
        parsed.major, parsed.minor, parsed.patch
    ))
}

async fn race_shutdown<F, T>(fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    if is_shutting_down() {
        return None;
    }
    let notify = updater_cancel_notify();
    let mut fut = pin!(fut);
    let mut notified = pin!(notify.notified());
    let _ = notified.as_mut().enable();
    if is_shutting_down() {
        return None;
    }
    std::future::poll_fn(|cx| {
        if is_shutting_down() {
            return Poll::Ready(None);
        }
        if let Poll::Ready(value) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(value));
        }
        if notified.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    })
    .await
}

async fn check_for_updates_url(initial_url: Url, current_version: &str) -> UpdateStatus {
    let user_agent = match format_user_agent(current_version) {
        Ok(ua) => ua,
        Err(error) => return UpdateStatus::Error(error),
    };
    let Some(timed) = race_shutdown(tokio::time::timeout(
        UPDATE_TIMEOUT,
        fetch_release_json_bytes(initial_url, &user_agent),
    ))
    .await
    else {
        return UpdateStatus::Error("update check cancelled for shutdown".to_owned());
    };

    match timed {
        Ok(Ok(bytes)) => match std::str::from_utf8(&bytes) {
            Ok(body) => parse_github_release(body, current_version),
            Err(error) => {
                UpdateStatus::Error(format!("update response was not valid UTF-8: {error}"))
            },
        },
        Ok(Err(error)) => UpdateStatus::Error(error),
        Err(_) => UpdateStatus::Error(format!(
            "update check timed out after {}s",
            UPDATE_TIMEOUT.as_secs()
        )),
    }
}

async fn fetch_release_json_bytes(mut current_url: Url, user_agent: &str) -> Result<Bytes, String> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(provider)
        .map_err(|error| format!("failed to configure TLS for updater: {error}"))?
        .https_only()
        .enable_http1()
        .enable_http2()
        .build();

    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new())
        .timer(TokioTimer::new())
        .pool_timer(TokioTimer::new())
        .build(https);

    for _hop in 0..=MAX_REDIRECTS {
        validate_https_url(current_url.as_str())?;

        let request = Request::builder()
            .method(Method::GET)
            .uri(current_url.as_str())
            .header(header::USER_AGENT, user_agent)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .body(Empty::<Bytes>::new())
            .map_err(|error| format!("failed to build update request: {error}"))?;

        let response = client
            .request(request)
            .await
            .map_err(|error| format!("update request failed: {error}"))?;

        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
            else {
                return Err(format!(
                    "update server returned redirect {} without Location header",
                    status.as_u16()
                ));
            };
            let next_url = current_url
                .join(location)
                .map_err(|error| format!("invalid redirect URL: {error}"))?;
            // Re-enforce HTTPS-only on every redirect hop.
            current_url = validate_https_url(next_url.as_str())?;
            continue;
        }

        if status != StatusCode::OK {
            return Err(format!("update server returned HTTP {}", status.as_u16()));
        }

        let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|error| format!("failed to read update response body: {error}"))?;
        return Ok(collected.to_bytes());
    }

    Err(format!(
        "update check exceeded maximum of {MAX_REDIRECTS} redirects"
    ))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    #[test]
    fn semver_comparison_handles_edge_cases() {
        // Basic major / minor / patch and leading `v`/`V`.
        assert!(is_newer_version("0.2.0", "0.3.0"));
        assert!(is_newer_version("0.2.0", "v0.2.1"));
        assert!(is_newer_version("v0.2.0", "V0.10.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("v0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.3.0", "0.2.9"));

        // SemVer 2.0.0 §11 pre-release precedence ladder.
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for pair in ordered.windows(2) {
            assert!(
                is_newer_version(pair[0], pair[1]),
                "expected {} > {}",
                pair[1],
                pair[0]
            );
            assert!(
                !is_newer_version(pair[1], pair[0]),
                "expected {} not > {}",
                pair[0],
                pair[1]
            );
        }

        // Build metadata does not affect precedence.
        assert!(!is_newer_version("1.0.0+build.1", "1.0.0+build.2"));
        assert!(is_newer_version("1.0.0+build.1", "1.0.1+build.0"));

        // Malformed versions fail closed.
        assert!(!is_newer_version("0.2.0", "not-a-version"));
        assert!(!is_newer_version("not-a-version", "0.3.0"));
        assert!(!is_newer_version("0.2.0", "01.2.3"));
        assert!(!is_newer_version("0.2.0", "1.2"));
        assert!(!is_newer_version("0.2.0", "1.2.3.4"));
        assert!(!is_newer_version("0.2.0", "1.2.3-"));
        assert!(!is_newer_version("0.2.0", "1.2.3+"));
    }

    #[test]
    fn github_release_json_parsing_and_platform_selection() {
        let sha_macos = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let sha_linux = "486ea46224d1bb4fb680f34f7c9ad96a8f24ec88be73ea8e5a6c65260e9cb8a7";
        let payload = format!(
            r#"{{
                "tag_name": "v0.3.0",
                "draft": false,
                "prerelease": false,
                "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
                "body": "Faster rendering and session restore.\n- `timpim-0.3.0-linux-x86_64.AppImage`: `{sha_linux}`",
                "assets": [
                    {{
                        "name": "SHA256SUMS",
                        "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/SHA256SUMS"
                    }},
                    {{
                        "name": "timpim-0.3.0-macos-arm64.dmg",
                        "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-arm64.dmg",
                        "digest": "sha256:{sha_macos}"
                    }},
                    {{
                        "name": "timpim-0.3.0-linux-x86_64.AppImage",
                        "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-linux-x86_64.AppImage"
                    }}
                ]
            }}"#
        );

        let mac_status = parse_github_release_for_platform(&payload, "0.2.0", "macos", "aarch64");
        assert_eq!(
            mac_status,
            UpdateStatus::Available {
                version: "0.3.0".to_owned(),
                download_url: "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-arm64.dmg".to_owned(),
                release_notes: format!(
                    "Faster rendering and session restore.\n- `timpim-0.3.0-linux-x86_64.AppImage`: `{sha_linux}`"
                ),
                sha256: Some(sha_macos.to_owned()),
            }
        );

        let linux_status = parse_github_release_for_platform(&payload, "0.2.0", "linux", "x86_64");
        assert_eq!(
            linux_status,
            UpdateStatus::Available {
                version: "0.3.0".to_owned(),
                download_url: "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-linux-x86_64.AppImage".to_owned(),
                release_notes: format!(
                    "Faster rendering and session restore.\n- `timpim-0.3.0-linux-x86_64.AppImage`: `{sha_linux}`"
                ),
                sha256: Some(sha_linux.to_owned()),
            }
        );

        // Windows falls back to html_url when no Windows asset is attached.
        let win_status = parse_github_release_for_platform(&payload, "0.2.0", "windows", "x86_64");
        assert_eq!(
            win_status,
            UpdateStatus::Available {
                version: "0.3.0".to_owned(),
                download_url: "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0"
                    .to_owned(),
                release_notes: format!(
                    "Faster rendering and session restore.\n- `timpim-0.3.0-linux-x86_64.AppImage`: `{sha_linux}`"
                ),
                sha256: None,
            }
        );

        // Already up to date.
        assert_eq!(
            parse_github_release(&payload, "0.3.0"),
            UpdateStatus::UpToDate {
                current: "0.3.0".to_owned(),
            }
        );

        // Reject insecure HTTP download URL inside release payload.
        let http_asset = r#"{
            "tag_name": "v0.4.0",
            "html_url": "http://insecure.example/release"
        }"#;
        assert!(matches!(
            parse_github_release(http_asset, "0.2.0"),
            UpdateStatus::Error(_)
        ));

        // Draft releases are ignored.
        let draft = r#"{
            "tag_name": "v0.5.0",
            "draft": true,
            "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.5.0"
        }"#;
        assert_eq!(
            parse_github_release(draft, "0.2.0"),
            UpdateStatus::UpToDate {
                current: "0.2.0".to_owned(),
            }
        );
    }

    #[test]
    fn enforces_https_only_urls() {
        assert!(validate_https_url(DEFAULT_UPDATE_URL).is_ok());
        assert!(resolve_update_url_from(None).is_ok());
        assert!(resolve_update_url_from(Some("https://releases.timpim.app/latest.json")).is_ok());

        assert!(
            validate_https_url("http://api.github.com/repos/enriquesouza/timpim/releases/latest")
                .is_err()
        );
        assert!(validate_https_url("file:///etc/passwd").is_err());
        assert!(validate_https_url("ftp://example.com/release.json").is_err());
        assert!(validate_https_url("javascript:alert(1)").is_err());
        assert!(validate_https_url("https://user:pass@example.com/latest").is_err());
        assert!(resolve_update_url_from(Some("http://localhost:8080/latest")).is_err());

        // Async entry point fails immediately on non-HTTPS without opening a socket.
        let fut = pin!(check_for_updates_at(
            "http://example.com/latest.json",
            "0.2.0"
        ));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match fut.poll(&mut cx) {
            Poll::Ready(UpdateStatus::Error(message)) => {
                assert!(
                    message.contains("https://"),
                    "expected https error message, got: {message}"
                );
            },
            other => panic!("expected immediate HTTPS-only error, got {other:?}"),
        }
    }

    #[test]
    fn sha256_verification_matches_known_vectors() {
        // Empty input NIST FIPS 180-4 test vector.
        let empty_sha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(sha256_hex(b""), empty_sha);
        assert!(verify_sha256(b"", empty_sha));

        // "abc" NIST FIPS 180-4 test vector.
        let abc_sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_sha256(b"abc", abc_sha));
        assert!(verify_sha256(b"abc", &abc_sha.to_ascii_uppercase()));
        assert!(verify_sha256(b"abc", &format!("sha256:{abc_sha}")));
        assert!(verify_sha256(b"abc", &format!("  SHA256:{abc_sha}  ")));

        // Tampered data or malformed expected digest must return false.
        assert!(!verify_sha256(b"abd", abc_sha));
        assert!(!verify_sha256(b"abc", "ba7816bf"));
        assert!(!verify_sha256(b"abc", &"z".repeat(64)));
        assert!(!verify_sha256(b"abc", ""));
    }

    #[test]
    fn platform_selection_excludes_wrong_os_tarballs_and_conflicting_arch() {
        let payload = r#"{
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
            "assets": [
                {
                    "name": "timpim-0.3.0-macos-arm64.tar.gz",
                    "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-arm64.tar.gz"
                },
                {
                    "name": "timpim-0.3.0-source.tar.gz",
                    "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-source.tar.gz"
                },
                {
                    "name": "timpim-0.3.0-macos-x86_64.dmg",
                    "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-x86_64.dmg"
                },
                {
                    "name": "timpim-0.3.0-linux-x86_64.tar.gz",
                    "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-linux-x86_64.tar.gz"
                }
            ]
        }"#;

        // Linux aarch64 must NOT select macOS arm64 tarball, source tarball, or Linux x86_64.
        let linux_arm = parse_github_release_for_platform(payload, "0.2.0", "linux", "aarch64");
        assert!(matches!(
            linux_arm,
            UpdateStatus::Available { download_url, .. }
                if download_url == "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0"
        ));

        // Linux x86_64 selects the matching Linux x86_64 tarball.
        let linux_x64 = parse_github_release_for_platform(payload, "0.2.0", "linux", "x86_64");
        assert!(matches!(
            linux_x64,
            UpdateStatus::Available { download_url, .. }
                if download_url.ends_with("timpim-0.3.0-linux-x86_64.tar.gz")
        ));

        // macOS aarch64 rejects x86_64-only DMG and falls back to html_url.
        let mac_only_x64 = r#"{
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
            "assets": [
                {
                    "name": "timpim-0.3.0-macos-x86_64.dmg",
                    "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-x86_64.dmg"
                }
            ]
        }"#;
        let mac_arm_fallback =
            parse_github_release_for_platform(mac_only_x64, "0.2.0", "macos", "aarch64");
        assert!(matches!(
            mac_arm_fallback,
            UpdateStatus::Available { download_url, .. }
                if download_url == "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0"
        ));

        // Universal macOS asset is accepted on both aarch64 and x86_64.
        let mac_universal = r#"{
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
            "assets": [
                {
                    "name": "timpim-0.3.0-macos-universal.dmg",
                    "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-universal.dmg"
                }
            ]
        }"#;
        let mac_arm_uni =
            parse_github_release_for_platform(mac_universal, "0.2.0", "macos", "aarch64");
        assert!(matches!(
            mac_arm_uni,
            UpdateStatus::Available { download_url, .. }
                if download_url.ends_with("timpim-0.3.0-macos-universal.dmg")
        ));
    }

    #[test]
    fn notes_sha256_fallback_skips_other_assets_and_current_version_is_validated() {
        let other_sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        // Multi-asset release: notes only mention SHA256 for Linux, not macOS.
        let multi_asset_payload = format!(
            r#"{{
                "tag_name": "v0.3.0",
                "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
                "body": "SHA256: `{other_sha}`",
                "assets": [
                    {{
                        "name": "timpim-0.3.0-macos-arm64.dmg",
                        "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-arm64.dmg"
                    }},
                    {{
                        "name": "timpim-0.3.0-linux-x86_64.AppImage",
                        "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-linux-x86_64.AppImage"
                    }}
                ]
            }}"#
        );
        let mac_status =
            parse_github_release_for_platform(&multi_asset_payload, "0.2.0", "macos", "aarch64");
        assert!(matches!(
            mac_status,
            UpdateStatus::Available { sha256: None, .. }
        ));

        // Single-asset release: untargeted SHA256 in notes still applies.
        let single_asset_payload = format!(
            r#"{{
                "tag_name": "v0.3.0",
                "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
                "body": "SHA-256: `{other_sha}`",
                "assets": [
                    {{
                        "name": "timpim-0.3.0-macos-arm64.dmg",
                        "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-arm64.dmg"
                    }}
                ]
            }}"#
        );
        let single_status =
            parse_github_release_for_platform(&single_asset_payload, "0.2.0", "macos", "aarch64");
        assert!(matches!(
            single_status,
            UpdateStatus::Available { sha256: Some(ref hex), .. } if hex.as_str() == other_sha
        ));

        // Invalid current_version returns UpdateStatus::Error up front.
        assert!(matches!(
            parse_github_release(&single_asset_payload, "timpim 0.2.0 (Servo 0.9.0-abc)"),
            UpdateStatus::Error(_)
        ));
        assert_eq!(
            format_user_agent("v0.2.0-rc.1+build.4"),
            Ok("timpim/0.2.0".to_owned())
        );
        assert!(format_user_agent("timpim 0.2.0 (Servo 0.9.0)").is_err());

        let fut = pin!(check_for_updates_at(
            "https://example.com/latest.json",
            "timpim 0.2.0 (Servo 0.9.0)"
        ));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(
            fut.poll(&mut cx),
            Poll::Ready(UpdateStatus::Error(_))
        ));
    }

    #[test]
    fn release_notes_are_truncated_to_16_kib_after_sha256_extraction() {
        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let huge_notes = format!("{}é\nSHA256: `{sha}`", "a".repeat(40_000));
        let payload = serde_json::json!({
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/enriquesouza/timpim/releases/tag/v0.3.0",
            "body": huge_notes,
            "assets": [{
                "name": "timpim-0.3.0-macos-arm64.dmg",
                "browser_download_url": "https://github.com/enriquesouza/timpim/releases/download/v0.3.0/timpim-0.3.0-macos-arm64.dmg"
            }]
        })
        .to_string();

        let status = parse_github_release_for_platform(&payload, "0.2.0", "macos", "aarch64");
        match status {
            UpdateStatus::Available {
                release_notes,
                sha256,
                ..
            } => {
                assert!(release_notes.len() <= MAX_RELEASE_NOTES_BYTES);
                assert_eq!(sha256.as_deref(), Some(sha));
            },
            other => panic!("expected Available, got {other:?}"),
        }

        let abc_sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_sha256_reader(&b"abc"[..], abc_sha).unwrap());
        assert!(!verify_sha256_reader(&b"abd"[..], abc_sha).unwrap());
    }
}
