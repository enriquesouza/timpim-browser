/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust WebExtensions MV3 content-script subset and `.user.js` runtime for `timpim`.
//!
//! Responsibilities:
//! - Parse WebExtensions Manifest V3 (`manifest.json`) and Tampermonkey/Greasemonkey
//!   `==UserScript==` metadata blocks without regex or extra crate dependencies.
//! - Compile and evaluate MDN WebExtensions Match Patterns (`<all_urls>`, scheme/host/path
//!   wildcards, IDN punycode normalization, subdomain matching, exclusions) in Rust, gating
//!   script execution in Servo before JS is parsed or evaluated.
//! - Manage unpacked extensions and single `.user.js` files under `<config_dir>/extensions/`
//!   with strict path-traversal and symlink-escape protection and atomic state persistence
//!   in `<config_dir>/extensions-state.json`.
//! - Generate Rust-match-gated [`UserScript`]s that inject rule CSS as `<style>` elements
//!   only on matched origins and run each JS asset in its own isolated IIFE with hardened
//!   `chrome.runtime`, `chrome.storage.local`, `browser`, and `GM_*` shims.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fmt, fs};

use log::warn;
use serde::Serialize;
use serde_json::{Map, Value};
use servo::user_contents::{UserScriptId, UserStyleSheet, UserStyleSheetId};
use servo::{UserContentManager, UserScript};
use url::{Host, Url};

const EXTENSIONS_DIR_NAME: &str = "extensions";
const EXTENSIONS_STATE_FILE: &str = "extensions-state.json";
const MANIFEST_FILE_NAME: &str = "manifest.json";
const USERSCRIPT_SUFFIX: &str = ".user.js";

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024; // 1 MiB
const MAX_ASSET_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB per JS/CSS file
const MAX_INSTALL_TOTAL_BYTES: u64 = 50 * 1024 * 1024; // 50 MiB total per unpacked extension
const MAX_INSTALL_FILES: usize = 1000;
const MAX_COPY_DEPTH: usize = 32;

const ALL_URLS_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "ftp", "file"];
const HOST_REQUIRED_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "ftp"];

static STATE_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Error returned when parsing a WebExtensions Match Pattern fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchPatternError {
    pub pattern: String,
    pub reason: String,
}

impl MatchPatternError {
    fn new(pattern: &str, reason: impl Into<String>) -> Self {
        Self {
            pattern: pattern.to_owned(),
            reason: reason.into(),
        }
    }
}

impl fmt::Display for MatchPatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid match pattern {:?}: {}",
            self.pattern, self.reason
        )
    }
}

impl std::error::Error for MatchPatternError {}

impl From<MatchPatternError> for io::Error {
    fn from(error: MatchPatternError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum SchemeMatcher {
    /// Matches `http` and `https` only, per the MDN WebExtensions specification.
    HttpOrHttps,
    Http,
    Https,
    Ws,
    Wss,
    Ftp,
    File,
}

impl SchemeMatcher {
    #[inline]
    fn matches(self, scheme: &str) -> bool {
        match self {
            Self::HttpOrHttps => {
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
            },
            Self::Http => scheme.eq_ignore_ascii_case("http"),
            Self::Https => scheme.eq_ignore_ascii_case("https"),
            Self::Ws => scheme.eq_ignore_ascii_case("ws"),
            Self::Wss => scheme.eq_ignore_ascii_case("wss"),
            Self::Ftp => scheme.eq_ignore_ascii_case("ftp"),
            Self::File => scheme.eq_ignore_ascii_case("file"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PathMatcher {
    /// `/*` — matches every hierarchical URL path in O(1) without allocating query strings.
    Any,
    /// Literal path without any `*` wildcards.
    Exact(String),
    /// Single trailing `*` (`prefix*`) without internal `*`.
    Prefix(String),
    /// General wildcard pattern with collapsed `*` runs.
    Wildcard(String),
}

impl PathMatcher {
    fn compile(path_str: &str) -> Self {
        let normalized = collapse_consecutive_stars(path_str);
        if normalized == "/*" {
            return Self::Any;
        }
        match normalized.find('*') {
            None => Self::Exact(normalized),
            Some(star_idx) if star_idx + 1 == normalized.len() => {
                Self::Prefix(normalized[..star_idx].to_owned())
            },
            Some(_) => Self::Wildcard(normalized),
        }
    }

    #[inline]
    fn matches_url(&self, url: &Url) -> bool {
        let path = url.path();
        let query = url.query();
        match self {
            Self::Any => path.starts_with('/'),
            Self::Exact(expected) => match query {
                None => path == expected,
                Some(q) => {
                    expected.len() == path.len() + 1 + q.len() &&
                        expected.starts_with(path) &&
                        expected.as_bytes()[path.len()] == b'?' &&
                        expected.ends_with(q)
                },
            },
            Self::Prefix(prefix) => match query {
                None => path.starts_with(prefix),
                Some(q) => {
                    let total_len = path.len() + 1 + q.len();
                    if prefix.len() > total_len {
                        false
                    } else if prefix.len() <= path.len() {
                        path.starts_with(prefix)
                    } else {
                        prefix.starts_with(path) &&
                            prefix.as_bytes()[path.len()] == b'?' &&
                            q.starts_with(&prefix[path.len() + 1..])
                    }
                },
            },
            Self::Wildcard(pattern) => wildcard_match_path_and_query(pattern, path, query),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HostMatcher {
    /// Matches any host (`*`).
    Any,
    /// Matches an exact lowercase host (`github.com`, `localhost`, `[::1]`).
    Exact(String),
    /// Matches the apex domain AND any subdomain (`*.example.com`).
    Subdomain(String),
    /// Matches an empty host (required for `file:///`).
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CompiledMatchPattern {
    AllUrls,
    Explicit {
        scheme: SchemeMatcher,
        host: HostMatcher,
        path: PathMatcher,
    },
}

/// Compiled MDN WebExtensions Match Pattern (pure Rust, zero regex dependencies).
///
/// Supported forms:
/// - `<all_urls>` (matches `http`, `https`, `ws`, `wss`, `ftp`, `file` — never `about:`/`javascript:`)
/// - `<scheme>://<host><path>` where:
///   - `<scheme>` is `*` (`http`/`https`), `http`, `https`, `ws`, `wss`, `ftp`, or `file`
///   - `<host>` is `*`, `*.domain.tld`, an exact domain/IP, or empty for `file:///`
///   - `<path>` begins with `/` and supports `*` wildcards matched against path + optional `?query`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchPattern {
    raw: String,
    compiled: CompiledMatchPattern,
}

impl MatchPattern {
    /// Parse and validate a WebExtensions Match Pattern per MDN rules.
    pub fn parse(pattern: &str) -> Result<Self, MatchPatternError> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err(MatchPatternError::new(pattern, "pattern is empty"));
        }

        if trimmed == "<all_urls>" {
            return Ok(Self {
                raw: trimmed.to_owned(),
                compiled: CompiledMatchPattern::AllUrls,
            });
        }

        let Some(scheme_sep) = trimmed.find("://") else {
            return Err(MatchPatternError::new(
                pattern,
                "missing '://' scheme separator",
            ));
        };

        let scheme_str = &trimmed[..scheme_sep];
        let rest = &trimmed[scheme_sep + 3..];

        let (scheme, is_file_scheme) = if scheme_str == "*" {
            (SchemeMatcher::HttpOrHttps, false)
        } else if scheme_str.eq_ignore_ascii_case("http") {
            (SchemeMatcher::Http, false)
        } else if scheme_str.eq_ignore_ascii_case("https") {
            (SchemeMatcher::Https, false)
        } else if scheme_str.eq_ignore_ascii_case("ws") {
            (SchemeMatcher::Ws, false)
        } else if scheme_str.eq_ignore_ascii_case("wss") {
            (SchemeMatcher::Wss, false)
        } else if scheme_str.eq_ignore_ascii_case("ftp") {
            (SchemeMatcher::Ftp, false)
        } else if scheme_str.eq_ignore_ascii_case("file") {
            (SchemeMatcher::File, true)
        } else {
            return Err(MatchPatternError::new(
                pattern,
                format!("unsupported scheme {:?}", scheme_str),
            ));
        };

        let Some(path_sep) = rest.find('/') else {
            return Err(MatchPatternError::new(
                pattern,
                "missing '/' path component",
            ));
        };

        let host_str = &rest[..path_sep];
        let path_str = &rest[path_sep..];

        let host = if is_file_scheme {
            if !host_str.is_empty() {
                return Err(MatchPatternError::new(
                    pattern,
                    "file:// match patterns must have an empty host (use file:///...)",
                ));
            }
            HostMatcher::Empty
        } else {
            parse_host_matcher(pattern, host_str)?
        };

        let path = PathMatcher::compile(path_str);

        Ok(Self {
            raw: trimmed.to_owned(),
            compiled: CompiledMatchPattern::Explicit { scheme, host, path },
        })
    }

    /// Returns the original trimmed pattern string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Returns `true` if `url` parses cleanly and satisfies this match pattern.
    pub fn matches(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        self.matches_url(&parsed)
    }

    /// Returns `true` if the already-parsed [`Url`] satisfies this match pattern.
    pub fn matches_url(&self, url: &Url) -> bool {
        let scheme = url.scheme();
        match &self.compiled {
            CompiledMatchPattern::AllUrls => ALL_URLS_SCHEMES
                .iter()
                .any(|allowed| scheme.eq_ignore_ascii_case(allowed)),
            CompiledMatchPattern::Explicit {
                scheme: scheme_matcher,
                host: host_matcher,
                path: path_matcher,
            } => {
                if !scheme_matcher.matches(scheme) {
                    return false;
                }

                let url_host = url.host_str().unwrap_or("");
                let host_ok = match host_matcher {
                    HostMatcher::Any => !url_host.is_empty(),
                    HostMatcher::Empty => url_host.is_empty(),
                    HostMatcher::Exact(expected) => url_host.eq_ignore_ascii_case(expected),
                    HostMatcher::Subdomain(domain) => host_matches_subdomain(url_host, domain),
                };
                if !host_ok {
                    return false;
                }

                path_matcher.matches_url(url)
            },
        }
    }
}

impl fmt::Display for MatchPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

fn parse_host_matcher(pattern: &str, host: &str) -> Result<HostMatcher, MatchPatternError> {
    if host.is_empty() {
        return Err(MatchPatternError::new(pattern, "host cannot be empty"));
    }

    if host == "*" {
        return Ok(HostMatcher::Any);
    }

    if let Some(domain) = host.strip_prefix("*.") {
        validate_domain_literal(pattern, domain)?;
        let normalized = match Host::parse(domain) {
            Ok(Host::Domain(normalized))
                if !normalized.is_empty() &&
                    !normalized.starts_with('.') &&
                    !normalized.ends_with('.') &&
                    !normalized.contains("..") =>
            {
                normalized
            },
            Ok(Host::Ipv4(_) | Host::Ipv6(_)) => {
                return Err(MatchPatternError::new(
                    pattern,
                    "subdomain wildcard '*.' cannot be used with an IP address host",
                ));
            },
            Ok(Host::Domain(_)) | Err(_) => {
                return Err(MatchPatternError::new(
                    pattern,
                    "invalid domain or IDN host literal",
                ));
            },
        };
        return Ok(HostMatcher::Subdomain(normalized));
    }

    if host.contains('*') {
        return Err(MatchPatternError::new(
            pattern,
            "wildcard '*' in host must be alone ('*') or a leading subdomain wildcard ('*.domain')",
        ));
    }

    // Allow bracketed IPv6 literals such as `[::1]`.
    if host.starts_with('[') || host.ends_with(']') {
        if !host.starts_with('[') ||
            !host.ends_with(']') ||
            host.bytes().any(|b| b.is_ascii_whitespace() || b == b'/')
        {
            return Err(MatchPatternError::new(pattern, "invalid IPv6 host literal"));
        }
        return match Host::parse(host) {
            Ok(parsed @ Host::Ipv6(_)) => Ok(HostMatcher::Exact(parsed.to_string())),
            _ => Err(MatchPatternError::new(pattern, "invalid IPv6 host literal")),
        };
    }

    validate_domain_literal(pattern, host)?;
    match Host::parse(host) {
        Ok(Host::Domain(normalized))
            if !normalized.is_empty() &&
                !normalized.starts_with('.') &&
                !normalized.ends_with('.') &&
                !normalized.contains("..") =>
        {
            Ok(HostMatcher::Exact(normalized))
        },
        Ok(parsed @ Host::Ipv4(_)) => Ok(HostMatcher::Exact(parsed.to_string())),
        _ => Err(MatchPatternError::new(pattern, "invalid host literal")),
    }
}

fn validate_domain_literal(pattern: &str, domain: &str) -> Result<(), MatchPatternError> {
    if domain.is_empty() {
        return Err(MatchPatternError::new(pattern, "domain cannot be empty"));
    }
    if domain.contains('*') {
        return Err(MatchPatternError::new(
            pattern,
            "unexpected '*' inside host domain",
        ));
    }
    if domain.contains(':') {
        return Err(MatchPatternError::new(
            pattern,
            "port numbers are not permitted in match pattern hosts",
        ));
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return Err(MatchPatternError::new(
            pattern,
            "host contains empty domain label",
        ));
    }
    if domain.bytes().any(|b| {
        b.is_ascii_whitespace() ||
            b.is_ascii_control() ||
            matches!(b, b'/' | b'?' | b'#' | b'@' | b'[' | b']' | b'%')
    }) {
        return Err(MatchPatternError::new(
            pattern,
            "host contains invalid characters",
        ));
    }
    Ok(())
}

#[inline]
fn host_matches_subdomain(url_host: &str, domain: &str) -> bool {
    if url_host.eq_ignore_ascii_case(domain) {
        return true;
    }
    if url_host.len() <= domain.len() {
        return false;
    }
    let split = url_host.len() - domain.len();
    url_host.as_bytes()[split - 1] == b'.' && url_host[split..].eq_ignore_ascii_case(domain)
}

fn collapse_consecutive_stars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_star = false;
    for ch in input.chars() {
        if ch == '*' {
            if !prev_star {
                out.push(ch);
                prev_star = true;
            }
        } else {
            out.push(ch);
            prev_star = false;
        }
    }
    out
}

/// Linear-space, backtracking-safe wildcard matcher over `(path, optional ?query)` with zero
/// heap allocation even when `query` is present.
#[inline]
fn wildcard_match_path_and_query(pattern: &str, path: &str, query: Option<&str>) -> bool {
    let Some(q) = query else {
        return wildcard_match(pattern, path);
    };
    let p = pattern.as_bytes();
    let path_bytes = path.as_bytes();
    let query_bytes = q.as_bytes();
    let total_len = path_bytes.len() + 1 + query_bytes.len();
    let byte_at = |idx: usize| -> u8 {
        if idx < path_bytes.len() {
            path_bytes[idx]
        } else if idx == path_bytes.len() {
            b'?'
        } else {
            query_bytes[idx - path_bytes.len() - 1]
        }
    };

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < total_len {
        if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == byte_at(ti) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }

    pi == p.len()
}

/// Linear-space, backtracking-safe wildcard matcher where `*` matches zero or more characters.
#[inline]
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }

    pi == p.len()
}

/// Lifecycle phase at which a content script should execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RunAt {
    DocumentStart,
    DocumentEnd,
    #[default]
    DocumentIdle,
}

impl RunAt {
    /// Parse a WebExtensions (`document_start`) or Tampermonkey (`document-start`) `run_at` value.
    pub fn parse(raw: Option<&str>) -> io::Result<Self> {
        let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::DocumentIdle);
        };
        match value.to_ascii_lowercase().as_str() {
            "document_start" | "document-start" => Ok(Self::DocumentStart),
            "document_end" | "document-end" => Ok(Self::DocumentEnd),
            "document_idle" | "document-idle" => Ok(Self::DocumentIdle),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported run_at value {other:?}"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DocumentStart => "document_start",
            Self::DocumentEnd => "document_end",
            Self::DocumentIdle => "document_idle",
        }
    }
}

/// Parsed content-script rule from an MV3 `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentScriptRule {
    pub matches: Vec<String>,
    pub exclude_matches: Vec<String>,
    pub js: Vec<String>,
    pub css: Vec<String>,
    pub run_at: Option<String>,
}

/// Parsed WebExtensions Manifest V3 (`manifest.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionManifest {
    pub manifest_version: u32,
    pub name: String,
    pub version: String,
    pub description: String,
    pub content_scripts: Vec<ContentScriptRule>,
    pub permissions: Vec<String>,
}

impl ExtensionManifest {
    /// Parse and validate a WebExtensions MV3 `manifest.json` string.
    pub fn parse(json: &str) -> io::Result<Self> {
        let cleaned = json.strip_prefix('\u{feff}').unwrap_or(json);
        let root: Value = serde_json::from_str(cleaned).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid manifest.json: {error}"),
            )
        })?;
        let obj = root.as_object().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "manifest.json root must be a JSON object",
            )
        })?;

        let manifest_version = obj
            .get("manifest_version")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "manifest.json missing integer 'manifest_version'",
                )
            })?;
        if manifest_version != 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported manifest_version {manifest_version}; only MV3 (3) is supported"
                ),
            ));
        }

        let name = required_non_empty_string(obj, "name")?;
        let version = required_non_empty_string(obj, "version")?;
        let description = optional_string(obj, "description")?.unwrap_or_default();
        let permissions = optional_string_array(obj, "permissions")?;

        let content_scripts = match obj.get("content_scripts") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut rules = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let rule_obj = item.as_object().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("content_scripts[{index}] must be a JSON object"),
                        )
                    })?;

                    let matches = required_string_array(rule_obj, "matches")?;
                    if matches.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("content_scripts[{index}].matches must not be empty"),
                        ));
                    }
                    let exclude_matches = optional_string_array(rule_obj, "exclude_matches")?;
                    let js = optional_string_array(rule_obj, "js")?;
                    let css = optional_string_array(rule_obj, "css")?;
                    let run_at = optional_string(rule_obj, "run_at")?;
                    // Validate run_at eagerly so malformed manifests fail fast.
                    let _ = RunAt::parse(run_at.as_deref())?;

                    rules.push(ContentScriptRule {
                        matches,
                        exclude_matches,
                        js,
                        css,
                        run_at,
                    });
                }
                rules
            },
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "manifest.json 'content_scripts' must be an array",
                ));
            },
        };

        Ok(Self {
            manifest_version,
            name,
            version,
            description,
            content_scripts,
            permissions,
        })
    }

    /// Read and parse a `manifest.json` file from disk (size-capped).
    pub fn from_file(path: &Path) -> io::Result<Self> {
        let raw = read_file_to_string_capped(path, MAX_MANIFEST_BYTES)?;
        Self::parse(&raw)
    }
}

/// Metadata parsed from a Tampermonkey/Greasemonkey `==UserScript==` header block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserScriptMetadata {
    pub name: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    pub matches: Vec<String>,
    pub excludes: Vec<String>,
    pub run_at: Option<String>,
    pub grants: Vec<String>,
}

impl UserScriptMetadata {
    /// Parse a `==UserScript==` ... `==/UserScript==` comment metadata block from JS source.
    pub fn parse(source: &str) -> io::Result<Self> {
        let cleaned = source.strip_prefix('\u{feff}').unwrap_or(source);
        let mut in_block = false;
        let mut found_end = false;
        let mut meta = Self::default();

        for raw_line in cleaned.lines() {
            let line = raw_line.trim();
            let Some(comment_body) = line.strip_prefix("//") else {
                if in_block {
                    // Metadata blocks must consist of `//` comment lines.
                    break;
                }
                continue;
            };
            let comment = comment_body.trim();

            if !in_block {
                if comment == "==UserScript==" {
                    in_block = true;
                }
                continue;
            }

            if comment == "==/UserScript==" {
                found_end = true;
                break;
            }

            let Some(rest) = comment.strip_prefix('@') else {
                continue;
            };
            let (key, value) = split_metadata_directive(rest);
            if value.is_empty() {
                continue;
            }

            match key {
                "name" if meta.name.is_none() => meta.name = Some(value.to_owned()),
                "version" if meta.version.is_none() => meta.version = Some(value.to_owned()),
                "description" if meta.description.is_none() => {
                    meta.description = Some(value.to_owned());
                },
                "match" => meta.matches.push(value.to_owned()),
                "include" => {
                    if let Some(converted) = convert_userscript_glob_to_match_pattern(value) {
                        meta.matches.push(converted);
                    } else {
                        warn!("Skipping unsupported @include pattern {value:?}");
                    }
                },
                "exclude-match" => meta.excludes.push(value.to_owned()),
                "exclude" => {
                    if let Some(converted) = convert_userscript_glob_to_match_pattern(value) {
                        meta.excludes.push(converted);
                    } else {
                        warn!("Skipping unsupported @exclude glob/regex {value:?}");
                    }
                },
                "run-at" if meta.run_at.is_none() => meta.run_at = Some(value.to_owned()),
                "grant" => {
                    if !value.eq_ignore_ascii_case("none") &&
                        !meta.grants.iter().any(|existing| existing == value)
                    {
                        meta.grants.push(value.to_owned());
                    }
                },
                _ => {},
            }
        }

        if !in_block || !found_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing or unterminated '==UserScript==' metadata block",
            ));
        }

        Ok(meta)
    }
}

fn split_metadata_directive(input: &str) -> (&str, &str) {
    match input.find(char::is_whitespace) {
        Some(idx) => (&input[..idx], input[idx..].trim()),
        None => (input, ""),
    }
}

/// Convert a classic Tampermonkey/Greasemonkey `@include`/`@exclude` glob into a valid
/// WebExtensions MatchPattern when representable, returning `None` for regexes or
/// unsupported wildcards (such as TLD globs) so callers can skip them gracefully.
fn convert_userscript_glob_to_match_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Regex literals such as `/^https:\/\/example\.com/` are not MatchPatterns.
    if trimmed.len() >= 2 && trimmed.starts_with('/') && trimmed.ends_with('/') {
        return None;
    }

    if trimmed == "*" || trimmed == "*://*" {
        return Some("<all_urls>".to_owned());
    }

    if MatchPattern::parse(trimmed).is_ok() {
        return Some(trimmed.to_owned());
    }

    // Normalize classic `http*://...` scheme globs and scheme-less `*.domain/path` globs.
    let candidate = if trimmed.as_bytes().len() >= 8 &&
        trimmed.as_bytes()[..8].eq_ignore_ascii_case(b"http*://")
    {
        // Safe: the leading 8 bytes matched ASCII `http*://`, so byte index 8 is a UTF-8 boundary.
        format!("*://{}", &trimmed[8..])
    } else if !trimmed.contains("://") && trimmed.starts_with("*.") && trimmed.contains('/') {
        format!("*://{trimmed}")
    } else {
        trimmed.to_owned()
    };

    if MatchPattern::parse(&candidate).is_ok() {
        return Some(candidate);
    }

    // Normalize `<scheme>://<host>` or `<scheme>://<host>*` missing a `/` path component.
    if let Some(scheme_sep) = candidate.find("://") {
        let scheme = &candidate[..scheme_sep];
        let rest = &candidate[scheme_sep + 3..];
        if !rest.contains('/') && !rest.is_empty() {
            let with_path = if let Some(host_only) = rest.strip_suffix('*') {
                if host_only.is_empty() {
                    format!("{scheme}://*/*")
                } else {
                    format!("{scheme}://{host_only}/*")
                }
            } else {
                format!("{scheme}://{rest}/")
            };
            if MatchPattern::parse(&with_path).is_ok() {
                return Some(with_path);
            }
        }
    }

    None
}

/// Kind of installed extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionKind {
    WebExtensionMv3,
    UserScript,
}

/// Loaded JS or CSS asset belonging to an installed extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedScriptAsset {
    pub path: PathBuf,
    pub source: String,
}

/// Compiled and loaded content-script rule ready for URL matching and injection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedContentScript {
    pub matches: Vec<MatchPattern>,
    pub exclude_matches: Vec<MatchPattern>,
    pub js: Vec<LoadedScriptAsset>,
    pub css: Vec<LoadedScriptAsset>,
    pub run_at: RunAt,
}

impl LoadedContentScript {
    /// Returns `true` if `url` matches at least one `matches` pattern and none of `exclude_matches`.
    pub fn matches_url(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        self.matches_parsed_url(&parsed)
    }

    #[inline]
    pub fn matches_parsed_url(&self, parsed: &Url) -> bool {
        let included = self
            .matches
            .iter()
            .any(|pattern| pattern.matches_url(parsed));
        if !included {
            return false;
        }
        !self
            .exclude_matches
            .iter()
            .any(|pattern| pattern.matches_url(parsed))
    }
}

/// An installed WebExtension MV3 package or `.user.js` script managed by [`ExtensionManager`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledExtension {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub root_dir: PathBuf,
    pub kind: ExtensionKind,
    pub content_scripts: Vec<LoadedContentScript>,
    pub permissions: Vec<String>,
}

/// Pure-Rust manager for installed WebExtensions MV3 and `.user.js` scripts.
#[derive(Debug)]
pub struct ExtensionManager {
    extensions_dir: Option<PathBuf>,
    state_path: Option<PathBuf>,
    enabled_state: BTreeMap<String, bool>,
    extensions: Vec<InstalledExtension>,
}

impl ExtensionManager {
    /// Load extensions and persisted enabled/disabled state from `<config_dir>`.
    ///
    /// Passing `None` creates an empty in-memory manager (e.g. for private/ephemeral sessions).
    pub fn load(config_dir: Option<&Path>) -> Self {
        let (extensions_dir, state_path) = match config_dir {
            Some(dir) => (
                Some(dir.join(EXTENSIONS_DIR_NAME)),
                Some(dir.join(EXTENSIONS_STATE_FILE)),
            ),
            None => (None, None),
        };

        let mut manager = Self {
            extensions_dir,
            state_path,
            enabled_state: BTreeMap::new(),
            extensions: Vec::new(),
        };
        manager.reload();
        manager
    }

    /// Convenience constructor when a config directory path is known.
    pub fn open(config_dir: &Path) -> Self {
        Self::load(Some(config_dir))
    }

    /// Path to `<config_dir>/extensions/`, if configured.
    pub fn extensions_dir(&self) -> Option<&Path> {
        self.extensions_dir.as_deref()
    }

    /// Path to `<config_dir>/extensions-state.json`, if configured.
    pub fn state_path(&self) -> Option<&Path> {
        self.state_path.as_deref()
    }

    /// Returns all currently loaded extensions in deterministic ID order.
    pub fn list(&self) -> &[InstalledExtension] {
        &self.extensions
    }

    /// Look up an installed extension by ID.
    pub fn get(&self, id: &str) -> Option<&InstalledExtension> {
        self.extensions
            .binary_search_by(|ext| ext.id.as_str().cmp(id))
            .ok()
            .map(|idx| &self.extensions[idx])
    }

    /// Re-read `<config_dir>/extensions-state.json` and rescan `<config_dir>/extensions/`.
    pub fn reload(&mut self) {
        self.enabled_state = self
            .state_path
            .as_deref()
            .map(load_state_file)
            .unwrap_or_default();
        self.extensions.clear();

        let Some(extensions_dir) = self.extensions_dir.as_deref() else {
            self.extensions.shrink_to_fit();
            return;
        };

        let read_dir = match fs::read_dir(extensions_dir) {
            Ok(rd) => rd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.extensions.shrink_to_fit();
                return;
            },
            Err(error) => {
                warn!(
                    "Could not read extensions directory {}: {error}",
                    extensions_dir.display()
                );
                self.extensions.shrink_to_fit();
                return;
            },
        };

        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry_result in read_dir {
            let Ok(entry) = entry_result else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Never follow top-level symlinks inside `<config_dir>/extensions/`.
            if file_type.is_symlink() {
                warn!(
                    "Skipping symlink inside extensions directory: {}",
                    entry.path().display()
                );
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') || validate_extension_id(&name).is_err() {
                continue;
            }
            entries.push((name, entry.path()));
        }

        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (id, path) in entries {
            let enabled = self.enabled_state.get(&id).copied().unwrap_or(true);
            if path.is_dir() {
                if !path.join(MANIFEST_FILE_NAME).is_file() {
                    continue;
                }
                match load_mv3_extension(&id, &path, enabled) {
                    Ok(ext) => self.extensions.push(ext),
                    Err(error) => warn!(
                        "Skipping invalid MV3 extension {:?} at {}: {error}",
                        id,
                        path.display()
                    ),
                }
            } else if path.is_file() && has_userscript_suffix(&id) {
                match load_userscript_extension(&id, extensions_dir, &path, enabled) {
                    Ok(ext) => self.extensions.push(ext),
                    Err(error) => warn!(
                        "Skipping invalid UserScript {:?} at {}: {error}",
                        id,
                        path.display()
                    ),
                }
            }
        }

        // Prune stale IDs in `enabled_state` that are no longer installed on disk.
        self.enabled_state.retain(|id, _| {
            self.extensions
                .binary_search_by(|ext| ext.id.cmp(id))
                .is_ok()
        });
        if self.extensions.is_empty() {
            self.extensions.shrink_to_fit();
        }
    }

    /// Install an unpacked MV3 extension directory or single `.user.js` file from `src`
    /// into `<config_dir>/extensions/` with strict path-traversal and symlink protection.
    pub fn install_from_path(&mut self, src: &Path) -> io::Result<InstalledExtension> {
        let extensions_dir = self
            .extensions_dir
            .as_ref()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "extensions directory is not configured",
                )
            })?
            .clone();

        let src_meta = fs::metadata(src)?;
        fs::create_dir_all(&extensions_dir)?;

        if src_meta.is_file() {
            let file_name = src.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid userscript file name")
            })?;
            if !has_userscript_suffix(file_name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "single-file installs must use the '.user.js' extension",
                ));
            }

            // Validate before copying into `<config_dir>/extensions/`.
            let source = read_file_to_string_capped(src, MAX_ASSET_BYTES)?;
            let preview_id = sanitize_userscript_id(file_name);
            let _ = parse_userscript_content(&preview_id, src, &source)?;

            let target_id = allocate_unique_userscript_id(&extensions_dir, &preview_id);
            let dest_path = extensions_dir.join(&target_id);
            write_atomic_bytes(&dest_path, source.as_bytes())?;

            let installed =
                match load_userscript_extension(&target_id, &extensions_dir, &dest_path, true) {
                    Ok(ext) => ext,
                    Err(error) => {
                        let _ = fs::remove_file(&dest_path);
                        return Err(error);
                    },
                };

            self.enabled_state.insert(target_id.clone(), true);
            if let Err(error) = self.save_state() {
                let _ = fs::remove_file(&dest_path);
                self.enabled_state.remove(&target_id);
                return Err(error);
            }
            self.insert_sorted(installed.clone());
            return Ok(installed);
        }

        if src_meta.is_dir() {
            let manifest_path = src.join(MANIFEST_FILE_NAME);
            if !manifest_path.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unpacked extension directory must contain manifest.json",
                ));
            }

            let canon_src = fs::canonicalize(src)?;
            let canon_ext_dir = fs::canonicalize(&extensions_dir)?;
            if canon_ext_dir.starts_with(&canon_src) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "extension source directory cannot contain the extensions directory",
                ));
            }

            // Validate manifest, patterns, and every referenced JS/CSS path BEFORE copying,
            // passing `enabled = false` so we do not buffer up to 50 MiB of source twice.
            let dir_name = canon_src
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("extension");
            let base_id = sanitize_directory_id(dir_name);
            let _ = load_mv3_extension(&base_id, &canon_src, false)?;

            let target_id = allocate_unique_directory_id(&extensions_dir, &base_id);
            let dest_dir = extensions_dir.join(&target_id);
            let staging_dir = extensions_dir.join(format!(
                ".install-{}-{}.tmp",
                std::process::id(),
                STATE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));

            let mut copy_budget = CopyBudget::default();
            if let Err(error) = copy_dir_secure(src, &staging_dir, 0, &mut copy_budget) {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(error);
            }

            if let Err(error) = fs::rename(&staging_dir, &dest_dir) {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(error);
            }

            let installed = match load_mv3_extension(&target_id, &dest_dir, true) {
                Ok(ext) => ext,
                Err(error) => {
                    let _ = fs::remove_dir_all(&dest_dir);
                    return Err(error);
                },
            };

            self.enabled_state.insert(target_id.clone(), true);
            if let Err(error) = self.save_state() {
                let _ = fs::remove_dir_all(&dest_dir);
                self.enabled_state.remove(&target_id);
                return Err(error);
            }
            self.insert_sorted(installed.clone());
            return Ok(installed);
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "extension source must be an unpacked MV3 directory or a '.user.js' file",
        ))
    }

    /// Uninstall an extension by ID, deleting its files under `<config_dir>/extensions/`
    /// and updating `<config_dir>/extensions-state.json`.
    pub fn uninstall(&mut self, id: &str) -> io::Result<bool> {
        validate_extension_id(id)?;

        let Ok(index) = self
            .extensions
            .binary_search_by(|ext| ext.id.as_str().cmp(id))
        else {
            return Ok(false);
        };

        let kind = self.extensions[index].kind;
        if let Some(extensions_dir) = self.extensions_dir.as_deref() {
            let target_path = extensions_dir.join(id);
            if let Ok(meta) = fs::symlink_metadata(&target_path) {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "refusing to uninstall symlink target",
                    ));
                }
                let canon_root = fs::canonicalize(extensions_dir)?;
                let canon_target = fs::canonicalize(&target_path)?;
                if canon_target.parent() != Some(canon_root.as_path()) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "extension path escapes extensions directory",
                    ));
                }
                match kind {
                    ExtensionKind::WebExtensionMv3 => fs::remove_dir_all(&target_path)?,
                    ExtensionKind::UserScript => fs::remove_file(&target_path)?,
                }
            }
        }

        self.extensions.remove(index);
        if self.extensions.is_empty() {
            self.extensions.shrink_to_fit();
        }
        self.enabled_state.remove(id);
        if self.state_path.is_some() {
            self.save_state()?;
        }
        Ok(true)
    }

    /// Enable or disable an installed extension and persist the change atomically.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> io::Result<bool> {
        validate_extension_id(id)?;

        let Ok(index) = self
            .extensions
            .binary_search_by(|ext| ext.id.as_str().cmp(id))
        else {
            return Ok(false);
        };

        let prev_ext_enabled = self.extensions[index].enabled;
        if enabled && !prev_ext_enabled {
            populate_extension_sources(&mut self.extensions[index])?;
        }

        let prev_state_entry = self.enabled_state.insert(id.to_owned(), enabled);
        self.extensions[index].enabled = enabled;

        if self.state_path.is_some() &&
            let Err(error) = self.save_state()
        {
            self.extensions[index].enabled = prev_ext_enabled;
            if !prev_ext_enabled {
                drop_extension_sources(&mut self.extensions[index]);
            }
            match prev_state_entry {
                Some(old) => {
                    self.enabled_state.insert(id.to_owned(), old);
                },
                None => {
                    self.enabled_state.remove(id);
                },
            }
            return Err(error);
        }

        if !enabled {
            // Immediately release all raw JS/CSS source buffers for disabled extensions.
            drop_extension_sources(&mut self.extensions[index]);
        }

        Ok(true)
    }

    fn rule_has_injectable_content(rule: &LoadedContentScript) -> bool {
        !rule.js.is_empty() || rule.css.iter().any(|asset| !asset.source.trim().is_empty())
    }

    fn build_rule_userscript(ext: &InstalledExtension, rule: &LoadedContentScript) -> UserScript {
        let wrapped = wrap_content_script_js(ext, rule);
        let source_file = rule
            .js
            .first()
            .or_else(|| rule.css.first())
            .map(|asset| asset.path.clone());
        let include_patterns = rule
            .matches
            .iter()
            .map(|pattern| pattern.as_str().to_owned())
            .collect();
        let exclude_patterns = rule
            .exclude_matches
            .iter()
            .map(|pattern| pattern.as_str().to_owned())
            .collect();
        UserScript::new(wrapped, source_file)
            .with_match_patterns(include_patterns, exclude_patterns)
    }

    /// Build Servo [`UserScript`]s for every enabled extension's content-script rules (JS and CSS).
    ///
    /// Each returned [`UserScript`] carries Rust-enforced `include_patterns` and `exclude_patterns`
    /// so Servo never parses or evaluates extension JS/CSS on non-matching, excluded, or internal
    /// (`about:*`, `javascript:`, `data:`, `blob:`, `servo:`, `view-source:`) pages. Rule CSS is
    /// injected as `<style>` elements inside the match-gated script, and each JS asset runs in its
    /// own isolated IIFE with hardened `chrome.runtime`, `chrome.storage.local`, `browser`, and
    /// `GM_*` shims.
    pub fn build_userscripts(&self) -> Vec<UserScript> {
        let mut scripts = Vec::new();
        for ext in &self.extensions {
            if !ext.enabled {
                continue;
            }
            for rule in &ext.content_scripts {
                if !Self::rule_has_injectable_content(rule) || rule.matches.is_empty() {
                    continue;
                }
                scripts.push(Self::build_rule_userscript(ext, rule));
            }
        }
        scripts
    }

    /// Build Servo [`UserScript`]s filtered in Rust to only those matching `url`.
    pub fn build_userscripts_for_url(&self, url: &str) -> Vec<UserScript> {
        let Ok(parsed) = Url::parse(url) else {
            return Vec::new();
        };
        let mut scripts = Vec::new();
        for ext in &self.extensions {
            if !ext.enabled {
                continue;
            }
            for rule in &ext.content_scripts {
                if !Self::rule_has_injectable_content(rule) || !rule.matches_parsed_url(&parsed) {
                    continue;
                }
                scripts.push(Self::build_rule_userscript(ext, rule));
            }
        }
        scripts
    }

    /// Collect raw CSS stylesheets from all enabled extensions.
    pub fn build_stylesheets(&self) -> Vec<String> {
        let mut stylesheets = Vec::new();
        for ext in &self.extensions {
            if !ext.enabled {
                continue;
            }
            for rule in &ext.content_scripts {
                for asset in &rule.css {
                    if !asset.source.trim().is_empty() {
                        stylesheets.push(asset.source.clone());
                    }
                }
            }
        }
        stylesheets
    }

    /// Collect raw CSS stylesheets from enabled extensions whose patterns match `url`.
    pub fn build_stylesheets_for_url(&self, url: &str) -> Vec<String> {
        let Ok(parsed) = Url::parse(url) else {
            return Vec::new();
        };
        let mut stylesheets = Vec::new();
        for ext in &self.extensions {
            if !ext.enabled {
                continue;
            }
            for rule in &ext.content_scripts {
                if !rule.matches_parsed_url(&parsed) {
                    continue;
                }
                for asset in &rule.css {
                    if !asset.source.trim().is_empty() {
                        stylesheets.push(asset.source.clone());
                    }
                }
            }
        }
        stylesheets
    }

    /// Build global Servo [`UserStyleSheet`] objects.
    ///
    /// Extension content-script CSS is intentionally NOT registered as unfiltered global
    /// `UserStyleSheet`s because Servo applies `UserStyleSheet`s to every document including
    /// excluded origins and `about:passwords`/`about:settings`. Instead, each rule's CSS is
    /// injected as `<style>` tags inside the Rust-match-gated [`UserScript`]s built by
    /// [`Self::build_userscripts`].
    pub fn build_user_stylesheets(&self) -> Vec<UserStyleSheet> {
        Vec::new()
    }

    fn insert_sorted(&mut self, extension: InstalledExtension) {
        self.extensions
            .retain(|existing| existing.id != extension.id);
        let pos = self
            .extensions
            .binary_search_by(|existing| existing.id.cmp(&extension.id))
            .unwrap_or_else(|idx| idx);
        self.extensions.insert(pos, extension);
    }

    fn save_state(&self) -> io::Result<()> {
        let state_path = self.state_path.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "extensions state path is not configured",
            )
        })?;

        #[derive(Serialize)]
        struct StateFile<'a> {
            version: u64,
            enabled: &'a BTreeMap<String, bool>,
        }

        let payload = StateFile {
            version: 1,
            enabled: &self.enabled_state,
        };
        let bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        write_atomic_bytes(state_path, &bytes)
    }
}

/// Tracks 4-byte [`UserScriptId`] and [`UserStyleSheetId`] handles currently registered in
/// Servo's [`UserContentManager`] without retaining duplicate multi-megabyte wrapped JS/CSS
/// script strings in the UI process.
#[derive(Default)]
pub struct AppliedExtensionContent {
    script_ids: Vec<UserScriptId>,
    stylesheet_ids: Vec<UserStyleSheetId>,
}

#[derive(Serialize)]
struct UserScriptRemoveStub {
    id: UserScriptId,
    script: &'static str,
    source_file: Option<PathBuf>,
}

#[derive(Serialize)]
struct UserStyleSheetRemoveStub {
    id: UserStyleSheetId,
    source: &'static str,
    url: &'static str,
}

fn empty_userscript_for_removal(id: UserScriptId) -> Option<Rc<UserScript>> {
    let bytes = serde_json::to_vec(&UserScriptRemoveStub {
        id,
        script: "",
        source_file: None,
    })
    .ok()?;
    serde_json::from_slice::<UserScript>(&bytes)
        .ok()
        .map(Rc::new)
}

fn empty_stylesheet_for_removal(id: UserStyleSheetId) -> Option<Rc<UserStyleSheet>> {
    let bytes = serde_json::to_vec(&UserStyleSheetRemoveStub {
        id,
        source: "",
        url: "about:blank",
    })
    .ok()?;
    serde_json::from_slice::<UserStyleSheet>(&bytes)
        .ok()
        .map(Rc::new)
}

impl AppliedExtensionContent {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace all previously registered extension scripts and stylesheets with the current
    /// enabled set from `manager`, immediately dropping the wrapped JS/CSS `String`s after
    /// sending them to the Constellation.
    pub fn sync(&mut self, manager: &ExtensionManager, user_content_manager: &UserContentManager) {
        self.clear(user_content_manager);

        for script in manager.build_userscripts() {
            let id = script.id();
            user_content_manager.add_script(Rc::new(script));
            self.script_ids.push(id);
        }

        for stylesheet in manager.build_user_stylesheets() {
            let id = stylesheet.id();
            user_content_manager.add_stylesheet(Rc::new(stylesheet));
            self.stylesheet_ids.push(id);
        }
    }

    /// Remove all tracked extension scripts and stylesheets from `user_content_manager`.
    pub fn clear(&mut self, user_content_manager: &UserContentManager) {
        for id in self.script_ids.drain(..) {
            if let Some(stub) = empty_userscript_for_removal(id) {
                user_content_manager.remove_script(stub);
            }
        }
        if self.script_ids.capacity() > 16 {
            self.script_ids.shrink_to_fit();
        }
        for id in self.stylesheet_ids.drain(..) {
            if let Some(stub) = empty_stylesheet_for_removal(id) {
                user_content_manager.remove_stylesheet(stub);
            }
        }
        if self.stylesheet_ids.capacity() > 16 {
            self.stylesheet_ids.shrink_to_fit();
        }
    }

    pub fn script_count(&self) -> usize {
        self.script_ids.len()
    }

    pub fn stylesheet_count(&self) -> usize {
        self.stylesheet_ids.len()
    }
}

fn drop_extension_sources(ext: &mut InstalledExtension) {
    for rule in &mut ext.content_scripts {
        for asset in &mut rule.js {
            asset.source = String::new();
        }
        for asset in &mut rule.css {
            asset.source = String::new();
        }
    }
}

fn populate_extension_sources(ext: &mut InstalledExtension) -> io::Result<()> {
    for rule in &mut ext.content_scripts {
        for asset in &mut rule.js {
            if asset.source.is_empty() {
                asset.source = read_file_to_string_capped(&asset.path, MAX_ASSET_BYTES)?;
            }
        }
        for asset in &mut rule.css {
            if asset.source.is_empty() {
                asset.source = read_file_to_string_capped(&asset.path, MAX_ASSET_BYTES)?;
            }
        }
    }
    Ok(())
}

fn load_mv3_extension(id: &str, root_dir: &Path, enabled: bool) -> io::Result<InstalledExtension> {
    let canon_root = fs::canonicalize(root_dir)?;
    let manifest_path = resolve_safe_extension_asset(&canon_root, MANIFEST_FILE_NAME)?;
    let manifest = ExtensionManifest::from_file(&manifest_path)?;

    let mut loaded_rules = Vec::with_capacity(manifest.content_scripts.len());
    for rule in &manifest.content_scripts {
        let mut matches = Vec::with_capacity(rule.matches.len());
        for raw in &rule.matches {
            matches.push(MatchPattern::parse(raw)?);
        }
        let mut exclude_matches = Vec::with_capacity(rule.exclude_matches.len());
        for raw in &rule.exclude_matches {
            exclude_matches.push(MatchPattern::parse(raw)?);
        }
        let run_at = RunAt::parse(rule.run_at.as_deref())?;

        let mut js_assets = Vec::with_capacity(rule.js.len());
        for rel in &rule.js {
            let resolved = resolve_safe_extension_asset(&canon_root, rel)?;
            let source = if enabled {
                read_file_to_string_capped(&resolved, MAX_ASSET_BYTES)?
            } else {
                validate_utf8_file_capped(&resolved, MAX_ASSET_BYTES)?;
                String::new()
            };
            js_assets.push(LoadedScriptAsset {
                path: resolved,
                source,
            });
        }

        let mut css_assets = Vec::with_capacity(rule.css.len());
        for rel in &rule.css {
            let resolved = resolve_safe_extension_asset(&canon_root, rel)?;
            let source = if enabled {
                read_file_to_string_capped(&resolved, MAX_ASSET_BYTES)?
            } else {
                validate_utf8_file_capped(&resolved, MAX_ASSET_BYTES)?;
                String::new()
            };
            css_assets.push(LoadedScriptAsset {
                path: resolved,
                source,
            });
        }

        loaded_rules.push(LoadedContentScript {
            matches,
            exclude_matches,
            js: js_assets,
            css: css_assets,
            run_at,
        });
    }

    Ok(InstalledExtension {
        id: id.to_owned(),
        name: manifest.name,
        version: manifest.version,
        description: manifest.description,
        enabled,
        root_dir: root_dir.to_path_buf(),
        kind: ExtensionKind::WebExtensionMv3,
        content_scripts: loaded_rules,
        permissions: manifest.permissions,
    })
}

fn load_userscript_extension(
    id: &str,
    extensions_dir: &Path,
    script_path: &Path,
    enabled: bool,
) -> io::Result<InstalledExtension> {
    let source = read_file_to_string_capped(script_path, MAX_ASSET_BYTES)?;
    let mut parsed = parse_userscript_content(id, script_path, &source)?;
    if !enabled {
        for asset in &mut parsed.rule.js {
            asset.source = String::new();
        }
    }
    Ok(InstalledExtension {
        id: id.to_owned(),
        name: parsed.name,
        version: parsed.version,
        description: parsed.description,
        enabled,
        root_dir: extensions_dir.to_path_buf(),
        kind: ExtensionKind::UserScript,
        content_scripts: vec![parsed.rule],
        permissions: parsed.permissions,
    })
}

struct ParsedUserScript {
    name: String,
    version: String,
    description: String,
    rule: LoadedContentScript,
    permissions: Vec<String>,
}

fn parse_userscript_content(
    id: &str,
    script_path: &Path,
    source: &str,
) -> io::Result<ParsedUserScript> {
    let meta = UserScriptMetadata::parse(source)?;
    let fallback_name = strip_userscript_suffix(id).to_owned();
    let name = meta
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_name);
    let version = meta
        .version
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "0.0.0".to_owned());
    let description = meta.description.unwrap_or_default();
    let run_at = RunAt::parse(meta.run_at.as_deref())?;

    let mut matches = Vec::with_capacity(meta.matches.len());
    for raw in &meta.matches {
        matches.push(MatchPattern::parse(raw)?);
    }
    if matches.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "userscript must specify at least one valid @match or @include pattern",
        ));
    }
    let mut exclude_matches = Vec::with_capacity(meta.excludes.len());
    for raw in &meta.excludes {
        exclude_matches.push(MatchPattern::parse(raw)?);
    }

    let rule = LoadedContentScript {
        matches,
        exclude_matches,
        js: vec![LoadedScriptAsset {
            path: script_path.to_path_buf(),
            source: source.to_owned(),
        }],
        css: Vec::new(),
        run_at,
    };

    Ok(ParsedUserScript {
        name,
        version,
        description,
        rule,
        permissions: meta.grants,
    })
}

/// Generate the isolated wrapper with match-gated CSS `<style>` injection, per-asset isolated
/// IIFEs (preventing multi-file `const`/`let` collisions), and hardened `chrome`/`browser`/`GM_*`
/// shims for a [`LoadedContentScript`].
///
/// URL `matches`/`exclude_matches` enforcement happens in Rust inside Servo's `userscripts` loader
/// before this JS is ever parsed or evaluated.
fn wrap_content_script_js(ext: &InstalledExtension, rule: &LoadedContentScript) -> String {
    let ext_id_js = js_json_literal(&Value::String(ext.id.clone()));

    let css_sources: Vec<Value> = rule
        .css
        .iter()
        .filter(|asset| !asset.source.trim().is_empty())
        .map(|asset| Value::String(asset.source.clone()))
        .collect();

    let css_block = if css_sources.is_empty() {
        String::new()
    } else {
        let css_array_js = js_json_literal(&Value::Array(css_sources));
        format!(
            r#"  var __ruleCss = {css_array_js};
  function __injectRuleCss(sheets) {{
    if (!sheets || !sheets.length) return;
    var apply = function() {{
      var target = document && (document.head || document.documentElement);
      if (!target) return false;
      for (var i = 0; i < sheets.length; i++) {{
        var style = document.createElement("style");
        style.setAttribute("data-timpim-ext", __extId);
        style.textContent = sheets[i];
        target.appendChild(style);
      }}
      return true;
    }};
    if (!apply() && typeof document !== "undefined" && document.addEventListener) {{
      document.addEventListener("DOMContentLoaded", apply, {{ once: true }});
    }}
  }}
  __injectRuleCss(__ruleCss);
"#
        )
    };

    if rule.js.is_empty() {
        return format!(
            "(function(document) {{\n  var __extId = {ext_id_js};\n{css_block}}})(document);\n"
        );
    }

    let manifest_val = {
        let mut obj = Map::new();
        obj.insert(
            "manifest_version".to_owned(),
            Value::Number(serde_json::Number::from(3u64)),
        );
        obj.insert("name".to_owned(), Value::String(ext.name.clone()));
        obj.insert("version".to_owned(), Value::String(ext.version.clone()));
        obj.insert(
            "description".to_owned(),
            Value::String(ext.description.clone()),
        );
        obj.insert(
            "permissions".to_owned(),
            Value::Array(
                ext.permissions
                    .iter()
                    .map(|p| Value::String(p.clone()))
                    .collect(),
            ),
        );
        Value::Object(obj)
    };
    let manifest_js = js_json_literal(&manifest_val);

    let total_js_bytes: usize = rule.js.iter().map(|a| a.source.len() + 384).sum();
    let mut asset_invocations = String::with_capacity(total_js_bytes);
    for asset in &rule.js {
        let cleaned = asset
            .source
            .strip_prefix('\u{feff}')
            .unwrap_or(&asset.source);
        asset_invocations.push_str(
            "    try {\n\
             \x20     (function(chrome, browser, unsafeWindow, GM, GM_info, GM_getValue, GM_setValue, GM_deleteValue, GM_listValues, GM_addStyle) {\n",
        );
        asset_invocations.push_str(cleaned);
        if !cleaned.ends_with('\n') {
            asset_invocations.push('\n');
        }
        asset_invocations.push_str(
            "      })(__chrome, __chrome, __unsafeWindow, __GM, __GM_info, __GM_getValue, __GM_setValue, __GM_deleteValue, __GM_listValues, __GM_addStyle);\n\
             \x20   } catch (__err) {\n\
             \x20     if (typeof console !== \"undefined\" && console.error) {\n\
             \x20       console.error(\"[timpim extension \" + __extId + \"]\", __err);\n\
             \x20     }\n\
             \x20   }\n",
        );
    }

    let scheduler = match rule.run_at {
        RunAt::DocumentStart => "__invoke();",
        RunAt::DocumentEnd => {
            "if (typeof document !== \"undefined\" && document.readyState === \"loading\") {\n\
               document.addEventListener(\"DOMContentLoaded\", __invoke, { once: true });\n\
             } else {\n\
               __invoke();\n\
             }"
        },
        RunAt::DocumentIdle => {
            "var __defer = function() {\n\
               if (typeof setTimeout === \"function\") { setTimeout(__invoke, 0); } else { __invoke(); }\n\
             };\n\
             if (typeof document !== \"undefined\" && document.readyState === \"loading\") {\n\
               document.addEventListener(\"DOMContentLoaded\", __defer, { once: true });\n\
             } else {\n\
               __defer();\n\
             }"
        },
    };

    format!(
        r#"(function(window, document, location) {{
  var __extId = {ext_id_js};
  var __manifest = {manifest_js};
{css_block}  var __hasOwn = Object.prototype.hasOwnProperty;
  var __defineProp = Object.defineProperty;
  var __createObj = Object.create;
  var __keysOf = Object.keys;

  function __setOwn(obj, key, value) {{
    __defineProp(obj, key, {{
      value: value,
      writable: true,
      enumerable: true,
      configurable: true
    }});
  }}

  var __storagePrefix = "__timpim_ext_storage__:" + __extId + ":";
  var __memStorage = __createObj(null);

  function __hasLocalStorage() {{
    try {{
      return typeof window !== "undefined" && !!window.localStorage;
    }} catch (_) {{
      return false;
    }}
  }}

  function __readRaw(key) {{
    if (__hasLocalStorage()) {{
      try {{
        var val = window.localStorage.getItem(__storagePrefix + key);
        if (val !== null) return JSON.parse(val);
        return undefined;
      }} catch (_) {{}}
    }}
    return __hasOwn.call(__memStorage, key)
      ? JSON.parse(__memStorage[key])
      : undefined;
  }}

  function __writeRaw(key, value) {{
    var encoded = JSON.stringify(value === undefined ? null : value);
    __setOwn(__memStorage, key, encoded);
    if (__hasLocalStorage()) {{
      try {{
        window.localStorage.setItem(__storagePrefix + key, encoded);
      }} catch (_) {{}}
    }}
  }}

  function __removeRaw(key) {{
    if (__hasOwn.call(__memStorage, key)) {{
      delete __memStorage[key];
    }}
    if (__hasLocalStorage()) {{
      try {{
        window.localStorage.removeItem(__storagePrefix + key);
      }} catch (_) {{}}
    }}
  }}

  function __listRawKeys() {{
    var seen = __createObj(null);
    var keys = [];
    if (__hasLocalStorage()) {{
      try {{
        for (var i = 0; i < window.localStorage.length; i++) {{
          var k = window.localStorage.key(i);
          if (k && k.indexOf(__storagePrefix) === 0) {{
            var shortKey = k.slice(__storagePrefix.length);
            if (!__hasOwn.call(seen, shortKey)) {{
              __setOwn(seen, shortKey, true);
              keys.push(shortKey);
            }}
          }}
        }}
      }} catch (_) {{}}
    }}
    var memKeys = __keysOf(__memStorage);
    for (var j = 0; j < memKeys.length; j++) {{
      if (!__hasOwn.call(seen, memKeys[j])) {{
        __setOwn(seen, memKeys[j], true);
        keys.push(memKeys[j]);
      }}
    }}
    return keys;
  }}

  function __makeEvent() {{
    var listeners = [];
    return {{
      addListener: function(fn) {{
        if (typeof fn === "function" && listeners.indexOf(fn) === -1) listeners.push(fn);
      }},
      removeListener: function(fn) {{
        var idx = listeners.indexOf(fn);
        if (idx !== -1) listeners.splice(idx, 1);
      }},
      hasListener: function(fn) {{
        return listeners.indexOf(fn) !== -1;
      }},
      __dispatch: function() {{
        var args = Array.prototype.slice.call(arguments);
        var copy = listeners.slice();
        for (var i = 0; i < copy.length; i++) {{
          try {{ copy[i].apply(null, args); }} catch (_) {{}}
        }}
      }}
    }};
  }}

  var __onChanged = __makeEvent();
  var __onMessage = __makeEvent();

  var __storageLocal = {{
    get: function(keys, callback) {{
      if (typeof keys === "function") {{
        callback = keys;
        keys = null;
      }}
      var result = __createObj(null);
      if (keys === null || keys === undefined) {{
        var allKeys = __listRawKeys();
        for (var i = 0; i < allKeys.length; i++) {{
          __setOwn(result, allKeys[i], __readRaw(allKeys[i]));
        }}
      }} else if (typeof keys === "string") {{
        var single = __readRaw(keys);
        if (single !== undefined) __setOwn(result, keys, single);
      }} else if (Array.isArray(keys)) {{
        for (var j = 0; j < keys.length; j++) {{
          var arrayKey = String(keys[j]);
          var val = __readRaw(arrayKey);
          if (val !== undefined) __setOwn(result, arrayKey, val);
        }}
      }} else if (typeof keys === "object") {{
        var entries = __keysOf(keys);
        for (var k = 0; k < entries.length; k++) {{
          var prop = entries[k];
          if (!__hasOwn.call(keys, prop)) continue;
          var stored = __readRaw(prop);
          __setOwn(result, prop, stored !== undefined ? stored : keys[prop]);
        }}
      }}
      if (typeof callback === "function") callback(result);
      return Promise.resolve(result);
    }},
    set: function(items, callback) {{
      var changes = __createObj(null);
      if (items && typeof items === "object") {{
        var keys = __keysOf(items);
        var changedAny = false;
        for (var i = 0; i < keys.length; i++) {{
          var key = keys[i];
          if (!__hasOwn.call(items, key)) continue;
          var oldValue = __readRaw(key);
          var newValue = items[key];
          __writeRaw(key, newValue);
          var change = __createObj(null);
          __setOwn(change, "oldValue", oldValue);
          __setOwn(change, "newValue", newValue);
          __setOwn(changes, key, change);
          changedAny = true;
        }}
        if (changedAny) __onChanged.__dispatch(changes, "local");
      }}
      if (typeof callback === "function") callback();
      return Promise.resolve();
    }},
    remove: function(keys, callback) {{
      var list = Array.isArray(keys) ? keys : [keys];
      var changes = __createObj(null);
      var removedAny = false;
      for (var i = 0; i < list.length; i++) {{
        var key = String(list[i]);
        var oldValue = __readRaw(key);
        if (oldValue !== undefined) {{
          __removeRaw(key);
          var change = __createObj(null);
          __setOwn(change, "oldValue", oldValue);
          __setOwn(changes, key, change);
          removedAny = true;
        }}
      }}
      if (removedAny) __onChanged.__dispatch(changes, "local");
      if (typeof callback === "function") callback();
      return Promise.resolve();
    }},
    clear: function(callback) {{
      var allKeys = __listRawKeys();
      var changes = __createObj(null);
      for (var i = 0; i < allKeys.length; i++) {{
        var key = allKeys[i];
        var change = __createObj(null);
        __setOwn(change, "oldValue", __readRaw(key));
        __setOwn(changes, key, change);
        __removeRaw(key);
      }}
      if (allKeys.length > 0) __onChanged.__dispatch(changes, "local");
      if (typeof callback === "function") callback();
      return Promise.resolve();
    }}
  }};

  var __chrome = {{
    runtime: {{
      id: __extId,
      lastError: null,
      getManifest: function() {{ return JSON.parse(JSON.stringify(__manifest)); }},
      getURL: function(path) {{
        var cleaned = String(path || "").replace(/^\/+/, "");
        return "timpim-extension://" + encodeURIComponent(__extId) + "/" + cleaned;
      }},
      onMessage: __onMessage,
      sendMessage: function() {{
        var cb = arguments.length > 0 && typeof arguments[arguments.length - 1] === "function"
          ? arguments[arguments.length - 1]
          : null;
        if (cb) cb(undefined);
        return Promise.resolve(undefined);
      }}
    }},
    storage: {{
      local: __storageLocal,
      onChanged: __onChanged
    }}
  }};

  var __unsafeWindow = window;
  var __GM_info = {{
    script: {{
      name: __manifest.name,
      version: __manifest.version,
      description: __manifest.description,
      namespace: __extId
    }},
    scriptHandler: "timpim",
    version: "0.2.0"
  }};
  function __GM_getValue(key, defaultValue) {{
    var val = __readRaw(String(key));
    return val !== undefined ? val : defaultValue;
  }}
  function __GM_setValue(key, value) {{
    __writeRaw(String(key), value);
  }}
  function __GM_deleteValue(key) {{
    __removeRaw(String(key));
  }}
  function __GM_listValues() {{
    return __listRawKeys();
  }}
  function __GM_addStyle(css) {{
    var style = document.createElement("style");
    style.setAttribute("data-timpim-ext", __extId);
    style.textContent = String(css || "");
    var target = document && (document.head || document.documentElement);
    if (target) target.appendChild(style);
    return style;
  }}
  var __GM = {{
    info: __GM_info,
    getValue: function(key, defaultValue) {{ return Promise.resolve(__GM_getValue(key, defaultValue)); }},
    setValue: function(key, value) {{ __GM_setValue(key, value); return Promise.resolve(); }},
    deleteValue: function(key) {{ __GM_deleteValue(key); return Promise.resolve(); }},
    listValues: function() {{ return Promise.resolve(__GM_listValues()); }},
    addStyle: __GM_addStyle
  }};

  function __invoke() {{
{asset_invocations}  }}

  {scheduler}
}})(window, document, window.location);
"#
    )
}

fn js_json_literal(value: &Value) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
    if !encoded.contains(['\u{2028}', '\u{2029}']) && !encoded.contains("</") {
        return encoded;
    }
    let mut out = String::with_capacity(encoded.len() + 16);
    let mut chars = encoded.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            '<' if chars.peek() == Some(&'/') => {
                let _ = chars.next();
                out.push_str("<\\/");
            },
            _ => out.push(ch),
        }
    }
    out
}

/// Resolve a relative script/CSS path from `manifest.json` strictly inside `canon_root`.
///
/// Rejects absolute paths, `..` traversal, Windows drive prefixes/backslashes, NUL bytes,
/// and symlinks whose target escapes `canon_root`.
fn resolve_safe_extension_asset(canon_root: &Path, relative_path: &str) -> io::Result<PathBuf> {
    if relative_path.is_empty() ||
        relative_path.contains('\0') ||
        relative_path.contains('\\') ||
        relative_path.starts_with('/')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe extension asset path {relative_path:?}"),
        ));
    }

    let rel = Path::new(relative_path);
    let mut normalized = PathBuf::new();
    let mut has_normal = false;

    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                normalized.push(part);
                has_normal = true;
            },
            Component::CurDir => {},
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("path traversal rejected in extension asset path {relative_path:?}"),
                ));
            },
        }
    }

    if !has_normal {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("empty extension asset path {relative_path:?}"),
        ));
    }

    let candidate = canon_root.join(&normalized);
    let canon_target = fs::canonicalize(&candidate)?;
    if !canon_target.starts_with(canon_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("extension asset path {relative_path:?} escapes extension root"),
        ));
    }
    if !canon_target.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("extension asset path {relative_path:?} is not a regular file"),
        ));
    }

    Ok(canon_target)
}

#[derive(Default)]
struct CopyBudget {
    files_copied: usize,
    bytes_copied: u64,
}

/// Recursively copy an unpacked extension directory, rejecting symlinks, path traversal,
/// excessive depth, and excessive file counts/sizes.
fn copy_dir_secure(
    src: &Path,
    dst: &Path,
    depth: usize,
    budget: &mut CopyBudget,
) -> io::Result<()> {
    if depth > MAX_COPY_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "extension directory nesting exceeds maximum allowed depth",
        ));
    }

    fs::create_dir_all(dst)?;

    for entry_result in fs::read_dir(src)? {
        let entry = entry_result?;
        let file_name = entry.file_name();
        let name_str = file_name.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "extension contains non-UTF-8 file name",
            )
        })?;
        validate_single_path_component(name_str)?;

        let src_path = entry.path();
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("symlinks are not permitted inside unpacked extensions: {name_str:?}"),
            ));
        }

        let dst_path = dst.join(name_str);
        if meta.is_dir() {
            copy_dir_secure(&src_path, &dst_path, depth + 1, budget)?;
        } else if meta.is_file() {
            budget.files_copied += 1;
            if budget.files_copied > MAX_INSTALL_FILES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "extension exceeds maximum allowed file count",
                ));
            }
            budget.bytes_copied = budget.bytes_copied.saturating_add(meta.len());
            if budget.bytes_copied > MAX_INSTALL_TOTAL_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "extension exceeds maximum allowed total size",
                ));
            }
            fs::copy(&src_path, &dst_path)?;
        }
    }

    Ok(())
}

fn validate_single_path_component(name: &str) -> io::Result<()> {
    if name.is_empty() ||
        name == "." ||
        name == ".." ||
        name.contains('/') ||
        name.contains('\\') ||
        name.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid path component {name:?}"),
        ));
    }

    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid path component {name:?}"),
        )),
    }
}

fn validate_extension_id(id: &str) -> io::Result<()> {
    if id.starts_with('.') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("extension id cannot start with '.': {id:?}"),
        ));
    }
    validate_single_path_component(id)
}

fn sanitize_directory_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['.', '-', '_']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "extension".to_owned()
    } else {
        trimmed.chars().take(80).collect()
    }
}

fn sanitize_userscript_id(raw_file_name: &str) -> String {
    let stem = strip_userscript_suffix(raw_file_name);
    let clean_stem = sanitize_directory_id(stem);
    format!("{clean_stem}{USERSCRIPT_SUFFIX}")
}

fn allocate_unique_directory_id(extensions_dir: &Path, base_id: &str) -> String {
    if !extensions_dir.join(base_id).exists() {
        return base_id.to_owned();
    }
    for suffix in 2usize.. {
        let candidate = format!("{base_id}-{suffix}");
        if !extensions_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    unreachable!("infinite counter will always find an unused directory name")
}

fn allocate_unique_userscript_id(extensions_dir: &Path, base_id: &str) -> String {
    if !extensions_dir.join(base_id).exists() {
        return base_id.to_owned();
    }
    let stem = strip_userscript_suffix(base_id);
    for suffix in 2usize.. {
        let candidate = format!("{stem}-{suffix}{USERSCRIPT_SUFFIX}");
        if !extensions_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    unreachable!("infinite counter will always find an unused userscript name")
}

fn has_userscript_suffix(name: &str) -> bool {
    let suffix = USERSCRIPT_SUFFIX.as_bytes();
    name.len() > suffix.len() &&
        name.as_bytes()[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn strip_userscript_suffix(name: &str) -> &str {
    if has_userscript_suffix(name) {
        // Safe: trailing bytes matched ASCII `.user.js`, so the split is a valid UTF-8 boundary.
        &name[..name.len() - USERSCRIPT_SUFFIX.len()]
    } else {
        name
    }
}

fn validate_utf8_file_capped(path: &Path, max_bytes: u64) -> io::Result<()> {
    let _ = read_file_to_string_capped(path, max_bytes)?;
    Ok(())
}

fn read_file_to_string_capped(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "file {} exceeds maximum allowed size ({} > {} bytes)",
                path.display(),
                meta.len(),
                max_bytes
            ),
        ));
    }

    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "file {} exceeds maximum allowed size ({max_bytes} bytes)",
                path.display()
            ),
        ));
    }

    String::from_utf8(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file {} is not valid UTF-8: {error}", path.display()),
        )
    })
}

fn load_state_file(path: &Path) -> BTreeMap<String, bool> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => {
            warn!(
                "Could not read extensions state file {}: {error}; using defaults",
                path.display()
            );
            return BTreeMap::new();
        },
    };

    let parsed: Value = match serde_json::from_str(&contents) {
        Ok(value) => value,
        Err(error) => {
            warn!(
                "Could not parse extensions state file {}: {error}; using defaults",
                path.display()
            );
            return BTreeMap::new();
        },
    };

    let mut state = BTreeMap::new();
    let Some(root) = parsed.as_object() else {
        return state;
    };

    // Support both `{ "version": 1, "enabled": { "<id>": true } }` and flat `{ "<id>": true }`.
    let map = root
        .get("enabled")
        .and_then(Value::as_object)
        .unwrap_or(root);
    for (id, value) in map {
        if let Some(enabled) = value.as_bool() &&
            validate_extension_id(id).is_ok()
        {
            state.insert(id.clone(), enabled);
        }
    }
    state
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() &&
        !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination path must name a file",
        )
    })?;

    let (temp_path, mut file) = loop {
        let mut temp_name = file_name.to_os_string();
        temp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            STATE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let temp_path = path.with_file_name(temp_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => break (temp_path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
            Err(error) => return Err(error),
        }
    };

    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn required_non_empty_string(obj: &Map<String, Value>, field: &str) -> io::Result<String> {
    let value = obj
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("manifest.json missing non-empty string '{field}'"),
            )
        })?;
    Ok(value.to_owned())
}

fn optional_string(obj: &Map<String, Value>, field: &str) -> io::Result<Option<String>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("manifest.json field '{field}' must be a string"),
        )),
    }
}

fn required_string_array(obj: &Map<String, Value>, field: &str) -> io::Result<Vec<String>> {
    let Some(value) = obj.get(field) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("manifest.json missing required array '{field}'"),
        ));
    };
    parse_string_array_value(value, field)
}

fn optional_string_array(obj: &Map<String, Value>, field: &str) -> io::Result<Vec<String>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(value) => parse_string_array_value(value, field),
    }
}

fn parse_string_array_value(value: &Value, field: &str) -> io::Result<Vec<String>> {
    let items = value.as_array().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("manifest.json field '{field}' must be an array of strings"),
        )
    })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let s = item.as_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("manifest.json field '{field}' must contain only strings"),
            )
        })?;
        out.push(s.to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let unique = format!(
                "timpim-ext-test-{}-{}-{}",
                label,
                std::process::id(),
                TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn test_mv3_manifest_parsing() {
        let json = r#"{
            "manifest_version": 3,
            "name": "Example Enhancer",
            "version": "1.4.2",
            "description": "Improves readability on example.com",
            "permissions": ["storage", "activeTab"],
            "content_scripts": [
                {
                    "matches": ["*://*.example.com/*", "https://github.com/*"],
                    "exclude_matches": ["https://github.com/login*"],
                    "js": ["scripts/common.js", "scripts/main.js"],
                    "css": ["styles/theme.css"],
                    "run_at": "document_end"
                }
            ]
        }"#;

        let manifest = ExtensionManifest::parse(json).expect("valid MV3 manifest");
        assert_eq!(manifest.manifest_version, 3);
        assert_eq!(manifest.name, "Example Enhancer");
        assert_eq!(manifest.version, "1.4.2");
        assert_eq!(manifest.description, "Improves readability on example.com");
        assert_eq!(manifest.permissions, vec!["storage", "activeTab"]);
        assert_eq!(manifest.content_scripts.len(), 1);
        let rule = &manifest.content_scripts[0];
        assert_eq!(
            rule.matches,
            vec!["*://*.example.com/*", "https://github.com/*"]
        );
        assert_eq!(rule.exclude_matches, vec!["https://github.com/login*"]);
        assert_eq!(rule.js, vec!["scripts/common.js", "scripts/main.js"]);
        assert_eq!(rule.css, vec!["styles/theme.css"]);
        assert_eq!(rule.run_at.as_deref(), Some("document_end"));

        // MV2 must be rejected.
        let mv2 = r#"{ "manifest_version": 2, "name": "Legacy", "version": "1.0" }"#;
        assert!(ExtensionManifest::parse(mv2).is_err());

        // Invalid run_at must be rejected.
        let bad_run_at = r#"{
            "manifest_version": 3,
            "name": "Bad RunAt",
            "version": "1.0",
            "content_scripts": [{ "matches": ["<all_urls>"], "run_at": "whenever" }]
        }"#;
        assert!(ExtensionManifest::parse(bad_run_at).is_err());
    }

    #[test]
    fn test_userscript_header_parsing() {
        let source = "\u{feff}// ==UserScript==\r\n\
            // @name         GitHub Tweaks\r\n\
            // @version      2.1.0\r\n\
            // @description  Clean up issue lists\r\n\
            // @match        https://github.com/*\r\n\
            // @match        *://*.github.io/*\r\n\
            // @exclude      https://github.com/settings/*\r\n\
            // @run-at       document-start\r\n\
            // @grant        GM_getValue\r\n\
            // @grant        GM_setValue\r\n\
            // ==/UserScript==\r\n\
            // @match https://should-be-ignored.example/*\r\n\
            console.log('active');\r\n";

        let meta = UserScriptMetadata::parse(source).expect("parse userscript metadata");
        assert_eq!(meta.name.as_deref(), Some("GitHub Tweaks"));
        assert_eq!(meta.version.as_deref(), Some("2.1.0"));
        assert_eq!(meta.description.as_deref(), Some("Clean up issue lists"));
        assert_eq!(
            meta.matches,
            vec!["https://github.com/*", "*://*.github.io/*"]
        );
        assert_eq!(meta.excludes, vec!["https://github.com/settings/*"]);
        assert_eq!(meta.run_at.as_deref(), Some("document-start"));
        assert_eq!(meta.grants, vec!["GM_getValue", "GM_setValue"]);

        assert!(UserScriptMetadata::parse("console.log('no header');").is_err());
    }

    #[test]
    fn test_match_pattern_all_urls_and_scheme_safety() {
        let all = MatchPattern::parse("<all_urls>").expect("parse <all_urls>");
        assert!(all.matches("http://example.com/"));
        assert!(all.matches("https://sub.example.com/a/b?x=1#frag"));
        assert!(all.matches("ws://localhost:8080/socket"));
        assert!(all.matches("wss://stream.example.com/live"));
        assert!(all.matches("ftp://files.example.com/pub/file.txt"));
        assert!(all.matches("file:///Users/alice/index.html"));

        // Internal and executable pseudo-schemes must NEVER match <all_urls>.
        assert!(!all.matches("about:blank"));
        assert!(!all.matches("about:settings"));
        assert!(!all.matches("about:extensions"));
        assert!(!all.matches("javascript:alert(1)"));
        assert!(!all.matches("data:text/html,<h1>hi</h1>"));
        assert!(!all.matches("chrome://settings"));
        assert!(!all.matches("not a valid url"));
    }

    #[test]
    fn test_match_pattern_subdomains_wildcards_and_exclusions() {
        let sub = MatchPattern::parse("*://*.example.com/*").expect("parse subdomain pattern");
        assert!(sub.matches("http://example.com/"));
        assert!(sub.matches("https://example.com"));
        assert!(sub.matches("https://a.example.com/path?k=v#h"));
        assert!(sub.matches("http://a.b.c.example.com:8443/deep"));
        assert!(sub.matches("https://SUB.EXAMPLE.COM/Case"));
        assert!(!sub.matches("https://notexample.com/"));
        assert!(!sub.matches("https://example.com.evil.com/"));
        assert!(!sub.matches("ftp://example.com/"));
        assert!(!sub.matches("ws://example.com/"));

        let gh = MatchPattern::parse("https://github.com/*").expect("parse exact host");
        assert!(gh.matches("https://github.com/servo/servo"));
        assert!(!gh.matches("http://github.com/servo/servo"));
        assert!(!gh.matches("https://api.github.com/repos"));

        let path_wild = MatchPattern::parse("https://*/api/*/items?page=*")
            .expect("parse wildcard host and query");
        assert!(path_wild.matches("https://any.host.dev/api/v2/items?page=3#top"));
        assert!(!path_wild.matches("https://any.host.dev/api/v2/items"));
        assert!(!path_wild.matches("http://any.host.dev/api/v2/items?page=3"));

        let file_pat = MatchPattern::parse("file:///Users/*").expect("parse file pattern");
        assert!(file_pat.matches("file:///Users/dev/test.html"));
        assert!(!file_pat.matches("file:///etc/passwd"));

        let ipv6 = MatchPattern::parse("http://[::1]/*").expect("parse ipv6 host");
        assert!(ipv6.matches("http://[::1]:3000/dashboard"));

        let rule = LoadedContentScript {
            matches: vec![gh],
            exclude_matches: vec![
                MatchPattern::parse("https://github.com/login*").expect("parse exclude"),
                MatchPattern::parse("https://github.com/settings/*").expect("parse exclude"),
            ],
            js: Vec::new(),
            css: Vec::new(),
            run_at: RunAt::DocumentIdle,
        };
        assert!(rule.matches_url("https://github.com/servo/servo"));
        assert!(!rule.matches_url("https://github.com/login"));
        assert!(!rule.matches_url("https://github.com/login?return_to=/"));
        assert!(!rule.matches_url("https://github.com/settings/tokens"));
        assert!(!rule.matches_url("https://example.com/"));
    }

    #[test]
    fn test_match_pattern_rejects_invalid_specs() {
        let invalid_cases = [
            "",
            "https://example.com",
            "http://localhost:8080/*",
            "http://foo.*.example.com/*",
            "http://example.*/*",
            "http://*example.com/*",
            "http://*./*",
            "http://a..b.com/*",
            "http:///*",
            "file://example.com/*",
            "about:blank",
            "javascript://*/*",
            "chrome://*/*",
            "http*://example.com/*",
        ];
        for bad in invalid_cases {
            assert!(
                MatchPattern::parse(bad).is_err(),
                "expected pattern {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn test_path_traversal_rejected_in_manifest_scripts() {
        let tmp = TestDir::new("traversal");
        let config_dir = tmp.path().join("config");
        let src_dir = tmp.path().join("evil-ext");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(tmp.path().join("evil.js"), "alert('pwned');").unwrap();

        let bad_paths = [
            "../../evil.js",
            "../evil.js",
            "/etc/passwd",
            "sub/../../evil.js",
            "..\\..\\evil.js",
        ];

        let mut manager = ExtensionManager::open(&config_dir);

        for bad_path in bad_paths {
            let manifest = format!(
                r#"{{
                    "manifest_version": 3,
                    "name": "Traversal Test",
                    "version": "1.0.0",
                    "content_scripts": [{{
                        "matches": ["<all_urls>"],
                        "js": [{bad_json}]
                    }}]
                }}"#,
                bad_json = serde_json::to_string(bad_path).unwrap()
            );
            fs::write(src_dir.join("manifest.json"), manifest).unwrap();

            assert!(
                manager.install_from_path(&src_dir).is_err(),
                "expected traversal path {bad_path:?} to be rejected during install"
            );
            assert!(
                manager.list().is_empty(),
                "no extension should be installed after rejecting {bad_path:?}"
            );
        }

        // Also ensure pre-existing extensions with traversal paths on disk are skipped on load.
        let on_disk_evil = config_dir.join("extensions").join("on-disk-evil");
        fs::create_dir_all(&on_disk_evil).unwrap();
        fs::write(
            on_disk_evil.join("manifest.json"),
            r#"{
                "manifest_version": 3,
                "name": "Disk Evil",
                "version": "1.0.0",
                "content_scripts": [{
                    "matches": ["<all_urls>"],
                    "js": ["../../evil.js"]
                }]
            }"#,
        )
        .unwrap();

        manager.reload();
        assert!(manager.list().is_empty());

        // Uninstall must also reject traversal IDs.
        assert!(manager.uninstall("../extensions-state.json").is_err());
        assert!(manager.uninstall("..").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_escape_rejected() {
        use std::os::unix::fs::symlink;

        let tmp = TestDir::new("symlink");
        let config_dir = tmp.path().join("config");
        let src_dir = tmp.path().join("symlink-ext");
        fs::create_dir_all(&src_dir).unwrap();
        let outside_secret = tmp.path().join("secret.js");
        fs::write(&outside_secret, "console.log('secret');").unwrap();
        symlink(&outside_secret, src_dir.join("content.js")).unwrap();
        fs::write(
            src_dir.join("manifest.json"),
            r#"{
                "manifest_version": 3,
                "name": "Symlink Escape",
                "version": "1.0.0",
                "content_scripts": [{
                    "matches": ["<all_urls>"],
                    "js": ["content.js"]
                }]
            }"#,
        )
        .unwrap();

        let mut manager = ExtensionManager::open(&config_dir);
        assert!(manager.install_from_path(&src_dir).is_err());
        assert!(manager.list().is_empty());
    }

    #[test]
    fn test_install_enable_disable_persistence_and_output_generation() {
        let tmp = TestDir::new("lifecycle");
        let config_dir = tmp.path().join("config");

        // Create an unpacked MV3 extension.
        let mv3_src = tmp.path().join("dark-docs");
        fs::create_dir_all(mv3_src.join("js")).unwrap();
        fs::create_dir_all(mv3_src.join("css")).unwrap();
        fs::write(
            mv3_src.join("manifest.json"),
            r#"{
                "manifest_version": 3,
                "name": "Dark Docs",
                "version": "1.0.0",
                "description": "Darkens documentation pages",
                "permissions": ["storage"],
                "content_scripts": [{
                    "matches": ["https://docs.example.com/*"],
                    "exclude_matches": ["https://docs.example.com/print/*"],
                    "js": ["js/content.js"],
                    "css": ["css/dark.css"],
                    "run_at": "document_end"
                }]
            }"#,
        )
        .unwrap();
        // Deliberately end with a single-line comment and no trailing newline.
        fs::write(
            mv3_src.join("js/content.js"),
            "chrome.storage.local.set({ theme: 'dark' });\n// trailing comment",
        )
        .unwrap();
        fs::write(
            mv3_src.join("css/dark.css"),
            "body { background: #111; color: #eee; }",
        )
        .unwrap();

        // Create a `.user.js` file.
        let userscript_src = tmp.path().join("helper.user.js");
        fs::write(
            &userscript_src,
            "// ==UserScript==\n\
             // @name Helper Script\n\
             // @version 0.5.0\n\
             // @description Adds helper shortcuts\n\
             // @match *://*.example.com/*\n\
             // @exclude https://admin.example.com/*\n\
             // @run-at document-start\n\
             // ==/UserScript==\n\
             GM_setValue('seen', true);\n",
        )
        .unwrap();

        let mut manager = ExtensionManager::open(&config_dir);
        let mv3 = manager
            .install_from_path(&mv3_src)
            .expect("install MV3 extension");
        assert_eq!(mv3.id, "dark-docs");
        assert_eq!(mv3.kind, ExtensionKind::WebExtensionMv3);
        assert!(mv3.enabled);

        let user_js = manager
            .install_from_path(&userscript_src)
            .expect("install userscript");
        assert_eq!(user_js.id, "helper.user.js");
        assert_eq!(user_js.kind, ExtensionKind::UserScript);
        assert!(user_js.enabled);

        assert_eq!(manager.list().len(), 2);

        let scripts = manager.build_userscripts();
        assert_eq!(scripts.len(), 2);
        let mv3_script = scripts
            .iter()
            .find(|s| s.script().contains("\"dark-docs\""))
            .expect("MV3 wrapped script present");
        assert!(mv3_script.script().contains("chrome.storage.local.set"));
        assert!(mv3_script.script().contains("DOMContentLoaded"));
        assert!(mv3_script.script().contains("timpim-extension://"));
        assert!(mv3_script.script().contains("// trailing comment\n"));

        let stylesheets = manager.build_stylesheets();
        assert_eq!(stylesheets.len(), 1);
        assert!(stylesheets[0].contains("background: #111"));

        // Disable the MV3 extension and verify immediate effect + persistence across reload,
        // AND verify disabled extensions retain 0 bytes of raw JS/CSS source in RAM!
        assert!(manager.set_enabled("dark-docs", false).unwrap());
        for rule in &manager.get("dark-docs").unwrap().content_scripts {
            assert!(rule.js.iter().all(|a| a.source.is_empty()));
            assert!(rule.css.iter().all(|a| a.source.is_empty()));
        }
        assert_eq!(manager.build_userscripts().len(), 1);
        assert!(manager.build_stylesheets().is_empty());

        let mut reloaded = ExtensionManager::open(&config_dir);
        assert_eq!(reloaded.list().len(), 2);
        assert!(!reloaded.get("dark-docs").unwrap().enabled);
        for rule in &reloaded.get("dark-docs").unwrap().content_scripts {
            assert!(rule.js.iter().all(|a| a.source.is_empty()));
            assert!(rule.css.iter().all(|a| a.source.is_empty()));
        }
        assert!(reloaded.get("helper.user.js").unwrap().enabled);
        assert_eq!(reloaded.build_userscripts().len(), 1);
        assert!(reloaded.build_stylesheets().is_empty());

        // Re-enabling reloads JS/CSS sources lazily from disk.
        assert!(reloaded.set_enabled("dark-docs", true).unwrap());
        assert_eq!(reloaded.build_userscripts().len(), 2);
        assert_eq!(reloaded.build_stylesheets().len(), 1);

        // Verify ID-only removal stub preserves exact UserScriptId with 0-byte script body.
        let sample = &reloaded.build_userscripts()[0];
        let stub = empty_userscript_for_removal(sample.id()).expect("valid removal stub");
        assert_eq!(stub.id(), sample.id());
        assert!(stub.script().is_empty());

        // Uninstall both and verify disk cleanup.
        assert!(manager.uninstall("dark-docs").unwrap());
        assert!(!config_dir.join("extensions").join("dark-docs").exists());
        assert!(manager.uninstall("helper.user.js").unwrap());
        assert!(
            !config_dir
                .join("extensions")
                .join("helper.user.js")
                .exists()
        );
        assert!(!manager.uninstall("nonexistent").unwrap());
        assert!(manager.list().is_empty());
    }

    #[test]
    fn test_corrupt_state_file_recovers_gracefully() {
        let tmp = TestDir::new("corrupt-state");
        let config_dir = tmp.path().join("config");
        let ext_dir = config_dir.join("extensions");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(config_dir.join("extensions-state.json"), "{ not valid json").unwrap();
        fs::write(
            ext_dir.join("ok.user.js"),
            "// ==UserScript==\n// @name OK\n// @match https://example.com/*\n// ==/UserScript==\nconsole.log(1);\n",
        )
        .unwrap();

        let manager = ExtensionManager::open(&config_dir);
        assert_eq!(manager.list().len(), 1);
        assert!(manager.get("ok.user.js").unwrap().enabled);
    }

    #[test]
    fn test_non_ascii_filenames_do_not_panic() {
        assert!(!has_userscript_suffix("éééé.user"));
        assert!(!has_userscript_suffix("ação.js"));
        assert!(has_userscript_suffix("título.user.js"));
        assert_eq!(strip_userscript_suffix("título.user.js"), "título");
        assert_eq!(strip_userscript_suffix("éééé.user"), "éééé.user");
    }

    #[test]
    fn test_rust_side_match_gating_css_isolation_and_storage_hardening() {
        let tmp = TestDir::new("security-hardening");
        let config_dir = tmp.path().join("config");

        let mv3_src = tmp.path().join("multi-file-ext");
        fs::create_dir_all(mv3_src.join("js")).unwrap();
        fs::create_dir_all(mv3_src.join("css")).unwrap();
        fs::write(
            mv3_src.join("manifest.json"),
            r#"{
                "manifest_version": 3,
                "name": "Multi File & CSS Only",
                "version": "1.0.0",
                "content_scripts": [
                    {
                        "matches": ["https://docs.example.com/*"],
                        "exclude_matches": ["https://docs.example.com/secret/*"],
                        "js": ["js/one.js", "js/two.js"],
                        "css": ["css/docs.css"],
                        "run_at": "document_start"
                    },
                    {
                        "matches": ["https://theme.example.com/*"],
                        "css": ["css/only.css"]
                    }
                ]
            }"#,
        )
        .unwrap();
        // Both JS files declare `const sharedName` and the first tries a lexical breakout.
        fs::write(
            mv3_src.join("js/one.js"),
            "const sharedName = 1; chrome.storage.local.set({ '__proto__': { polluted: true } });",
        )
        .unwrap();
        fs::write(mv3_src.join("js/two.js"), "const sharedName = 2;").unwrap();
        fs::write(
            mv3_src.join("css/docs.css"),
            "body { color: #222; } /* </style><script>alert(1)</script> */",
        )
        .unwrap();
        fs::write(mv3_src.join("css/only.css"), "body { background: #000; }").unwrap();

        let mut manager = ExtensionManager::open(&config_dir);
        manager
            .install_from_path(&mv3_src)
            .expect("install multi-file extension");

        // No unfiltered global UserStyleSheets may ever be emitted.
        assert!(manager.build_user_stylesheets().is_empty());

        let scripts = manager.build_userscripts();
        assert_eq!(scripts.len(), 2, "both JS+CSS and CSS-only rules must emit");

        let docs_script = scripts
            .iter()
            .find(|s| s.include_patterns == vec!["https://docs.example.com/*"])
            .expect("docs rule script present");
        assert_eq!(
            docs_script.exclude_patterns,
            vec!["https://docs.example.com/secret/*"]
        );
        // Rust-side match gate enforced on UserScript itself.
        assert!(docs_script.matches_url(&Url::parse("https://docs.example.com/page").unwrap()));
        assert!(
            !docs_script.matches_url(&Url::parse("https://docs.example.com/secret/a").unwrap())
        );
        assert!(!docs_script.matches_url(&Url::parse("about:passwords").unwrap()));
        assert!(!docs_script.matches_url(&Url::parse("about:settings").unwrap()));
        assert!(!docs_script.matches_url(&Url::parse("javascript:alert(1)").unwrap()));
        assert!(!docs_script.matches_url(&Url::parse("data:text/html,hi").unwrap()));
        assert!(!docs_script.matches_url(&Url::parse("blob:https://docs.example.com/1").unwrap()));
        assert!(!docs_script.matches_url(&Url::parse("servo:blank").unwrap()));
        assert!(
            !docs_script
                .matches_url(&Url::parse("view-source:https://docs.example.com/page").unwrap())
        );

        // No spoofable JS `new URL` match gate, CSS injected via `<style>` textContent,
        // each JS asset wrapped in its own IIFE, and prototype-safe storage helpers.
        let src = docs_script.script();
        assert!(!src.contains("new URL("));
        assert!(src.contains("__injectRuleCss"));
        assert!(src.contains("createElement(\"style\")"));
        assert!(src.contains("<\\/style><script>"));
        assert_eq!(
            src.matches("(function(chrome, browser,").count(),
            2,
            "each JS asset must be wrapped in its own isolated IIFE"
        );
        assert!(src.contains("Object.create"));
        assert!(src.contains("Object.defineProperty"));
        assert!(src.contains("Object.prototype.hasOwnProperty"));

        // CSS-only rule emits a match-gated script injecting its `<style>`.
        let css_only_script = scripts
            .iter()
            .find(|s| s.include_patterns == vec!["https://theme.example.com/*"])
            .expect("CSS-only rule script present");
        assert!(css_only_script.matches_url(&Url::parse("https://theme.example.com/").unwrap()));
        assert!(!css_only_script.matches_url(&Url::parse("about:passwords").unwrap()));
        assert!(!css_only_script.matches_url(&Url::parse("https://other.example.com/").unwrap()));
        assert!(css_only_script.script().contains("background: #000;"));
        assert!(css_only_script.script().contains("__injectRuleCss"));
    }

    #[test]
    fn test_idn_hosts_and_userscript_glob_and_empty_match_handling() {
        // IDN punycode normalization for exact and subdomain patterns.
        let idn_exact = MatchPattern::parse("https://münchen.de/*").expect("parse IDN host");
        assert!(idn_exact.matches("https://münchen.de/rathaus"));
        assert!(idn_exact.matches("https://xn--mnchen-3ya.de/rathaus"));
        assert!(idn_exact.matches("https://MÜNCHEN.DE/rathaus"));
        assert!(!idn_exact.matches("https://sub.münchen.de/rathaus"));

        let idn_sub = MatchPattern::parse("https://*.münchen.de/*").expect("parse IDN subdomain");
        assert!(idn_sub.matches("https://münchen.de/"));
        assert!(idn_sub.matches("https://sub.münchen.de/info"));
        assert!(idn_sub.matches("https://bäcker.münchen.de/shop"));
        assert!(!idn_sub.matches("https://evilmünchen.de/"));

        // Subdomain wildcard on IP address and malformed IPv6 must be rejected.
        assert!(MatchPattern::parse("http://*.127.0.0.1/*").is_err());
        assert!(MatchPattern::parse("http://[not-ipv6]/*").is_err());

        // Userscript with zero valid @match/@include rules must be rejected on install.
        let tmp = TestDir::new("userscript-edge-cases");
        let config_dir = tmp.path().join("config");
        let mut manager = ExtensionManager::open(&config_dir);

        let empty_match_path = tmp.path().join("empty.user.js");
        fs::write(
            &empty_match_path,
            "// ==UserScript==\n\
             // @name Dead Script\n\
             // @include /unsupported-regex/\n\
             // ==/UserScript==\n\
             console.log('never');\n",
        )
        .unwrap();
        assert!(
            manager.install_from_path(&empty_match_path).is_err(),
            "userscript with zero valid matches must be rejected"
        );
        assert!(manager.list().is_empty());

        // Non-ASCII globs must never panic on UTF-8 boundaries.
        assert!(convert_userscript_glob_to_match_pattern("a😀😀/test").is_none());
        assert_eq!(
            convert_userscript_glob_to_match_pattern("HTTP*://münchen.de/*").as_deref(),
            Some("*://münchen.de/*")
        );

        // Classic Tampermonkey @include/@exclude globs and regexes must not hard-fail install.
        let glob_path = tmp.path().join("tampermonkey.user.js");
        fs::write(
            &glob_path,
            "// ==UserScript==\n\
             // @name Tampermonkey Globs\n\
             // @include http*://example.com*\n\
             // @exclude http*://example.com/admin/*\n\
             // @exclude /\\/regex-only\\//\n\
             // @exclude *arbitrary-glob*\n\
             // ==/UserScript==\n\
             console.log('ok');\n",
        )
        .unwrap();
        let installed = manager
            .install_from_path(&glob_path)
            .expect("Tampermonkey globs should install cleanly");
        assert_eq!(installed.content_scripts.len(), 1);
        let rule = &installed.content_scripts[0];
        assert!(rule.matches_url("https://example.com/docs"));
        assert!(rule.matches_url("http://example.com/docs"));
        assert!(!rule.matches_url("https://example.com/admin/panel"));
        assert!(!rule.matches_url("http://example.com/admin/panel"));
    }
}
