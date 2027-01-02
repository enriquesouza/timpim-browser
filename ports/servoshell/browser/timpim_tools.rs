/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native `browser__*` tool catalog, strict privacy/safety guards, pure-Rust
//! bookmarks/history executors, and safe DOM JavaScript builders for the
//! Timpim AI ↔ Timpim Browser WebSocket protocol (`timpim-browser-ws/v1`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::{Host, Url};

use crate::browser::bookmarks::BookmarkStore;
use crate::browser::history::HistoryStore;

/// Required prefix for every browser tool exposed over `timpim-browser-ws/v1`.
pub const TOOL_NAME_PREFIX: &str = "browser__";

/// Minimum tool name length enforced by `timpim-browser-ws/v1` (§4.1).
pub const MIN_TOOL_NAME_LEN: usize = 10;
/// Maximum tool name length enforced by `timpim-browser-ws/v1` (§4.1).
pub const MAX_TOOL_NAME_LEN: usize = 96;
/// Maximum serialized JSON byte size of a single tool parameter schema (§4.1).
pub const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
/// Maximum serialized byte size of a `tool_call_result.content` payload (§4.6).
pub const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

/// Default character budget for `browser__read_page`.
pub const DEFAULT_READ_PAGE_MAX_CHARS: usize = 8_000;
/// Minimum `max_chars` accepted by `browser__read_page`.
pub const MIN_READ_PAGE_MAX_CHARS: usize = 256;
/// Maximum `max_chars` accepted by `browser__read_page`.
pub const MAX_READ_PAGE_MAX_CHARS: usize = 32_000;

/// Default match cap for `browser__find_in_page`.
pub const DEFAULT_FIND_MAX_MATCHES: usize = 20;
/// Minimum `max_matches` accepted by `browser__find_in_page`.
pub const MIN_FIND_MAX_MATCHES: usize = 1;
/// Maximum `max_matches` accepted by `browser__find_in_page`.
pub const MAX_FIND_MAX_MATCHES: usize = 100;

/// Default viewport capture width for `browser__screenshot`.
pub const DEFAULT_SCREENSHOT_MAX_WIDTH: u32 = 800;
/// Minimum `max_width` accepted by `browser__screenshot`.
pub const MIN_SCREENSHOT_MAX_WIDTH: u32 = 128;
/// Maximum `max_width` accepted by `browser__screenshot`.
pub const MAX_SCREENSHOT_MAX_WIDTH: u32 = 1_280;

/// Default result cap for `browser__search_bookmarks` and `browser__search_history`.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
/// Minimum `limit` accepted by bookmark/history search tools.
pub const MIN_SEARCH_LIMIT: usize = 1;
/// Maximum `limit` accepted by bookmark/history search tools.
pub const MAX_SEARCH_LIMIT: usize = 50;

/// Maximum character count accepted for CSS selectors.
pub const MAX_SELECTOR_CHARS: usize = 512;
/// Maximum character count accepted for search queries.
pub const MAX_QUERY_CHARS: usize = 512;
/// Maximum character count accepted for accessible click text matchers.
pub const MAX_CLICK_TEXT_CHARS: usize = 512;
/// Maximum character count accepted for tab identifiers.
pub const MAX_TAB_ID_CHARS: usize = 128;
/// Maximum byte length accepted for navigation URLs.
pub const MAX_URL_BYTES: usize = 8_192;
/// Maximum character count accepted for `browser__type` text input.
pub const MAX_TYPE_TEXT_CHARS: usize = 16_384;
/// Maximum scroll delta magnitude in CSS pixels per `browser__scroll` call.
pub const MAX_SCROLL_DELTA_PX: f64 = 100_000.0;
/// Default vertical scroll step in CSS pixels when `browser__scroll` omits deltas and position.
pub const DEFAULT_SCROLL_DELTA_Y_PX: f64 = 480.0;

// Standard 14 `browser__*` tool names (§5).
pub const TOOL_LIST_TABS: &str = "browser__list_tabs";
pub const TOOL_GET_ACTIVE_TAB: &str = "browser__get_active_tab";
pub const TOOL_READ_PAGE: &str = "browser__read_page";
pub const TOOL_FIND_IN_PAGE: &str = "browser__find_in_page";
pub const TOOL_SCREENSHOT: &str = "browser__screenshot";
pub const TOOL_SEARCH_BOOKMARKS: &str = "browser__search_bookmarks";
pub const TOOL_SEARCH_HISTORY: &str = "browser__search_history";
pub const TOOL_OPEN_TAB: &str = "browser__open_tab";
pub const TOOL_SWITCH_TAB: &str = "browser__switch_tab";
pub const TOOL_CLOSE_TAB: &str = "browser__close_tab";
pub const TOOL_NAVIGATE: &str = "browser__navigate";
pub const TOOL_CLICK: &str = "browser__click";
pub const TOOL_TYPE: &str = "browser__type";
pub const TOOL_SCROLL: &str = "browser__scroll";

/// Complete ordered list of the 14 standard v1 `browser__*` tool names (§5).
pub const ALL_TOOL_NAMES: &[&str] = &[
    TOOL_LIST_TABS,
    TOOL_GET_ACTIVE_TAB,
    TOOL_READ_PAGE,
    TOOL_FIND_IN_PAGE,
    TOOL_SCREENSHOT,
    TOOL_SEARCH_BOOKMARKS,
    TOOL_SEARCH_HISTORY,
    TOOL_OPEN_TAB,
    TOOL_SWITCH_TAB,
    TOOL_CLOSE_TAB,
    TOOL_NAVIGATE,
    TOOL_CLICK,
    TOOL_TYPE,
    TOOL_SCROLL,
];

/// Capability tokens advertised in `browser_hello.capabilities` (§4.1).
pub const CAPABILITIES: &[&str] = &[
    "tabs",
    "read_page",
    "navigate",
    "click",
    "type",
    "scroll",
    "find_in_page",
    "screenshot",
    "bookmarks",
    "history",
];

/// Absolute scroll jump target for `browser__scroll`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollPosition {
    Top,
    Bottom,
}

impl ScrollPosition {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }
}

/// Validated, strongly-typed representation of one of the 14 `browser__*` tool calls.
#[derive(Clone, Debug, PartialEq)]
pub enum ParsedBrowserTool {
    ListTabs,
    GetActiveTab,
    ReadPage {
        tab_id: Option<String>,
        max_chars: usize,
        include_links: bool,
    },
    FindInPage {
        query: String,
        tab_id: Option<String>,
        max_matches: usize,
    },
    Screenshot {
        tab_id: Option<String>,
        max_width: u32,
    },
    SearchBookmarks {
        query: String,
        limit: usize,
    },
    SearchHistory {
        query: String,
        limit: usize,
    },
    OpenTab {
        url: Url,
    },
    SwitchTab {
        tab_id: String,
    },
    CloseTab {
        tab_id: String,
    },
    Navigate {
        url: Url,
        tab_id: Option<String>,
    },
    Click {
        selector: Option<String>,
        text: Option<String>,
        tab_id: Option<String>,
    },
    Type {
        selector: Option<String>,
        text: String,
        clear: bool,
        submit: bool,
        tab_id: Option<String>,
    },
    Scroll {
        delta_x: f64,
        delta_y: f64,
        position: Option<ScrollPosition>,
        tab_id: Option<String>,
    },
}

impl ParsedBrowserTool {
    /// Canonical `browser__*` wire tool name.
    #[inline]
    pub const fn tool_name(&self) -> &'static str {
        match self {
            Self::ListTabs => TOOL_LIST_TABS,
            Self::GetActiveTab => TOOL_GET_ACTIVE_TAB,
            Self::ReadPage { .. } => TOOL_READ_PAGE,
            Self::FindInPage { .. } => TOOL_FIND_IN_PAGE,
            Self::Screenshot { .. } => TOOL_SCREENSHOT,
            Self::SearchBookmarks { .. } => TOOL_SEARCH_BOOKMARKS,
            Self::SearchHistory { .. } => TOOL_SEARCH_HISTORY,
            Self::OpenTab { .. } => TOOL_OPEN_TAB,
            Self::SwitchTab { .. } => TOOL_SWITCH_TAB,
            Self::CloseTab { .. } => TOOL_CLOSE_TAB,
            Self::Navigate { .. } => TOOL_NAVIGATE,
            Self::Click { .. } => TOOL_CLICK,
            Self::Type { .. } => TOOL_TYPE,
            Self::Scroll { .. } => TOOL_SCROLL,
        }
    }

    /// Optional explicit target `tab_id` supplied by the caller.
    #[inline]
    pub fn target_tab_id(&self) -> Option<&str> {
        match self {
            Self::ReadPage { tab_id, .. }
            | Self::FindInPage { tab_id, .. }
            | Self::Screenshot { tab_id, .. }
            | Self::Navigate { tab_id, .. }
            | Self::Click { tab_id, .. }
            | Self::Type { tab_id, .. }
            | Self::Scroll { tab_id, .. } => tab_id.as_deref(),
            Self::SwitchTab { tab_id } | Self::CloseTab { tab_id } => Some(tab_id.as_str()),
            Self::ListTabs
            | Self::GetActiveTab
            | Self::SearchBookmarks { .. }
            | Self::SearchHistory { .. }
            | Self::OpenTab { .. } => None,
        }
    }

    /// Sanitized destination origin (`scheme://host[:port]`) for navigation tools.
    #[inline]
    pub fn target_origin(&self) -> Option<String> {
        match self {
            Self::OpenTab { url } | Self::Navigate { url, .. } => sanitize_origin(url),
            _ => None,
        }
    }
}

/// Sanitized metadata for a public, non-private browser tab (§4.1, §5, §6.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedTabInfo {
    pub tab_id: String,
    pub title: String,
    pub origin: String,
    pub active: bool,
}

#[derive(Serialize)]
struct BookmarkSearchResultItem {
    title: String,
    url: String,
    folder: String,
}

#[derive(Serialize)]
struct HistorySearchResultItem {
    title: String,
    url: String,
    visit_count: u64,
}

/// Return whether `name` conforms to the `timpim-browser-ws/v1` `browser__*` naming grammar.
#[inline]
pub fn is_valid_tool_name(name: &str) -> bool {
    let len = name.len();
    (MIN_TOOL_NAME_LEN..=MAX_TOOL_NAME_LEN).contains(&len)
        && name.starts_with(TOOL_NAME_PREFIX)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Build the standard 14-tool `browser__*` JSON catalog sent in `browser_hello.tools`
/// and `MessageDTO.clientTools` (§4.1, §4.5, §5).
pub fn tool_catalog_json() -> Vec<Value> {
    vec![
        // 1. browser__list_tabs
        json!({
            "name": TOOL_LIST_TABS,
            "description": "List all open non-private http(s) tabs (tab_id, title, origin, active).",
            "parameters": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        // 2. browser__get_active_tab
        json!({
            "name": TOOL_GET_ACTIVE_TAB,
            "description": "Return the active non-private http(s) tab id, title, and origin.",
            "parameters": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        // 3. browser__read_page
        json!({
            "name": TOOL_READ_PAGE,
            "description": "Extract visible readable text, user selection, and optional http(s) links from a non-private tab (excluding password and secret inputs).",
            "parameters": {
                "type": "object",
                "properties": {
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": MIN_READ_PAGE_MAX_CHARS,
                        "maximum": MAX_READ_PAGE_MAX_CHARS,
                        "description": "Maximum readable text characters to return (256..=32000, default 8000)."
                    },
                    "include_links": {
                        "type": "boolean",
                        "description": "Whether to include visible http(s) links (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 4. browser__find_in_page
        json!({
            "name": TOOL_FIND_IN_PAGE,
            "description": "Search case-insensitive visible text matches inside a non-private tab.",
            "parameters": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_QUERY_CHARS,
                        "description": "Non-empty text query to find on the page."
                    },
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    },
                    "max_matches": {
                        "type": "integer",
                        "minimum": MIN_FIND_MAX_MATCHES,
                        "maximum": MAX_FIND_MAX_MATCHES,
                        "description": "Maximum match snippets to return (1..=100, default 20)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 5. browser__screenshot
        json!({
            "name": TOOL_SCREENSHOT,
            "description": "Capture a bounded viewport screenshot or summary of a non-private http(s) tab.",
            "parameters": {
                "type": "object",
                "properties": {
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    },
                    "max_width": {
                        "type": "integer",
                        "minimum": MIN_SCREENSHOT_MAX_WIDTH,
                        "maximum": MAX_SCREENSHOT_MAX_WIDTH,
                        "description": "Maximum output image width in pixels (128..=1280, default 800)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 6. browser__search_bookmarks
        json!({
            "name": TOOL_SEARCH_BOOKMARKS,
            "description": "Search saved http(s) bookmarks by title, URL, or folder.",
            "parameters": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_QUERY_CHARS,
                        "description": "Non-empty search query for bookmarks."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": MIN_SEARCH_LIMIT,
                        "maximum": MAX_SEARCH_LIMIT,
                        "description": "Maximum bookmarks to return (1..=50, default 10)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 7. browser__search_history
        json!({
            "name": TOOL_SEARCH_HISTORY,
            "description": "Search non-private http(s) browsing history by title or URL (query strings and credentials stripped).",
            "parameters": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_QUERY_CHARS,
                        "description": "Non-empty search query for browsing history."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": MIN_SEARCH_LIMIT,
                        "maximum": MAX_SEARCH_LIMIT,
                        "description": "Maximum history items to return (1..=50, default 10)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 8. browser__open_tab
        json!({
            "name": TOOL_OPEN_TAB,
            "description": "Open a new non-private browser tab at an http:// or https:// URL.",
            "parameters": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_URL_BYTES,
                        "description": "Public http:// or https:// URL without embedded credentials."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 9. browser__switch_tab
        json!({
            "name": TOOL_SWITCH_TAB,
            "description": "Focus an open non-private browser tab by tab_id.",
            "parameters": {
                "type": "object",
                "required": ["tab_id"],
                "properties": {
                    "tab_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Target non-private tab identifier."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 10. browser__close_tab
        json!({
            "name": TOOL_CLOSE_TAB,
            "description": "Close an open non-private browser tab by tab_id.",
            "parameters": {
                "type": "object",
                "required": ["tab_id"],
                "properties": {
                    "tab_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Target non-private tab identifier to close."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 11. browser__navigate
        json!({
            "name": TOOL_NAVIGATE,
            "description": "Navigate a non-private tab to an http:// or https:// URL.",
            "parameters": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_URL_BYTES,
                        "description": "Public http:// or https:// URL without embedded credentials."
                    },
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 12. browser__click
        json!({
            "name": TOOL_CLICK,
            "description": "Click a visible interactive non-password element matched by CSS selector or accessible label/text.",
            "parameters": {
                "type": "object",
                "properties": {
                    "selector": {
                        "type": "string",
                        "maxLength": MAX_SELECTOR_CHARS,
                        "description": "CSS selector for the target interactive element."
                    },
                    "text": {
                        "type": "string",
                        "maxLength": MAX_CLICK_TEXT_CHARS,
                        "description": "Accessible name or visible text of the interactive element."
                    },
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 13. browser__type
        json!({
            "name": TOOL_TYPE,
            "description": "Type text into a visible editable non-password, non-credit-card element.",
            "parameters": {
                "type": "object",
                "required": ["text"],
                "properties": {
                    "selector": {
                        "type": "string",
                        "maxLength": MAX_SELECTOR_CHARS,
                        "description": "Optional CSS selector for the editable field; defaults to the focused editable element."
                    },
                    "text": {
                        "type": "string",
                        "maxLength": MAX_TYPE_TEXT_CHARS,
                        "description": "Text to insert into the editable element."
                    },
                    "clear": {
                        "type": "boolean",
                        "description": "Clear existing value before typing (default false)."
                    },
                    "submit": {
                        "type": "boolean",
                        "description": "Submit enclosing form / dispatch Enter after typing (default false)."
                    },
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 14. browser__scroll
        json!({
            "name": TOOL_SCROLL,
            "description": "Scroll the viewport of a non-private tab by CSS pixel deltas or to top/bottom.",
            "parameters": {
                "type": "object",
                "properties": {
                    "delta_y": {
                        "type": "number",
                        "description": "Vertical scroll delta in CSS pixels (positive scrolls down)."
                    },
                    "delta_x": {
                        "type": "number",
                        "description": "Horizontal scroll delta in CSS pixels (positive scrolls right)."
                    },
                    "position": {
                        "type": "string",
                        "enum": ["top", "bottom"],
                        "description": "Optional jump target ('top' or 'bottom')."
                    },
                    "tab_id": {
                        "type": "string",
                        "maxLength": MAX_TAB_ID_CHARS,
                        "description": "Optional non-private tab id; defaults to the active tab."
                    }
                },
                "additionalProperties": false
            }
        }),
    ]
}

/// Return `true` when `host` is the `"internal"` pseudo-TLD or any `*.internal`
/// subdomain (ignoring trailing dots and ASCII case).
pub(crate) fn is_internal_domain(host: &str) -> bool {
    let clean = host.trim().trim_end_matches('.');
    if clean.is_empty() {
        return false;
    }
    let lower = clean.to_ascii_lowercase();
    lower == "internal" || lower.ends_with(".internal")
}

#[inline]
fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_link_local() || ip.is_unspecified()
}

#[inline]
fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    // Link-local: fe80::/10 (manual bit test since `is_unicast_link_local` is unstable).
    (ip.segments()[0] & 0xffc0) == 0xfe80
        || ip.is_unspecified()
        || ip.to_ipv4_mapped().is_some_and(is_blocked_ipv4)
}

pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

/// Return `true` iff `url` uses `http://` or `https://`, has a non-empty host,
/// carries **no** userinfo (`username` or `password`), and is NOT `internal` /
/// `*.internal`, link-local/metadata (`169.254.0.0/16`, `fe80::/10`), or
/// unspecified (`0.0.0.0`, `::`) (§6.2).
///
/// Strictly rejects `about:*`, `file:*`, `javascript:*`, `data:*`, `chrome:*`,
/// `timpim:*`, `blob:*`, `view-source:*`, `*.internal`, metadata IPs, and
/// credentialed `http(s)` URLs while keeping `http://127.0.0.1` / `localhost`
/// working for local dev testing.
#[inline]
pub fn is_tool_allowed_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host() {
        Some(Host::Domain(domain)) => {
            let clean = domain.trim_end_matches('.');
            !clean.is_empty()
                && !is_internal_domain(clean)
                && !clean.parse::<IpAddr>().is_ok_and(is_blocked_ip)
        },
        Some(Host::Ipv4(ip)) => !is_blocked_ipv4(ip),
        Some(Host::Ipv6(ip)) => !is_blocked_ipv6(ip),
        None => false,
    }
}

/// Extract `Some("scheme://host[:port]")` for allowed `http(s)` URLs, stripping
/// path, query, and fragment (§4.1, §6.1, §6.2).
///
/// Returns `None` for any URL rejected by [`is_tool_allowed_url`].
pub fn sanitize_origin(url: &Url) -> Option<String> {
    if !is_tool_allowed_url(url) {
        return None;
    }
    let scheme = url.scheme();
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// Fail-closed access guard for executing any `browser__*` tool against a tab (§6.2).
///
/// Rejects private/incognito tabs (`is_private == true`), tabs without a current URL,
/// and tabs on non-`http(s)` or credentialed URLs. On success, returns the tab's
/// sanitized origin (`scheme://host[:port]`).
pub fn validate_tab_access(is_private: bool, url: Option<&Url>) -> Result<String, String> {
    if is_private {
        return Err(
            "private_tab_blocked: browser__* tools cannot access private/incognito tabs".to_owned(),
        );
    }
    let Some(current_url) = url else {
        return Err("tab_url_unavailable: target tab has no active http(s) URL".to_owned());
    };
    sanitize_origin(current_url).ok_or_else(|| {
        format!(
            "disallowed_tab_scheme: browser__* tools cannot access '{}' pages",
            current_url.scheme()
        )
    })
}

/// Build a [`SanitizedTabInfo`] only when the tab passes [`validate_tab_access`].
pub fn build_sanitized_tab_info(
    tab_id: &str,
    title: &str,
    is_private: bool,
    url: Option<&Url>,
    active: bool,
) -> Option<SanitizedTabInfo> {
    let origin = validate_tab_access(is_private, url).ok()?;
    let trimmed_id = tab_id.trim();
    if trimmed_id.is_empty() {
        return None;
    }
    let clean_title = truncate_str_chars(title.trim(), 256).to_owned();
    Some(SanitizedTabInfo {
        tab_id: trimmed_id.to_owned(),
        title: clean_title,
        origin,
        active,
    })
}

/// Serialize a slice of sanitized public tabs for `browser__list_tabs`, capped to `<= 64 KiB`.
pub fn serialize_list_tabs(tabs: &[SanitizedTabInfo]) -> String {
    let payload = json!({
        "tabs": tabs,
        "count": tabs.len(),
    });
    truncate_tool_result(payload.to_string())
}

/// Serialize the active sanitized public tab (or `{ "active_tab": null }`) for `browser__get_active_tab`.
pub fn serialize_active_tab(active_tab: Option<&SanitizedTabInfo>) -> String {
    let payload = match active_tab {
        Some(tab) => json!({
            "active_tab": tab,
        }),
        None => json!({
            "active_tab": Value::Null,
        }),
    };
    truncate_tool_result(payload.to_string())
}

/// Format a structured JSON tool error response capped to `<= 64 KiB`.
pub fn format_tool_error(code: &str, message: &str) -> String {
    truncate_tool_result(
        json!({
            "error": code,
            "message": message,
        })
        .to_string(),
    )
}

/// Parse and strictly validate a `tool_call_request` (`name` + `arguments_json`)
/// into a [`ParsedBrowserTool`] (§4.6, §5, §6).
pub fn parse_tool_call(name: &str, arguments_json: &str) -> Result<ParsedBrowserTool, String> {
    if !is_valid_tool_name(name) {
        return Err(format!("invalid_tool_name: disallowed tool name {name:?}"));
    }
    if arguments_json.len() > MAX_TOOL_RESULT_BYTES {
        return Err("arguments_too_large: tool arguments exceed 64 KiB".to_owned());
    }

    let trimmed_args = arguments_json.trim();
    let args_map: Map<String, Value> = if trimmed_args.is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(trimmed_args) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err("invalid_arguments: tool arguments JSON must be an object".to_owned());
            },
            Err(err) => {
                return Err(format!("invalid_arguments_json: {err}"));
            },
        }
    };

    match name {
        TOOL_LIST_TABS => Ok(ParsedBrowserTool::ListTabs),
        TOOL_GET_ACTIVE_TAB => Ok(ParsedBrowserTool::GetActiveTab),
        TOOL_READ_PAGE => {
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            let max_chars = parse_bounded_usize(
                &args_map,
                "max_chars",
                DEFAULT_READ_PAGE_MAX_CHARS,
                MIN_READ_PAGE_MAX_CHARS,
                MAX_READ_PAGE_MAX_CHARS,
            )?;
            let include_links = parse_optional_bool(&args_map, "include_links", true)?;
            Ok(ParsedBrowserTool::ReadPage {
                tab_id,
                max_chars,
                include_links,
            })
        },
        TOOL_FIND_IN_PAGE => {
            let query = parse_required_non_empty_str(&args_map, "query", MAX_QUERY_CHARS)?;
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            let max_matches = parse_bounded_usize(
                &args_map,
                "max_matches",
                DEFAULT_FIND_MAX_MATCHES,
                MIN_FIND_MAX_MATCHES,
                MAX_FIND_MAX_MATCHES,
            )?;
            Ok(ParsedBrowserTool::FindInPage {
                query,
                tab_id,
                max_matches,
            })
        },
        TOOL_SCREENSHOT => {
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            let max_width_usize = parse_bounded_usize(
                &args_map,
                "max_width",
                DEFAULT_SCREENSHOT_MAX_WIDTH as usize,
                MIN_SCREENSHOT_MAX_WIDTH as usize,
                MAX_SCREENSHOT_MAX_WIDTH as usize,
            )?;
            let max_width = u32::try_from(max_width_usize).unwrap_or(DEFAULT_SCREENSHOT_MAX_WIDTH);
            Ok(ParsedBrowserTool::Screenshot { tab_id, max_width })
        },
        TOOL_SEARCH_BOOKMARKS => {
            let query = parse_required_non_empty_str(&args_map, "query", MAX_QUERY_CHARS)?;
            let limit = parse_bounded_usize(
                &args_map,
                "limit",
                DEFAULT_SEARCH_LIMIT,
                MIN_SEARCH_LIMIT,
                MAX_SEARCH_LIMIT,
            )?;
            Ok(ParsedBrowserTool::SearchBookmarks { query, limit })
        },
        TOOL_SEARCH_HISTORY => {
            let query = parse_required_non_empty_str(&args_map, "query", MAX_QUERY_CHARS)?;
            let limit = parse_bounded_usize(
                &args_map,
                "limit",
                DEFAULT_SEARCH_LIMIT,
                MIN_SEARCH_LIMIT,
                MAX_SEARCH_LIMIT,
            )?;
            Ok(ParsedBrowserTool::SearchHistory { query, limit })
        },
        TOOL_OPEN_TAB => {
            let url = parse_required_allowed_url(&args_map, "url")?;
            Ok(ParsedBrowserTool::OpenTab { url })
        },
        TOOL_SWITCH_TAB => {
            let tab_id = parse_required_tab_id(&args_map, "tab_id")?;
            Ok(ParsedBrowserTool::SwitchTab { tab_id })
        },
        TOOL_CLOSE_TAB => {
            let tab_id = parse_required_tab_id(&args_map, "tab_id")?;
            Ok(ParsedBrowserTool::CloseTab { tab_id })
        },
        TOOL_NAVIGATE => {
            let url = parse_required_allowed_url(&args_map, "url")?;
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            Ok(ParsedBrowserTool::Navigate { url, tab_id })
        },
        TOOL_CLICK => {
            let selector = parse_optional_trimmed_str(&args_map, "selector", MAX_SELECTOR_CHARS)?;
            let text = parse_optional_trimmed_str(&args_map, "text", MAX_CLICK_TEXT_CHARS)?;
            if selector.is_none() && text.is_none() {
                return Err(
                    "missing_target: browser__click requires a non-empty 'selector' or 'text'"
                        .to_owned(),
                );
            }
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            Ok(ParsedBrowserTool::Click {
                selector,
                text,
                tab_id,
            })
        },
        TOOL_TYPE => {
            let selector = parse_optional_trimmed_str(&args_map, "selector", MAX_SELECTOR_CHARS)?;
            let clear = parse_optional_bool(&args_map, "clear", false)?;
            let submit = parse_optional_bool(&args_map, "submit", false)?;
            let text = parse_required_str(&args_map, "text", MAX_TYPE_TEXT_CHARS)?;
            if text.is_empty() && !clear && !submit {
                return Err(
                    "invalid_text: browser__type requires non-empty 'text' unless 'clear' or 'submit' is true"
                        .to_owned(),
                );
            }
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            Ok(ParsedBrowserTool::Type {
                selector,
                text,
                clear,
                submit,
                tab_id,
            })
        },
        TOOL_SCROLL => {
            let delta_x_opt =
                parse_optional_bounded_f64(&args_map, "delta_x", MAX_SCROLL_DELTA_PX)?;
            let delta_y_opt =
                parse_optional_bounded_f64(&args_map, "delta_y", MAX_SCROLL_DELTA_PX)?;
            let position = parse_optional_scroll_position(&args_map, "position")?;
            let delta_x = delta_x_opt.unwrap_or(0.0);
            let delta_y = match delta_y_opt {
                Some(dy) => dy,
                None if delta_x_opt.is_none() && position.is_none() => DEFAULT_SCROLL_DELTA_Y_PX,
                None => 0.0,
            };
            let tab_id = parse_optional_tab_id(&args_map, "tab_id")?;
            Ok(ParsedBrowserTool::Scroll {
                delta_x,
                delta_y,
                position,
                tab_id,
            })
        },
        _ => Err(format!("unknown_tool: unsupported browser tool {name:?}")),
    }
}

/// Return `true` when executing `tool` from a remote Timpim AI session requires
/// explicit user confirmation in the browser sidebar (§6.4).
///
/// Requires confirmation for mutating actions:
/// - `browser__click`
/// - `browser__type`
/// - `browser__close_tab`
/// - `browser__open_tab`
/// - `browser__navigate` whenever the target URL origin differs from `active_origin`
///   (or when `active_origin` is absent / unparseable).
pub fn requires_remote_confirmation(tool: &ParsedBrowserTool, active_origin: Option<&str>) -> bool {
    match tool {
        ParsedBrowserTool::Click { .. }
        | ParsedBrowserTool::Type { .. }
        | ParsedBrowserTool::CloseTab { .. }
        | ParsedBrowserTool::OpenTab { .. } => true,
        ParsedBrowserTool::Navigate { url, .. } => {
            let Some(target_origin) = sanitize_origin(url) else {
                return true;
            };
            let normalized_active = active_origin
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
                .and_then(|raw| Url::parse(raw).ok())
                .and_then(|parsed| sanitize_origin(&parsed));
            match normalized_active {
                Some(current_origin) => current_origin != target_origin,
                None => true,
            }
        },
        ParsedBrowserTool::ListTabs
        | ParsedBrowserTool::GetActiveTab
        | ParsedBrowserTool::ReadPage { .. }
        | ParsedBrowserTool::FindInPage { .. }
        | ParsedBrowserTool::Screenshot { .. }
        | ParsedBrowserTool::SearchBookmarks { .. }
        | ParsedBrowserTool::SearchHistory { .. }
        | ParsedBrowserTool::SwitchTab { .. }
        | ParsedBrowserTool::Scroll { .. } => false,
    }
}

/// Build a clear, human-readable Portuguese summary of `tool` for the sidebar
/// remote-action approval banner (§6.4).
pub fn describe_tool_for_confirmation(tool: &ParsedBrowserTool) -> String {
    match tool {
        ParsedBrowserTool::OpenTab { url } => {
            let origin = sanitize_origin(url).unwrap_or_else(|| "site externo".to_owned());
            format!("Abrir nova aba em {origin}")
        },
        ParsedBrowserTool::Navigate { url, tab_id } => {
            let origin = sanitize_origin(url).unwrap_or_else(|| "site externo".to_owned());
            match tab_id {
                Some(id) => format!("Navegar a aba {id} para {origin}"),
                None => format!("Navegar para {origin}"),
            }
        },
        ParsedBrowserTool::CloseTab { tab_id } => format!("Fechar a aba {tab_id}"),
        ParsedBrowserTool::SwitchTab { tab_id } => format!("Alternar para a aba {tab_id}"),
        ParsedBrowserTool::Click {
            selector,
            text,
            tab_id,
        } => {
            let target = match (text.as_deref(), selector.as_deref()) {
                (Some(label), _) => format!("elemento \"{}\"", preview_inline(label, 48)),
                (None, Some(sel)) => format!("seletor \"{}\"", preview_inline(sel, 48)),
                (None, None) => "elemento da página".to_owned(),
            };
            match tab_id {
                Some(id) => format!("Clicar no {target} (aba {id})"),
                None => format!("Clicar no {target}"),
            }
        },
        ParsedBrowserTool::Type {
            selector,
            text,
            clear,
            submit,
            tab_id,
        } => {
            let action = if text.is_empty() && *clear {
                "Limpar campo editável".to_owned()
            } else {
                format!("Digitar \"{}\"", preview_inline(text, 40))
            };
            let field_note = match selector.as_deref() {
                Some(sel) => format!(" em \"{}\"", preview_inline(sel, 36)),
                None => String::new(),
            };
            let submit_note = if *submit { " e enviar" } else { "" };
            let tab_note = match tab_id {
                Some(id) => format!(" (aba {id})"),
                None => String::new(),
            };
            format!("{action}{field_note}{submit_note}{tab_note}")
        },
        ParsedBrowserTool::Scroll {
            delta_y,
            position,
            tab_id,
            ..
        } => {
            let motion = match position {
                Some(ScrollPosition::Top) => "Rolar para o topo da página",
                Some(ScrollPosition::Bottom) => "Rolar para o final da página",
                None if *delta_y < 0.0 => "Rolar a página para cima",
                None => "Rolar a página para baixo",
            };
            match tab_id {
                Some(id) => format!("{motion} (aba {id})"),
                None => motion.to_owned(),
            }
        },
        ParsedBrowserTool::ListTabs => "Listar abas públicas abertas".to_owned(),
        ParsedBrowserTool::GetActiveTab => "Ler dados da aba pública ativa".to_owned(),
        ParsedBrowserTool::ReadPage { tab_id, .. } => match tab_id {
            Some(id) => format!("Ler texto visível da aba {id}"),
            None => "Ler texto visível da página atual".to_owned(),
        },
        ParsedBrowserTool::FindInPage { query, .. } => {
            format!("Buscar \"{}\" na página", preview_inline(query, 40))
        },
        ParsedBrowserTool::Screenshot { tab_id, .. } => match tab_id {
            Some(id) => format!("Capturar visualização da aba {id}"),
            None => "Capturar visualização da página atual".to_owned(),
        },
        ParsedBrowserTool::SearchBookmarks { query, .. } => {
            format!("Pesquisar \"{}\" nos favoritos", preview_inline(query, 40))
        },
        ParsedBrowserTool::SearchHistory { query, .. } => {
            format!("Pesquisar \"{}\" no histórico", preview_inline(query, 40))
        },
    }
}

/// Enforce the `<= 64 KiB` (`65_536` bytes) UTF-8-boundary-safe cap on a
/// `tool_call_result.content` string (§4.6).
///
/// - Payloads already `<= 65_536` bytes are returned unchanged without reallocation.
/// - Valid JSON payloads exceeding `65_536` bytes are shrunk cleanly at UTF-8
///   character boundaries so the output remains valid JSON `<= 65_536` bytes.
/// - Non-JSON strings exceeding `65_536` bytes are truncated at the highest valid
///   UTF-8 character boundary `<= 65_536` bytes.
pub fn truncate_tool_result(mut json_str: String) -> String {
    if json_str.len() <= MAX_TOOL_RESULT_BYTES {
        return json_str;
    }

    let original_bytes = json_str.len();
    if let Ok(parsed) = serde_json::from_str::<Value>(&json_str) {
        if let Some(compacted) = shrink_json_value_to_cap(parsed, original_bytes) {
            return compacted;
        }
        return wrap_truncated_json_preview(&json_str, original_bytes);
    }

    let boundary = floor_char_boundary(&json_str, MAX_TOOL_RESULT_BYTES);
    json_str.truncate(boundary);
    json_str
}

/// Execute `browser__search_bookmarks` against [`BookmarkStore`] (§5, §6).
///
/// Returns a JSON array of `{ title, url, folder }` capped at `<= 64 KiB`,
/// filtering out any non-`http(s)` bookmarks (`file:`, `about:`, `javascript:`,
/// `data:`, `chrome:`, `timpim:`, `blob:`) and stripping embedded URL credentials.
pub fn execute_search_bookmarks(store: &BookmarkStore, query: &str, limit: usize) -> String {
    if limit == 0 {
        return "[]".to_owned();
    }
    let clamped_limit = limit.min(MAX_SEARCH_LIMIT);
    let fetch_limit = clamped_limit.saturating_mul(4).max(32);

    let mut results = Vec::with_capacity(clamped_limit);
    for entry in store.search(query, fetch_limit) {
        let Some(sanitized_url) = sanitize_bookmark_url(&entry.url) else {
            continue;
        };
        results.push(BookmarkSearchResultItem {
            title: entry.title,
            url: sanitized_url,
            folder: entry.folder,
        });
        if results.len() >= clamped_limit {
            break;
        }
    }

    let serialized = serde_json::to_string(&results).unwrap_or_else(|_| "[]".to_owned());
    truncate_tool_result(serialized)
}

/// Execute `browser__search_history` against [`HistoryStore`] (§5, §6).
///
/// Returns a JSON array of `{ title, url, visit_count }` capped at `<= 64 KiB`,
/// filtering out non-`http(s)` entries and stripping embedded credentials, query
/// strings (`?...`), and fragments (`#...`). Entries that collapse to the same
/// sanitized URL have their `visit_count` aggregated while preserving rank order.
pub fn execute_search_history(store: &HistoryStore, query: &str, limit: usize) -> String {
    if limit == 0 {
        return "[]".to_owned();
    }
    let clamped_limit = limit.min(MAX_SEARCH_LIMIT);
    let fetch_limit = clamped_limit.saturating_mul(4).max(32);

    let mut results: Vec<HistorySearchResultItem> = Vec::with_capacity(clamped_limit);
    let mut index_by_url: FxHashMap<String, usize> =
        FxHashMap::with_capacity_and_hasher(clamped_limit, Default::default());

    for entry in store.search(query, fetch_limit) {
        let Some(sanitized_url) = sanitize_history_url(&entry.url) else {
            continue;
        };
        if let Some(&existing_idx) = index_by_url.get(&sanitized_url) {
            let existing = &mut results[existing_idx];
            existing.visit_count = existing.visit_count.saturating_add(entry.visit_count);
            if existing.title.is_empty() && !entry.title.is_empty() {
                existing.title = entry.title;
            }
            continue;
        }
        if results.len() >= clamped_limit {
            continue;
        }
        let idx = results.len();
        index_by_url.insert(sanitized_url.clone(), idx);
        results.push(HistorySearchResultItem {
            title: entry.title,
            url: sanitized_url,
            visit_count: entry.visit_count,
        });
    }

    let serialized = serde_json::to_string(&results).unwrap_or_else(|_| "[]".to_owned());
    truncate_tool_result(serialized)
}

/// Convert a [`servo::JSValue`] returned by `WebView::evaluate_javascript` into a
/// clean [`serde_json::Value`].
pub fn js_value_to_json(value: &servo::JSValue) -> Value {
    match value {
        servo::JSValue::Undefined | servo::JSValue::Null => Value::Null,
        servo::JSValue::Boolean(flag) => Value::Bool(*flag),
        servo::JSValue::Number(num) => serde_json::Number::from_f64(*num)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        servo::JSValue::String(s)
        | servo::JSValue::Element(s)
        | servo::JSValue::ShadowRoot(s)
        | servo::JSValue::Frame(s)
        | servo::JSValue::Window(s) => Value::String(s.clone()),
        servo::JSValue::Array(items) => Value::Array(items.iter().map(js_value_to_json).collect()),
        servo::JSValue::Object(entries) => {
            let mut map = Map::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), js_value_to_json(v));
            }
            Value::Object(map)
        },
    }
}

/// Unpack a `WebView::evaluate_javascript` callback result produced by any
/// `build_*_js` builder, optionally attach `tab_id` and sanitized `origin`, and
/// enforce the `<= 64 KiB` UTF-8 cap.
pub fn finalize_dom_tool_result<E: std::fmt::Debug>(
    result: Result<servo::JSValue, E>,
    tab_id: Option<&str>,
    origin: Option<&str>,
) -> String {
    let mut payload = match result {
        Ok(servo::JSValue::String(raw_json)) => {
            serde_json::from_str::<Value>(&raw_json).unwrap_or(Value::String(raw_json))
        },
        Ok(other) => js_value_to_json(&other),
        Err(err) => {
            return format_tool_error("js_evaluation_failed", &format!("{err:?}"));
        },
    };

    if let Value::Object(ref mut map) = payload {
        if let Some(id) = tab_id {
            map.entry("tab_id".to_owned())
                .or_insert_with(|| Value::String(id.to_owned()));
        }
        if let Some(orig) = origin {
            map.entry("origin".to_owned())
                .or_insert_with(|| Value::String(orig.to_owned()));
        }
    }

    truncate_tool_result(payload.to_string())
}

/// Shared DOM sensitive-field detector used across `browser__read_page`,
/// `browser__find_in_page`, `browser__click`, and `browser__type` (§6.3).
///
/// Uses word-boundary `/(?:^|[\s_-])cc(?:[\s_-]|$)/` so harmless names like
/// `acc-name` are not false-positived while password, credit-card, CVV, OTP,
/// token, and secret fields (including via `aria-label`, `placeholder`,
/// `aria-labelledby`, and associated `<label>`) are blocked/redacted.
const SENSITIVE_FIELD_MATCHER_JS: &str = r#"
    const SENSITIVE_FIELD_RE = /password|passwd|passcode|pwd|senha|(?:^|[\s_-])cc(?:[\s_-]|$)|cvv|cvc|csc|card|cartao|cartão|codigo.?seguranca|código.?segurança|(?:^|[\s_-])pin(?:[\s_-]|$)|pincode|secret|token|apikey|api_key|otp|totp/i;
    const isFormOrEditableControl = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const tag = (el.tagName || "").toUpperCase();
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
      if (el.isContentEditable) return true;
      const ce = el.getAttribute && el.getAttribute("contenteditable");
      return ce === "" || ce === "true" || ce === "plaintext-only";
    };
    const hasSensitiveFieldMetadata = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const typeAttr = String(el.type || (el.getAttribute && el.getAttribute("type")) || "").toLowerCase();
      if (typeAttr === "password") return true;
      const acRaw = String((el.getAttribute && el.getAttribute("autocomplete")) || el.autocomplete || "").toLowerCase();
      if (acRaw) {
        const tokens = acRaw.split(/\s+/);
        for (let i = 0; i < tokens.length; i++) {
          const tok = tokens[i];
          if (
            tok === "cc" ||
            tok.startsWith("cc-") ||
            tok === "current-password" ||
            tok === "new-password" ||
            tok === "one-time-code"
          ) {
            return true;
          }
        }
      }
      const nameAttr = String((el.getAttribute && el.getAttribute("name")) || el.name || "");
      const idAttr = String((el.getAttribute && el.getAttribute("id")) || el.id || "");
      const ariaLabel = String((el.getAttribute && el.getAttribute("aria-label")) || "");
      const placeholderAttr = String((el.getAttribute && el.getAttribute("placeholder")) || el.placeholder || "");
      if (
        SENSITIVE_FIELD_RE.test(typeAttr) ||
        SENSITIVE_FIELD_RE.test(nameAttr) ||
        SENSITIVE_FIELD_RE.test(idAttr) ||
        SENSITIVE_FIELD_RE.test(acRaw) ||
        SENSITIVE_FIELD_RE.test(ariaLabel) ||
        SENSITIVE_FIELD_RE.test(placeholderAttr)
      ) {
        return true;
      }
      const labelledBy = String((el.getAttribute && el.getAttribute("aria-labelledby")) || "").trim();
      if (labelledBy && typeof document !== "undefined" && document.getElementById) {
        const ids = labelledBy.split(/\s+/);
        for (let i = 0; i < ids.length; i++) {
          const ref = ids[i] ? document.getElementById(ids[i]) : null;
          const refText = ref ? String(ref.innerText || ref.textContent || "") : "";
          if (refText && SENSITIVE_FIELD_RE.test(refText)) return true;
        }
      }
      if (el.labels && el.labels.length > 0) {
        for (let i = 0; i < el.labels.length; i++) {
          const lblText = String((el.labels[i] && (el.labels[i].innerText || el.labels[i].textContent)) || "");
          if (lblText && SENSITIVE_FIELD_RE.test(lblText)) return true;
        }
      }
      if (typeof el.closest === "function") {
        const parentLabel = el.closest("label");
        if (parentLabel) {
          const lblText = String(parentLabel.innerText || parentLabel.textContent || "");
          if (lblText && SENSITIVE_FIELD_RE.test(lblText)) return true;
        }
      }
      if (idAttr && typeof document !== "undefined" && document.querySelectorAll) {
        const labels = document.querySelectorAll("label[for]");
        for (let i = 0; i < labels.length; i++) {
          const lbl = labels[i];
          if (lbl.getAttribute && lbl.getAttribute("for") === idAttr) {
            const lblText = String(lbl.innerText || lbl.textContent || "");
            if (lblText && SENSITIVE_FIELD_RE.test(lblText)) return true;
          }
        }
      }
      return false;
    };
"#;

/// Build a self-contained, zero-global-pollution JavaScript expression for
/// `browser__read_page` (`WebView::evaluate_javascript`) (§5, §6.3).
///
/// Evaluates to `JSON.stringify({ title, selection, text, links })`, strictly
/// skipping `input[type="password"]`, sensitive password/card/CVV/secret/token
/// inputs, `script`/`style`/`noscript`/`template`, and hidden subtrees.
pub fn build_read_page_js(max_chars: usize, include_links: bool) -> String {
    let clamped_chars = max_chars.clamp(MIN_READ_PAGE_MAX_CHARS, MAX_READ_PAGE_MAX_CHARS);
    let include_links_lit = if include_links { "true" } else { "false" };

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const MAX_CHARS = {clamped_chars};
    const INCLUDE_LINKS = {include_links_lit};
    const SKIP_TAGS = new Set([
      "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "HEAD", "META", "LINK",
      "SVG", "CANVAS", "IFRAME", "OBJECT", "EMBED"
    ]);
    const BLOCK_TAGS = new Set([
      "P", "DIV", "SECTION", "ARTICLE", "MAIN", "HEADER", "FOOTER", "ASIDE",
      "NAV", "H1", "H2", "H3", "H4", "H5", "H6", "LI", "TR", "DT", "DD",
      "BLOCKQUOTE", "PRE", "FIGCAPTION", "DETAILS", "SUMMARY", "BR", "HR"
    ]);
{SENSITIVE_FIELD_MATCHER_JS}
    const isSensitiveControl = (el) => {{
      if (!isFormOrEditableControl(el)) return false;
      const typeAttr = String(el.type || (el.getAttribute && el.getAttribute("type")) || "").toLowerCase();
      if (typeAttr === "hidden") return true;
      return hasSensitiveFieldMetadata(el);
    }};

    const isHiddenElement = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      if (el.hidden) return true;
      if (el.getAttribute) {{
        if (el.getAttribute("aria-hidden") === "true" || el.hasAttribute("inert")) return true;
      }}
      if (typeof getComputedStyle === "function") {{
        const st = getComputedStyle(el);
        if (st && (st.display === "none" || st.visibility === "hidden" || st.visibility === "collapse")) {{
          return true;
        }}
      }}
      return false;
    }};

    const nodeInsideSensitiveOrSkipped = (node) => {{
      let cur = node && node.nodeType === 1 ? node : (node ? node.parentElement : null);
      while (cur) {{
        const tag = (cur.tagName || "").toUpperCase();
        if (SKIP_TAGS.has(tag) || isSensitiveControl(cur) || isHiddenElement(cur)) return true;
        cur = cur.parentElement;
      }}
      return false;
    }};

    let selection = "";
    try {{
      const active = document.activeElement;
      if (!isSensitiveControl(active) && typeof getSelection === "function") {{
        const sel = getSelection();
        if (sel && sel.rangeCount > 0) {{
          const anchorBlocked = nodeInsideSensitiveOrSkipped(sel.anchorNode);
          const focusBlocked = nodeInsideSensitiveOrSkipped(sel.focusNode);
          if (!anchorBlocked && !focusBlocked) {{
            selection = String(sel.toString() || "").replace(/\s+/g, " ").trim().slice(0, Math.min(MAX_CHARS, 4000));
          }}
        }}
      }}
    }} catch (_) {{}}

    const chunks = [];
    let charCount = 0;
    const pushChunk = (piece) => {{
      if (!piece || charCount >= MAX_CHARS) return;
      const remaining = MAX_CHARS - charCount;
      if (piece.length <= remaining) {{
        chunks.push(piece);
        charCount += piece.length;
      }} else {{
        chunks.push(piece.slice(0, remaining));
        charCount = MAX_CHARS;
      }}
    }};

    const walk = (node) => {{
      if (!node || charCount >= MAX_CHARS) return;
      const nt = node.nodeType;
      if (nt === 3) {{
        const collapsed = String(node.nodeValue || "").replace(/\s+/g, " ");
        if (collapsed.trim().length > 0) {{
          pushChunk(collapsed);
        }}
        return;
      }}
      if (nt !== 1) return;
      const tag = (node.tagName || "").toUpperCase();
      if (SKIP_TAGS.has(tag) || isSensitiveControl(node) || isHiddenElement(node)) return;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
      const isBlock = BLOCK_TAGS.has(tag);
      if (isBlock && chunks.length > 0 && !chunks[chunks.length - 1].endsWith("\n")) {{
        pushChunk("\n");
      }}
      const children = node.childNodes;
      if (children) {{
        for (let i = 0; i < children.length && charCount < MAX_CHARS; i++) {{
          walk(children[i]);
        }}
      }}
      if (isBlock && chunks.length > 0 && !chunks[chunks.length - 1].endsWith("\n")) {{
        pushChunk("\n");
      }}
    }};

    const root = document.body || document.documentElement;
    if (root) walk(root);

    const text = chunks
      .join("")
      .replace(/[ \t]+\n/g, "\n")
      .replace(/\n[ \t]+/g, "\n")
      .replace(/\n{{3,}}/g, "\n\n")
      .trim()
      .slice(0, MAX_CHARS);

    const links = [];
    if (INCLUDE_LINKS && document.querySelectorAll) {{
      const seen = new Set();
      const anchors = document.querySelectorAll("a[href]");
      for (let i = 0; i < anchors.length && links.length < 50; i++) {{
        const a = anchors[i];
        if (nodeInsideSensitiveOrSkipped(a)) continue;
        let parsed;
        try {{
          parsed = new URL(a.href, document.baseURI || location.href);
        }} catch (_) {{
          continue;
        }}
        if ((parsed.protocol !== "http:" && parsed.protocol !== "https:") || parsed.username || parsed.password) {{
          continue;
        }}
        const cleanHref = parsed.href;
        if (seen.has(cleanHref)) continue;
        seen.add(cleanHref);
        const label = String(a.innerText || a.textContent || a.getAttribute("aria-label") || "")
          .replace(/\s+/g, " ")
          .trim()
          .slice(0, 120);
        links.push({{ text: label, url: cleanHref }});
      }}
    }}

    return JSON.stringify({{
      title: String(document.title || "").trim().slice(0, 256),
      selection,
      text,
      links
    }});
  }} catch (err) {{
    return JSON.stringify({{
      error: "read_page_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a self-contained, zero-global-pollution JavaScript expression for
/// `browser__find_in_page` (`WebView::evaluate_javascript`) (§5, §6.3).
///
/// Finds case-insensitive visible text matches (skipping password/secret fields
/// and `script`/`style`/`noscript`/`template`) and evaluates to
/// `JSON.stringify({ total, matches: [{ snippet }] })`.
pub fn build_find_in_page_js(query: &str, max_matches: usize) -> String {
    let clamped_max = max_matches.clamp(MIN_FIND_MAX_MATCHES, MAX_FIND_MAX_MATCHES);
    let query_lit = js_string_literal(query.trim());

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const RAW_QUERY = {query_lit};
    const MAX_MATCHES = {clamped_max};
    const needle = String(RAW_QUERY || "").replace(/\s+/g, " ").trim().toLowerCase();
    if (!needle) {{
      return JSON.stringify({{ total: 0, matches: [] }});
    }}

    const SKIP_TAGS = new Set([
      "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "HEAD", "META", "LINK",
      "SVG", "CANVAS", "IFRAME", "OBJECT", "EMBED"
    ]);
{SENSITIVE_FIELD_MATCHER_JS}
    const isSensitiveControl = (el) => {{
      if (!isFormOrEditableControl(el)) return false;
      const typeAttr = String(el.type || (el.getAttribute && el.getAttribute("type")) || "").toLowerCase();
      if (typeAttr === "hidden") return true;
      return hasSensitiveFieldMetadata(el);
    }};

    const isHiddenElement = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      if (el.hidden) return true;
      if (el.getAttribute && (el.getAttribute("aria-hidden") === "true" || el.hasAttribute("inert"))) return true;
      if (typeof getComputedStyle === "function") {{
        const st = getComputedStyle(el);
        if (st && (st.display === "none" || st.visibility === "hidden" || st.visibility === "collapse")) {{
          return true;
        }}
      }}
      return false;
    }};

    const segments = [];
    let gathered = 0;
    const MAX_SCAN_CHARS = 200000;
    const walk = (node) => {{
      if (!node || gathered >= MAX_SCAN_CHARS) return;
      if (node.nodeType === 3) {{
        const clean = String(node.nodeValue || "").replace(/\s+/g, " ").trim();
        if (clean) {{
          segments.push(clean);
          gathered += clean.length + 1;
        }}
        return;
      }}
      if (node.nodeType !== 1) return;
      const tag = (node.tagName || "").toUpperCase();
      if (SKIP_TAGS.has(tag) || isSensitiveControl(node) || isHiddenElement(node)) return;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
      const children = node.childNodes;
      if (children) {{
        for (let i = 0; i < children.length && gathered < MAX_SCAN_CHARS; i++) {{
          walk(children[i]);
        }}
      }}
    }};

    const root = document.body || document.documentElement;
    if (root) walk(root);

    const corpus = segments.join(" ");
    const lower = corpus.toLowerCase();
    const matches = [];
    let total = 0;
    let pos = 0;
    while (pos <= lower.length - needle.length) {{
      const idx = lower.indexOf(needle, pos);
      if (idx === -1) break;
      total += 1;
      if (matches.length < MAX_MATCHES) {{
        const start = Math.max(0, idx - 60);
        const end = Math.min(corpus.length, idx + needle.length + 60);
        const prefix = start > 0 ? "…" : "";
        const suffix = end < corpus.length ? "…" : "";
        matches.push({{ snippet: prefix + corpus.slice(start, end).trim() + suffix }});
      }}
      pos = idx + Math.max(1, needle.length);
    }}

    return JSON.stringify({{ total, matches }});
  }} catch (err) {{
    return JSON.stringify({{
      error: "find_in_page_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a self-contained, zero-global-pollution JavaScript expression for
/// `browser__click` (`WebView::evaluate_javascript`) (§5, §6.3).
///
/// Locates a visible interactive non-password element by CSS `selector` and/or
/// accessible label/`text`, scrolls it into view, clicks it, and evaluates to
/// `JSON.stringify({ clicked: true, tag, text })` (refusing hidden or password
/// elements).
pub fn build_click_js(selector: Option<&str>, text: Option<&str>) -> String {
    let selector_lit = match selector.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sel) => js_string_literal(truncate_str_chars(sel, MAX_SELECTOR_CHARS)),
        None => "null".to_owned(),
    };
    let text_lit = match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => js_string_literal(truncate_str_chars(t, MAX_CLICK_TEXT_CHARS)),
        None => "null".to_owned(),
    };

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const SELECTOR = {selector_lit};
    const TARGET_TEXT = {text_lit};
    if (!SELECTOR && !TARGET_TEXT) {{
      return JSON.stringify({{ clicked: false, error: "missing_target" }});
    }}

{SENSITIVE_FIELD_MATCHER_JS}
    const isBlockedPasswordOrSecret = (el) =>
      isFormOrEditableControl(el) && hasSensitiveFieldMetadata(el);

    const isVisible = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      let cur = el;
      while (cur && cur.nodeType === 1) {{
        if (cur.hidden) return false;
        if (cur.getAttribute && (cur.getAttribute("aria-hidden") === "true" || cur.hasAttribute("inert"))) {{
          return false;
        }}
        if (typeof getComputedStyle === "function") {{
          const st = getComputedStyle(cur);
          if (st && (st.display === "none" || st.visibility === "hidden" || st.visibility === "collapse")) {{
            return false;
          }}
        }}
        cur = cur.parentElement;
      }}
      const typeAttr = String(el.type || (el.getAttribute && el.getAttribute("type")) || "").toLowerCase();
      if (typeAttr === "hidden" || el.disabled) return false;
      if (typeof el.getBoundingClientRect === "function") {{
        const rect = el.getBoundingClientRect();
        if (rect && rect.width <= 0 && rect.height <= 0) return false;
      }}
      return true;
    }};

    const elementLabel = (el) => {{
      if (!el) return "";
      const aria = (el.getAttribute && el.getAttribute("aria-label")) || "";
      if (aria && aria.trim()) return aria.replace(/\s+/g, " ").trim();
      const labelledBy = (el.getAttribute && el.getAttribute("aria-labelledby")) || "";
      if (labelledBy && document.getElementById) {{
        const parts = labelledBy
          .split(/\s+/)
          .map((id) => {{
            const ref = document.getElementById(id);
            return ref ? String(ref.innerText || ref.textContent || "").trim() : "";
          }})
          .filter(Boolean);
        if (parts.length > 0) return parts.join(" ").replace(/\s+/g, " ").trim();
      }}
      const raw = String(
        el.innerText ||
        el.textContent ||
        el.value ||
        (el.getAttribute && (el.getAttribute("title") || el.getAttribute("alt") || el.getAttribute("placeholder"))) ||
        ""
      );
      return raw.replace(/\s+/g, " ").trim();
    }};

    let candidate = null;
    if (SELECTOR) {{
      let nodes;
      try {{
        nodes = Array.from(document.querySelectorAll(SELECTOR));
      }} catch (_) {{
        return JSON.stringify({{ clicked: false, error: "invalid_selector" }});
      }}
      if (nodes.length === 0) {{
        return JSON.stringify({{ clicked: false, error: "element_not_found" }});
      }}
      if (nodes.some(isBlockedPasswordOrSecret)) {{
        return JSON.stringify({{ clicked: false, error: "password_field_blocked" }});
      }}
      const visibleNodes = nodes.filter(isVisible);
      if (visibleNodes.length === 0) {{
        return JSON.stringify({{ clicked: false, error: "element_hidden_or_disabled" }});
      }}
      if (TARGET_TEXT) {{
        const needle = TARGET_TEXT.replace(/\s+/g, " ").trim().toLowerCase();
        candidate =
          visibleNodes.find((n) => elementLabel(n).toLowerCase() === needle) ||
          visibleNodes.find((n) => elementLabel(n).toLowerCase().includes(needle)) ||
          null;
      }} else {{
        candidate = visibleNodes[0];
      }}
    }} else if (TARGET_TEXT) {{
      const INTERACTIVE_QUERY = [
        "button",
        "a[href]",
        "input[type='button']",
        "input[type='submit']",
        "input[type='reset']",
        "input[type='checkbox']",
        "input[type='radio']",
        "summary",
        "label",
        "[role='button']",
        "[role='link']",
        "[role='tab']",
        "[role='menuitem']",
        "[role='option']",
        "[role='checkbox']",
        "[role='switch']",
        "[onclick]",
        "[tabindex]"
      ].join(",");
      const needle = TARGET_TEXT.replace(/\s+/g, " ").trim().toLowerCase();
      const pool = Array.from(document.querySelectorAll(INTERACTIVE_QUERY)).filter(
        (el) => !isBlockedPasswordOrSecret(el) && isVisible(el)
      );
      candidate =
        pool.find((el) => elementLabel(el).toLowerCase() === needle) ||
        pool.find((el) => elementLabel(el).toLowerCase().startsWith(needle)) ||
        pool.find((el) => elementLabel(el).toLowerCase().includes(needle)) ||
        null;
    }}

    if (!candidate) {{
      return JSON.stringify({{ clicked: false, error: "element_not_found" }});
    }}
    if (isBlockedPasswordOrSecret(candidate)) {{
      return JSON.stringify({{ clicked: false, error: "password_field_blocked" }});
    }}

    try {{
      if (typeof candidate.scrollIntoView === "function") {{
        candidate.scrollIntoView({{ block: "center", inline: "nearest" }});
      }}
    }} catch (_) {{}}

    const labelOut = elementLabel(candidate).slice(0, 120);
    const tagOut = String(candidate.tagName || "").toLowerCase();
    if (typeof candidate.focus === "function") {{
      try {{ candidate.focus({{ preventScroll: true }}); }} catch (_) {{}}
    }}
    candidate.click();

    return JSON.stringify({{
      clicked: true,
      tag: tagOut,
      text: labelOut
    }});
  }} catch (err) {{
    return JSON.stringify({{
      clicked: false,
      error: "click_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a self-contained, zero-global-pollution JavaScript expression for
/// `browser__type` (`WebView::evaluate_javascript`) (§5, §6.3).
///
/// Targets an editable non-password element (`input:not([type="password"])`,
/// `textarea`, `[contenteditable]`), **strictly refuses** `type="password"`,
/// credit-card `autocomplete` (`cc-*`), and secret/token fields returning
/// `JSON.stringify({ error: "password_field_blocked" })`, updates the value via
/// the React-compatible native prototype value setter, and dispatches `input`
/// and `change` events.
pub fn build_type_js(selector: Option<&str>, text: &str, clear: bool, submit: bool) -> String {
    let selector_lit = match selector.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sel) => js_string_literal(truncate_str_chars(sel, MAX_SELECTOR_CHARS)),
        None => "null".to_owned(),
    };
    let text_lit = js_string_literal(truncate_str_chars(text, MAX_TYPE_TEXT_CHARS));
    let clear_lit = if clear { "true" } else { "false" };
    let submit_lit = if submit { "true" } else { "false" };

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const SELECTOR = {selector_lit};
    const TEXT_TO_TYPE = {text_lit};
    const SHOULD_CLEAR = {clear_lit};
    const SHOULD_SUBMIT = {submit_lit};

{SENSITIVE_FIELD_MATCHER_JS}
    const NON_TEXT_INPUT_TYPES = new Set([
      "button", "submit", "reset", "checkbox", "radio", "file", "image", "range", "color", "hidden"
    ]);

    const isPasswordOrCardField = (el) => hasSensitiveFieldMetadata(el);

    const isVisible = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      let cur = el;
      while (cur && cur.nodeType === 1) {{
        if (cur.hidden) return false;
        if (cur.getAttribute && (cur.getAttribute("aria-hidden") === "true" || cur.hasAttribute("inert"))) {{
          return false;
        }}
        if (typeof getComputedStyle === "function") {{
          const st = getComputedStyle(cur);
          if (st && (st.display === "none" || st.visibility === "hidden" || st.visibility === "collapse")) {{
            return false;
          }}
        }}
        cur = cur.parentElement;
      }}
      if (typeof el.getBoundingClientRect === "function") {{
        const rect = el.getBoundingClientRect();
        if (rect && rect.width <= 0 && rect.height <= 0) return false;
      }}
      return true;
    }};

    const isEditableElement = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      if (el.disabled || el.readOnly) return false;
      const tag = (el.tagName || "").toUpperCase();
      if (tag === "TEXTAREA") return true;
      if (tag === "INPUT") {{
        const t = String(el.type || (el.getAttribute && el.getAttribute("type")) || "text").toLowerCase();
        return !NON_TEXT_INPUT_TYPES.has(t);
      }}
      if (el.isContentEditable) return true;
      const ce = el.getAttribute && el.getAttribute("contenteditable");
      return ce === "" || ce === "true" || ce === "plaintext-only";
    }};

    let target = null;
    if (SELECTOR) {{
      try {{
        target = document.querySelector(SELECTOR);
      }} catch (_) {{
        return JSON.stringify({{ error: "invalid_selector" }});
      }}
      if (!target) {{
        return JSON.stringify({{ error: "element_not_found" }});
      }}
      if (isPasswordOrCardField(target)) {{
        return JSON.stringify({{ error: "password_field_blocked" }});
      }}
    }} else {{
      const active = document.activeElement;
      if (active && isPasswordOrCardField(active)) {{
        return JSON.stringify({{ error: "password_field_blocked" }});
      }}
      if (active && isEditableElement(active) && isVisible(active)) {{
        target = active;
      }} else if (document.querySelectorAll) {{
        const candidates = document.querySelectorAll(
          "input:not([type='password']):not([type='hidden']), textarea, [contenteditable='true'], [contenteditable='']"
        );
        for (let i = 0; i < candidates.length; i++) {{
          const c = candidates[i];
          if (!isPasswordOrCardField(c) && isEditableElement(c) && isVisible(c)) {{
            target = c;
            break;
          }}
        }}
      }}
    }}

    if (!target) {{
      return JSON.stringify({{ error: "editable_element_not_found" }});
    }}
    if (isPasswordOrCardField(target)) {{
      return JSON.stringify({{ error: "password_field_blocked" }});
    }}
    if (!isEditableElement(target)) {{
      return JSON.stringify({{ error: "element_not_editable" }});
    }}
    if (!isVisible(target)) {{
      return JSON.stringify({{ error: "element_hidden" }});
    }}

    if (typeof target.focus === "function") {{
      try {{ target.focus(); }} catch (_) {{}}
    }}

    const tag = String(target.tagName || "").toUpperCase();
    if (tag === "INPUT" || tag === "TEXTAREA") {{
      const currentVal = String(target.value || "");
      const nextVal = SHOULD_CLEAR ? TEXT_TO_TYPE : currentVal + TEXT_TO_TYPE;
      const proto =
        tag === "TEXTAREA" && typeof HTMLTextAreaElement !== "undefined"
          ? HTMLTextAreaElement.prototype
          : typeof HTMLInputElement !== "undefined"
            ? HTMLInputElement.prototype
            : Object.getPrototypeOf(target);
      const descriptor = proto ? Object.getOwnPropertyDescriptor(proto, "value") : null;
      if (descriptor && typeof descriptor.set === "function") {{
        descriptor.set.call(target, nextVal);
      }} else {{
        target.value = nextVal;
      }}
    }} else {{
      const currentText = String(target.textContent || "");
      target.textContent = SHOULD_CLEAR ? TEXT_TO_TYPE : currentText + TEXT_TO_TYPE;
    }}

    const dispatchInputAndChange = (el) => {{
      try {{
        if (typeof InputEvent === "function") {{
          el.dispatchEvent(
            new InputEvent("input", {{
              bubbles: true,
              cancelable: false,
              data: TEXT_TO_TYPE,
              inputType: SHOULD_CLEAR ? "insertReplacementText" : "insertText"
            }})
          );
        }} else {{
          el.dispatchEvent(new Event("input", {{ bubbles: true }}));
        }}
      }} catch (_) {{
        try {{ el.dispatchEvent(new Event("input", {{ bubbles: true }})); }} catch (_e) {{}}
      }}
      try {{
        el.dispatchEvent(new Event("change", {{ bubbles: true }}));
      }} catch (_) {{}}
    }};

    dispatchInputAndChange(target);

    if (SHOULD_SUBMIT) {{
      try {{
        if (typeof KeyboardEvent === "function") {{
          target.dispatchEvent(
            new KeyboardEvent("keydown", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true, cancelable: true }})
          );
          target.dispatchEvent(
            new KeyboardEvent("keyup", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true, cancelable: true }})
          );
        }}
      }} catch (_) {{}}
      if (target.form) {{
        try {{
          if (typeof target.form.requestSubmit === "function") {{
            target.form.requestSubmit();
          }} else if (typeof target.form.submit === "function") {{
            target.form.submit();
          }}
        }} catch (_) {{}}
      }}
    }}

    return JSON.stringify({{
      typed: true,
      tag: tag.toLowerCase(),
      cleared: SHOULD_CLEAR,
      submitted: SHOULD_SUBMIT,
      length: TEXT_TO_TYPE.length
    }});
  }} catch (err) {{
    return JSON.stringify({{
      error: "type_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a self-contained, zero-global-pollution JavaScript expression for
/// `browser__scroll` (`WebView::evaluate_javascript`) (§5).
///
/// Scrolls the window smoothly by `(delta_x, delta_y)` or to `Some("top" | "bottom")`
/// and evaluates to `JSON.stringify({ scrollX, scrollY, scrollHeight, innerHeight })`.
pub fn build_scroll_js(delta_x: f64, delta_y: f64, position: Option<&str>) -> String {
    let clean_dx = sanitize_scroll_delta(delta_x);
    let clean_dy = sanitize_scroll_delta(delta_y);
    let pos_lit = match position.map(str::trim).filter(|p| !p.is_empty()) {
        None => "null".to_owned(),
        Some(p) if p.eq_ignore_ascii_case("top") => "\"top\"".to_owned(),
        Some(p) if p.eq_ignore_ascii_case("bottom") => "\"bottom\"".to_owned(),
        Some(_) => {
            return r#"(() => { "use strict"; return JSON.stringify({ error: "invalid_scroll_position" }); })()"#
                .to_owned();
        },
    };

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const DX = {clean_dx};
    const DY = {clean_dy};
    const POS = {pos_lit};
    const docEl = document.documentElement;
    const body = document.body;
    const scrollHeight = Math.max(
      (docEl && docEl.scrollHeight) || 0,
      (body && body.scrollHeight) || 0
    );

    if (POS === "top") {{
      try {{
        window.scrollTo({{ top: 0, left: 0, behavior: "smooth" }});
      }} catch (_) {{
        window.scrollTo(0, 0);
      }}
    }} else if (POS === "bottom") {{
      const curX = Number(window.scrollX || window.pageXOffset || 0);
      try {{
        window.scrollTo({{ top: scrollHeight, left: curX, behavior: "smooth" }});
      }} catch (_) {{
        window.scrollTo(curX, scrollHeight);
      }}
    }} else {{
      try {{
        window.scrollBy({{ left: DX, top: DY, behavior: "smooth" }});
      }} catch (_) {{
        window.scrollBy(DX, DY);
      }}
    }}

    return JSON.stringify({{
      scrollX: Math.round(Number(window.scrollX || window.pageXOffset || 0)),
      scrollY: Math.round(Number(window.scrollY || window.pageYOffset || 0)),
      scrollHeight: Math.round(Number(scrollHeight || 0)),
      innerHeight: Math.round(Number(window.innerHeight || (docEl && docEl.clientHeight) || 0))
    }});
  }} catch (err) {{
    return JSON.stringify({{
      error: "scroll_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

#[inline]
fn sanitize_scroll_delta(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let clamped = value.clamp(-MAX_SCROLL_DELTA_PX, MAX_SCROLL_DELTA_PX);
    if clamped == 0.0 { 0.0 } else { clamped }
}

fn sanitize_bookmark_url(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(None);
    }
    if !is_tool_allowed_url(&parsed) {
        return None;
    }
    Some(parsed.to_string())
}

fn sanitize_history_url(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(None);
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    if !is_tool_allowed_url(&parsed) {
        return None;
    }
    Some(parsed.to_string())
}

/// Serialize `value` as a JavaScript string literal, escaping `U+2028`, `U+2029`,
/// and `</` so the resulting literal is valid in every JS/HTML evaluation context.
fn js_string_literal(value: &str) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    if !raw.contains('\u{2028}') && !raw.contains('\u{2029}') && !raw.contains("</") {
        return raw;
    }
    raw.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace("</", "<\\/")
}

/// Return the highest UTF-8 character boundary in `s` that is `<= max_bytes`.
#[inline]
fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn truncate_str_chars(s: &str, max_chars: usize) -> &str {
    if s.len() <= max_chars {
        return s;
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

fn preview_inline(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in s.trim().chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_ws && !out.is_empty() {
                prev_ws = true;
            }
            continue;
        }
        if prev_ws {
            if count + 1 >= max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            prev_ws = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

fn shrink_json_value_to_cap(value: Value, original_bytes: usize) -> Option<String> {
    match value {
        Value::Object(mut map) => {
            map.insert("truncated".to_owned(), Value::Bool(true));
            map.insert("original_bytes".to_owned(), json!(original_bytes));

            for array_key in ["links", "matches", "tabs"] {
                if let Some(Value::Array(items)) = map.get_mut(array_key)
                    && items.len() > 8
                {
                    items.truncate(8);
                }
            }
            if let Ok(s) = serde_json::to_string(&Value::Object(map.clone()))
                && s.len() <= MAX_TOOL_RESULT_BYTES
            {
                return Some(s);
            }

            if let Some(Value::String(text)) = map.get("text").cloned() {
                let mut budget = text.len().min(MAX_TOOL_RESULT_BYTES.saturating_sub(512));
                while budget > 0 {
                    let end = floor_char_boundary(&text, budget);
                    let mut shortened = text[..end].to_owned();
                    shortened.push('…');
                    map.insert("text".to_owned(), Value::String(shortened));
                    if let Ok(candidate) = serde_json::to_string(&Value::Object(map.clone())) {
                        if candidate.len() <= MAX_TOOL_RESULT_BYTES {
                            return Some(candidate);
                        }
                        let excess = candidate.len() - MAX_TOOL_RESULT_BYTES;
                        budget = end.saturating_sub(excess.max(128));
                    } else {
                        break;
                    }
                }
            }
            None
        },
        Value::Array(mut items) => {
            while !items.is_empty() {
                let half = (items.len() * 3 / 4).min(items.len() - 1);
                items.truncate(half);
                if let Ok(candidate) = serde_json::to_string(&Value::Array(items.clone()))
                    && candidate.len() <= MAX_TOOL_RESULT_BYTES
                {
                    return Some(candidate);
                }
            }
            Some("[]".to_owned())
        },
        Value::String(inner) => {
            let mut budget = inner.len().min(MAX_TOOL_RESULT_BYTES.saturating_sub(16));
            while budget > 0 {
                let end = floor_char_boundary(&inner, budget);
                let mut shortened = inner[..end].to_owned();
                shortened.push('…');
                if let Ok(candidate) = serde_json::to_string(&Value::String(shortened)) {
                    if candidate.len() <= MAX_TOOL_RESULT_BYTES {
                        return Some(candidate);
                    }
                    let excess = candidate.len() - MAX_TOOL_RESULT_BYTES;
                    budget = end.saturating_sub(excess.max(64));
                } else {
                    break;
                }
            }
            Some("\"\"".to_owned())
        },
        _ => None,
    }
}

fn wrap_truncated_json_preview(raw: &str, original_bytes: usize) -> String {
    let mut budget = MAX_TOOL_RESULT_BYTES.saturating_sub(128);
    loop {
        let end = floor_char_boundary(raw, budget);
        let candidate = json!({
            "truncated": true,
            "original_bytes": original_bytes,
            "preview": &raw[..end],
        })
        .to_string();
        if candidate.len() <= MAX_TOOL_RESULT_BYTES {
            return candidate;
        }
        if end == 0 {
            return "{\"truncated\":true}".to_owned();
        }
        let excess = candidate.len() - MAX_TOOL_RESULT_BYTES;
        budget = end.saturating_sub(excess.max(64));
    }
}

fn parse_optional_tab_id(map: &Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    let Some(val) = map.get(field) else {
        return Ok(None);
    };
    match val {
        Value::Null => Ok(None),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            validate_tab_id_str(trimmed, field)?;
            Ok(Some(trimmed.to_owned()))
        },
        _ => Err(format!("invalid_field: '{field}' must be a string")),
    }
}

fn parse_required_tab_id(map: &Map<String, Value>, field: &str) -> Result<String, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a string"
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be empty"));
    }
    validate_tab_id_str(trimmed, field)?;
    Ok(trimmed.to_owned())
}

fn validate_tab_id_str(trimmed: &str, field: &str) -> Result<(), String> {
    if trimmed.chars().count() > MAX_TAB_ID_CHARS {
        return Err(format!(
            "invalid_field: '{field}' exceeds maximum length of {MAX_TAB_ID_CHARS}"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!(
            "invalid_field: '{field}' must not contain control characters"
        ));
    }
    Ok(())
}

fn parse_required_non_empty_str(
    map: &Map<String, Value>,
    field: &str,
    max_chars: usize,
) -> Result<String, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a string"
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be empty"));
    }
    if trimmed.chars().count() > max_chars {
        return Err(format!(
            "invalid_field: '{field}' exceeds maximum length of {max_chars} characters"
        ));
    }
    Ok(trimmed.to_owned())
}

fn parse_required_str(
    map: &Map<String, Value>,
    field: &str,
    max_chars: usize,
) -> Result<String, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a string"
        ));
    };
    if raw.chars().count() > max_chars {
        return Err(format!(
            "invalid_field: '{field}' exceeds maximum length of {max_chars} characters"
        ));
    }
    Ok(raw.clone())
}

fn parse_optional_trimmed_str(
    map: &Map<String, Value>,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let Some(val) = map.get(field) else {
        return Ok(None);
    };
    match val {
        Value::Null => Ok(None),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > max_chars {
                return Err(format!(
                    "invalid_field: '{field}' exceeds maximum length of {max_chars} characters"
                ));
            }
            Ok(Some(trimmed.to_owned()))
        },
        _ => Err(format!("invalid_field: '{field}' must be a string")),
    }
}

fn parse_optional_bool(
    map: &Map<String, Value>,
    field: &str,
    default: bool,
) -> Result<bool, String> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(format!("invalid_field: '{field}' must be a boolean")),
    }
}

fn parse_bounded_usize(
    map: &Map<String, Value>,
    field: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    let Some(val) = map.get(field) else {
        return Ok(default);
    };
    if val.is_null() {
        return Ok(default);
    }
    let Some(raw_u64) = val.as_u64() else {
        return Err(format!(
            "invalid_field: '{field}' must be an integer between {min} and {max}"
        ));
    };
    let parsed = usize::try_from(raw_u64).map_err(|_| {
        format!("invalid_field: '{field}' must be an integer between {min} and {max}")
    })?;
    if !(min..=max).contains(&parsed) {
        return Err(format!(
            "out_of_bounds: '{field}'={parsed} must be within {min}..={max}"
        ));
    }
    Ok(parsed)
}

fn parse_optional_bounded_f64(
    map: &Map<String, Value>,
    field: &str,
    max_abs: f64,
) -> Result<Option<f64>, String> {
    let Some(val) = map.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(num) = val.as_f64() else {
        return Err(format!("invalid_field: '{field}' must be a finite number"));
    };
    if !num.is_finite() || !(-max_abs..=max_abs).contains(&num) {
        return Err(format!(
            "out_of_bounds: '{field}' must be a finite number within -{max_abs}..={max_abs}"
        ));
    }
    Ok(Some(num))
}

fn parse_optional_scroll_position(
    map: &Map<String, Value>,
    field: &str,
) -> Result<Option<ScrollPosition>, String> {
    let Some(val) = map.get(field) else {
        return Ok(None);
    };
    match val {
        Value::Null => Ok(None),
        Value::String(raw) => match raw.trim() {
            "" => Ok(None),
            s if s.eq_ignore_ascii_case("top") => Ok(Some(ScrollPosition::Top)),
            s if s.eq_ignore_ascii_case("bottom") => Ok(Some(ScrollPosition::Bottom)),
            other => Err(format!(
                "invalid_field: '{field}' must be 'top' or 'bottom', got {other:?}"
            )),
        },
        _ => Err(format!(
            "invalid_field: '{field}' must be 'top' or 'bottom'"
        )),
    }
}

fn parse_required_allowed_url(map: &Map<String, Value>, field: &str) -> Result<Url, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a URL string"
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid_url: '{field}' must not be empty"));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(format!(
            "invalid_url: '{field}' exceeds maximum length of {MAX_URL_BYTES} bytes"
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid_url: {err}"))?;
    if !is_tool_allowed_url(&parsed) {
        return Err(format!(
            "disallowed_url: '{field}' must use http:// or https:// without embedded credentials (got scheme '{}')",
            parsed.scheme()
        ));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::*;

    #[test]
    fn catalog_contains_exact_14_valid_browser_tools_within_protocol_bounds() {
        let catalog = tool_catalog_json();
        assert_eq!(catalog.len(), 14);
        assert_eq!(ALL_TOOL_NAMES.len(), 14);
        assert_eq!(
            CAPABILITIES,
            &[
                "tabs",
                "read_page",
                "navigate",
                "click",
                "type",
                "scroll",
                "find_in_page",
                "screenshot",
                "bookmarks",
                "history",
            ]
        );

        let mut seen_names = FxHashSet::default();
        for (idx, item) in catalog.iter().enumerate() {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .expect("tool schema must carry string 'name'");
            assert_eq!(name, ALL_TOOL_NAMES[idx]);
            assert!(is_valid_tool_name(name), "invalid tool name: {name}");
            assert!(name.starts_with("browser__"));
            assert!((10..=96).contains(&name.len()));
            assert!(
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            );
            assert!(seen_names.insert(name.to_owned()), "duplicate tool {name}");

            let description = item
                .get("description")
                .and_then(Value::as_str)
                .expect("tool schema must carry string 'description'");
            assert!(!description.trim().is_empty());

            let params = item
                .get("parameters")
                .expect("tool schema must carry 'parameters'");
            assert_eq!(params.get("type").and_then(Value::as_str), Some("object"));
            assert!(params.get("properties").is_some_and(Value::is_object));

            let params_bytes = serde_json::to_vec(params).unwrap();
            assert!(
                params_bytes.len() <= MAX_TOOL_SCHEMA_BYTES,
                "parameters schema for {name} exceeds 16 KiB: {} bytes",
                params_bytes.len()
            );
            let full_bytes = serde_json::to_vec(item).unwrap();
            assert!(full_bytes.len() <= MAX_TOOL_SCHEMA_BYTES);
        }
    }

    #[test]
    fn url_safety_and_origin_sanitization_strictly_enforce_http_https_without_userinfo() {
        let allowed = [
            (
                "https://example.com/path/to/page?token=secret#frag",
                "https://example.com",
            ),
            (
                "http://127.0.0.1:8080/ws/chat?foo=bar",
                "http://127.0.0.1:8080",
            ),
            ("https://example.com:443/login", "https://example.com"),
            ("https://example.com:8443/a/b", "https://example.com:8443"),
            ("http://[::1]:3000/test?x=1", "http://[::1]:3000"),
        ];
        for (raw, expected_origin) in allowed {
            let parsed = Url::parse(raw).unwrap();
            assert!(is_tool_allowed_url(&parsed), "expected allowed: {raw}");
            assert_eq!(
                sanitize_origin(&parsed).as_deref(),
                Some(expected_origin),
                "unexpected sanitized origin for {raw}"
            );
        }

        let rejected = [
            "javascript:alert(document.cookie)",
            "file:///etc/passwd",
            "data:text/html,<script>alert(1)</script>",
            "about:blank",
            "about:passwords",
            "about:config",
            "chrome://settings",
            "timpim://settings",
            "timpim:ai",
            "blob:https://example.com/550e8400-e29b-41d4-a716-446655440000",
            "view-source:https://example.com/",
            "wss://api.aizzy.ai/ws/chat",
            "ftp://files.example.com/pub",
            "https://user:pass@example.com/dashboard",
            "https://user@example.com/dashboard",
            "http://:secret@example.com/",
            "https://timpim-ai.internal/vault",
            "https://timpim-ai.internal./vault",
            "http://internal/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://0.0.0.0:8080/",
            "http://[::]/",
        ];
        for raw in rejected {
            let parsed = Url::parse(raw).unwrap();
            assert!(!is_tool_allowed_url(&parsed), "must reject URL: {raw}");
            assert_eq!(
                sanitize_origin(&parsed),
                None,
                "must not emit origin: {raw}"
            );
        }

        assert!(is_internal_domain("internal"));
        assert!(is_internal_domain("timpim-ai.internal"));
        assert!(is_internal_domain("TIMPIM-AI.INTERNAL."));
        assert!(!is_internal_domain("internal.example.com"));

        // Verify unified PT-BR sensitive field detection in JS builders.
        let type_js = build_type_js(Some("#cpf"), "abc", false, false);
        assert!(type_js.contains("senha"));
        assert!(type_js.contains("cartao|cartão"));
        assert!(type_js.contains("codigo.?seguranca"));
    }

    #[test]
    fn validate_tab_access_fails_closed_for_private_and_internal_tabs() {
        let public_url = Url::parse("https://doc.rust-lang.org/std/?search=vec#main").unwrap();
        assert_eq!(
            validate_tab_access(false, Some(&public_url)).unwrap(),
            "https://doc.rust-lang.org"
        );

        // Private / incognito tab MUST fail closed even on a valid https:// URL.
        assert!(validate_tab_access(true, Some(&public_url)).is_err());
        assert!(
            build_sanitized_tab_info("tab-1", "Rust Docs", true, Some(&public_url), true).is_none()
        );

        // Missing URL or internal/disallowed URLs MUST fail closed.
        assert!(validate_tab_access(false, None).is_err());
        for raw in [
            "about:passwords",
            "file:///Users/alice/secret.pdf",
            "timpim://internal",
            "javascript:void(0)",
            "https://alice:hunter2@example.com/",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(
                validate_tab_access(false, Some(&url)).is_err(),
                "tab access must reject {raw}"
            );
        }
    }

    #[test]
    fn parse_tool_call_validates_all_14_tools_and_rejects_out_of_bounds_or_unsafe_inputs() {
        assert_eq!(
            parse_tool_call("browser__list_tabs", "").unwrap(),
            ParsedBrowserTool::ListTabs
        );
        assert_eq!(
            parse_tool_call("browser__get_active_tab", "{}").unwrap(),
            ParsedBrowserTool::GetActiveTab
        );

        // ReadPage defaults & bounds
        assert_eq!(
            parse_tool_call("browser__read_page", "{}").unwrap(),
            ParsedBrowserTool::ReadPage {
                tab_id: None,
                max_chars: 8_000,
                include_links: true,
            }
        );
        assert_eq!(
            parse_tool_call(
                "browser__read_page",
                r#"{"tab_id":"tab-2","max_chars":4096,"include_links":false}"#
            )
            .unwrap(),
            ParsedBrowserTool::ReadPage {
                tab_id: Some("tab-2".to_owned()),
                max_chars: 4096,
                include_links: false,
            }
        );
        assert!(parse_tool_call("browser__read_page", r#"{"max_chars":100}"#).is_err());
        assert!(parse_tool_call("browser__read_page", r#"{"max_chars":32001}"#).is_err());

        // FindInPage, Screenshot, Bookmarks & History bounds
        assert_eq!(
            parse_tool_call(
                "browser__find_in_page",
                r#"{"query":"Servo","max_matches":15}"#
            )
            .unwrap(),
            ParsedBrowserTool::FindInPage {
                query: "Servo".to_owned(),
                tab_id: None,
                max_matches: 15,
            }
        );
        assert!(parse_tool_call("browser__find_in_page", r#"{"query":"   "}"#).is_err());
        assert!(
            parse_tool_call(
                "browser__find_in_page",
                r#"{"query":"x","max_matches":101}"#
            )
            .is_err()
        );

        assert_eq!(
            parse_tool_call("browser__screenshot", r#"{"max_width":1024}"#).unwrap(),
            ParsedBrowserTool::Screenshot {
                tab_id: None,
                max_width: 1024,
            }
        );
        assert!(parse_tool_call("browser__screenshot", r#"{"max_width":64}"#).is_err());
        assert!(parse_tool_call("browser__screenshot", r#"{"max_width":1920}"#).is_err());

        assert_eq!(
            parse_tool_call(
                "browser__search_bookmarks",
                r#"{"query":"rust","limit":25}"#
            )
            .unwrap(),
            ParsedBrowserTool::SearchBookmarks {
                query: "rust".to_owned(),
                limit: 25,
            }
        );
        assert!(
            parse_tool_call("browser__search_bookmarks", r#"{"query":"rust","limit":0}"#).is_err()
        );
        assert!(
            parse_tool_call("browser__search_history", r#"{"query":"rust","limit":51}"#).is_err()
        );

        // Action tools + URL scheme guard + selector length cap
        let open =
            parse_tool_call("browser__open_tab", r#"{"url":"https://servo.org/docs"}"#).unwrap();
        assert_eq!(open.target_origin().as_deref(), Some("https://servo.org"));
        assert!(parse_tool_call("browser__open_tab", r#"{"url":"javascript:alert(1)"}"#).is_err());
        assert!(parse_tool_call("browser__open_tab", r#"{"url":"file:///etc/hosts"}"#).is_err());
        assert!(
            parse_tool_call(
                "browser__navigate",
                r#"{"url":"https://user:pass@example.com/"}"#
            )
            .is_err()
        );

        assert_eq!(
            parse_tool_call("browser__switch_tab", r#"{"tab_id":"tab-9"}"#).unwrap(),
            ParsedBrowserTool::SwitchTab {
                tab_id: "tab-9".to_owned(),
            }
        );
        assert!(parse_tool_call("browser__close_tab", r#"{"tab_id":" "}"#).is_err());

        assert!(parse_tool_call("browser__click", "{}").is_err());
        let oversized_sel = "a".repeat(MAX_SELECTOR_CHARS + 1);
        assert!(
            parse_tool_call(
                "browser__click",
                &json!({ "selector": oversized_sel }).to_string()
            )
            .is_err()
        );

        assert_eq!(
            parse_tool_call(
                "browser__type",
                r##"{"selector":"#search","text":"timpim","clear":true,"submit":true}"##
            )
            .unwrap(),
            ParsedBrowserTool::Type {
                selector: Some("#search".to_owned()),
                text: "timpim".to_owned(),
                clear: true,
                submit: true,
                tab_id: None,
            }
        );
        assert!(parse_tool_call("browser__type", r#"{"text":""}"#).is_err());

        assert_eq!(
            parse_tool_call("browser__scroll", r#"{"position":"bottom"}"#).unwrap(),
            ParsedBrowserTool::Scroll {
                delta_x: 0.0,
                delta_y: 0.0,
                position: Some(ScrollPosition::Bottom),
                tab_id: None,
            }
        );
        assert!(parse_tool_call("browser__scroll", r#"{"position":"middle"}"#).is_err());
        assert!(parse_tool_call("shell__exec", "{}").is_err());
    }

    #[test]
    fn remote_confirmation_classification_and_portuguese_banner_descriptions() {
        let same_nav = parse_tool_call(
            "browser__navigate",
            r#"{"url":"https://example.com/docs/intro"}"#,
        )
        .unwrap();
        let cross_nav = parse_tool_call(
            "browser__navigate",
            r#"{"url":"https://other.example.org/"}"#,
        )
        .unwrap();
        let open_tab =
            parse_tool_call("browser__open_tab", r#"{"url":"https://example.com/"}"#).unwrap();
        let click = parse_tool_call("browser__click", r#"{"text":"Comprar agora"}"#).unwrap();
        let type_tool =
            parse_tool_call("browser__type", r##"{"selector":"#q","text":"servo"}"##).unwrap();
        let close_tab = parse_tool_call("browser__close_tab", r#"{"tab_id":"tab-3"}"#).unwrap();
        let read_page = parse_tool_call("browser__read_page", "{}").unwrap();
        let scroll = parse_tool_call("browser__scroll", r#"{"delta_y":320}"#).unwrap();
        let switch_tab = parse_tool_call("browser__switch_tab", r#"{"tab_id":"tab-2"}"#).unwrap();

        // Same-origin navigate does NOT require remote confirmation; cross-origin or missing origin DOES.
        assert!(!requires_remote_confirmation(
            &same_nav,
            Some("https://example.com")
        ));
        assert!(requires_remote_confirmation(
            &cross_nav,
            Some("https://example.com")
        ));
        assert!(requires_remote_confirmation(&same_nav, None));

        // Mutating remote actions always require confirmation.
        for mutating in [&open_tab, &click, &type_tool, &close_tab] {
            assert!(
                requires_remote_confirmation(mutating, Some("https://example.com")),
                "expected remote confirmation for {:?}",
                mutating.tool_name()
            );
            let banner = describe_tool_for_confirmation(mutating);
            assert!(!banner.is_empty());
        }

        // Non-mutating read / view actions do not require remote confirmation.
        for safe in [&read_page, &scroll, &switch_tab] {
            assert!(!requires_remote_confirmation(
                safe,
                Some("https://example.com")
            ));
        }

        assert!(describe_tool_for_confirmation(&open_tab).contains("Abrir nova aba"));
        assert!(describe_tool_for_confirmation(&close_tab).contains("Fechar a aba tab-3"));
        assert!(describe_tool_for_confirmation(&click).contains("Clicar"));
        assert!(describe_tool_for_confirmation(&type_tool).contains("Digitar"));
    }

    #[test]
    fn truncate_tool_result_enforces_64_kib_utf8_and_json_validity() {
        let small = json!({"title": "Olá", "text": "Curto 🦀"}).to_string();
        assert_eq!(truncate_tool_result(small.clone()), small);

        // JSON object with multi-byte UTF-8 ("🦀" = 4 bytes, "ã" = 2 bytes, "\u{2028}" = 3 bytes)
        let huge_json = json!({
            "title": "Página enorme",
            "origin": "https://example.com",
            "text": "🦀ã\u{2028}".repeat(15_000),
        })
        .to_string();
        assert!(huge_json.len() > MAX_TOOL_RESULT_BYTES);
        let truncated_json = truncate_tool_result(huge_json);
        assert!(truncated_json.len() <= MAX_TOOL_RESULT_BYTES);
        let reparsed: Value =
            serde_json::from_str(&truncated_json).expect("truncated JSON must remain valid JSON");
        assert_eq!(reparsed.get("truncated"), Some(&Value::Bool(true)));
        assert_eq!(
            reparsed.get("title").and_then(Value::as_str),
            Some("Página enorme")
        );

        // Raw non-JSON strings with 4-byte emoji straddling every alignment modulo 4 around 65_536
        for pad in 0..4 {
            let mut raw = "x".repeat(pad);
            raw.push_str(&"🦀".repeat(20_000));
            assert!(raw.len() > MAX_TOOL_RESULT_BYTES);
            let out = truncate_tool_result(raw);
            assert!(out.len() <= MAX_TOOL_RESULT_BYTES);
            assert!(out.len() >= MAX_TOOL_RESULT_BYTES - 3);
        }
    }

    #[test]
    fn dom_js_builders_escape_dangerous_literals_avoid_window_pollution_and_block_passwords() {
        let tricky = "quote\"single'back\\slash\nline\u{2028}para\u{2029}</script>";

        let read_js = build_read_page_js(50_000, true);
        let find_js = build_find_in_page_js(tricky, 250);
        let click_js = build_click_js(Some("button.save"), Some(tricky));
        let type_js = build_type_js(Some("#email"), tricky, true, true);
        let scroll_js = build_scroll_js(0.0, 640.0, Some("bottom"));

        for script in [&read_js, &find_js, &click_js, &type_js, &scroll_js] {
            assert!(script.starts_with("(() => {"));
            assert!(script.ends_with("})()"));
            assert!(!script.contains('\u{2028}'), "raw U+2028 leaked into JS");
            assert!(!script.contains('\u{2029}'), "raw U+2029 leaked into JS");
            assert!(
                !script.contains("</script>"),
                "raw </script> leaked into JS"
            );
            // Zero window.* property assignment pollution.
            assert!(!script.contains("window.__"));
        }

        // Clamping checks
        assert!(read_js.contains("const MAX_CHARS = 32000;"));
        assert!(find_js.contains("const MAX_MATCHES = 100;"));
        // Escaped unicode line separators and script tag present in tricky builders
        for script in [&find_js, &click_js, &type_js] {
            assert!(script.contains("\\u2028"));
            assert!(script.contains("\\u2029"));
            assert!(script.contains("<\\/script>"));
        }
        // Password & credit-card guard + React native setter in build_type_js
        assert!(type_js.contains("password_field_blocked"));
        assert!(type_js.contains("tok.startsWith(\"cc-\")"));
        assert!(type_js.contains("Object.getOwnPropertyDescriptor(proto, \"value\")"));

        // Hardened sensitive-field checks across type_js & read_js: aria-label, placeholder,
        // <label>, and word-boundary `cc` regex (never unanchored `cc-`).
        for script in [&type_js, &read_js, &find_js, &click_js] {
            assert!(script.contains("aria-label"));
            assert!(script.contains("placeholder"));
            assert!(script.contains("el.labels"));
            assert!(script.contains("closest(\"label\")"));
            assert!(script.contains(r"(?:^|[\s_-])cc(?:[\s_-]|$)"));
            assert!(!script.contains("cc-|cc_"));
        }
    }

    #[test]
    fn execute_search_bookmarks_and_history_filter_schemes_and_strip_secrets() {
        // In-memory BookmarkStore
        let bookmarks = BookmarkStore::open(None);
        bookmarks
            .add(
                "https://alice:s3cr3t@docs.servo.org/guide?chapter=2",
                "Servo Guide",
                Some("Rust"),
            )
            .unwrap();
        bookmarks
            .add(
                "file:///Users/alice/passwords.txt",
                "Servo Local File",
                None,
            )
            .unwrap();
        bookmarks
            .add("javascript:alert('Servo')", "Servo Bookmarklet", None)
            .unwrap();
        bookmarks
            .add("about:passwords", "Servo Passwords", None)
            .unwrap();

        let bm_json = execute_search_bookmarks(&bookmarks, "Servo", 10);
        assert!(!bm_json.contains("s3cr3t"));
        assert!(!bm_json.contains("alice:"));
        assert!(!bm_json.contains("file:"));
        assert!(!bm_json.contains("javascript:"));
        assert!(!bm_json.contains("about:"));

        let bm_items: Vec<Value> = serde_json::from_str(&bm_json).unwrap();
        assert_eq!(bm_items.len(), 1);
        assert_eq!(
            bm_items[0].get("title").and_then(Value::as_str),
            Some("Servo Guide")
        );
        assert_eq!(
            bm_items[0].get("url").and_then(Value::as_str),
            Some("https://docs.servo.org/guide?chapter=2")
        );
        assert_eq!(
            bm_items[0].get("folder").and_then(Value::as_str),
            Some("Rust")
        );

        // In-memory HistoryStore
        let history = HistoryStore::open(None);
        history.record_visit(
            "https://bob:hunter2@servo.org/download?oauth_token=topsecret&v=1#frag",
            "Download Servo",
            false,
        );
        history.record_visit(
            "https://servo.org/download?utm_source=news",
            "Download Servo",
            false,
        );
        history.record_visit("file:///Users/bob/servo-notes.md", "Servo Notes", false);
        history.record_visit("timpim://settings", "Servo Internal", false);
        // Private visit is ignored by HistoryStore itself too.
        history.record_visit("https://servo.org/private-room", "Servo Secret", true);

        let hist_json = execute_search_history(&history, "Servo", 10);
        assert!(!hist_json.contains("hunter2"));
        assert!(!hist_json.contains("oauth_token"));
        assert!(!hist_json.contains("topsecret"));
        assert!(!hist_json.contains("utm_source"));
        assert!(!hist_json.contains("#frag"));
        assert!(!hist_json.contains("file:"));
        assert!(!hist_json.contains("timpim:"));
        assert!(!hist_json.contains("private-room"));

        let hist_items: Vec<Value> = serde_json::from_str(&hist_json).unwrap();
        assert_eq!(hist_items.len(), 1);
        assert_eq!(
            hist_items[0].get("title").and_then(Value::as_str),
            Some("Download Servo")
        );
        assert_eq!(
            hist_items[0].get("url").and_then(Value::as_str),
            Some("https://servo.org/download")
        );
        // Both query variants of https://servo.org/download collapsed into visit_count = 2.
        assert_eq!(
            hist_items[0].get("visit_count").and_then(Value::as_u64),
            Some(2)
        );
    }
}
