/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): pure-Rust browser settings, search engines, and omnibox URL
//! resolution persisted atomically to `<config_dir>/settings.json`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use log::warn;
use serde::{Deserialize, Serialize};
use url::Url;

/// Minimum allowed default page zoom percentage.
pub const MIN_ZOOM_PERCENT: u16 = 25;

/// Maximum allowed default page zoom percentage.
pub const MAX_ZOOM_PERCENT: u16 = 300;

/// Default page zoom percentage.
pub const DEFAULT_ZOOM_PERCENT: u16 = 100;

const SETTINGS_FILENAME: &str = "settings.json";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Built-in or user-supplied search engine used by the omnibox.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchEngine {
    Google,
    #[default]
    DuckDuckGo,
    Kagi,
    Brave,
    Perplexity,
    /// Custom search URL template using `%s` as the query placeholder
    /// (e.g. `https://example.com/search?q=%s`).
    Custom(String),
}

impl SearchEngine {
    /// Built-in search engine presets in display order.
    pub fn presets() -> &'static [SearchEngine] {
        &[
            SearchEngine::Google,
            SearchEngine::DuckDuckGo,
            SearchEngine::Kagi,
            SearchEngine::Brave,
            SearchEngine::Perplexity,
        ]
    }

    /// Human-readable display label for settings UIs.
    pub fn label(&self) -> &'static str {
        match self {
            SearchEngine::Google => "Google",
            SearchEngine::DuckDuckGo => "DuckDuckGo",
            SearchEngine::Kagi => "Kagi",
            SearchEngine::Brave => "Brave",
            SearchEngine::Perplexity => "Perplexity",
            SearchEngine::Custom(_) => "Custom",
        }
    }

    /// Build a search URL for `query` using pure-Rust RFC 3986 percent-encoding.
    pub fn search_url(&self, query: &str) -> String {
        let encoded = percent_encode_query(query.trim());
        self.search_url_with_encoded(&encoded)
    }

    fn search_url_with_encoded(&self, encoded: &str) -> String {
        match self {
            SearchEngine::Google => format!("https://www.google.com/search?q={encoded}"),
            SearchEngine::DuckDuckGo => format!("https://duckduckgo.com/?q={encoded}"),
            SearchEngine::Kagi => format!("https://kagi.com/search?q={encoded}"),
            SearchEngine::Brave => format!("https://search.brave.com/search?q={encoded}"),
            SearchEngine::Perplexity => format!("https://www.perplexity.ai/search?q={encoded}"),
            SearchEngine::Custom(template) => {
                let template = template.trim();
                if template.is_empty() {
                    return format!("https://duckduckgo.com/?q={encoded}");
                }
                let candidate = if template.contains("%s") {
                    template.replace("%s", encoded)
                } else if template.contains("{query}") {
                    template.replace("{query}", encoded)
                } else if template.ends_with('=') ||
                    template.ends_with('?') ||
                    template.ends_with('&')
                {
                    format!("{template}{encoded}")
                } else if template.contains('?') {
                    format!("{template}&q={encoded}")
                } else {
                    format!("{template}?q={encoded}")
                };
                if let Ok(parsed) = Url::parse(&candidate) &&
                    matches!(parsed.scheme(), "https" | "http") &&
                    parsed.has_host()
                {
                    candidate
                } else {
                    format!("https://duckduckgo.com/?q={encoded}")
                }
            },
        }
    }

    /// Resolve raw omnibox input into a navigable [`Url`].
    ///
    /// Distinguishes:
    /// - empty input (`about:blank`)
    /// - explicit URLs with standard schemes (`https://`, `http://`, `file://`,
    ///   `ftp://`, `ws://`, `wss://`, `servo://`, `resource://`, `about:*`,
    ///   `data:`, `blob:`, `mailto:`, `view-source:`, `javascript:`)
    /// - `localhost` and `localhost:<port>` (resolving to `http://`)
    /// - IPv4 and bracketed IPv6 literals with optional `:port` (resolving to `http://`)
    /// - bare domain names like `alugue.io` or `docs.rs/url` (resolving to `https://`,
    ///   or `http://` when an explicit non-443 port is given)
    /// - everything else, routed through [`Self::search_url`]
    pub fn resolve_omnibox_input(&self, input: &str) -> Url {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Url::parse("about:blank").expect("about:blank is always a valid URL");
        }

        if !trimmed.chars().any(char::is_whitespace) {
            if let Some(url) = try_parse_explicit_scheme(trimmed) {
                return url;
            }
            if let Some(url) = try_parse_localhost(trimmed) {
                return url;
            }
            if let Some(url) = try_parse_ip_literal(trimmed) {
                return url;
            }
            if let Some(url) = try_parse_bare_domain(trimmed) {
                return url;
            }
        }

        // Fall back to the configured search engine; reject unsafe or invalid
        // custom templates so omnibox searches always yield a valid HTTP(S) URL.
        let candidate = self.search_url(trimmed);
        if let Ok(url) = Url::parse(&candidate) &&
            matches!(url.scheme(), "https" | "http")
        {
            return url;
        }

        Url::parse(&SearchEngine::DuckDuckGo.search_url(trimmed))
            .unwrap_or_else(|_| Url::parse("about:blank").expect("about:blank is valid"))
    }
}

/// Action taken when `timpim` launches without explicit URL arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StartupBehavior {
    #[default]
    RestoreSession,
    HomePage,
    BlankPage,
}

/// Default environment identifier for Timpim AI (`"hlg"`).
fn default_timpim_ai_environment() -> String {
    "hlg".to_owned()
}

fn default_timpim_ai_custom_ws_url() -> String {
    String::new()
}

const fn default_timpim_ai_allow_remote_tools() -> bool {
    false
}

const fn default_true() -> bool {
    true
}

/// Persistent browser settings stored atomically in `<config_dir>/settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserSettings {
    pub search_engine: SearchEngine,
    pub startup_behavior: StartupBehavior,
    pub home_page: String,
    pub show_bookmarks_bar: bool,
    pub adblock_enabled: bool,
    pub accessibility_enabled: bool,
    pub hardware_video_decode: bool,
    pub rust_media_player: bool,
    pub auto_check_updates: bool,
    pub downloads_dir: Option<PathBuf>,
    pub default_zoom_percent: u16,
    #[serde(default = "default_timpim_ai_environment")]
    pub timpim_ai_environment: String,
    #[serde(default = "default_timpim_ai_custom_ws_url")]
    pub timpim_ai_custom_ws_url: String,
    #[serde(default = "default_timpim_ai_allow_remote_tools")]
    pub timpim_ai_allow_remote_tools: bool,
    #[serde(default = "default_true")]
    pub mcp_server_enabled: bool,
}

impl Default for BrowserSettings {
    fn default() -> Self {
        Self {
            search_engine: SearchEngine::default(),
            startup_behavior: StartupBehavior::default(),
            home_page: "about:blank".to_owned(),
            show_bookmarks_bar: true,
            adblock_enabled: true,
            accessibility_enabled: true,
            hardware_video_decode: true,
            rust_media_player: false,
            auto_check_updates: true,
            downloads_dir: default_downloads_dir(),
            default_zoom_percent: DEFAULT_ZOOM_PERCENT,
            timpim_ai_environment: default_timpim_ai_environment(),
            timpim_ai_custom_ws_url: default_timpim_ai_custom_ws_url(),
            timpim_ai_allow_remote_tools: default_timpim_ai_allow_remote_tools(),
            mcp_server_enabled: default_true(),
        }
    }
}

impl BrowserSettings {
    /// Load settings from `<config_dir>/settings.json`, falling back to
    /// [`Self::default`] when `config_dir` is `None`, the file is missing, or
    /// the JSON is corrupt.
    ///
    /// Missing fields in older settings files are filled from defaults, and
    /// `default_zoom_percent` is clamped to `25..=300`.
    pub fn load(config_dir: Option<&Path>) -> Self {
        let Some(dir) = config_dir else {
            return Self::default();
        };

        let settings_path = dir.join(SETTINGS_FILENAME);
        let mut settings = match fs::read_to_string(&settings_path) {
            Ok(contents) => match serde_json::from_str::<BrowserSettings>(&contents) {
                Ok(parsed) => parsed,
                Err(error) => {
                    warn!("Failed to parse settings.json, falling back to defaults: {error}");
                    Self::default()
                },
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                warn!("Failed to read settings.json, falling back to defaults: {error}");
                Self::default()
            },
        };

        settings.sanitize();
        settings
    }

    /// Persist settings atomically to `<config_dir>/settings.json`.
    ///
    /// A sanitized copy (with `default_zoom_percent` clamped to `25..=300`) is
    /// serialized to a sibling temporary file, fsynced, and renamed into place.
    pub fn save(&self, config_dir: Option<&Path>) -> io::Result<()> {
        let Some(dir) = config_dir else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "cannot save browser settings without a configuration directory",
            ));
        };

        let mut normalized = self.clone();
        normalized.sanitize();

        let bytes = serde_json::to_vec_pretty(&normalized)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        atomic_write(&dir.join(SETTINGS_FILENAME), &bytes)
    }

    /// Resolve the active downloads directory, using `self.downloads_dir` when
    /// set and non-empty or falling back to the OS downloads directory.
    pub fn effective_downloads_dir(&self) -> Option<PathBuf> {
        self.downloads_dir
            .as_ref()
            .filter(|path| !path.as_os_str().is_empty())
            .cloned()
            .or_else(default_downloads_dir)
    }

    /// Update `default_zoom_percent`, clamping to `25..=300`.
    pub fn set_default_zoom_percent(&mut self, percent: u16) {
        self.default_zoom_percent = clamp_zoom_percent(percent);
    }

    /// Apply the engine-level toggles in [`BrowserSettings`] to a Servo
    /// [`servo::Preferences`] struct (`network_adblock_enabled`,
    /// `accessibility_enabled`, `media_hardware_video_decoding_enabled`, and
    /// `media_rust_player_enabled`).
    pub fn apply_to_servo_preferences(&self, prefs: &mut servo::Preferences) {
        prefs.network_adblock_enabled = self.adblock_enabled;
        prefs.accessibility_enabled = self.accessibility_enabled;
        prefs.media_hardware_video_decoding_enabled = self.hardware_video_decode;
        prefs.media_rust_player_enabled = self.rust_media_player;
    }

    /// Resolve the configured [`crate::browser::timpim_ws::TimpimAiEnvironment`].
    pub fn timpim_ai_ws_environment(&self) -> crate::browser::timpim_ws::TimpimAiEnvironment {
        match self.timpim_ai_environment.as_str() {
            "prod" => crate::browser::timpim_ws::TimpimAiEnvironment::Production,
            "local" => crate::browser::timpim_ws::TimpimAiEnvironment::LocalDev,
            "custom" => crate::browser::timpim_ws::TimpimAiEnvironment::Custom(
                self.timpim_ai_custom_ws_url.clone(),
            ),
            _ => crate::browser::timpim_ws::TimpimAiEnvironment::Homologacao,
        }
    }

    fn sanitize(&mut self) {
        self.default_zoom_percent = clamp_zoom_percent(self.default_zoom_percent);
        self.home_page = sanitize_home_page(&self.home_page);
        self.timpim_ai_environment = sanitize_timpim_ai_environment(&self.timpim_ai_environment);
        self.timpim_ai_custom_ws_url =
            sanitize_timpim_ai_custom_ws_url(&self.timpim_ai_custom_ws_url);
    }
}

fn sanitize_timpim_ai_environment(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hlg" => "hlg".to_owned(),
        "prod" => "prod".to_owned(),
        "local" => "local".to_owned(),
        "custom" => "custom".to_owned(),
        _ => default_timpim_ai_environment(),
    }
}

fn sanitize_timpim_ai_custom_ws_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return String::new();
    }
    trimmed.to_owned()
}

fn sanitize_home_page(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|ch| ch.is_ascii_control()) {
        return "about:blank".to_owned();
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        match parsed.scheme() {
            "http" | "https" if parsed.has_host() => return trimmed.to_owned(),
            "file" => return trimmed.to_owned(),
            "about" => {
                let target = parsed.path().trim_matches('/');
                if parsed.query().is_none() &&
                    parsed.fragment().is_none() &&
                    (target.eq_ignore_ascii_case("blank") ||
                        target.eq_ignore_ascii_case("newtab"))
                {
                    return format!("about:{}", target.to_ascii_lowercase());
                }
            },
            _ => {},
        }
    }
    "about:blank".to_owned()
}

/// Percent-encode a search query component according to RFC 3986 unreserved
/// characters (`ALPHA / DIGIT / "-" / "." / "_" / "~"`).
pub fn percent_encode_query(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        ) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

fn clamp_zoom_percent(percent: u16) -> u16 {
    percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT)
}

#[cfg(not(any(target_os = "android", target_env = "ohos")))]
fn default_downloads_dir() -> Option<PathBuf> {
    dirs::download_dir()
}

#[cfg(any(target_os = "android", target_env = "ohos"))]
fn default_downloads_dir() -> Option<PathBuf> {
    None
}

fn try_parse_explicit_scheme(input: &str) -> Option<Url> {
    let (scheme, rest) = input.split_once(':')?;
    if scheme.is_empty() ||
        !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }

    let is_hierarchical = [
        "http", "https", "file", "ftp", "ws", "wss", "servo", "resource",
    ]
    .iter()
    .any(|candidate| scheme.eq_ignore_ascii_case(candidate));
    if is_hierarchical {
        if !rest.starts_with("//") {
            return None;
        }
        return Url::parse(input).ok();
    }

    let is_opaque = [
        "about",
        "data",
        "blob",
        "mailto",
        "view-source",
        "javascript",
    ]
    .iter()
    .any(|candidate| scheme.eq_ignore_ascii_case(candidate));
    if is_opaque {
        return Url::parse(input).ok();
    }

    None
}

fn try_parse_localhost(input: &str) -> Option<Url> {
    let authority = split_authority(input);
    let (host, port) = split_host_and_port(authority)?;
    if !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let scheme = if port == Some(443) { "https" } else { "http" };
    let url = Url::parse(&format!("{scheme}://{input}")).ok()?;
    (url.host_str() == Some("localhost")).then_some(url)
}

fn try_parse_ip_literal(input: &str) -> Option<Url> {
    let authority = split_authority(input);
    let (host, port) = split_host_and_port(authority)?;

    let is_ipv4 = host.parse::<Ipv4Addr>().is_ok();
    let is_bracketed_ipv6 = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .is_some_and(|inner| inner.parse::<Ipv6Addr>().is_ok());

    if !is_ipv4 && !is_bracketed_ipv6 {
        return None;
    }

    let scheme = if port == Some(443) { "https" } else { "http" };
    Url::parse(&format!("{scheme}://{input}")).ok()
}

fn try_parse_bare_domain(input: &str) -> Option<Url> {
    if input.starts_with('/') || input.starts_with('.') {
        return None;
    }

    let authority = split_authority(input);
    let (host, port) = split_host_and_port(authority)?;
    if !looks_like_domain(host) {
        return None;
    }

    let scheme = match port {
        Some(p) if p != 443 => "http",
        _ => "https",
    };

    let url = Url::parse(&format!("{scheme}://{input}")).ok()?;
    url.host().is_some().then_some(url)
}

fn split_authority(input: &str) -> &str {
    input.split(['/', '?', '#']).next().unwrap_or(input)
}

fn split_host_and_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty() {
        return None;
    }

    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = &authority[..=close];
        let rest = &authority[close + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port_str = rest.strip_prefix(':')?;
        let port = parse_valid_port(port_str)?;
        return Some((host, Some(port)));
    }

    match authority.split_once(':') {
        None => Some((authority, None)),
        Some((host, port_str)) => {
            let port = parse_valid_port(port_str)?;
            Some((host, Some(port)))
        },
    }
}

fn parse_valid_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port_str.parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

fn looks_like_domain(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return false;
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }

    let mut label_count = 0usize;
    let mut tld = "";
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || ch == '-' || (!ch.is_ascii() && ch.is_alphanumeric())
        }) {
            return false;
        }
        label_count += 1;
        tld = label;
    }
    if label_count < 2 || tld.len() < 2 {
        return false;
    }

    // Require an alphabetic, punycode (`xn--...`), or Unicode TLD so decimals
    // like `3.14` and version strings like `v1.2.3` route to search instead.
    let is_ascii_alpha_tld = tld.bytes().all(|b| b.is_ascii_alphabetic());
    let is_punycode_tld = tld.len() >= 5 &&
        tld.as_bytes()[..4].eq_ignore_ascii_case(b"xn--") &&
        tld.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let is_unicode_alpha_tld = !tld.is_ascii() && tld.chars().all(|ch| ch.is_alphabetic());

    is_ascii_alpha_tld || is_punycode_tld || is_unicode_alpha_tld
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SETTINGS_FILENAME);
    let pid = std::process::id();

    let (tmp_path, mut file) = loop {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    let write_result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }

    if let Err(error) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "timpim-settings-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test dir");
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
    fn default_values_match_specification() {
        let settings = BrowserSettings::default();
        assert_eq!(settings.search_engine, SearchEngine::DuckDuckGo);
        assert_eq!(settings.startup_behavior, StartupBehavior::RestoreSession);
        assert_eq!(settings.home_page, "about:blank");
        assert!(settings.show_bookmarks_bar);
        assert!(settings.adblock_enabled);
        assert!(settings.accessibility_enabled);
        assert!(settings.hardware_video_decode);
        assert!(!settings.rust_media_player);
        assert!(settings.auto_check_updates);
        assert_eq!(settings.downloads_dir, default_downloads_dir());
        assert_eq!(settings.default_zoom_percent, 100);
        assert_eq!(settings.timpim_ai_environment, "hlg");
        assert_eq!(settings.timpim_ai_custom_ws_url, "");
        assert!(!settings.timpim_ai_allow_remote_tools);
        assert!(settings.mcp_server_enabled);
    }

    #[test]
    fn search_engine_labels_and_percent_encoding() {
        assert_eq!(SearchEngine::Google.label(), "Google");
        assert_eq!(SearchEngine::DuckDuckGo.label(), "DuckDuckGo");
        assert_eq!(SearchEngine::Kagi.label(), "Kagi");
        assert_eq!(SearchEngine::Brave.label(), "Brave");
        assert_eq!(SearchEngine::Perplexity.label(), "Perplexity");
        assert_eq!(
            SearchEngine::Custom("https://searx.example/search?q=%s".to_owned()).label(),
            "Custom"
        );

        assert_eq!(
            SearchEngine::Google.search_url("São Paulo & salas+hora=100%"),
            "https://www.google.com/search?q=S%C3%A3o%20Paulo%20%26%20salas%2Bhora%3D100%25"
        );
        assert_eq!(
            SearchEngine::DuckDuckGo.search_url("rust servo"),
            "https://duckduckgo.com/?q=rust%20servo"
        );
        assert_eq!(
            SearchEngine::Kagi.search_url("timpim browser"),
            "https://kagi.com/search?q=timpim%20browser"
        );
        assert_eq!(
            SearchEngine::Brave.search_url("hello world"),
            "https://search.brave.com/search?q=hello%20world"
        );
        assert_eq!(
            SearchEngine::Perplexity.search_url("what is servo"),
            "https://www.perplexity.ai/search?q=what%20is%20servo"
        );
        assert_eq!(
            SearchEngine::Custom("https://my.engine/find?term=%s&lang=pt".to_owned())
                .search_url("consultório médico"),
            "https://my.engine/find?term=consult%C3%B3rio%20m%C3%A9dico&lang=pt"
        );
    }

    #[test]
    fn omnibox_resolution_distinguishes_urls_localhost_about_domains_and_queries() {
        let engine = SearchEngine::Google;

        // Empty -> about:blank
        assert_eq!(engine.resolve_omnibox_input("   ").as_str(), "about:blank");

        // Explicit schemes
        assert_eq!(
            engine
                .resolve_omnibox_input("https://alugue.io/busca?cidade=sp")
                .as_str(),
            "https://alugue.io/busca?cidade=sp"
        );
        assert_eq!(
            engine.resolve_omnibox_input("http://example.com").as_str(),
            "http://example.com/"
        );
        assert_eq!(
            engine.resolve_omnibox_input("about:passwords").as_str(),
            "about:passwords"
        );
        assert_eq!(
            engine.resolve_omnibox_input("about:blank").as_str(),
            "about:blank"
        );
        assert_eq!(
            engine
                .resolve_omnibox_input("file:///tmp/index.html")
                .as_str(),
            "file:///tmp/index.html"
        );

        // Localhost and IP literals
        assert_eq!(
            engine.resolve_omnibox_input("localhost").as_str(),
            "http://localhost/"
        );
        assert_eq!(
            engine.resolve_omnibox_input("localhost:3000").as_str(),
            "http://localhost:3000/"
        );
        assert_eq!(
            engine
                .resolve_omnibox_input("localhost:8080/api/health")
                .as_str(),
            "http://localhost:8080/api/health"
        );
        assert_eq!(
            engine.resolve_omnibox_input("127.0.0.1:5173").as_str(),
            "http://127.0.0.1:5173/"
        );
        assert_eq!(
            engine.resolve_omnibox_input("[::1]:8000/test").as_str(),
            "http://[::1]:8000/test"
        );

        // Bare domains
        assert_eq!(
            engine.resolve_omnibox_input("alugue.io").as_str(),
            "https://alugue.io/"
        );
        assert_eq!(
            engine.resolve_omnibox_input("alugue.io/salas/sp").as_str(),
            "https://alugue.io/salas/sp"
        );
        assert_eq!(
            engine
                .resolve_omnibox_input("dev.example.com:8080")
                .as_str(),
            "http://dev.example.com:8080/"
        );

        // Search queries (not URLs)
        assert_eq!(
            engine.resolve_omnibox_input("rust programming").as_str(),
            "https://www.google.com/search?q=rust%20programming"
        );
        assert_eq!(
            engine.resolve_omnibox_input("3.14").as_str(),
            "https://www.google.com/search?q=3.14"
        );
        assert_eq!(
            engine.resolve_omnibox_input("v1.2.3").as_str(),
            "https://www.google.com/search?q=v1.2.3"
        );
        assert_eq!(
            engine.resolve_omnibox_input("hello").as_str(),
            "https://www.google.com/search?q=hello"
        );
        assert_eq!(
            engine.resolve_omnibox_input("foo:bar").as_str(),
            "https://www.google.com/search?q=foo%3Abar"
        );

        // Unsafe Custom search template falls back safely to DuckDuckGo.
        let unsafe_custom = SearchEngine::Custom("javascript:alert(%s)".to_owned());
        assert_eq!(
            unsafe_custom.resolve_omnibox_input("hello world").as_str(),
            "https://duckduckgo.com/?q=hello%20world"
        );
    }

    #[test]
    fn atomic_save_load_clamps_zoom_and_preserves_fields() {
        let dir = TestDir::new("save-load");
        let custom_downloads = dir.path().join("my-downloads");
        let settings = BrowserSettings {
            search_engine: SearchEngine::Kagi,
            startup_behavior: StartupBehavior::HomePage,
            home_page: "https://alugue.io/".to_owned(),
            show_bookmarks_bar: false,
            adblock_enabled: true,
            accessibility_enabled: false,
            hardware_video_decode: false,
            rust_media_player: true,
            auto_check_updates: false,
            downloads_dir: Some(custom_downloads.clone()),
            default_zoom_percent: 999,
            timpim_ai_environment: "prod".to_owned(),
            timpim_ai_custom_ws_url: "wss://custom.timpim.ai/ws/chat".to_owned(),
            timpim_ai_allow_remote_tools: true,
            mcp_server_enabled: false,
        };

        settings.save(Some(dir.path())).expect("save settings.json");

        // No stray temporary files remain.
        let entries: Vec<String> = fs::read_dir(dir.path())
            .expect("read test dir")
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![SETTINGS_FILENAME.to_owned()]);

        let reloaded = BrowserSettings::load(Some(dir.path()));
        assert_eq!(reloaded.search_engine, SearchEngine::Kagi);
        assert_eq!(reloaded.startup_behavior, StartupBehavior::HomePage);
        assert_eq!(reloaded.home_page, "https://alugue.io/");
        assert!(!reloaded.show_bookmarks_bar);
        assert!(reloaded.adblock_enabled);
        assert!(!reloaded.accessibility_enabled);
        assert!(!reloaded.hardware_video_decode);
        assert!(reloaded.rust_media_player);
        assert!(!reloaded.auto_check_updates);
        assert_eq!(reloaded.effective_downloads_dir(), Some(custom_downloads));
        assert_eq!(reloaded.default_zoom_percent, MAX_ZOOM_PERCENT);
        assert_eq!(reloaded.timpim_ai_environment, "prod");
        assert_eq!(
            reloaded.timpim_ai_custom_ws_url,
            "wss://custom.timpim.ai/ws/chat"
        );
        assert!(reloaded.timpim_ai_allow_remote_tools);
        assert!(!reloaded.mcp_server_enabled);

        // Verify lower clamp from tampered JSON on disk too.
        fs::write(
            dir.path().join(SETTINGS_FILENAME),
            r#"{"default_zoom_percent": 5, "home_page": ""}"#,
        )
        .expect("write partial json");
        let clamped = BrowserSettings::load(Some(dir.path()));
        assert_eq!(clamped.default_zoom_percent, MIN_ZOOM_PERCENT);
        assert_eq!(clamped.home_page, "about:blank");
        // Omitted fields keep their defaults.
        assert!(clamped.show_bookmarks_bar);
        assert!(clamped.adblock_enabled);
        assert_eq!(clamped.timpim_ai_environment, "hlg");
        assert_eq!(clamped.timpim_ai_custom_ws_url, "");
        assert!(!clamped.timpim_ai_allow_remote_tools);
    }

    #[test]
    fn timpim_ai_settings_backward_compat_and_sanitization() {
        let dir = TestDir::new("timpim-ai-settings");
        // Legacy settings.json without Timpim AI keys must deserialize cleanly with defaults.
        fs::write(
            dir.path().join(SETTINGS_FILENAME),
            r#"{"home_page":"https://alugue.io/","show_bookmarks_bar":false}"#,
        )
        .expect("write legacy settings");
        let loaded = BrowserSettings::load(Some(dir.path()));
        assert_eq!(loaded.timpim_ai_environment, "hlg");
        assert_eq!(loaded.timpim_ai_custom_ws_url, "");
        assert!(!loaded.timpim_ai_allow_remote_tools);
        assert!(loaded.mcp_server_enabled);

        // Unknown environment names sanitize to "hlg", control chars in URL are stripped.
        fs::write(
            dir.path().join(SETTINGS_FILENAME),
            r#"{"timpim_ai_environment":"staging","timpim_ai_custom_ws_url":"wss://bad\nurl","timpim_ai_allow_remote_tools":false}"#,
        )
        .expect("write invalid ai settings");
        let sanitized = BrowserSettings::load(Some(dir.path()));
        assert_eq!(sanitized.timpim_ai_environment, "hlg");
        assert_eq!(sanitized.timpim_ai_custom_ws_url, "");
        assert!(!sanitized.timpim_ai_allow_remote_tools);
    }

    #[test]
    fn corrupt_settings_and_downloads_fallback() {
        let dir = TestDir::new("corrupt");
        fs::write(dir.path().join(SETTINGS_FILENAME), "not-json").expect("write corrupt");

        let loaded = BrowserSettings::load(Some(dir.path()));
        assert_eq!(loaded, BrowserSettings::default());

        let mut no_custom_downloads = BrowserSettings {
            downloads_dir: None,
            ..BrowserSettings::default()
        };
        assert_eq!(
            no_custom_downloads.effective_downloads_dir(),
            default_downloads_dir()
        );

        no_custom_downloads.set_default_zoom_percent(10);
        assert_eq!(no_custom_downloads.default_zoom_percent, MIN_ZOOM_PERCENT);
        no_custom_downloads.set_default_zoom_percent(400);
        assert_eq!(no_custom_downloads.default_zoom_percent, MAX_ZOOM_PERCENT);

        let mut prefs = servo::Preferences::default();
        no_custom_downloads.adblock_enabled = false;
        no_custom_downloads.accessibility_enabled = true;
        no_custom_downloads.hardware_video_decode = false;
        no_custom_downloads.rust_media_player = true;
        no_custom_downloads.apply_to_servo_preferences(&mut prefs);
        assert!(!prefs.network_adblock_enabled);
        assert!(prefs.accessibility_enabled);
        assert!(!prefs.media_hardware_video_decoding_enabled);
        assert!(prefs.media_rust_player_enabled);

        no_custom_downloads.adblock_enabled = true;
        no_custom_downloads.apply_to_servo_preferences(&mut prefs);
        assert!(prefs.network_adblock_enabled);
    }

    #[test]
    fn custom_search_url_and_home_page_validate_schemes() {
        // Direct callers of `search_url` must never receive unsafe schemes or invalid URLs.
        for bad_template in [
            "javascript:alert(%s)",
            "file:///etc/passwd?q=%s",
            "data:text/html,%s",
            "https://",
            "not-a-url",
        ] {
            assert_eq!(
                SearchEngine::Custom(bad_template.to_owned()).search_url("rust"),
                "https://duckduckgo.com/?q=rust",
                "expected {bad_template:?} to fall back to DuckDuckGo"
            );
        }
        assert_eq!(
            SearchEngine::Custom("http://localhost:8080/search?q=%s".to_owned()).search_url("rust"),
            "http://localhost:8080/search?q=rust"
        );

        let dir = TestDir::new("home-page-sanitize");
        for (raw, expected) in [
            ("https://alugue.io/", "https://alugue.io/"),
            (
                "  http://localhost:3000/home  ",
                "http://localhost:3000/home",
            ),
            ("file:///tmp/start.html", "file:///tmp/start.html"),
            ("about:blank", "about:blank"),
            ("  ABOUT:NEWTAB  ", "about:newtab"),
            ("about:crash", "about:blank"),
            ("about:passwords", "about:blank"),
            ("javascript:alert(1)", "about:blank"),
            ("data:text/html,<script>alert(1)</script>", "about:blank"),
            ("https://", "about:blank"),
            ("not a url", "about:blank"),
        ] {
            let json = serde_json::json!({ "home_page": raw }).to_string();
            fs::write(dir.path().join(SETTINGS_FILENAME), json).expect("write home_page json");
            let loaded = BrowserSettings::load(Some(dir.path()));
            assert_eq!(
                loaded.home_page, expected,
                "unexpected home_page for {raw:?}"
            );
        }
    }
}
