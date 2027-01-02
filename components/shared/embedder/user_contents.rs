/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use malloc_size_of::MallocSizeOfOps;
use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

const ALL_URLS_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "ftp", "file"];
const HOST_REQUIRED_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "ftp"];
const FORBIDDEN_EXTENSION_SCHEMES: &[&str] = &[
    "about",
    "javascript",
    "data",
    "blob",
    "servo",
    "view-source",
];

static USER_CONTENT_MANAGER_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct UserContentManagerId(u32);

impl UserContentManagerId {
    pub fn next() -> Self {
        Self(USER_CONTENT_MANAGER_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct UserContents {
    pub scripts: Vec<UserScript>,
    pub stylesheets: Vec<UserStyleSheet>,
}

impl UserContents {
    pub fn new() -> Self {
        UserContents::default()
    }
}

static USER_STYLE_SHEET_ID: AtomicU32 = AtomicU32::new(1);

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct UserStyleSheetId(u32);

impl UserStyleSheetId {
    fn next() -> Self {
        UserStyleSheetId(USER_STYLE_SHEET_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct UserStyleSheet {
    id: UserStyleSheetId,
    source: String,
    url: Url,
}

impl UserStyleSheet {
    /// Create a new `UserStyleSheet` for the given source and url representing its location. The
    /// `url` can be a local file url.
    pub fn new(source: String, url: Url) -> Self {
        Self {
            id: UserStyleSheetId::next(),
            source,
            url,
        }
    }

    #[doc(hidden)]
    pub fn id(&self) -> UserStyleSheetId {
        self.id
    }

    /// Return a reference to the source string of this `UserStyleSheet`.
    pub fn source(&self) -> &String {
        &self.source
    }

    /// Return the source url of this `UserStyleSheet`.
    pub fn url(&self) -> Url {
        self.url.clone()
    }
}

static USER_SCRIPT_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct UserScriptId(u32);

impl UserScriptId {
    fn next() -> Self {
        UserScriptId(USER_SCRIPT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserScript {
    id: UserScriptId,
    script: String,
    source_file: Option<PathBuf>,
    #[serde(default)]
    pub include_patterns: Vec<String>,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
}

impl UserScript {
    /// Create a new `UserScript` for the given source string and an optional `PathBuf` representing
    /// the location of the script on disk.
    pub fn new(script: String, source_file: Option<PathBuf>) -> Self {
        Self {
            id: UserScriptId::next(),
            script,
            source_file,
            include_patterns: Vec::new(),
            exclude_patterns: Vec::new(),
        }
    }

    /// Attach WebExtensions-style URL include and exclude match patterns to this `UserScript`.
    pub fn with_match_patterns(mut self, include: Vec<String>, exclude: Vec<String>) -> Self {
        self.include_patterns = include;
        self.exclude_patterns = exclude;
        self
    }

    #[doc(hidden)]
    pub fn id(&self) -> UserScriptId {
        self.id
    }

    /// Returns the optional path that represents the location of this `UserScript`.
    pub fn source_file(&self) -> Option<PathBuf> {
        self.source_file.clone()
    }

    /// Returns a reference to the source string of this `UserScript`.
    pub fn script(&self) -> &String {
        &self.script
    }

    /// Returns `true` if this script is permitted to execute on `url`.
    ///
    /// Legacy scripts with empty `include_patterns` and `exclude_patterns` match all URLs for
    /// backwards compatibility (for example, CLI `--userscripts`).
    ///
    /// When any include or exclude pattern is specified, internal and executable pseudo-schemes
    /// (`about:`, `javascript:`, `data:`, `blob:`, `servo:`, `view-source:`) and unsupported
    /// schemes never match; if `include_patterns` is non-empty, `url` must match at least one
    /// include pattern; and if `url` matches any pattern in `exclude_patterns`, the script is
    /// skipped.
    pub fn matches_url(&self, url: &Url) -> bool {
        if self.include_patterns.is_empty() && self.exclude_patterns.is_empty() {
            return true;
        }

        let scheme = url.scheme();
        if is_forbidden_extension_scheme(scheme) || !is_allowed_extension_scheme(scheme) {
            return false;
        }

        if !self.include_patterns.is_empty()
            && !self
                .include_patterns
                .iter()
                .any(|pattern| match_pattern_matches_url(pattern, url))
        {
            return false;
        }

        if self
            .exclude_patterns
            .iter()
            .any(|pattern| match_pattern_matches_url(pattern, url))
        {
            return false;
        }

        true
    }
}

// Maybe we should implement `MallocSizeOf` for `PathBuf` in `malloc_size_of` crate?
impl malloc_size_of::MallocSizeOf for UserScript {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        let mut sum = 0;
        sum += self.id.0.size_of(ops);
        sum += self.script.size_of(ops);
        if let Some(path) = &self.source_file {
            sum += unsafe { ops.malloc_size_of(path.as_path()) };
        }
        sum += self.include_patterns.size_of(ops);
        sum += self.exclude_patterns.size_of(ops);
        sum
    }
}

impl<T: Into<String>> From<T> for UserScript {
    fn from(script: T) -> Self {
        UserScript::new(script.into(), None)
    }
}

fn is_forbidden_extension_scheme(scheme: &str) -> bool {
    FORBIDDEN_EXTENSION_SCHEMES
        .iter()
        .any(|forbidden| scheme.eq_ignore_ascii_case(forbidden))
}

fn is_allowed_extension_scheme(scheme: &str) -> bool {
    ALL_URLS_SCHEMES
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
}

fn match_pattern_matches_url(pattern: &str, url: &Url) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return false;
    }

    let url_scheme = url.scheme();
    if is_forbidden_extension_scheme(url_scheme) || !is_allowed_extension_scheme(url_scheme) {
        return false;
    }

    if trimmed == "<all_urls>" {
        return true;
    }

    let Some(scheme_sep) = trimmed.find("://") else {
        return false;
    };

    let scheme_str = &trimmed[..scheme_sep];
    let rest = &trimmed[scheme_sep + 3..];

    let is_file_scheme = if scheme_str == "*" {
        if !url_scheme.eq_ignore_ascii_case("http") && !url_scheme.eq_ignore_ascii_case("https") {
            return false;
        }
        false
    } else if scheme_str.eq_ignore_ascii_case("file") {
        if !url_scheme.eq_ignore_ascii_case("file") {
            return false;
        }
        true
    } else if HOST_REQUIRED_SCHEMES
        .iter()
        .any(|allowed| scheme_str.eq_ignore_ascii_case(allowed))
    {
        if !url_scheme.eq_ignore_ascii_case(scheme_str) {
            return false;
        }
        false
    } else {
        return false;
    };

    let Some(path_sep) = rest.find('/') else {
        return false;
    };

    let host_str = &rest[..path_sep];
    let path_str = &rest[path_sep..];

    let url_host = url.host_str().unwrap_or("");
    let host_ok = if is_file_scheme {
        host_str.is_empty() && url_host.is_empty()
    } else {
        host_pattern_matches(host_str, url_host)
    };
    if !host_ok {
        return false;
    }

    match url.query() {
        Some(query) => {
            let mut path_and_query = String::with_capacity(url.path().len() + 1 + query.len());
            path_and_query.push_str(url.path());
            path_and_query.push('?');
            path_and_query.push_str(query);
            wildcard_match(path_str, &path_and_query)
        },
        None => wildcard_match(path_str, url.path()),
    }
}

fn host_pattern_matches(pattern_host: &str, url_host: &str) -> bool {
    if pattern_host.is_empty() || url_host.is_empty() {
        return false;
    }

    if pattern_host == "*" {
        return true;
    }

    if let Some(domain) = pattern_host.strip_prefix("*.") {
        let Some(normalized) = normalize_domain_host(domain) else {
            return false;
        };
        return host_matches_subdomain(url_host, &normalized);
    }

    if pattern_host.contains('*') {
        return false;
    }

    let Some(normalized) = normalize_exact_host(pattern_host) else {
        return false;
    };
    url_host.eq_ignore_ascii_case(&normalized)
}

fn has_invalid_domain_chars(domain: &str) -> bool {
    domain.is_empty()
        || domain.contains('*')
        || domain.contains(':')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || domain.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(b, b'/' | b'?' | b'#' | b'@' | b'[' | b']' | b'%')
        })
}

fn normalize_domain_host(domain: &str) -> Option<String> {
    if has_invalid_domain_chars(domain) {
        return None;
    }
    match Host::parse(domain).ok()? {
        Host::Domain(normalized) => {
            if normalized.is_empty()
                || normalized.starts_with('.')
                || normalized.ends_with('.')
                || normalized.contains("..")
            {
                None
            } else {
                Some(normalized)
            }
        },
        Host::Ipv4(_) | Host::Ipv6(_) => None,
    }
}

fn normalize_exact_host(host: &str) -> Option<String> {
    if host.is_empty() {
        return None;
    }
    if host.starts_with('[') || host.ends_with(']') {
        if !host.starts_with('[')
            || !host.ends_with(']')
            || host.bytes().any(|b| b.is_ascii_whitespace() || b == b'/')
        {
            return None;
        }
        return match Host::parse(host).ok()? {
            parsed @ Host::Ipv6(_) => Some(parsed.to_string()),
            Host::Domain(_) | Host::Ipv4(_) => None,
        };
    }

    if has_invalid_domain_chars(host) {
        return None;
    }

    match Host::parse(host).ok()? {
        Host::Domain(normalized) => {
            if normalized.is_empty()
                || normalized.starts_with('.')
                || normalized.ends_with('.')
                || normalized.contains("..")
            {
                None
            } else {
                Some(normalized)
            }
        },
        parsed @ Host::Ipv4(_) => Some(parsed.to_string()),
        Host::Ipv6(_) => None,
    }
}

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

#[cfg(test)]
mod tests {
    use url::Url;

    use super::UserScript;

    #[test]
    fn legacy_userscript_without_patterns_matches_all_urls() {
        let script = UserScript::new("console.log(1);".to_owned(), None);
        assert!(script.include_patterns.is_empty());
        assert!(script.exclude_patterns.is_empty());
        assert!(script.matches_url(&Url::parse("https://example.com/").unwrap()));
        assert!(script.matches_url(&Url::parse("data:text/html,<!DOCTYPE html>").unwrap()));
        assert!(script.matches_url(&Url::parse("about:blank").unwrap()));
    }

    #[test]
    fn all_urls_blocks_internal_and_pseudo_schemes() {
        let script = UserScript::new("console.log(1);".to_owned(), None)
            .with_match_patterns(vec!["<all_urls>".to_owned()], Vec::new());

        assert!(script.matches_url(&Url::parse("http://example.com/").unwrap()));
        assert!(script.matches_url(&Url::parse("https://sub.example.com/a?b=1").unwrap()));
        assert!(script.matches_url(&Url::parse("ws://localhost:8080/ws").unwrap()));
        assert!(script.matches_url(&Url::parse("wss://stream.example.com/").unwrap()));
        assert!(script.matches_url(&Url::parse("ftp://files.example.com/pub").unwrap()));
        assert!(script.matches_url(&Url::parse("file:///Users/alice/index.html").unwrap()));

        for blocked in [
            "about:blank",
            "about:passwords",
            "about:settings",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
            "blob:https://example.com/550e8400-e29b-41d4-a716-446655440000",
            "servo:blank",
            "view-source:https://example.com/",
            "view-source:about:passwords",
            "chrome://settings",
        ] {
            assert!(
                !script.matches_url(&Url::parse(blocked).unwrap()),
                "expected {blocked} to be rejected by <all_urls>"
            );
        }
    }

    #[test]
    fn match_patterns_handle_subdomains_wildcards_exclusions_and_idn() {
        let script = UserScript::new("console.log(1);".to_owned(), None).with_match_patterns(
            vec![
                "*://*.example.com/app/*".to_owned(),
                "https://münchen.de/*".to_owned(),
                "https://*.bücher.example/*".to_owned(),
                "http://[::1]/*".to_owned(),
                "file:///Users/dev/*".to_owned(),
            ],
            vec![
                "https://admin.example.com/*".to_owned(),
                "https://münchen.de/private/*".to_owned(),
            ],
        );

        assert!(script.matches_url(&Url::parse("https://example.com/app/home").unwrap()));
        assert!(script.matches_url(&Url::parse("http://docs.example.com/app/v1?q=1").unwrap()));
        assert!(!script.matches_url(&Url::parse("https://admin.example.com/app/home").unwrap()));
        assert!(!script.matches_url(&Url::parse("https://notexample.com/app/home").unwrap()));

        assert!(script.matches_url(&Url::parse("https://münchen.de/info").unwrap()));
        assert!(script.matches_url(&Url::parse("https://xn--mnchen-3ya.de/info").unwrap()));
        assert!(!script.matches_url(&Url::parse("https://münchen.de/private/keys").unwrap()));
        assert!(
            !script.matches_url(&Url::parse("https://xn--mnchen-3ya.de/private/keys").unwrap())
        );
        assert!(!script.matches_url(&Url::parse("https://sub.münchen.de/info").unwrap()));

        assert!(script.matches_url(&Url::parse("https://bücher.example/").unwrap()));
        assert!(script.matches_url(&Url::parse("https://shop.bücher.example/catalog").unwrap()));
        assert!(!script.matches_url(&Url::parse("https://evilbücher.example/").unwrap()));

        assert!(script.matches_url(&Url::parse("http://[::1]:3000/test").unwrap()));
        assert!(script.matches_url(&Url::parse("http://[0:0::1]/test").unwrap()));
        assert!(script.matches_url(&Url::parse("file:///Users/dev/page.html").unwrap()));
        assert!(!script.matches_url(&Url::parse("file:///etc/passwd").unwrap()));
        assert!(!script.matches_url(&Url::parse("about:passwords").unwrap()));
    }

    #[test]
    fn exclude_only_and_invalid_patterns_fail_safe() {
        let exclude_only = UserScript::new("console.log(1);".to_owned(), None)
            .with_match_patterns(Vec::new(), vec!["https://secret.example/*".to_owned()]);
        assert!(exclude_only.matches_url(&Url::parse("https://public.example/").unwrap()));
        assert!(!exclude_only.matches_url(&Url::parse("https://secret.example/").unwrap()));
        assert!(!exclude_only.matches_url(&Url::parse("about:passwords").unwrap()));
        assert!(!exclude_only.matches_url(&Url::parse("javascript:alert(1)").unwrap()));
        assert!(!exclude_only.matches_url(&Url::parse("data:text/html,hi").unwrap()));
        assert!(!exclude_only.matches_url(&Url::parse("blob:https://public.example/1").unwrap()));
        assert!(!exclude_only.matches_url(&Url::parse("servo:blank").unwrap()));
        assert!(
            !exclude_only.matches_url(&Url::parse("view-source:https://public.example/").unwrap())
        );

        let invalid_include = UserScript::new("console.log(1);".to_owned(), None)
            .with_match_patterns(vec!["not-a-valid-pattern".to_owned()], Vec::new());
        assert!(!invalid_include.matches_url(&Url::parse("https://example.com/").unwrap()));
    }
}
