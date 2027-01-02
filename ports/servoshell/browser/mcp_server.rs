/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust native **MCP (Model Context Protocol, JSON-RPC 2.0 `2025-03-26`)**
//! Browser Server built directly into Timpim Browser.
//!
//! Enables any MCP-capable AI agent (Antigravity, Claude, Codex, ZCode, Cursor)
//! to drive Timpim Browser natively — including interactive DOM snapshots with
//! `[e1]` refs, zero-secret `PasswordVault` auto-login/logout, and Apple
//! Passwords / Chrome / Bitwarden CSV import — with zero Chrome debugging
//! permission popups.
//!
//! ### Two Seamless Pure-Rust Modes
//! 1. **Always-on Local Unix Domain Socket Bridge** ([`McpServerHandle::start_unix_socket`]):
//!    runs inside the live Timpim Browser process at `timpim-mcp-<uid>.sock`
//!    (`chmod 0600`), accepting multiple concurrent local MCP clients with zero
//!    extra Tokio runtime threads and deterministic microsecond shutdown for
//!    `macos::deinit()`.
//! 2. **Direct Stdio Proxy-or-Standalone Mode** ([`try_run_stdio_proxy`] +
//!    [`McpServerHandle::start_stdio`]): when an agent launches `timpim --mcp`,
//!    transparently proxies `stdin` ↔ `UnixStream` ↔ `stdout` if a live Timpim
//!    window is already open, or returns `Ok(false)` so `servoshell` boots a
//!    standalone headless/headed MCP session over `stdin`/`stdout`.

use std::collections::HashMap;
use std::fmt;
#[cfg(unix)]
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

pub use crate::browser::timpim_tools::ScrollPosition;

/// Official MCP protocol revision supported by Timpim Browser.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Canonical MCP `serverInfo.name` advertised during `initialize`.
pub const MCP_SERVER_NAME: &str = "timpim-browser";

/// Canonical MCP `serverInfo.version` advertised during `initialize`.
pub const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Environment variable overriding the default Unix domain socket path.
pub const ENV_TIMPIM_MCP_SOCKET: &str = "TIMPIM_MCP_SOCKET";

/// Environment variable disabling the always-on local MCP Unix socket server.
pub const ENV_TIMPIM_MCP_DISABLE: &str = "TIMPIM_MCP_DISABLE";

/// Hard upper bound (1 MiB) on an incoming JSON-RPC line or `Content-Length` frame body.
pub const MAX_MCP_MESSAGE_BYTES: usize = 1024 * 1024;

/// Hard UTF-8-safe upper bound (128 KiB) on text returned in MCP `tools/call` results.
pub const MAX_MCP_TOOL_OUTPUT_BYTES: usize = 128 * 1024;

/// Default deadline waiting for the browser main thread to execute a `tools/call` request.
pub const DEFAULT_TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(45);

/// Extended deadline waiting for multi-step `browser_login` execution.
pub const LOGIN_TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Standard JSON-RPC 2.0 error code: invalid JSON was received (`-32700`).
pub const JSONRPC_PARSE_ERROR: i64 = -32700;
/// Standard JSON-RPC 2.0 error code: the JSON sent is not a valid Request object (`-32600`).
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
/// Standard JSON-RPC 2.0 error code: the method does not exist / is not available (`-32601`).
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
/// Standard JSON-RPC 2.0 error code: invalid method parameter(s) (`-32602`).
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
/// Standard JSON-RPC 2.0 error code: internal JSON-RPC error (`-32603`).
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;

/// Default interactive element cap for `browser_snapshot`.
pub const DEFAULT_SNAPSHOT_MAX_ELEMENTS: usize = 150;
/// Minimum `max_elements` accepted by `browser_snapshot`.
pub const MIN_SNAPSHOT_MAX_ELEMENTS: usize = 10;
/// Maximum `max_elements` accepted by `browser_snapshot`.
pub const MAX_SNAPSHOT_MAX_ELEMENTS: usize = 400;

/// Default character budget for `browser_read_page`.
pub const DEFAULT_READ_PAGE_MAX_CHARS: usize = 8_000;
/// Minimum `max_chars` accepted by `browser_read_page`.
pub const MIN_READ_PAGE_MAX_CHARS: usize = 256;
/// Maximum `max_chars` accepted by `browser_read_page`.
pub const MAX_READ_PAGE_MAX_CHARS: usize = 32_000;

/// Default match cap for `browser_find_in_page`.
pub const DEFAULT_FIND_MAX_MATCHES: usize = 20;
/// Minimum `max_matches` accepted by `browser_find_in_page`.
pub const MIN_FIND_MAX_MATCHES: usize = 1;
/// Maximum `max_matches` accepted by `browser_find_in_page`.
pub const MAX_FIND_MAX_MATCHES: usize = 100;

/// Default viewport width in pixels for `browser_screenshot`.
pub const DEFAULT_SCREENSHOT_MAX_WIDTH: u32 = 800;
/// Minimum `max_width` accepted by `browser_screenshot`.
pub const MIN_SCREENSHOT_MAX_WIDTH: u32 = 128;
/// Maximum `max_width` accepted by `browser_screenshot`.
pub const MAX_SCREENSHOT_MAX_WIDTH: u32 = 1_280;

/// Default result cap for `browser_search_bookmarks` and `browser_search_history`.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
/// Minimum `limit` accepted by bookmark/history search tools.
pub const MIN_SEARCH_LIMIT: usize = 1;
/// Maximum `limit` accepted by bookmark/history search tools.
pub const MAX_SEARCH_LIMIT: usize = 50;

/// Minimum wait duration in milliseconds for `browser_wait` (clamped).
pub const MIN_WAIT_MS: u64 = 50;
/// Maximum wait duration in milliseconds for `browser_wait` (clamped).
pub const MAX_WAIT_MS: u64 = 15_000;

/// Maximum character count accepted for tab identifiers.
pub const MAX_TAB_ID_CHARS: usize = 128;
/// Maximum character count accepted for snapshot element refs (`e1`, `e42`).
pub const MAX_ELEMENT_REF_CHARS: usize = 64;
/// Maximum character count accepted for CSS selectors.
pub const MAX_SELECTOR_CHARS: usize = 512;
/// Maximum character count accepted for search queries.
pub const MAX_QUERY_CHARS: usize = 512;
/// Maximum character count accepted for accessible click text matchers.
pub const MAX_CLICK_TEXT_CHARS: usize = 512;
/// Maximum character count accepted for keyboard key names.
pub const MAX_KEY_CHARS: usize = 64;
/// Maximum character count accepted for `browser_login` / `browser_logout` site hints.
pub const MAX_SITE_CHARS: usize = 2_048;
/// Maximum character count accepted for optional account username selectors.
pub const MAX_USERNAME_CHARS: usize = 512;
/// Maximum character count accepted for local CSV import file paths.
pub const MAX_CSV_PATH_CHARS: usize = 4_096;
/// Maximum byte length accepted for navigation URLs.
pub const MAX_URL_BYTES: usize = 8_192;
/// Maximum character count accepted for `browser_type` text input.
pub const MAX_TYPE_TEXT_CHARS: usize = 16_384;
/// Maximum scroll delta magnitude in CSS pixels per `browser_scroll` call.
pub const MAX_SCROLL_DELTA_PX: f64 = 100_000.0;
/// Default vertical scroll step in CSS pixels when `browser_scroll` omits deltas and position.
pub const DEFAULT_SCROLL_DELTA_Y_PX: f64 = 480.0;

// Complete 24 native MCP browser tool names.
pub const TOOL_BROWSER_LIST_TABS: &str = "browser_list_tabs";
pub const TOOL_BROWSER_GET_ACTIVE_TAB: &str = "browser_get_active_tab";
pub const TOOL_BROWSER_OPEN_TAB: &str = "browser_open_tab";
pub const TOOL_BROWSER_SWITCH_TAB: &str = "browser_switch_tab";
pub const TOOL_BROWSER_CLOSE_TAB: &str = "browser_close_tab";
pub const TOOL_BROWSER_NAVIGATE: &str = "browser_navigate";
pub const TOOL_BROWSER_BACK: &str = "browser_back";
pub const TOOL_BROWSER_FORWARD: &str = "browser_forward";
pub const TOOL_BROWSER_RELOAD: &str = "browser_reload";
pub const TOOL_BROWSER_SNAPSHOT: &str = "browser_snapshot";
pub const TOOL_BROWSER_READ_PAGE: &str = "browser_read_page";
pub const TOOL_BROWSER_FIND_IN_PAGE: &str = "browser_find_in_page";
pub const TOOL_BROWSER_SCREENSHOT: &str = "browser_screenshot";
pub const TOOL_BROWSER_CLICK: &str = "browser_click";
pub const TOOL_BROWSER_TYPE: &str = "browser_type";
pub const TOOL_BROWSER_PRESS_KEY: &str = "browser_press_key";
pub const TOOL_BROWSER_SCROLL: &str = "browser_scroll";
pub const TOOL_BROWSER_WAIT: &str = "browser_wait";
pub const TOOL_BROWSER_LIST_SAVED_ACCOUNTS: &str = "browser_list_saved_accounts";
pub const TOOL_BROWSER_LOGIN: &str = "browser_login";
pub const TOOL_BROWSER_LOGOUT: &str = "browser_logout";
pub const TOOL_BROWSER_IMPORT_PASSWORDS_CSV: &str = "browser_import_passwords_csv";
pub const TOOL_BROWSER_SEARCH_BOOKMARKS: &str = "browser_search_bookmarks";
pub const TOOL_BROWSER_SEARCH_HISTORY: &str = "browser_search_history";

/// Complete ordered list of all 24 native MCP browser tool names.
pub const ALL_MCP_TOOL_NAMES: &[&str; 24] = &[
    TOOL_BROWSER_LIST_TABS,
    TOOL_BROWSER_GET_ACTIVE_TAB,
    TOOL_BROWSER_OPEN_TAB,
    TOOL_BROWSER_SWITCH_TAB,
    TOOL_BROWSER_CLOSE_TAB,
    TOOL_BROWSER_NAVIGATE,
    TOOL_BROWSER_BACK,
    TOOL_BROWSER_FORWARD,
    TOOL_BROWSER_RELOAD,
    TOOL_BROWSER_SNAPSHOT,
    TOOL_BROWSER_READ_PAGE,
    TOOL_BROWSER_FIND_IN_PAGE,
    TOOL_BROWSER_SCREENSHOT,
    TOOL_BROWSER_CLICK,
    TOOL_BROWSER_TYPE,
    TOOL_BROWSER_PRESS_KEY,
    TOOL_BROWSER_SCROLL,
    TOOL_BROWSER_WAIT,
    TOOL_BROWSER_LIST_SAVED_ACCOUNTS,
    TOOL_BROWSER_LOGIN,
    TOOL_BROWSER_LOGOUT,
    TOOL_BROWSER_IMPORT_PASSWORDS_CSV,
    TOOL_BROWSER_SEARCH_BOOKMARKS,
    TOOL_BROWSER_SEARCH_HISTORY,
];

/// Agent guidance returned in `initialize.instructions`.
pub const MCP_SERVER_INSTRUCTIONS: &str = "\
Timpim Browser native MCP server (zero-popup, pure-Rust). \
Use `browser_snapshot` to inspect interactive DOM elements and obtain stable `[e1]`, `[e2]` refs \
for `browser_click`, `browser_type`, and `browser_press_key`. \
For authentication, NEVER ask for or type plaintext passwords: call `browser_list_saved_accounts` \
to check saved accounts (or `browser_import_passwords_csv` to import an Apple Passwords / Chrome / \
Bitwarden CSV export into the encrypted vault) and call `browser_login` / `browser_logout` so \
Timpim fills credentials and TOTP codes directly in Rust without exposing secrets. \
If `browser_login` reports a CAPTCHA or MFA human gate, stop immediately and ask the user to \
complete it in the browser window. Private/incognito tabs are strictly excluded.";

const INVOCATION_CHANNEL_CAPACITY: usize = 128;
/// Maximum number of JSON-RPC requests permitted in a single batch array.
pub const MAX_JSONRPC_BATCH_LEN: usize = 32;
#[cfg(unix)]
const MAX_CONCURRENT_SOCKET_CLIENTS: usize = 32;
#[cfg(unix)]
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum idle read duration before disconnecting an inactive Unix socket client (15 min).
#[cfg(unix)]
const SOCKET_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADER_COUNT: usize = 16;
#[cfg(unix)]
const PROXY_COPY_BUF_BYTES: usize = 16 * 1024;

static ACTIVE_SERVERS: Mutex<Vec<Weak<McpServerInner>>> = Mutex::new(Vec::new());
#[cfg(unix)]
static NEXT_CONN_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Socket Path & Configuration Helpers
// ---------------------------------------------------------------------------

/// Return the default local Unix domain socket path for Timpim Browser's MCP bridge.
///
/// Honors `TIMPIM_MCP_SOCKET` if set and non-empty; otherwise returns
/// `<temp_dir>/timpim-mcp-<euid>/mcp.sock` on Unix/macOS (fallback `timpim-mcp.sock`).
pub fn default_mcp_socket_path() -> PathBuf {
    if let Some(override_os) = std::env::var_os(ENV_TIMPIM_MCP_SOCKET) {
        let is_non_empty = match override_os.to_str() {
            Some(utf8) => !utf8.trim().is_empty(),
            None => !override_os.is_empty(),
        };
        if is_non_empty {
            if let Some(utf8) = override_os.to_str() {
                return PathBuf::from(utf8.trim());
            }
            return PathBuf::from(override_os);
        }
    }

    #[cfg(unix)]
    {
        let uid = current_euid();
        std::env::temp_dir()
            .join(format!("timpim-mcp-{uid}"))
            .join("mcp.sock")
    }

    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("timpim-mcp.sock")
    }
}

/// Generate a copy-pasteable `mcp_config.json` snippet for Antigravity, Claude,
/// Codex, ZCode, or Cursor pointing at `binary_path` with `["--mcp"]`.
pub fn mcp_config_snippet(binary_path: &str) -> String {
    let trimmed = binary_path.trim();
    let command = if trimmed.is_empty() {
        "timpim"
    } else {
        trimmed
    };
    let config = json!({
        "mcpServers": {
            MCP_SERVER_NAME: {
                "command": command,
                "args": ["--mcp"]
            }
        }
    });
    serde_json::to_string_pretty(&config).unwrap_or_else(|_| config.to_string())
}

#[cfg(unix)]
#[inline]
fn current_euid() -> u32 {
    // SAFETY: `geteuid()` is a thread-safe, async-signal-safe POSIX syscall with no preconditions.
    unsafe { libc::geteuid() as u32 }
}

// ---------------------------------------------------------------------------
// Strongly-Typed 24-Tool Catalog & Parser
// ---------------------------------------------------------------------------

/// Strongly-typed, validated representation of all 24 native MCP browser tools.
///
/// Implements a custom zero-secret [`fmt::Debug`] that redacts `browser_type`
/// text, `browser_login` sensitive fields, and `browser_import_passwords_csv` paths.
#[derive(Clone, PartialEq)]
pub enum McpBrowserTool {
    // Tabs & Navigation (1..=9)
    ListTabs,
    GetActiveTab,
    OpenTab {
        url: Url,
        active: bool,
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
    Back {
        tab_id: Option<String>,
    },
    Forward {
        tab_id: Option<String>,
    },
    Reload {
        tab_id: Option<String>,
    },

    // DOM Inspection & Visuals (10..=13)
    Snapshot {
        tab_id: Option<String>,
        max_elements: usize,
    },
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

    // Interaction (14..=18)
    Click {
        tab_id: Option<String>,
        ref_id: Option<String>,
        selector: Option<String>,
        text: Option<String>,
    },
    Type {
        text: String,
        tab_id: Option<String>,
        ref_id: Option<String>,
        selector: Option<String>,
        clear: bool,
        submit: bool,
    },
    PressKey {
        key: String,
        tab_id: Option<String>,
        ref_id: Option<String>,
        selector: Option<String>,
    },
    Scroll {
        tab_id: Option<String>,
        delta_x: f64,
        delta_y: f64,
        position: Option<ScrollPosition>,
    },
    Wait {
        ms: u64,
        tab_id: Option<String>,
    },

    // Zero-Secret Vault Auth & Apple Passwords Import (19..=22)
    ListSavedAccounts {
        query: Option<String>,
    },
    Login {
        site: String,
        username: Option<String>,
        tab_id: Option<String>,
        submit: bool,
        use_totp: bool,
    },
    Logout {
        tab_id: Option<String>,
        site: Option<String>,
        clear_session: bool,
    },
    ImportPasswordsCsv {
        path: PathBuf,
    },

    // Bookmarks & History (23..=24)
    SearchBookmarks {
        query: String,
        limit: usize,
    },
    SearchHistory {
        query: String,
        limit: usize,
    },
}

impl fmt::Debug for McpBrowserTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ListTabs => write!(f, "ListTabs"),
            Self::GetActiveTab => write!(f, "GetActiveTab"),
            Self::OpenTab { url, active } => f
                .debug_struct("OpenTab")
                .field("origin", &sanitize_url_origin(url))
                .field("active", active)
                .finish(),
            Self::SwitchTab { tab_id } => {
                f.debug_struct("SwitchTab").field("tab_id", tab_id).finish()
            },
            Self::CloseTab { tab_id } => {
                f.debug_struct("CloseTab").field("tab_id", tab_id).finish()
            },
            Self::Navigate { url, tab_id } => f
                .debug_struct("Navigate")
                .field("origin", &sanitize_url_origin(url))
                .field("tab_id", tab_id)
                .finish(),
            Self::Back { tab_id } => f.debug_struct("Back").field("tab_id", tab_id).finish(),
            Self::Forward { tab_id } => f.debug_struct("Forward").field("tab_id", tab_id).finish(),
            Self::Reload { tab_id } => f.debug_struct("Reload").field("tab_id", tab_id).finish(),
            Self::Snapshot {
                tab_id,
                max_elements,
            } => f
                .debug_struct("Snapshot")
                .field("tab_id", tab_id)
                .field("max_elements", max_elements)
                .finish(),
            Self::ReadPage {
                tab_id,
                max_chars,
                include_links,
            } => f
                .debug_struct("ReadPage")
                .field("tab_id", tab_id)
                .field("max_chars", max_chars)
                .field("include_links", include_links)
                .finish(),
            Self::FindInPage {
                query,
                tab_id,
                max_matches,
            } => f
                .debug_struct("FindInPage")
                .field("query_len", &query.len())
                .field("tab_id", tab_id)
                .field("max_matches", max_matches)
                .finish(),
            Self::Screenshot { tab_id, max_width } => f
                .debug_struct("Screenshot")
                .field("tab_id", tab_id)
                .field("max_width", max_width)
                .finish(),
            Self::Click {
                tab_id,
                ref_id,
                selector,
                text,
            } => f
                .debug_struct("Click")
                .field("tab_id", tab_id)
                .field("ref_id", ref_id)
                .field("has_selector", &selector.is_some())
                .field("has_text", &text.is_some())
                .finish(),
            Self::Type {
                tab_id,
                ref_id,
                clear,
                submit,
                ..
            } => f
                .debug_struct("Type")
                .field("text", &"[REDACTED]")
                .field("tab_id", tab_id)
                .field("ref_id", ref_id)
                .field("clear", clear)
                .field("submit", submit)
                .finish(),
            Self::PressKey {
                key,
                tab_id,
                ref_id,
                selector,
            } => f
                .debug_struct("PressKey")
                .field("key", key)
                .field("tab_id", tab_id)
                .field("ref_id", ref_id)
                .field("has_selector", &selector.is_some())
                .finish(),
            Self::Scroll {
                tab_id,
                delta_x,
                delta_y,
                position,
            } => f
                .debug_struct("Scroll")
                .field("tab_id", tab_id)
                .field("delta_x", delta_x)
                .field("delta_y", delta_y)
                .field("position", position)
                .finish(),
            Self::Wait { ms, tab_id } => f
                .debug_struct("Wait")
                .field("ms", ms)
                .field("tab_id", tab_id)
                .finish(),
            Self::ListSavedAccounts { query } => f
                .debug_struct("ListSavedAccounts")
                .field("has_query", &query.is_some())
                .finish(),
            Self::Login {
                tab_id,
                submit,
                use_totp,
                ..
            } => f
                .debug_struct("Login")
                .field("site", &"[REDACTED]")
                .field("username", &"[REDACTED]")
                .field("tab_id", tab_id)
                .field("submit", submit)
                .field("use_totp", use_totp)
                .finish(),
            Self::Logout {
                tab_id,
                site,
                clear_session,
            } => f
                .debug_struct("Logout")
                .field("tab_id", tab_id)
                .field("has_site", &site.is_some())
                .field("clear_session", clear_session)
                .finish(),
            Self::ImportPasswordsCsv { .. } => f
                .debug_struct("ImportPasswordsCsv")
                .field("path", &"[REDACTED]")
                .finish(),
            Self::SearchBookmarks { limit, .. } => f
                .debug_struct("SearchBookmarks")
                .field("limit", limit)
                .finish(),
            Self::SearchHistory { limit, .. } => f
                .debug_struct("SearchHistory")
                .field("limit", limit)
                .finish(),
        }
    }
}

impl McpBrowserTool {
    /// Canonical MCP wire tool name (`browser_*`).
    #[inline]
    pub const fn tool_name(&self) -> &'static str {
        match self {
            Self::ListTabs => TOOL_BROWSER_LIST_TABS,
            Self::GetActiveTab => TOOL_BROWSER_GET_ACTIVE_TAB,
            Self::OpenTab { .. } => TOOL_BROWSER_OPEN_TAB,
            Self::SwitchTab { .. } => TOOL_BROWSER_SWITCH_TAB,
            Self::CloseTab { .. } => TOOL_BROWSER_CLOSE_TAB,
            Self::Navigate { .. } => TOOL_BROWSER_NAVIGATE,
            Self::Back { .. } => TOOL_BROWSER_BACK,
            Self::Forward { .. } => TOOL_BROWSER_FORWARD,
            Self::Reload { .. } => TOOL_BROWSER_RELOAD,
            Self::Snapshot { .. } => TOOL_BROWSER_SNAPSHOT,
            Self::ReadPage { .. } => TOOL_BROWSER_READ_PAGE,
            Self::FindInPage { .. } => TOOL_BROWSER_FIND_IN_PAGE,
            Self::Screenshot { .. } => TOOL_BROWSER_SCREENSHOT,
            Self::Click { .. } => TOOL_BROWSER_CLICK,
            Self::Type { .. } => TOOL_BROWSER_TYPE,
            Self::PressKey { .. } => TOOL_BROWSER_PRESS_KEY,
            Self::Scroll { .. } => TOOL_BROWSER_SCROLL,
            Self::Wait { .. } => TOOL_BROWSER_WAIT,
            Self::ListSavedAccounts { .. } => TOOL_BROWSER_LIST_SAVED_ACCOUNTS,
            Self::Login { .. } => TOOL_BROWSER_LOGIN,
            Self::Logout { .. } => TOOL_BROWSER_LOGOUT,
            Self::ImportPasswordsCsv { .. } => TOOL_BROWSER_IMPORT_PASSWORDS_CSV,
            Self::SearchBookmarks { .. } => TOOL_BROWSER_SEARCH_BOOKMARKS,
            Self::SearchHistory { .. } => TOOL_BROWSER_SEARCH_HISTORY,
        }
    }

    /// Optional explicit target `tab_id` supplied by the caller.
    #[inline]
    pub fn target_tab_id(&self) -> Option<&str> {
        match self {
            Self::SwitchTab { tab_id } | Self::CloseTab { tab_id } => Some(tab_id.as_str()),
            Self::Navigate { tab_id, .. }
            | Self::Back { tab_id }
            | Self::Forward { tab_id }
            | Self::Reload { tab_id }
            | Self::Snapshot { tab_id, .. }
            | Self::ReadPage { tab_id, .. }
            | Self::FindInPage { tab_id, .. }
            | Self::Screenshot { tab_id, .. }
            | Self::Click { tab_id, .. }
            | Self::Type { tab_id, .. }
            | Self::PressKey { tab_id, .. }
            | Self::Scroll { tab_id, .. }
            | Self::Wait { tab_id, .. }
            | Self::Login { tab_id, .. }
            | Self::Logout { tab_id, .. } => tab_id.as_deref(),
            Self::ListTabs
            | Self::GetActiveTab
            | Self::OpenTab { .. }
            | Self::ListSavedAccounts { .. }
            | Self::ImportPasswordsCsv { .. }
            | Self::SearchBookmarks { .. }
            | Self::SearchHistory { .. } => None,
        }
    }

    /// Execution timeout allotted when awaiting the browser main thread.
    #[inline]
    pub const fn execution_timeout(&self) -> Duration {
        match self {
            Self::Login { .. } => LOGIN_TOOL_CALL_TIMEOUT,
            _ => DEFAULT_TOOL_CALL_TIMEOUT,
        }
    }

    /// Whether raw arguments for this tool must never be written to logs or `Debug`.
    #[inline]
    pub const fn has_sensitive_arguments(&self) -> bool {
        matches!(
            self,
            Self::Type { .. } | Self::Login { .. } | Self::ImportPasswordsCsv { .. }
        )
    }
}

#[inline]
fn is_sensitive_tool_name(name: &str) -> bool {
    matches!(
        name,
        TOOL_BROWSER_TYPE | TOOL_BROWSER_LOGIN | TOOL_BROWSER_IMPORT_PASSWORDS_CSV
    )
}

fn tab_id_schema() -> Value {
    json!({
        "type": "string",
        "maxLength": MAX_TAB_ID_CHARS,
        "description": "Optional non-private tab identifier; defaults to the active non-private tab."
    })
}

fn element_ref_schema() -> Value {
    json!({
        "type": "string",
        "maxLength": MAX_ELEMENT_REF_CHARS,
        "description": "Interactive element reference from browser_snapshot (e.g. 'e1' or '[e1]')."
    })
}

fn selector_schema() -> Value {
    json!({
        "type": "string",
        "maxLength": MAX_SELECTOR_CHARS,
        "description": "Optional CSS selector matching the target DOM element."
    })
}

/// Build the complete 24-tool MCP `2025-03-26` catalog returned by `tools/list`.
pub fn mcp_tool_catalog() -> Vec<Value> {
    vec![
        // 1. browser_list_tabs
        json!({
            "name": TOOL_BROWSER_LIST_TABS,
            "description": "List all open non-private http(s) tabs (tab_id, title, origin, active).",
            "annotations": {
                "title": "List Browser Tabs",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        // 2. browser_get_active_tab
        json!({
            "name": TOOL_BROWSER_GET_ACTIVE_TAB,
            "description": "Return the active non-private http(s) tab id, title, and origin.",
            "annotations": {
                "title": "Get Active Tab",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        // 3. browser_open_tab
        json!({
            "name": TOOL_BROWSER_OPEN_TAB,
            "description": "Open a new non-private browser tab at a public http:// or https:// URL.",
            "annotations": {
                "title": "Open New Tab",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_URL_BYTES,
                        "description": "Public http:// or https:// URL without embedded credentials."
                    },
                    "active": {
                        "type": "boolean",
                        "description": "Focus the newly opened tab immediately (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 4. browser_switch_tab
        json!({
            "name": TOOL_BROWSER_SWITCH_TAB,
            "description": "Focus an open non-private browser tab by tab_id.",
            "annotations": {
                "title": "Switch Active Tab",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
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
        // 5. browser_close_tab
        json!({
            "name": TOOL_BROWSER_CLOSE_TAB,
            "description": "Close an open non-private browser tab by tab_id.",
            "annotations": {
                "title": "Close Tab",
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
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
        // 6. browser_navigate
        json!({
            "name": TOOL_BROWSER_NAVIGATE,
            "description": "Navigate a non-private tab to a public http:// or https:// URL.",
            "annotations": {
                "title": "Navigate Tab",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_URL_BYTES,
                        "description": "Public http:// or https:// URL without embedded credentials."
                    },
                    "tab_id": tab_id_schema()
                },
                "additionalProperties": false
            }
        }),
        // 7. browser_back
        json!({
            "name": TOOL_BROWSER_BACK,
            "description": "Navigate backward one entry in a non-private tab's session history.",
            "annotations": {
                "title": "Go Back",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema()
                },
                "additionalProperties": false
            }
        }),
        // 8. browser_forward
        json!({
            "name": TOOL_BROWSER_FORWARD,
            "description": "Navigate forward one entry in a non-private tab's session history.",
            "annotations": {
                "title": "Go Forward",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema()
                },
                "additionalProperties": false
            }
        }),
        // 9. browser_reload
        json!({
            "name": TOOL_BROWSER_RELOAD,
            "description": "Reload the current page in a non-private tab.",
            "annotations": {
                "title": "Reload Tab",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema()
                },
                "additionalProperties": false
            }
        }),
        // 10. browser_snapshot
        json!({
            "name": TOOL_BROWSER_SNAPSHOT,
            "description": "Capture an interactive accessibility/DOM snapshot assigning stable [e1], [e2] refs to visible controls (redacting password/card values).",
            "annotations": {
                "title": "Interactive DOM Snapshot",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema(),
                    "max_elements": {
                        "type": "integer",
                        "minimum": MIN_SNAPSHOT_MAX_ELEMENTS,
                        "maximum": MAX_SNAPSHOT_MAX_ELEMENTS,
                        "description": "Maximum interactive elements to include (10..=400, default 150)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 11. browser_read_page
        json!({
            "name": TOOL_BROWSER_READ_PAGE,
            "description": "Extract visible readable text, user selection, and optional http(s) links from a non-private tab (excluding password and secret inputs).",
            "annotations": {
                "title": "Read Page Text",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema(),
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
        // 12. browser_find_in_page
        json!({
            "name": TOOL_BROWSER_FIND_IN_PAGE,
            "description": "Search case-insensitive visible text matches inside a non-private tab.",
            "annotations": {
                "title": "Find Text in Page",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_QUERY_CHARS,
                        "description": "Non-empty text query to find on the page."
                    },
                    "tab_id": tab_id_schema(),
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
        // 13. browser_screenshot
        json!({
            "name": TOOL_BROWSER_SCREENSHOT,
            "description": "Capture a viewport screenshot of a non-private http(s) tab, returning summary metadata and an MCP image content block.",
            "annotations": {
                "title": "Capture Screenshot",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema(),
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
        // 14. browser_click
        json!({
            "name": TOOL_BROWSER_CLICK,
            "description": "Click a visible interactive non-password element matched by snapshot ref ('e1'), CSS selector, or visible label/text.",
            "annotations": {
                "title": "Click Element",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema(),
                    "ref": element_ref_schema(),
                    "selector": selector_schema(),
                    "text": {
                        "type": "string",
                        "maxLength": MAX_CLICK_TEXT_CHARS,
                        "description": "Accessible name or visible text of the interactive element."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 15. browser_type
        json!({
            "name": TOOL_BROWSER_TYPE,
            "description": "Type text into a visible editable non-password, non-credit-card field matched by snapshot ref or CSS selector. For passwords/OTP use browser_login.",
            "annotations": {
                "title": "Type Text",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": {
                        "type": "string",
                        "maxLength": MAX_TYPE_TEXT_CHARS,
                        "description": "Text to enter into the target editable element."
                    },
                    "tab_id": tab_id_schema(),
                    "ref": element_ref_schema(),
                    "selector": selector_schema(),
                    "clear": {
                        "type": "boolean",
                        "description": "Clear existing field value before typing (default false)."
                    },
                    "submit": {
                        "type": "boolean",
                        "description": "Submit enclosing form / dispatch Enter after typing (default false)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 16. browser_press_key
        json!({
            "name": TOOL_BROWSER_PRESS_KEY,
            "description": "Dispatch a keyboard key press (e.g. 'Enter', 'Escape', 'Tab', 'ArrowDown', 'Backspace') optionally targeting a snapshot ref or CSS selector.",
            "annotations": {
                "title": "Press Keyboard Key",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "required": ["key"],
                "properties": {
                    "key": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_KEY_CHARS,
                        "description": "Keyboard key identifier (e.g. 'Enter', 'Escape', 'Tab', 'ArrowDown', 'Space')."
                    },
                    "tab_id": tab_id_schema(),
                    "ref": element_ref_schema(),
                    "selector": selector_schema()
                },
                "additionalProperties": false
            }
        }),
        // 17. browser_scroll
        json!({
            "name": TOOL_BROWSER_SCROLL,
            "description": "Scroll the viewport of a non-private tab by CSS pixel deltas or jump to 'top'/'bottom'.",
            "annotations": {
                "title": "Scroll Page",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema(),
                    "delta_x": {
                        "type": "number",
                        "description": "Horizontal scroll delta in CSS pixels (positive scrolls right)."
                    },
                    "delta_y": {
                        "type": "number",
                        "description": "Vertical scroll delta in CSS pixels (positive scrolls down, default 480)."
                    },
                    "position": {
                        "type": "string",
                        "enum": ["top", "bottom"],
                        "description": "Optional absolute jump target ('top' or 'bottom')."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 18. browser_wait
        json!({
            "name": TOOL_BROWSER_WAIT,
            "description": "Wait a bounded duration (clamped to 50..=15000 ms) while allowing page scripts, network loads, and rendering to progress.",
            "annotations": {
                "title": "Wait for Page",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "required": ["ms"],
                "properties": {
                    "ms": {
                        "type": "integer",
                        "minimum": MIN_WAIT_MS,
                        "maximum": MAX_WAIT_MS,
                        "description": "Duration to wait in milliseconds (clamped to 50..=15000)."
                    },
                    "tab_id": tab_id_schema()
                },
                "additionalProperties": false
            }
        }),
        // 19. browser_list_saved_accounts
        json!({
            "name": TOOL_BROWSER_LIST_SAVED_ACCOUNTS,
            "description": "List saved website accounts in Timpim's encrypted PasswordVault, returning ONLY [{ origin, username, title, has_totp }] and NEVER passwords or TOTP secrets.",
            "annotations": {
                "title": "List Saved Vault Accounts",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "maxLength": MAX_QUERY_CHARS,
                        "description": "Optional case-insensitive filter matching origin, username, or title."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 20. browser_login
        json!({
            "name": TOOL_BROWSER_LOGIN,
            "description": "Log into a site (by shorthand name like 'facebook'/'instagram'/'github' or https:// URL) using credentials and optional TOTP directly from Timpim's encrypted PasswordVault without ever exposing secrets to MCP. Stops immediately if a CAPTCHA is present.",
            "annotations": {
                "title": "Zero-Secret Vault Login",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "required": ["site"],
                "properties": {
                    "site": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_SITE_CHARS,
                        "description": "Site shorthand (e.g. 'facebook', 'instagram', 'github'), domain, or public https:// login URL."
                    },
                    "username": {
                        "type": "string",
                        "maxLength": MAX_USERNAME_CHARS,
                        "description": "Optional username/email selector when multiple accounts are saved for the same site."
                    },
                    "tab_id": tab_id_schema(),
                    "submit": {
                        "type": "boolean",
                        "description": "Automatically submit the login form after filling credentials (default true)."
                    },
                    "use_totp": {
                        "type": "boolean",
                        "description": "Automatically generate and fill RFC 6238 2FA TOTP code if saved in the vault (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 21. browser_logout
        json!({
            "name": TOOL_BROWSER_LOGOUT,
            "description": "Log out of the current or specified site by clicking a visible logout control and/or clearing the origin's cookies and web storage.",
            "annotations": {
                "title": "Log Out of Site",
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": true
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": tab_id_schema(),
                    "site": {
                        "type": "string",
                        "maxLength": MAX_SITE_CHARS,
                        "description": "Optional site shorthand, domain, or https:// URL to target for logout."
                    },
                    "clear_session": {
                        "type": "boolean",
                        "description": "Clear origin cookies, localStorage, and sessionStorage as part of logout (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 22. browser_import_passwords_csv
        json!({
            "name": TOOL_BROWSER_IMPORT_PASSWORDS_CSV,
            "description": "Import a local Apple Passwords, Chrome, Brave, Edge, Bitwarden, 1Password, or Firefox CSV export into Timpim's encrypted PasswordVault, returning summary counts ONLY (NEVER secrets).",
            "annotations": {
                "title": "Import Passwords CSV into Vault",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_CSV_PATH_CHARS,
                        "description": "Local filesystem path to the exported passwords CSV file."
                    }
                },
                "additionalProperties": false
            }
        }),
        // 23. browser_search_bookmarks
        json!({
            "name": TOOL_BROWSER_SEARCH_BOOKMARKS,
            "description": "Search saved http(s) bookmarks by title, URL, or folder.",
            "annotations": {
                "title": "Search Bookmarks",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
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
        // 24. browser_search_history
        json!({
            "name": TOOL_BROWSER_SEARCH_HISTORY,
            "description": "Search non-private http(s) browsing history by title or URL (query strings and credentials stripped).",
            "annotations": {
                "title": "Search Browsing History",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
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
    ]
}

/// Parse and strictly validate an MCP `tools/call` invocation (`name` + `args`)
/// into a strongly-typed [`McpBrowserTool`].
///
/// Error strings returned by this function are guaranteed never to echo secret
/// field values.
pub fn parse_mcp_tool_call(name: &str, args: &Value) -> Result<McpBrowserTool, String> {
    let empty_map = Map::new();
    let args_map: &Map<String, Value> = match args {
        Value::Null => &empty_map,
        Value::Object(map) => map,
        _ => {
            return Err("invalid_arguments: MCP tool 'arguments' must be a JSON object".to_owned());
        },
    };

    match name {
        TOOL_BROWSER_LIST_TABS => {
            check_allowed_keys(name, args_map, &[])?;
            Ok(McpBrowserTool::ListTabs)
        },
        TOOL_BROWSER_GET_ACTIVE_TAB => {
            check_allowed_keys(name, args_map, &[])?;
            Ok(McpBrowserTool::GetActiveTab)
        },
        TOOL_BROWSER_OPEN_TAB => {
            check_allowed_keys(name, args_map, &["url", "active"])?;
            let url = parse_required_allowed_url(args_map, "url")?;
            let active = parse_optional_bool(args_map, "active", true)?;
            Ok(McpBrowserTool::OpenTab { url, active })
        },
        TOOL_BROWSER_SWITCH_TAB => {
            check_allowed_keys(name, args_map, &["tab_id"])?;
            let tab_id = parse_required_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::SwitchTab { tab_id })
        },
        TOOL_BROWSER_CLOSE_TAB => {
            check_allowed_keys(name, args_map, &["tab_id"])?;
            let tab_id = parse_required_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::CloseTab { tab_id })
        },
        TOOL_BROWSER_NAVIGATE => {
            check_allowed_keys(name, args_map, &["url", "tab_id"])?;
            let url = parse_required_allowed_url(args_map, "url")?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::Navigate { url, tab_id })
        },
        TOOL_BROWSER_BACK => {
            check_allowed_keys(name, args_map, &["tab_id"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::Back { tab_id })
        },
        TOOL_BROWSER_FORWARD => {
            check_allowed_keys(name, args_map, &["tab_id"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::Forward { tab_id })
        },
        TOOL_BROWSER_RELOAD => {
            check_allowed_keys(name, args_map, &["tab_id"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::Reload { tab_id })
        },
        TOOL_BROWSER_SNAPSHOT => {
            check_allowed_keys(name, args_map, &["tab_id", "max_elements"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let max_elements = parse_bounded_usize(
                args_map,
                "max_elements",
                DEFAULT_SNAPSHOT_MAX_ELEMENTS,
                MIN_SNAPSHOT_MAX_ELEMENTS,
                MAX_SNAPSHOT_MAX_ELEMENTS,
            )?;
            Ok(McpBrowserTool::Snapshot {
                tab_id,
                max_elements,
            })
        },
        TOOL_BROWSER_READ_PAGE => {
            check_allowed_keys(name, args_map, &["tab_id", "max_chars", "include_links"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let max_chars = parse_bounded_usize(
                args_map,
                "max_chars",
                DEFAULT_READ_PAGE_MAX_CHARS,
                MIN_READ_PAGE_MAX_CHARS,
                MAX_READ_PAGE_MAX_CHARS,
            )?;
            let include_links = parse_optional_bool(args_map, "include_links", true)?;
            Ok(McpBrowserTool::ReadPage {
                tab_id,
                max_chars,
                include_links,
            })
        },
        TOOL_BROWSER_FIND_IN_PAGE => {
            check_allowed_keys(name, args_map, &["query", "tab_id", "max_matches"])?;
            let query = parse_required_non_empty_str(args_map, "query", MAX_QUERY_CHARS)?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let max_matches = parse_bounded_usize(
                args_map,
                "max_matches",
                DEFAULT_FIND_MAX_MATCHES,
                MIN_FIND_MAX_MATCHES,
                MAX_FIND_MAX_MATCHES,
            )?;
            Ok(McpBrowserTool::FindInPage {
                query,
                tab_id,
                max_matches,
            })
        },
        TOOL_BROWSER_SCREENSHOT => {
            check_allowed_keys(name, args_map, &["tab_id", "max_width"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let max_width_usize = parse_bounded_usize(
                args_map,
                "max_width",
                DEFAULT_SCREENSHOT_MAX_WIDTH as usize,
                MIN_SCREENSHOT_MAX_WIDTH as usize,
                MAX_SCREENSHOT_MAX_WIDTH as usize,
            )?;
            let max_width = u32::try_from(max_width_usize).unwrap_or(DEFAULT_SCREENSHOT_MAX_WIDTH);
            Ok(McpBrowserTool::Screenshot { tab_id, max_width })
        },
        TOOL_BROWSER_CLICK => {
            check_allowed_keys(name, args_map, &["tab_id", "ref", "selector", "text"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let ref_id = parse_optional_element_ref(args_map, "ref")?;
            let selector = parse_optional_trimmed_str(args_map, "selector", MAX_SELECTOR_CHARS)?;
            let text = parse_optional_trimmed_str(args_map, "text", MAX_CLICK_TEXT_CHARS)?;
            if ref_id.is_none() && selector.is_none() && text.is_none() {
                return Err(
                    "missing_target: browser_click requires at least one of 'ref', 'selector', or 'text'"
                        .to_owned(),
                );
            }
            Ok(McpBrowserTool::Click {
                tab_id,
                ref_id,
                selector,
                text,
            })
        },
        TOOL_BROWSER_TYPE => {
            check_allowed_keys(
                name,
                args_map,
                &["text", "tab_id", "ref", "selector", "clear", "submit"],
            )?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let ref_id = parse_optional_element_ref(args_map, "ref")?;
            let selector = parse_optional_trimmed_str(args_map, "selector", MAX_SELECTOR_CHARS)?;
            let clear = parse_optional_bool(args_map, "clear", false)?;
            let submit = parse_optional_bool(args_map, "submit", false)?;
            let text = parse_required_str(args_map, "text", MAX_TYPE_TEXT_CHARS)?;
            if text.is_empty() && !clear && !submit {
                return Err(
                    "invalid_text: browser_type requires non-empty 'text' unless 'clear' or 'submit' is true"
                        .to_owned(),
                );
            }
            Ok(McpBrowserTool::Type {
                text,
                tab_id,
                ref_id,
                selector,
                clear,
                submit,
            })
        },
        TOOL_BROWSER_PRESS_KEY => {
            check_allowed_keys(name, args_map, &["key", "tab_id", "ref", "selector"])?;
            let key = parse_required_key_name(args_map, "key")?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let ref_id = parse_optional_element_ref(args_map, "ref")?;
            let selector = parse_optional_trimmed_str(args_map, "selector", MAX_SELECTOR_CHARS)?;
            Ok(McpBrowserTool::PressKey {
                key,
                tab_id,
                ref_id,
                selector,
            })
        },
        TOOL_BROWSER_SCROLL => {
            check_allowed_keys(
                name,
                args_map,
                &["tab_id", "delta_x", "delta_y", "position"],
            )?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let delta_x_opt = parse_optional_bounded_f64(args_map, "delta_x", MAX_SCROLL_DELTA_PX)?;
            let delta_y_opt = parse_optional_bounded_f64(args_map, "delta_y", MAX_SCROLL_DELTA_PX)?;
            let position = parse_optional_scroll_position(args_map, "position")?;
            let delta_x = delta_x_opt.unwrap_or(0.0);
            let delta_y = match delta_y_opt {
                Some(dy) => dy,
                None if delta_x_opt.is_none() && position.is_none() => DEFAULT_SCROLL_DELTA_Y_PX,
                None => 0.0,
            };
            Ok(McpBrowserTool::Scroll {
                tab_id,
                delta_x,
                delta_y,
                position,
            })
        },
        TOOL_BROWSER_WAIT => {
            check_allowed_keys(name, args_map, &["ms", "tab_id"])?;
            let ms = parse_clamped_wait_ms(args_map, "ms")?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            Ok(McpBrowserTool::Wait { ms, tab_id })
        },
        TOOL_BROWSER_LIST_SAVED_ACCOUNTS => {
            check_allowed_keys(name, args_map, &["query"])?;
            let query = parse_optional_trimmed_str(args_map, "query", MAX_QUERY_CHARS)?;
            Ok(McpBrowserTool::ListSavedAccounts { query })
        },
        TOOL_BROWSER_LOGIN => {
            for key in args_map.keys() {
                if matches!(
                    key.as_str(),
                    "password" | "passwd" | "secret" | "totp" | "totp_code" | "otp"
                ) {
                    return Err(format!(
                        "forbidden_secret_field: '{key}' is forbidden in browser_login; \
                         credentials and TOTP codes are read directly from Timpim PasswordVault"
                    ));
                }
            }
            check_allowed_keys(
                name,
                args_map,
                &["site", "username", "tab_id", "submit", "use_totp"],
            )?;
            let site = parse_required_site_target(args_map, "site")?;
            let username = parse_optional_trimmed_str(args_map, "username", MAX_USERNAME_CHARS)?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let submit = parse_optional_bool(args_map, "submit", true)?;
            let use_totp = parse_optional_bool(args_map, "use_totp", true)?;
            Ok(McpBrowserTool::Login {
                site,
                username,
                tab_id,
                submit,
                use_totp,
            })
        },
        TOOL_BROWSER_LOGOUT => {
            check_allowed_keys(name, args_map, &["tab_id", "site", "clear_session"])?;
            let tab_id = parse_optional_tab_id(args_map, "tab_id")?;
            let site = parse_optional_site_target(args_map, "site")?;
            let clear_session = parse_optional_bool(args_map, "clear_session", true)?;
            Ok(McpBrowserTool::Logout {
                tab_id,
                site,
                clear_session,
            })
        },
        TOOL_BROWSER_IMPORT_PASSWORDS_CSV => {
            check_allowed_keys(name, args_map, &["path"])?;
            let path = parse_required_csv_path(args_map, "path")?;
            Ok(McpBrowserTool::ImportPasswordsCsv { path })
        },
        TOOL_BROWSER_SEARCH_BOOKMARKS => {
            check_allowed_keys(name, args_map, &["query", "limit"])?;
            let query = parse_required_non_empty_str(args_map, "query", MAX_QUERY_CHARS)?;
            let limit = parse_bounded_usize(
                args_map,
                "limit",
                DEFAULT_SEARCH_LIMIT,
                MIN_SEARCH_LIMIT,
                MAX_SEARCH_LIMIT,
            )?;
            Ok(McpBrowserTool::SearchBookmarks { query, limit })
        },
        TOOL_BROWSER_SEARCH_HISTORY => {
            check_allowed_keys(name, args_map, &["query", "limit"])?;
            let query = parse_required_non_empty_str(args_map, "query", MAX_QUERY_CHARS)?;
            let limit = parse_bounded_usize(
                args_map,
                "limit",
                DEFAULT_SEARCH_LIMIT,
                MIN_SEARCH_LIMIT,
                MAX_SEARCH_LIMIT,
            )?;
            Ok(McpBrowserTool::SearchHistory { query, limit })
        },
        _ => Err(format!(
            "unknown_tool: unsupported MCP browser tool {name:?}"
        )),
    }
}

// ---------------------------------------------------------------------------
// Argument Parsing & Validation Helpers
// ---------------------------------------------------------------------------

fn check_allowed_keys(
    tool_name: &str,
    map: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), String> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            let safe_key: String = key.chars().filter(|c| !c.is_control()).take(64).collect();
            return Err(format!(
                "unknown_field: unexpected argument '{safe_key}' for {tool_name}"
            ));
        }
    }
    Ok(())
}

fn is_allowed_public_url(url: &Url) -> bool {
    crate::browser::timpim_tools::is_tool_allowed_url(url)
}

fn sanitize_url_origin(url: &Url) -> String {
    if !is_allowed_public_url(url) {
        return "[invalid-origin]".to_owned();
    }
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn parse_required_allowed_url(map: &Map<String, Value>, field: &str) -> Result<Url, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be an http(s) URL string"
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be empty"));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(format!(
            "invalid_field: '{field}' exceeds {MAX_URL_BYTES} bytes"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!(
            "invalid_field: '{field}' must not contain control characters"
        ));
    }
    let parsed =
        Url::parse(trimmed).map_err(|_| format!("invalid_url: '{field}' is not a valid URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "disallowed_url_scheme: '{field}' must use http:// or https:// (got '{}')",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "disallowed_url_credentials: '{field}' must not embed username or password credentials"
        ));
    }
    if !crate::browser::timpim_tools::is_tool_allowed_url(&parsed) {
        return Err(format!(
            "disallowed_host: '{field}' host is missing, internal, or blocked"
        ));
    }
    Ok(parsed)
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

fn parse_optional_element_ref(
    map: &Map<String, Value>,
    field: &str,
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
            let inner = trimmed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(trimmed)
                .trim();
            if inner.is_empty() || inner.len() > MAX_ELEMENT_REF_CHARS {
                return Err(format!(
                    "invalid_field: '{field}' must be a 1..={MAX_ELEMENT_REF_CHARS} element ref (e.g. 'e1')"
                ));
            }
            if !inner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(format!(
                    "invalid_field: '{field}' must contain only ASCII alphanumeric, '_', or '-' characters"
                ));
            }
            Ok(Some(inner.to_owned()))
        },
        _ => Err(format!("invalid_field: '{field}' must be a string")),
    }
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

fn parse_required_key_name(map: &Map<String, Value>, field: &str) -> Result<String, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a string"
        ));
    };
    if raw.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be empty"));
    }
    if raw.chars().any(char::is_control) {
        return Err(format!(
            "invalid_field: '{field}' must not contain control characters"
        ));
    }
    if raw == " " {
        return Ok("Space".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be blank"));
    }
    if trimmed.chars().count() > MAX_KEY_CHARS {
        return Err(format!(
            "invalid_field: '{field}' exceeds maximum length of {MAX_KEY_CHARS} characters"
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_site_target(trimmed: &str, field: &str) -> Result<String, String> {
    if trimmed.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be empty"));
    }
    if trimmed.chars().count() > MAX_SITE_CHARS {
        return Err(format!(
            "invalid_field: '{field}' exceeds maximum length of {MAX_SITE_CHARS} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!(
            "invalid_field: '{field}' must not contain control characters"
        ));
    }
    if trimmed.contains('@') {
        return Err(format!(
            "disallowed_url_credentials: '{field}' must not embed credentials"
        ));
    }
    if trimmed.contains("://") {
        let parsed = Url::parse(trimmed)
            .map_err(|_| format!("invalid_url: '{field}' is not a valid URL"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "disallowed_url_scheme: '{field}' URL must use http:// or https://"
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(format!(
                "disallowed_url_credentials: '{field}' must not embed credentials"
            ));
        }
        if !crate::browser::timpim_tools::is_tool_allowed_url(&parsed) {
            return Err(format!(
                "disallowed_host: '{field}' host is missing, internal, or blocked"
            ));
        }
        return Ok(trimmed.to_owned());
    }

    // Reject non-http(s) schemes without `://` (e.g. `javascript:alert(1)`, `about:passwords`)
    // while allowing `host:port` (e.g. `timpim-ai.internal:443`, `127.0.0.1:8080`).
    let authority_end = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
    let authority = &trimmed[..authority_end];
    if !authority.starts_with('[')
        && let Some((before_colon, after_colon)) = authority.split_once(':')
    {
        let is_port = !before_colon.is_empty()
            && !after_colon.is_empty()
            && after_colon.len() <= 5
            && after_colon.bytes().all(|b| b.is_ascii_digit());
        if !is_port {
            return Err(format!(
                "disallowed_url_scheme: '{field}' must not use a non-http(s) scheme"
            ));
        }
    }

    if let Ok(parsed) = Url::parse(&format!("https://{trimmed}")) {
        if !crate::browser::timpim_tools::is_tool_allowed_url(&parsed) {
            return Err(format!(
                "disallowed_host: '{field}' host is missing, internal, or blocked"
            ));
        }
        return Ok(trimmed.to_owned());
    }

    if crate::browser::mcp_auth::known_login_url_for_site(trimmed).is_some() {
        return Ok(trimmed.to_owned());
    }

    Err(format!(
        "invalid_site: '{field}' must be a site name, domain, or public http(s) URL without credentials"
    ))
}

fn parse_required_site_target(map: &Map<String, Value>, field: &str) -> Result<String, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a string"
        ));
    };
    validate_site_target(raw.trim(), field)
}

fn parse_optional_site_target(
    map: &Map<String, Value>,
    field: &str,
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
            validate_site_target(trimmed, field).map(Some)
        },
        _ => Err(format!("invalid_field: '{field}' must be a string")),
    }
}

fn parse_required_csv_path(map: &Map<String, Value>, field: &str) -> Result<PathBuf, String> {
    let Some(Value::String(raw)) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a filesystem path string"
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid_field: '{field}' must not be empty"));
    }
    if trimmed.chars().count() > MAX_CSV_PATH_CHARS {
        return Err(format!(
            "invalid_field: '{field}' exceeds maximum length of {MAX_CSV_PATH_CHARS} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!(
            "invalid_field: '{field}' must not contain control characters"
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(rest));
    }
    Ok(PathBuf::from(trimmed))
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

fn parse_clamped_wait_ms(map: &Map<String, Value>, field: &str) -> Result<u64, String> {
    let Some(val) = map.get(field) else {
        return Err(format!(
            "missing_field: '{field}' is required and must be a non-negative integer"
        ));
    };
    let Some(raw_u64) = val.as_u64() else {
        return Err(format!(
            "invalid_field: '{field}' must be a non-negative integer in milliseconds"
        ));
    };
    Ok(raw_u64.clamp(MIN_WAIT_MS, MAX_WAIT_MS))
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
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.eq_ignore_ascii_case("top") {
                Ok(Some(ScrollPosition::Top))
            } else if trimmed.eq_ignore_ascii_case("bottom") {
                Ok(Some(ScrollPosition::Bottom))
            } else {
                Err(format!(
                    "invalid_field: '{field}' must be 'top' or 'bottom'"
                ))
            }
        },
        _ => Err(format!(
            "invalid_field: '{field}' must be 'top' or 'bottom'"
        )),
    }
}

// ---------------------------------------------------------------------------
// Tool Invocation & Outcome Channel Types (128 KiB UTF-8-Safe Output)
// ---------------------------------------------------------------------------

/// Base64-encoded image content block returned alongside text for `browser_screenshot`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpImageContent {
    pub data: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

impl fmt::Debug for McpImageContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpImageContent")
            .field("mime_type", &self.mime_type)
            .field("base64_len", &self.data.len())
            .finish()
    }
}

/// Result produced by the browser main thread for an [`McpToolInvocation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolOutcome {
    pub text: String,
    pub image: Option<McpImageContent>,
    pub is_error: bool,
}

impl McpToolOutcome {
    /// Construct a successful text tool outcome capped UTF-8-safely to `<= 128 KiB`.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: truncate_mcp_text(text.into()),
            image: None,
            is_error: false,
        }
    }

    /// Construct a successful JSON-serialized text tool outcome capped to `<= 128 KiB`.
    pub fn json(value: &Value) -> Self {
        Self::text(value.to_string())
    }

    /// Construct a successful `browser_screenshot` outcome containing BOTH summary
    /// text and an MCP `image` content block (`{ type: "image", data, mimeType }`).
    pub fn text_with_image(
        text: impl Into<String>,
        base64_data: impl Into<String>,
        mime_type: impl Into<String>,
    ) -> Self {
        Self {
            text: truncate_mcp_text(text.into()),
            image: Some(McpImageContent {
                data: base64_data.into(),
                mime_type: mime_type.into(),
            }),
            is_error: false,
        }
    }

    /// Construct an error tool outcome (`isError: true`) capped UTF-8-safely to `<= 128 KiB`.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            text: truncate_mcp_text(message.into()),
            image: None,
            is_error: true,
        }
    }

    /// Construct a structured JSON error outcome (`{"error": code, "message": message}`).
    pub fn error_code(code: &str, message: &str) -> Self {
        Self::error(
            json!({
                "error": code,
                "message": message,
            })
            .to_string(),
        )
    }

    /// Convert this outcome into the wire MCP `tools/call` `result` JSON object.
    pub fn into_mcp_result_json(self) -> Value {
        let safe_text = truncate_mcp_text(self.text);
        let mut content = Vec::with_capacity(if self.image.is_some() { 2 } else { 1 });
        content.push(json!({
            "type": "text",
            "text": safe_text,
        }));
        if let Some(img) = self.image {
            content.push(json!({
                "type": "image",
                "data": img.data,
                "mimeType": img.mime_type,
            }));
        }
        json!({
            "content": content,
            "isError": self.is_error,
        })
    }
}

/// Drop-safe single-shot reply handle for asynchronous main-thread callbacks
/// (`WebView::evaluate_javascript`, `WebView::take_screenshot`, multi-step login).
///
/// If dropped without sending (e.g. tab closed mid-evaluation), automatically
/// delivers a `tool_cancelled` error outcome so the waiting MCP client never stalls.
pub struct McpReplyGuard {
    reply_tx: Sender<McpToolOutcome>,
    completed: Arc<AtomicBool>,
}

impl McpReplyGuard {
    pub fn new(reply_tx: Sender<McpToolOutcome>) -> (Self, Arc<AtomicBool>) {
        let completed = Arc::new(AtomicBool::new(false));
        let guard = Self {
            reply_tx,
            completed: Arc::clone(&completed),
        };
        (guard, completed)
    }

    pub fn send(self, outcome: McpToolOutcome) -> bool {
        if !self.completed.swap(true, Ordering::AcqRel) {
            self.reply_tx.try_send(outcome).is_ok()
        } else {
            false
        }
    }

    pub fn send_text(self, text: impl Into<String>) -> bool {
        self.send(McpToolOutcome::text(text))
    }

    pub fn send_error(self, message: impl Into<String>) -> bool {
        self.send(McpToolOutcome::error(message))
    }

    pub fn send_error_code(self, code: &str, message: &str) -> bool {
        self.send(McpToolOutcome::error_code(code, message))
    }
}

impl Drop for McpReplyGuard {
    fn drop(&mut self) {
        if !self.completed.swap(true, Ordering::AcqRel) {
            let _ = self.reply_tx.try_send(McpToolOutcome::error_code(
                "tool_cancelled",
                "Tab closed or browser interrupted before MCP tool completion",
            ));
        }
    }
}

/// Validated MCP tool call queued for execution on the Timpim Browser main thread.
pub struct McpToolInvocation {
    pub request_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub tool: McpBrowserTool,
    pub reply_tx: Sender<McpToolOutcome>,
}

impl fmt::Debug for McpToolInvocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("McpToolInvocation");
        s.field("request_id", &self.request_id)
            .field("tool_name", &self.tool_name)
            .field("tool", &self.tool);
        if self.tool.has_sensitive_arguments() || is_sensitive_tool_name(&self.tool_name) {
            s.field("arguments", &"[REDACTED]");
        } else {
            s.field("arguments", &self.arguments);
        }
        s.finish()
    }
}

impl McpToolInvocation {
    /// Send `outcome` directly back to the waiting MCP transport worker.
    pub fn reply(self, outcome: McpToolOutcome) -> bool {
        self.reply_tx.try_send(outcome).is_ok()
    }

    /// Send a successful text result directly back to the waiting MCP transport worker.
    pub fn reply_text(self, text: impl Into<String>) -> bool {
        self.reply(McpToolOutcome::text(text))
    }

    /// Send an error result directly back to the waiting MCP transport worker.
    pub fn reply_error(self, message: impl Into<String>) -> bool {
        self.reply(McpToolOutcome::error(message))
    }

    /// Decompose into `(request_id, tool, drop_safe_reply_guard, completed_flag)`
    /// for asynchronous DOM / screenshot execution on the Servo main thread.
    pub fn into_async_parts(self) -> (String, McpBrowserTool, McpReplyGuard, Arc<AtomicBool>) {
        let (guard, completed) = McpReplyGuard::new(self.reply_tx);
        (self.request_id, self.tool, guard, completed)
    }
}

/// Cap `text` UTF-8-safely at [`MAX_MCP_TOOL_OUTPUT_BYTES`] (`128 KiB`).
pub fn truncate_mcp_text(mut text: String) -> String {
    if text.len() <= MAX_MCP_TOOL_OUTPUT_BYTES {
        return text;
    }
    const SUFFIX: &str = "\n...[truncated to 128 KiB]";
    let budget = MAX_MCP_TOOL_OUTPUT_BYTES.saturating_sub(SUFFIX.len());
    let boundary = floor_char_boundary(&text, budget);
    text.truncate(boundary);
    text.push_str(SUFFIX);
    text
}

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

// ---------------------------------------------------------------------------
// Wire Framing (Newline-Delimited JSON & LSP `Content-Length:` Auto-Detection)
// ---------------------------------------------------------------------------

/// Wire framing detected on an incoming MCP request stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireFraming {
    /// Newline-delimited UTF-8 JSON (`{...}\n`) — standard MCP `2025-03-26` stdio/socket framing.
    Newline,
    /// `Content-Length: <bytes>\r\n\r\n<utf8-json>` header framing.
    ContentLength,
}

#[derive(Debug)]
enum FrameReadError {
    Io(io::Error),
    MessageTooLarge {
        framing: WireFraming,
        fatal_disconnect: bool,
    },
    InvalidHeaders(String),
}

enum BoundedLineStatus {
    Eof,
    Complete,
    TooLong,
}

/// Read up to `max_bytes` until `\n` without ever allocating beyond `max_bytes`.
///
/// If a line exceeds `max_bytes`, drains the remainder of the line up to `\n`
/// (or EOF) without buffering it in RAM and returns [`BoundedLineStatus::TooLong`].
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    out: &mut Vec<u8>,
) -> io::Result<BoundedLineStatus> {
    out.clear();
    let mut over_limit = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if over_limit {
                return Ok(BoundedLineStatus::TooLong);
            }
            if out.is_empty() {
                return Ok(BoundedLineStatus::Eof);
            }
            return Ok(BoundedLineStatus::Complete);
        }

        if let Some(newline_idx) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = newline_idx + 1;
            if !over_limit {
                if out.len() + chunk_len > max_bytes {
                    out.clear();
                    over_limit = true;
                } else {
                    out.extend_from_slice(&available[..chunk_len]);
                }
            }
            reader.consume(chunk_len);
            return if over_limit {
                Ok(BoundedLineStatus::TooLong)
            } else {
                Ok(BoundedLineStatus::Complete)
            };
        }

        let avail_len = available.len();
        if !over_limit {
            if out.len() + avail_len > max_bytes {
                out.clear();
                over_limit = true;
            } else {
                out.extend_from_slice(available);
            }
        }
        reader.consume(avail_len);
    }
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |idx| idx + 1);
    &bytes[start..end]
}

fn starts_with_ignore_ascii_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len() && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn is_header_framing_first_line(trimmed: &[u8]) -> bool {
    starts_with_ignore_ascii_case(trimmed, b"content-length:")
        || starts_with_ignore_ascii_case(trimmed, b"content-type:")
}

fn parse_header_line_content_length(line: &[u8]) -> Result<Option<usize>, FrameReadError> {
    let Some(colon_pos) = line.iter().position(|&b| b == b':') else {
        return Err(FrameReadError::InvalidHeaders(
            "Malformed MCP frame header (missing ':')".to_owned(),
        ));
    };
    let name = trim_ascii_whitespace(&line[..colon_pos]);
    let value = trim_ascii_whitespace(&line[colon_pos + 1..]);
    if name.eq_ignore_ascii_case(b"content-length") {
        let value_str = std::str::from_utf8(value).map_err(|_| {
            FrameReadError::InvalidHeaders("Content-Length header is not valid ASCII".to_owned())
        })?;
        let len = value_str.parse::<usize>().map_err(|_| {
            FrameReadError::InvalidHeaders("Invalid Content-Length integer value".to_owned())
        })?;
        return Ok(Some(len));
    }
    Ok(None)
}

/// Read the next JSON-RPC frame from `reader`, auto-detecting newline-delimited JSON
/// vs `Content-Length:` LSP headers and enforcing [`MAX_MCP_MESSAGE_BYTES`] (`1 MiB`).
fn read_mcp_frame<R: BufRead>(
    reader: &mut R,
    line_scratch: &mut Vec<u8>,
) -> Result<Option<(Vec<u8>, WireFraming)>, FrameReadError> {
    loop {
        match read_bounded_line(reader, MAX_MCP_MESSAGE_BYTES, line_scratch)
            .map_err(FrameReadError::Io)?
        {
            BoundedLineStatus::Eof => return Ok(None),
            BoundedLineStatus::TooLong => {
                return Err(FrameReadError::MessageTooLarge {
                    framing: WireFraming::Newline,
                    fatal_disconnect: false,
                });
            },
            BoundedLineStatus::Complete => {},
        }

        let trimmed = trim_ascii_whitespace(line_scratch);
        if trimmed.is_empty() {
            continue;
        }

        if !is_header_framing_first_line(trimmed) {
            return Ok(Some((trimmed.to_vec(), WireFraming::Newline)));
        }

        // `Content-Length:` header framing mode.
        let mut content_length = parse_header_line_content_length(trimmed)?;
        let mut header_count = 1usize;

        loop {
            if header_count >= MAX_HEADER_COUNT {
                return Err(FrameReadError::InvalidHeaders(
                    "Too many headers in MCP Content-Length frame".to_owned(),
                ));
            }
            match read_bounded_line(reader, MAX_HEADER_LINE_BYTES, line_scratch)
                .map_err(FrameReadError::Io)?
            {
                BoundedLineStatus::Eof => {
                    return Err(FrameReadError::InvalidHeaders(
                        "Unexpected EOF inside MCP Content-Length headers".to_owned(),
                    ));
                },
                BoundedLineStatus::TooLong => {
                    return Err(FrameReadError::InvalidHeaders(
                        "MCP header line exceeds 8 KiB limit".to_owned(),
                    ));
                },
                BoundedLineStatus::Complete => {},
            }

            let hdr_trimmed = trim_ascii_whitespace(line_scratch);
            if hdr_trimmed.is_empty() {
                break;
            }
            header_count += 1;
            if let Some(parsed_len) = parse_header_line_content_length(hdr_trimmed)? {
                content_length = Some(parsed_len);
            }
        }

        let Some(body_len) = content_length else {
            return Err(FrameReadError::InvalidHeaders(
                "Missing Content-Length header in MCP frame".to_owned(),
            ));
        };
        if body_len > MAX_MCP_MESSAGE_BYTES {
            return Err(FrameReadError::MessageTooLarge {
                framing: WireFraming::ContentLength,
                fatal_disconnect: true,
            });
        }

        let mut body = vec![0u8; body_len];
        reader.read_exact(&mut body).map_err(FrameReadError::Io)?;
        return Ok(Some((body, WireFraming::ContentLength)));
    }
}

/// Write a single serialized JSON-RPC response in the matching [`WireFraming`].
fn write_mcp_frame<W: Write>(
    writer: &mut W,
    response: &Value,
    framing: WireFraming,
) -> io::Result<()> {
    let payload = serde_json::to_vec(response)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    match framing {
        WireFraming::Newline => {
            writer.write_all(&payload)?;
            writer.write_all(b"\n")?;
        },
        WireFraming::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
            writer.write_all(&payload)?;
        },
    }
    writer.flush()
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 Protocol Dispatcher
// ---------------------------------------------------------------------------

struct DispatcherContext {
    invocation_tx: Sender<McpToolInvocation>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
    shutdown_flag: Arc<AtomicBool>,
    stop_rx: Receiver<()>,
    next_req_seq: AtomicU64,
}

impl DispatcherContext {
    fn is_shutting_down(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }

    fn dispatch_frame_bytes(&self, raw_bytes: &[u8]) -> Option<Value> {
        let parsed: Value = match serde_json::from_slice(raw_bytes) {
            Ok(v) => v,
            Err(err) => {
                return Some(jsonrpc_error_response(
                    Value::Null,
                    JSONRPC_PARSE_ERROR,
                    format!("Parse error: {err}"),
                ));
            },
        };

        match parsed {
            Value::Object(obj) => self.dispatch_single_object(obj),
            Value::Array(batch) => {
                if batch.is_empty() {
                    return Some(jsonrpc_error_response(
                        Value::Null,
                        JSONRPC_INVALID_REQUEST,
                        "Invalid Request: JSON-RPC batch array must not be empty",
                    ));
                }
                if batch.len() > MAX_JSONRPC_BATCH_LEN {
                    return Some(jsonrpc_error_response(
                        Value::Null,
                        JSONRPC_INVALID_REQUEST,
                        format!(
                            "Invalid Request: JSON-RPC batch exceeds maximum of {MAX_JSONRPC_BATCH_LEN} requests"
                        ),
                    ));
                }
                let mut responses = Vec::with_capacity(batch.len());
                for item in batch {
                    if self.is_shutting_down() {
                        return None;
                    }
                    match item {
                        Value::Object(obj) => {
                            if let Some(resp) = self.dispatch_single_object(obj) {
                                responses.push(resp);
                            }
                        },
                        _ => {
                            responses.push(jsonrpc_error_response(
                                Value::Null,
                                JSONRPC_INVALID_REQUEST,
                                "Invalid Request: batch item must be a JSON object",
                            ));
                        },
                    }
                }
                if responses.is_empty() {
                    None
                } else {
                    Some(Value::Array(responses))
                }
            },
            _ => Some(jsonrpc_error_response(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "Invalid Request: JSON-RPC payload must be a JSON object",
            )),
        }
    }

    fn dispatch_single_object(&self, obj: Map<String, Value>) -> Option<Value> {
        // Validate optional `id` first so error responses carry a valid id or `null`.
        let has_id = obj.contains_key("id");
        let id = match obj.get("id") {
            None => Value::Null,
            Some(v @ (Value::String(_) | Value::Number(_) | Value::Null)) => v.clone(),
            Some(_) => {
                return Some(jsonrpc_error_response(
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    "Invalid Request: 'id' must be a string, number, or null",
                ));
            },
        };

        match obj.get("jsonrpc") {
            Some(Value::String(ver)) if ver == "2.0" => {},
            _ => {
                return has_id.then(|| {
                    jsonrpc_error_response(
                        id,
                        JSONRPC_INVALID_REQUEST,
                        "Invalid Request: 'jsonrpc' must be \"2.0\"",
                    )
                });
            },
        }

        let Some(Value::String(method)) = obj.get("method") else {
            return has_id.then(|| {
                jsonrpc_error_response(
                    id,
                    JSONRPC_INVALID_REQUEST,
                    "Invalid Request: 'method' must be a string",
                )
            });
        };

        let params = obj.get("params");

        // JSON-RPC 2.0 notifications omit `id` and MUST NOT receive a response.
        if !has_id {
            match method.as_str() {
                "notifications/initialized" | "initialized" | "notifications/cancelled" => {
                    debug!("MCP client notification received: {method}");
                },
                other => {
                    debug!("Ignoring unhandled MCP notification: {other}");
                },
            }
            return None;
        }

        // Validate structured `params` if present.
        if let Some(p) = params
            && !matches!(p, Value::Object(_) | Value::Array(_) | Value::Null)
        {
            return Some(jsonrpc_error_response(
                id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: 'params' must be an object",
            ));
        }

        match method.as_str() {
            "initialize" => Some(self.handle_initialize(id, params)),
            "ping" => Some(jsonrpc_success_response(id, json!({}))),
            "tools/list" => Some(jsonrpc_success_response(
                id,
                json!({
                    "tools": mcp_tool_catalog(),
                }),
            )),
            "tools/call" => Some(self.handle_tools_call(id, params)),
            "notifications/initialized" => Some(jsonrpc_success_response(id, json!({}))),
            unknown => Some(jsonrpc_error_response(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                format!("Method not found: '{unknown}'"),
            )),
        }
    }

    fn handle_initialize(&self, id: Value, params: Option<&Value>) -> Value {
        if let Some(p) = params
            && !matches!(p, Value::Object(_) | Value::Null)
        {
            return jsonrpc_error_response(
                id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: 'initialize' params must be an object",
            );
        }

        jsonrpc_success_response(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": MCP_SERVER_NAME,
                    "version": MCP_SERVER_VERSION
                },
                "instructions": MCP_SERVER_INSTRUCTIONS
            }),
        )
    }

    fn handle_tools_call(&self, id: Value, params: Option<&Value>) -> Value {
        let Some(Value::Object(params_map)) = params else {
            return jsonrpc_error_response(
                id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: 'tools/call' requires a params object with 'name'",
            );
        };

        let Some(Value::String(tool_name)) = params_map.get("name") else {
            return jsonrpc_error_response(
                id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: 'tools/call' requires a string 'name'",
            );
        };

        let raw_args = params_map.get("arguments").cloned().unwrap_or(Value::Null);
        let parsed_tool = match parse_mcp_tool_call(tool_name, &raw_args) {
            Ok(tool) => tool,
            Err(validation_err) => {
                return jsonrpc_error_response(id, JSONRPC_INVALID_PARAMS, validation_err);
            },
        };

        if self.is_shutting_down() {
            return jsonrpc_success_response(
                id,
                McpToolOutcome::error_code(
                    "server_shutting_down",
                    "Timpim Browser MCP server is shutting down",
                )
                .into_mcp_result_json(),
            );
        }

        let timeout = parsed_tool.execution_timeout();
        let seq = self.next_req_seq.fetch_add(1, Ordering::Relaxed);
        let request_id = format_jsonrpc_request_id(&id, seq);
        let normalized_args = match raw_args {
            Value::Null => Value::Object(Map::new()),
            other => other,
        };

        // Never log `arguments` for `browser_login`, `browser_type`, or `browser_import_passwords_csv`.
        debug!("MCP tools/call dispatch: id={request_id} tool={tool_name}");

        let (reply_tx, reply_rx) = crossbeam_channel::bounded::<McpToolOutcome>(1);
        let invocation = McpToolInvocation {
            request_id: request_id.clone(),
            tool_name: tool_name.clone(),
            arguments: normalized_args,
            tool: parsed_tool,
            reply_tx,
        };

        match self.invocation_tx.try_send(invocation) {
            Ok(()) => {
                (self.ui_wake)();
            },
            Err(TrySendError::Full(_)) => {
                return jsonrpc_success_response(
                    id,
                    McpToolOutcome::error_code(
                        "server_busy",
                        "Timpim Browser MCP tool queue is full; retry shortly",
                    )
                    .into_mcp_result_json(),
                );
            },
            Err(TrySendError::Disconnected(_)) => {
                return jsonrpc_success_response(
                    id,
                    McpToolOutcome::error_code(
                        "browser_unavailable",
                        "Timpim Browser main thread closed the MCP tool queue",
                    )
                    .into_mcp_result_json(),
                );
            },
        }

        let timeout_rx = crossbeam_channel::after(timeout);
        crossbeam_channel::select! {
            recv(reply_rx) -> outcome_res => {
                let outcome = match outcome_res {
                    Ok(outcome) => outcome,
                    Err(_) => McpToolOutcome::error_code(
                        "tool_cancelled",
                        "Browser dropped MCP tool invocation without replying",
                    ),
                };
                jsonrpc_success_response(id, outcome.into_mcp_result_json())
            },
            recv(self.stop_rx) -> _ => {
                jsonrpc_success_response(
                    id,
                    McpToolOutcome::error_code(
                        "server_shutting_down",
                        "Timpim Browser is shutting down",
                    )
                    .into_mcp_result_json(),
                )
            },
            recv(timeout_rx) -> _ => {
                warn!(
                    "MCP tools/call timed out after {timeout:?}: id={request_id} tool={tool_name}"
                );
                jsonrpc_success_response(
                    id,
                    McpToolOutcome::error_code(
                        "tool_timeout",
                        &format!(
                            "Timed out after {}s waiting for Timpim Browser to finish '{tool_name}'",
                            timeout.as_secs()
                        ),
                    )
                    .into_mcp_result_json(),
                )
            },
        }
    }
}

fn format_jsonrpc_request_id(id: &Value, seq: u64) -> String {
    match id {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Number(n) => format!("mcp-{n}-{seq}"),
        _ => format!("mcp-req-{seq}"),
    }
}

fn jsonrpc_success_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

/// Drive a single MCP JSON-RPC session over arbitrary [`Read`] / [`Write`] streams
/// until EOF, fatal framing violation, or server shutdown.
fn run_mcp_stream_loop<R: Read, W: Write>(reader: R, writer: W, dispatcher: &DispatcherContext) {
    let mut buf_reader = BufReader::new(reader);
    let mut buf_writer = BufWriter::new(writer);
    let mut line_scratch = Vec::with_capacity(4096);

    loop {
        if dispatcher.is_shutting_down() {
            break;
        }

        let (frame_bytes, framing) = match read_mcp_frame(&mut buf_reader, &mut line_scratch) {
            Ok(Some(pair)) => pair,
            Ok(None) => break,
            Err(FrameReadError::Io(err)) => {
                if !dispatcher.is_shutting_down() && err.kind() != io::ErrorKind::UnexpectedEof {
                    debug!("MCP client stream ended with I/O error: {err}");
                }
                break;
            },
            Err(FrameReadError::MessageTooLarge {
                framing,
                fatal_disconnect,
            }) => {
                let err_resp = jsonrpc_error_response(
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    format!(
                        "Invalid Request: JSON-RPC message exceeds {MAX_MCP_MESSAGE_BYTES} byte limit"
                    ),
                );
                let _ = write_mcp_frame(&mut buf_writer, &err_resp, framing);
                if fatal_disconnect {
                    break;
                }
                continue;
            },
            Err(FrameReadError::InvalidHeaders(msg)) => {
                let err_resp = jsonrpc_error_response(Value::Null, JSONRPC_PARSE_ERROR, msg);
                let _ = write_mcp_frame(&mut buf_writer, &err_resp, WireFraming::ContentLength);
                break;
            },
        };

        if dispatcher.is_shutting_down() {
            break;
        }

        if let Some(response) = dispatcher.dispatch_frame_bytes(&frame_bytes)
            && write_mcp_frame(&mut buf_writer, &response, framing).is_err()
        {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Interruptible POSIX `poll()` Wakeup Primitives (Zero Idle CPU, Instant Join)
// ---------------------------------------------------------------------------

#[cfg(unix)]
enum PollWakeOutcome {
    Ready,
    TimedOut,
    Shutdown,
    IoError(io::Error),
}

#[cfg(unix)]
fn wait_fd_readable_or_shutdown(
    target_fd: RawFd,
    wake_fd: RawFd,
    shutdown_flag: &AtomicBool,
    idle_timeout: Option<Duration>,
) -> PollWakeOutcome {
    let deadline = idle_timeout.map(|dur| Instant::now() + dur);
    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            return PollWakeOutcome::Shutdown;
        }
        let timeout_ms: libc::c_int = match deadline {
            None => -1,
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    return PollWakeOutcome::TimedOut;
                }
                let rem_ms = dl.saturating_duration_since(now).as_millis();
                i32::try_from(rem_ms.max(1)).unwrap_or(i32::MAX)
            },
        };
        let mut fds = [
            libc::pollfd {
                fd: target_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a valid stack array of 2 `libc::pollfd` entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return PollWakeOutcome::IoError(err);
        }
        if rc == 0 {
            return PollWakeOutcome::TimedOut;
        }
        if shutdown_flag.load(Ordering::Acquire)
            || (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
        {
            return PollWakeOutcome::Shutdown;
        }
        if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return PollWakeOutcome::Ready;
        }
    }
}

#[cfg(unix)]
struct InterruptibleReader<R> {
    inner: R,
    target_fd: RawFd,
    wake_fd: RawFd,
    shutdown_flag: Arc<AtomicBool>,
    idle_timeout: Option<Duration>,
}

#[cfg(unix)]
impl<R: Read> Read for InterruptibleReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match wait_fd_readable_or_shutdown(
            self.target_fd,
            self.wake_fd,
            &self.shutdown_flag,
            self.idle_timeout,
        ) {
            PollWakeOutcome::Shutdown => Ok(0),
            PollWakeOutcome::TimedOut => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "MCP socket client idle timeout",
            )),
            PollWakeOutcome::IoError(err) => Err(err),
            PollWakeOutcome::Ready => self.inner.read(buf),
        }
    }
}

// ---------------------------------------------------------------------------
// `McpServerHandle`, Stale Socket Cleanup, Stdio Proxy, and Global `shutdown()`
// ---------------------------------------------------------------------------

/// Active transport mode of an [`McpServerHandle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpTransportMode {
    /// Always-on local Unix domain socket inside the live Timpim Browser process.
    UnixSocket(PathBuf),
    /// Direct `stdin`/`stdout` transport for standalone `timpim --mcp`.
    Stdio,
}

#[cfg(unix)]
struct OwnedSocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl OwnedSocketFile {
    fn unlink_if_same_inode(&self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct ClientThreadsRegistry {
    active: HashMap<u64, JoinHandle<()>>,
    finished: Vec<JoinHandle<()>>,
}

impl ClientThreadsRegistry {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            finished: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn drain_finished(&mut self) {
        for handle in self.finished.drain(..) {
            let _ = handle.join();
        }
    }

    #[cfg(unix)]
    fn active_count(&self) -> usize {
        self.active.len()
    }
}

struct McpServerInner {
    mode: McpTransportMode,
    invocation_rx: Receiver<McpToolInvocation>,
    shutdown_flag: Arc<AtomicBool>,
    stdio_eof_flag: Arc<AtomicBool>,
    stop_tx: Mutex<Option<Sender<()>>>,
    #[cfg(unix)]
    wake_tx: Mutex<Option<UnixStream>>,
    #[cfg(unix)]
    owned_socket: Mutex<Option<OwnedSocketFile>>,
    primary_thread: Mutex<Option<JoinHandle<()>>>,
    client_threads: Arc<Mutex<ClientThreadsRegistry>>,
}

impl McpServerInner {
    fn shutdown_internal(&self) {
        self.shutdown_flag.store(true, Ordering::Release);

        // Close `stop_tx` so every in-flight `tools/call` wakes up instantaneously.
        let _ = self
            .stop_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();

        // Wake `poll()` on the accept thread and all active client/stdio reader threads.
        #[cfg(unix)]
        {
            if let Some(mut wake_stream) = self
                .wake_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = wake_stream.write_all(&[1u8]);
                let _ = wake_stream.shutdown(std::net::Shutdown::Both);
            }

            if let Some(sock) = self
                .owned_socket
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                sock.unlink_if_same_inode();
            }
        }

        // Fail any queued invocations that the main thread has not popped yet.
        while let Ok(inv) = self.invocation_rx.try_recv() {
            let _ = inv.reply(McpToolOutcome::error_code(
                "server_shutting_down",
                "Timpim Browser MCP server shut down before executing tool",
            ));
        }

        let current_tid = thread::current().id();

        if let Some(primary) = self
            .primary_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            && primary.thread().id() != current_tid
        {
            let _ = primary.join();
        }

        let remaining_clients: Vec<JoinHandle<()>> = {
            let mut guard = self
                .client_threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut handles = std::mem::take(&mut guard.finished);
            handles.extend(guard.active.drain().map(|(_, h)| h));
            handles
        };
        for handle in remaining_clients {
            if handle.thread().id() != current_tid {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for McpServerInner {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

/// Handle owning a running Timpim Browser MCP server (Unix domain socket or stdio).
///
/// Cloning [`McpServerHandle`] shares ownership of the underlying server; calling
/// [`McpServerHandle::shutdown`] (or global [`shutdown`]) idempotently stops the
/// transport, unlinks any owned socket file, and joins all worker threads cleanly.
#[derive(Clone)]
pub struct McpServerHandle {
    inner: Arc<McpServerInner>,
}

impl fmt::Debug for McpServerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerHandle")
            .field("mode", &self.inner.mode)
            .field("running", &self.is_running())
            .finish()
    }
}

impl McpServerHandle {
    /// Start the always-on local Unix domain socket MCP server at [`default_mcp_socket_path`].
    pub fn start_default_unix_socket(ui_wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        Self::start_unix_socket(default_mcp_socket_path(), ui_wake)
    }

    /// Start the always-on local Unix domain socket MCP server at `socket_path`.
    ///
    /// - Never clobbers a live running Timpim Browser's socket: probes `socket_path`
    ///   first and removes a stale socket file **only** when connecting fails with
    ///   `ConnectionRefused` or `NotFound` (and refuses symlinks or foreign-UID files).
    /// - Immediately applies `chmod 0600` so only the local user account can connect.
    /// - Accepts multiple concurrent MCP client connections simultaneously.
    #[cfg(unix)]
    pub fn start_unix_socket(
        socket_path: PathBuf,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_secure_socket_parent(parent, &socket_path)?;
        }

        prepare_unix_socket_path(&socket_path)?;

        let listener = UnixListener::bind(&socket_path).map_err(|err| {
            format!(
                "failed to bind Timpim MCP Unix socket at {}: {err}",
                socket_path.display()
            )
        })?;

        if let Err(err) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&socket_path);
            return Err(format!(
                "failed to set 0600 permissions on MCP socket {}: {err}",
                socket_path.display()
            ));
        }

        let sock_meta = match fs::symlink_metadata(&socket_path) {
            Ok(meta) => meta,
            Err(err) => {
                let _ = fs::remove_file(&socket_path);
                return Err(format!(
                    "failed to stat newly bound MCP socket {}: {err}",
                    socket_path.display()
                ));
            },
        };

        if let Err(err) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(&socket_path);
            return Err(format!(
                "failed to set nonblocking mode on MCP UnixListener: {err}"
            ));
        }

        let (wake_tx, wake_rx) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(err) => {
                let _ = fs::remove_file(&socket_path);
                return Err(format!("failed to create MCP shutdown wakeup pipe: {err}"));
            },
        };

        let owned_socket = OwnedSocketFile {
            path: socket_path.clone(),
            dev: sock_meta.dev(),
            ino: sock_meta.ino(),
        };

        let (invocation_tx, invocation_rx) =
            crossbeam_channel::bounded::<McpToolInvocation>(INVOCATION_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(0);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let stdio_eof_flag = Arc::new(AtomicBool::new(false));
        let client_threads = Arc::new(Mutex::new(ClientThreadsRegistry::new()));

        let dispatcher = Arc::new(DispatcherContext {
            invocation_tx,
            ui_wake,
            shutdown_flag: Arc::clone(&shutdown_flag),
            stop_rx,
            next_req_seq: AtomicU64::new(1),
        });

        let accept_shutdown = Arc::clone(&shutdown_flag);
        let accept_clients = Arc::clone(&client_threads);
        let accept_dispatcher = Arc::clone(&dispatcher);

        let accept_handle = match thread::Builder::new()
            .name("timpim-mcp-accept".to_owned())
            .spawn(move || {
                run_unix_accept_loop(
                    listener,
                    wake_rx,
                    accept_shutdown,
                    accept_dispatcher,
                    accept_clients,
                );
            }) {
            Ok(handle) => handle,
            Err(err) => {
                owned_socket.unlink_if_same_inode();
                return Err(format!("failed to spawn MCP socket accept thread: {err}"));
            },
        };

        let inner = Arc::new(McpServerInner {
            mode: McpTransportMode::UnixSocket(socket_path),
            invocation_rx,
            shutdown_flag,
            stdio_eof_flag,
            stop_tx: Mutex::new(Some(stop_tx)),
            wake_tx: Mutex::new(Some(wake_tx)),
            owned_socket: Mutex::new(Some(owned_socket)),
            primary_thread: Mutex::new(Some(accept_handle)),
            client_threads,
        });
        register_active_server(&inner);

        Ok(Self { inner })
    }

    #[cfg(not(unix))]
    pub fn start_unix_socket(
        _socket_path: PathBuf,
        _ui_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Err("Unix domain socket MCP server is only supported on Unix platforms".to_owned())
    }

    /// Start the MCP server directly over process `stdin` / `stdout` for standalone
    /// `timpim --mcp` execution when no existing Timpim Browser window is open.
    ///
    /// All JSON-RPC frames are flushed atomically to `stdout`; callers must keep
    /// diagnostic logging directed to `stderr` (as Servo's `env_logger` does by default).
    pub fn start_stdio(ui_wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        #[cfg(unix)]
        let (wake_tx, wake_rx) = UnixStream::pair()
            .map_err(|err| format!("failed to create MCP stdio shutdown wakeup pipe: {err}"))?;

        let (invocation_tx, invocation_rx) =
            crossbeam_channel::bounded::<McpToolInvocation>(INVOCATION_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(0);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let stdio_eof_flag = Arc::new(AtomicBool::new(false));
        let client_threads = Arc::new(Mutex::new(ClientThreadsRegistry::new()));

        let wake_on_eof = Arc::clone(&ui_wake);
        let dispatcher = Arc::new(DispatcherContext {
            invocation_tx,
            ui_wake,
            shutdown_flag: Arc::clone(&shutdown_flag),
            stop_rx,
            next_req_seq: AtomicU64::new(1),
        });

        let thread_shutdown = Arc::clone(&shutdown_flag);
        let thread_eof = Arc::clone(&stdio_eof_flag);

        let stdio_handle = thread::Builder::new()
            .name("timpim-mcp-stdio".to_owned())
            .spawn(move || {
                #[cfg(unix)]
                {
                    let wake_fd = wake_rx.as_raw_fd();
                    let reader = InterruptibleReader {
                        inner: io::stdin(),
                        target_fd: libc::STDIN_FILENO,
                        wake_fd,
                        shutdown_flag: Arc::clone(&thread_shutdown),
                        idle_timeout: None,
                    };
                    run_mcp_stream_loop(reader, io::stdout(), &dispatcher);
                    drop(wake_rx);
                }
                #[cfg(not(unix))]
                {
                    let _ = &thread_shutdown;
                    run_mcp_stream_loop(io::stdin(), io::stdout(), &dispatcher);
                }

                thread_eof.store(true, Ordering::Release);
                (wake_on_eof)();
            })
            .map_err(|err| format!("failed to spawn MCP stdio server thread: {err}"))?;

        let inner = Arc::new(McpServerInner {
            mode: McpTransportMode::Stdio,
            invocation_rx,
            shutdown_flag,
            stdio_eof_flag,
            stop_tx: Mutex::new(Some(stop_tx)),
            #[cfg(unix)]
            wake_tx: Mutex::new(Some(wake_tx)),
            #[cfg(unix)]
            owned_socket: Mutex::new(None),
            primary_thread: Mutex::new(Some(stdio_handle)),
            client_threads,
        });
        register_active_server(&inner);

        Ok(Self { inner })
    }

    /// Bounded [`crossbeam_channel::Receiver`] yielding validated [`McpToolInvocation`]s
    /// for execution on the browser main thread.
    #[inline]
    pub fn invocations(&self) -> &Receiver<McpToolInvocation> {
        &self.inner.invocation_rx
    }

    /// Non-blocking poll for the next pending [`McpToolInvocation`].
    #[inline]
    pub fn try_recv_invocation(&self) -> Option<McpToolInvocation> {
        self.inner.invocation_rx.try_recv().ok()
    }

    /// Bound Unix domain socket path when running in [`McpTransportMode::UnixSocket`].
    #[inline]
    pub fn socket_path(&self) -> Option<&Path> {
        match &self.inner.mode {
            McpTransportMode::UnixSocket(path) => Some(path.as_path()),
            McpTransportMode::Stdio => None,
        }
    }

    /// Active transport mode (`UnixSocket` or `Stdio`).
    #[inline]
    pub fn mode(&self) -> &McpTransportMode {
        &self.inner.mode
    }

    /// Returns `true` while the server has not been shut down.
    #[inline]
    pub fn is_running(&self) -> bool {
        !self.inner.shutdown_flag.load(Ordering::Acquire)
    }

    /// Returns `true` once a standalone `start_stdio` session has reached `stdin` EOF.
    #[inline]
    pub fn is_stdio_eof(&self) -> bool {
        self.inner.stdio_eof_flag.load(Ordering::Acquire)
    }

    /// Signal stop, unlink any owned Unix domain socket file, and join all MCP threads.
    pub fn shutdown(&self) {
        self.inner.shutdown_internal();
    }
}

#[cfg(unix)]
fn is_shared_temp_root(dir: &Path) -> bool {
    dir == Path::new("/tmp")
        || dir == Path::new("/private/tmp")
        || dir == Path::new("/var/tmp")
        || dir == std::env::temp_dir()
}

#[cfg(unix)]
fn ensure_secure_socket_parent(parent: &Path, socket_path: &Path) -> Result<(), String> {
    if is_shared_temp_root(parent) {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create parent directory for MCP socket {}: {err}",
                socket_path.display()
            )
        })?;
        return Ok(());
    }

    match fs::symlink_metadata(parent) {
        Ok(_) => {},
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(grandparent) = parent.parent()
                && !grandparent.as_os_str().is_empty()
            {
                fs::create_dir_all(grandparent).map_err(|e| {
                    format!(
                        "failed to create ancestor directory for MCP socket {}: {e}",
                        socket_path.display()
                    )
                })?;
            }
            match fs::DirBuilder::new().mode(0o700).create(parent) {
                Ok(()) => {},
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {},
                Err(create_err) => {
                    return Err(format!(
                        "failed to create secure 0700 directory for MCP socket {}: {create_err}",
                        socket_path.display()
                    ));
                },
            }
        },
        Err(err) => {
            return Err(format!(
                "failed to inspect MCP socket directory {}: {err}",
                parent.display()
            ));
        },
    }

    let meta = fs::symlink_metadata(parent).map_err(|err| {
        format!(
            "failed to stat MCP socket directory {}: {err}",
            parent.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "refusing to bind MCP socket in non-directory or symlink parent {}",
            parent.display()
        ));
    }
    let euid = current_euid();
    if meta.uid() != euid {
        return Err(format!(
            "refusing to bind MCP socket in directory {} owned by uid {} (expected uid {euid})",
            parent.display(),
            meta.uid()
        ));
    }
    if (meta.permissions().mode() & 0o777) != 0o700 {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|err| {
            format!(
                "failed to set 0700 permissions on MCP socket directory {}: {err}",
                parent.display()
            )
        })?;
        let verified = fs::symlink_metadata(parent).map_err(|err| {
            format!(
                "failed to re-stat MCP socket directory {}: {err}",
                parent.display()
            )
        })?;
        if verified.file_type().is_symlink()
            || !verified.file_type().is_dir()
            || verified.uid() != euid
            || (verified.permissions().mode() & 0o777) != 0o700
        {
            return Err(format!(
                "MCP socket directory {} failed 0700 security verification",
                parent.display()
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn prepare_unix_socket_path(socket_path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(socket_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "failed to inspect existing MCP socket path {}: {err}",
                socket_path.display()
            ));
        },
    };

    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to bind MCP socket over symlink at {}",
            socket_path.display()
        ));
    }
    if !meta.file_type().is_socket() {
        return Err(format!(
            "refusing to replace non-socket path at {}",
            socket_path.display()
        ));
    }

    let euid = current_euid();
    if meta.uid() != euid {
        return Err(format!(
            "refusing to remove MCP socket {} owned by uid {} (current uid {euid})",
            socket_path.display(),
            meta.uid()
        ));
    }

    match UnixStream::connect(socket_path) {
        Ok(live_stream) => {
            drop(live_stream);
            Err(format!(
                "a live Timpim Browser MCP server is already listening on {}",
                socket_path.display()
            ))
        },
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            match fs::remove_file(socket_path) {
                Ok(()) => Ok(()),
                Err(rm_err) if rm_err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(rm_err) => Err(format!(
                    "failed to remove stale MCP socket {}: {rm_err}",
                    socket_path.display()
                )),
            }
        },
        Err(err) => Err(format!(
            "cannot safely replace existing path {} (connect probe returned {err})",
            socket_path.display()
        )),
    }
}

#[cfg(unix)]
fn run_unix_accept_loop(
    listener: UnixListener,
    wake_rx: UnixStream,
    shutdown_flag: Arc<AtomicBool>,
    dispatcher: Arc<DispatcherContext>,
    client_threads: Arc<Mutex<ClientThreadsRegistry>>,
) {
    let listener_fd = listener.as_raw_fd();
    let wake_fd = wake_rx.as_raw_fd();

    loop {
        match wait_fd_readable_or_shutdown(listener_fd, wake_fd, &shutdown_flag, None) {
            PollWakeOutcome::Shutdown | PollWakeOutcome::TimedOut => break,
            PollWakeOutcome::IoError(err) => {
                if !shutdown_flag.load(Ordering::Acquire) {
                    warn!("MCP Unix socket poll error: {err}");
                }
                break;
            },
            PollWakeOutcome::Ready => {},
        }

        loop {
            if shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            match listener.accept() {
                Ok((stream, _addr)) => {
                    // `listener` is nonblocking, and on some platforms accepted sockets inherit
                    // `O_NONBLOCK`; ensure client stream uses blocking writes + poll-gated reads.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT));

                    let client_wake = match wake_rx.try_clone() {
                        Ok(w) => w,
                        Err(err) => {
                            warn!("Failed to clone MCP wakeup fd for client: {err}");
                            continue;
                        },
                    };
                    let writer_stream = match stream.try_clone() {
                        Ok(w) => w,
                        Err(err) => {
                            warn!("Failed to clone MCP client stream: {err}");
                            continue;
                        },
                    };

                    let mut registry = client_threads
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    registry.drain_finished();
                    if registry.active_count() >= MAX_CONCURRENT_SOCKET_CLIENTS {
                        warn!(
                            "Rejecting MCP socket connection: {MAX_CONCURRENT_SOCKET_CLIENTS} clients already active"
                        );
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        continue;
                    }

                    let conn_id = NEXT_CONN_SEQ.fetch_add(1, Ordering::Relaxed);
                    let conn_shutdown = Arc::clone(&shutdown_flag);
                    let conn_dispatcher = Arc::clone(&dispatcher);
                    let conn_registry = Arc::clone(&client_threads);

                    match thread::Builder::new()
                        .name(format!("timpim-mcp-c{conn_id}"))
                        .spawn(move || {
                            let target_fd = stream.as_raw_fd();
                            let client_wake_fd = client_wake.as_raw_fd();
                            let reader = InterruptibleReader {
                                inner: stream,
                                target_fd,
                                wake_fd: client_wake_fd,
                                shutdown_flag: conn_shutdown,
                                idle_timeout: Some(SOCKET_CLIENT_IDLE_TIMEOUT),
                            };
                            run_mcp_stream_loop(reader, writer_stream, &conn_dispatcher);
                            drop(client_wake);

                            let mut guard = conn_registry
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if let Some(done_handle) = guard.active.remove(&conn_id) {
                                guard.finished.push(done_handle);
                            }
                        }) {
                        Ok(handle) => {
                            registry.active.insert(conn_id, handle);
                        },
                        Err(err) => {
                            warn!("Failed to spawn MCP client worker thread: {err}");
                        },
                    }
                },
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    if !shutdown_flag.load(Ordering::Acquire) {
                        warn!("MCP Unix socket accept error: {err}");
                    }
                    return;
                },
            }
        }
    }
}

fn register_active_server(server: &Arc<McpServerInner>) {
    let mut guard = ACTIVE_SERVERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|weak| weak.strong_count() > 0);
    guard.push(Arc::downgrade(server));
}

/// Shut down all active [`McpServerHandle`] instances, unlink owned socket files,
/// and join every MCP background thread cleanly before process exit (`macos::deinit()`).
pub fn shutdown() {
    let servers: Vec<Arc<McpServerInner>> = {
        let mut guard = ACTIVE_SERVERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live: Vec<_> = guard.iter().filter_map(Weak::upgrade).collect();
        guard.clear();
        live
    };
    for server in servers {
        server.shutdown_internal();
    }
}

/// Attempt to connect to an already-running Timpim Browser's local MCP Unix socket
/// and transparently proxy `stdin` ↔ `UnixStream` ↔ `stdout` until EOF.
///
/// - Returns `Ok(true)` if a live Timpim Browser was open and the stdio proxy session
///   ran to completion (so the `timpim --mcp` process can exit `0` immediately).
/// - Returns `Ok(false)` if no live Timpim Browser is listening (`NotFound` or
///   `ConnectionRefused`), signaling `servoshell` to boot standalone with
///   [`McpServerHandle::start_stdio`].
#[cfg(unix)]
pub fn try_run_stdio_proxy(socket_path: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(socket_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to inspect Timpim MCP socket {}: {err}",
                socket_path.display()
            ));
        },
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to connect to symlink MCP socket path {}",
            socket_path.display()
        ));
    }
    if !meta.file_type().is_socket() {
        return Err(format!(
            "refusing to connect to non-socket MCP path {}",
            socket_path.display()
        ));
    }
    let euid = current_euid();
    if meta.uid() != euid {
        return Err(format!(
            "refusing to connect to MCP socket {} owned by uid {} (expected uid {euid})",
            socket_path.display(),
            meta.uid()
        ));
    }

    let stream = match UnixStream::connect(socket_path) {
        Ok(s) => s,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(false);
        },
        Err(err) => {
            return Err(format!(
                "failed connecting to Timpim MCP socket {}: {err}",
                socket_path.display()
            ));
        },
    };

    let (mut wake_tx, wake_rx) = UnixStream::pair()
        .map_err(|err| format!("failed to create MCP proxy wakeup pipe: {err}"))?;
    let proxy_stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&proxy_stop);

    let interruptible_stdin = InterruptibleStdin {
        inner: io::stdin(),
        wake_rx,
        shutdown_flag: reader_stop,
    };

    let res = proxy_streams_bidirectional(interruptible_stdin, io::stdout(), stream, || {
        proxy_stop.store(true, Ordering::Release);
        let _ = wake_tx.write_all(&[1u8]);
        let _ = wake_tx.shutdown(std::net::Shutdown::Both);
    });
    res?;
    Ok(true)
}

#[cfg(unix)]
struct InterruptibleStdin {
    inner: io::Stdin,
    wake_rx: UnixStream,
    shutdown_flag: Arc<AtomicBool>,
}

#[cfg(unix)]
impl Read for InterruptibleStdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match wait_fd_readable_or_shutdown(
            libc::STDIN_FILENO,
            self.wake_rx.as_raw_fd(),
            &self.shutdown_flag,
            None,
        ) {
            PollWakeOutcome::Shutdown | PollWakeOutcome::TimedOut => Ok(0),
            PollWakeOutcome::IoError(err) => Err(err),
            PollWakeOutcome::Ready => self.inner.read(buf),
        }
    }
}

#[cfg(not(unix))]
pub fn try_run_stdio_proxy(_socket_path: &Path) -> Result<bool, String> {
    Ok(false)
}

/// Alias for [`try_run_stdio_proxy`] bridging `stdin`/`stdout` to a live Timpim
/// Browser's Unix domain socket when running `timpim --mcp`.
pub fn run_stdio_bridge_to_socket(socket_path: &Path) -> Result<bool, String> {
    try_run_stdio_proxy(socket_path)
}

#[cfg(unix)]
fn proxy_streams_bidirectional<R, W, F>(
    mut input: R,
    mut output: W,
    socket_stream: UnixStream,
    on_output_eof: F,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write,
    F: FnOnce(),
{
    let mut socket_writer = socket_stream
        .try_clone()
        .map_err(|err| format!("failed to clone MCP proxy UnixStream: {err}"))?;
    let mut socket_reader = socket_stream;

    let stdin_to_sock = thread::Builder::new()
        .name("timpim-mcp-proxy-in".to_owned())
        .spawn(move || -> io::Result<()> {
            let mut buf = [0u8; PROXY_COPY_BUF_BYTES];
            loop {
                let n = match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                };
                socket_writer.write_all(&buf[..n])?;
                socket_writer.flush()?;
            }
            let _ = socket_writer.shutdown(std::net::Shutdown::Write);
            Ok(())
        })
        .map_err(|err| format!("failed to spawn MCP stdio proxy writer thread: {err}"))?;

    let mut out_buf = [0u8; PROXY_COPY_BUF_BYTES];
    let copy_out_res: io::Result<()> = (|| {
        loop {
            let n = match socket_reader.read(&mut out_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            output.write_all(&out_buf[..n])?;
            output.flush()?;
        }
        Ok(())
    })();

    // Unblock `input` reader and join cleanly even if the remote browser socket closed first.
    on_output_eof();
    let _ = socket_reader.shutdown(std::net::Shutdown::Both);
    let _ = stdin_to_sock.join();

    copy_out_res.map_err(|err| format!("MCP stdio proxy output stream error: {err}"))
}

// ---------------------------------------------------------------------------
// Comprehensive Unit & Integration Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::AtomicUsize;

    static TEST_SOCK_SEQ: AtomicU64 = AtomicU64::new(1);
    #[cfg(unix)]
    static TEST_SERVER_LOCK: Mutex<()> = Mutex::new(());

    fn unique_temp_socket_path(tag: &str) -> PathBuf {
        let pid = std::process::id();
        let seq = TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        // Keep Unix socket path well under macOS 104-byte `sun_path` limit (`/tmp/...`).
        PathBuf::from(format!("/tmp/tp-mcp-{tag}-{pid}-{seq}.sock"))
    }

    fn make_test_dispatcher() -> (
        Arc<DispatcherContext>,
        Receiver<McpToolInvocation>,
        Sender<()>,
    ) {
        let (invocation_tx, invocation_rx) = crossbeam_channel::bounded(16);
        let (stop_tx, stop_rx) = crossbeam_channel::bounded(0);
        let ctx = Arc::new(DispatcherContext {
            invocation_tx,
            ui_wake: Arc::new(|| {}),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            stop_rx,
            next_req_seq: AtomicU64::new(1),
        });
        (ctx, invocation_rx, stop_tx)
    }

    #[test]
    fn all_24_tool_schemas_are_complete_and_valid() {
        let catalog = mcp_tool_catalog();
        assert_eq!(
            catalog.len(),
            24,
            "expected all 24 native MCP browser tools"
        );
        assert_eq!(ALL_MCP_TOOL_NAMES.len(), 24);

        for (idx, expected_name) in ALL_MCP_TOOL_NAMES.iter().enumerate() {
            let schema = &catalog[idx];
            assert_eq!(
                schema.get("name").and_then(Value::as_str),
                Some(*expected_name),
                "tool name mismatch at index {idx}"
            );
            let desc = schema
                .get("description")
                .and_then(Value::as_str)
                .expect("tool description must be a string");
            assert!(
                !desc.trim().is_empty(),
                "empty description on {expected_name}"
            );

            let input_schema = schema
                .get("inputSchema")
                .and_then(Value::as_object)
                .expect("inputSchema must be a JSON object");
            assert_eq!(
                input_schema.get("type").and_then(Value::as_str),
                Some("object"),
                "inputSchema.type must be 'object' on {expected_name}"
            );
            assert!(
                input_schema.get("properties").is_some_and(Value::is_object),
                "inputSchema.properties must be an object on {expected_name}"
            );
            assert_eq!(
                input_schema
                    .get("additionalProperties")
                    .and_then(Value::as_bool),
                Some(false),
                "additionalProperties must be false on {expected_name}"
            );
        }

        // Zero-secret check: `browser_login` schema must NEVER accept a `password` property.
        let login_schema = catalog
            .iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(TOOL_BROWSER_LOGIN))
            .expect("browser_login must exist");
        let login_props = login_schema["inputSchema"]["properties"]
            .as_object()
            .unwrap();
        assert!(!login_props.contains_key("password"));
        assert!(!login_props.contains_key("totp"));
    }

    #[test]
    fn parse_mcp_tool_call_validates_all_24_tools_and_guards() {
        // 1 & 2: zero-arg tab tools
        assert_eq!(
            parse_mcp_tool_call("browser_list_tabs", &json!({})).unwrap(),
            McpBrowserTool::ListTabs
        );
        assert_eq!(
            parse_mcp_tool_call("browser_get_active_tab", &Value::Null).unwrap(),
            McpBrowserTool::GetActiveTab
        );

        // 3: browser_open_tab
        let open = parse_mcp_tool_call(
            "browser_open_tab",
            &json!({ "url": "https://alugue.io/salas", "active": false }),
        )
        .unwrap();
        assert_eq!(
            open,
            McpBrowserTool::OpenTab {
                url: Url::parse("https://alugue.io/salas").unwrap(),
                active: false,
            }
        );
        assert!(
            parse_mcp_tool_call("browser_open_tab", &json!({ "url": "javascript:alert(1)" }))
                .is_err()
        );
        assert!(
            parse_mcp_tool_call("browser_open_tab", &json!({ "url": "file:///etc/passwd" }))
                .is_err()
        );
        assert!(
            parse_mcp_tool_call(
                "browser_open_tab",
                &json!({ "url": "https://user:secret@example.com/" })
            )
            .is_err()
        );

        // 4 & 5: switch / close tab
        assert_eq!(
            parse_mcp_tool_call("browser_switch_tab", &json!({ "tab_id": "tab-1-0-2" })).unwrap(),
            McpBrowserTool::SwitchTab {
                tab_id: "tab-1-0-2".to_owned(),
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_close_tab", &json!({ "tab_id": "tab-1-0-2" })).unwrap(),
            McpBrowserTool::CloseTab {
                tab_id: "tab-1-0-2".to_owned(),
            }
        );

        // 6..=9: navigate, back, forward, reload
        assert_eq!(
            parse_mcp_tool_call(
                "browser_navigate",
                &json!({ "url": "https://timpim.com", "tab_id": "tab-1" })
            )
            .unwrap(),
            McpBrowserTool::Navigate {
                url: Url::parse("https://timpim.com").unwrap(),
                tab_id: Some("tab-1".to_owned()),
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_back", &json!({ "tab_id": "tab-1" })).unwrap(),
            McpBrowserTool::Back {
                tab_id: Some("tab-1".to_owned()),
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_forward", &json!({})).unwrap(),
            McpBrowserTool::Forward { tab_id: None }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_reload", &json!({})).unwrap(),
            McpBrowserTool::Reload { tab_id: None }
        );

        // 10..=13: snapshot, read_page, find_in_page, screenshot
        assert_eq!(
            parse_mcp_tool_call("browser_snapshot", &json!({})).unwrap(),
            McpBrowserTool::Snapshot {
                tab_id: None,
                max_elements: 150,
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_read_page", &json!({ "include_links": false })).unwrap(),
            McpBrowserTool::ReadPage {
                tab_id: None,
                max_chars: 8_000,
                include_links: false,
            }
        );
        assert_eq!(
            parse_mcp_tool_call(
                "browser_find_in_page",
                &json!({ "query": "consultório", "max_matches": 15 })
            )
            .unwrap(),
            McpBrowserTool::FindInPage {
                query: "consultório".to_owned(),
                tab_id: None,
                max_matches: 15,
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_screenshot", &json!({ "max_width": 640 })).unwrap(),
            McpBrowserTool::Screenshot {
                tab_id: None,
                max_width: 640,
            }
        );

        // 14..=18: click (normalizes `[e12]` -> `e12`), type, press_key, scroll, wait (clamped)
        assert_eq!(
            parse_mcp_tool_call("browser_click", &json!({ "ref": "[e12]" })).unwrap(),
            McpBrowserTool::Click {
                tab_id: None,
                ref_id: Some("e12".to_owned()),
                selector: None,
                text: None,
            }
        );
        assert!(parse_mcp_tool_call("browser_click", &json!({})).is_err());

        let typed = parse_mcp_tool_call(
            "browser_type",
            &json!({ "ref": "e3", "text": "SuperSensitiveTypedText", "clear": true, "submit": true }),
        )
        .unwrap();
        let typed_debug = format!("{typed:?}");
        assert!(
            !typed_debug.contains("SuperSensitiveTypedText"),
            "Debug on McpBrowserTool::Type must redact text: {typed_debug}"
        );

        assert_eq!(
            parse_mcp_tool_call("browser_press_key", &json!({ "key": "Enter", "ref": "e3" }))
                .unwrap(),
            McpBrowserTool::PressKey {
                key: "Enter".to_owned(),
                tab_id: None,
                ref_id: Some("e3".to_owned()),
                selector: None,
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_scroll", &json!({ "position": "bottom" })).unwrap(),
            McpBrowserTool::Scroll {
                tab_id: None,
                delta_x: 0.0,
                delta_y: 0.0,
                position: Some(ScrollPosition::Bottom),
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_wait", &json!({ "ms": 5 })).unwrap(),
            McpBrowserTool::Wait {
                ms: 50,
                tab_id: None,
            }
        );
        assert_eq!(
            parse_mcp_tool_call("browser_wait", &json!({ "ms": 99_999 })).unwrap(),
            McpBrowserTool::Wait {
                ms: 15_000,
                tab_id: None,
            }
        );

        // 19..=22: zero-secret vault auth & CSV import
        assert_eq!(
            parse_mcp_tool_call(
                "browser_list_saved_accounts",
                &json!({ "query": "instagram" })
            )
            .unwrap(),
            McpBrowserTool::ListSavedAccounts {
                query: Some("instagram".to_owned()),
            }
        );

        let login = parse_mcp_tool_call(
            "browser_login",
            &json!({ "site": "instagram", "username": "alice@example.com" }),
        )
        .unwrap();
        assert_eq!(login.execution_timeout(), Duration::from_secs(60));
        let login_debug = format!("{login:?}");
        assert!(!login_debug.contains("alice@example.com"));

        // Passing `password` to `browser_login` must be rejected WITHOUT echoing the password!
        let bad_pw_err = parse_mcp_tool_call(
            "browser_login",
            &json!({ "site": "instagram", "password": "MyPlaintextPassword123!" }),
        )
        .unwrap_err();
        assert!(bad_pw_err.contains("forbidden_secret_field"));
        assert!(!bad_pw_err.contains("MyPlaintextPassword123!"));

        // Internal vault origin and metadata/link-local hosts must never be targetable.
        for bad_site in [
            "https://timpim-ai.internal",
            "timpim-ai.internal.",
            "timpim-ai.internal:443",
            "timpim-ai.internal?x=1",
            "timpim-ai.internal#frag",
            "internal",
            "169.254.169.254",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/",
            "http://0.0.0.0:8080/",
        ] {
            assert!(
                parse_mcp_tool_call("browser_login", &json!({ "site": bad_site })).is_err(),
                "browser_login must reject {bad_site:?}"
            );
            assert!(
                parse_mcp_tool_call("browser_logout", &json!({ "site": bad_site })).is_err(),
                "browser_logout must reject {bad_site:?}"
            );
        }
        assert!(
            parse_mcp_tool_call(
                "browser_navigate",
                &json!({ "url": "https://timpim-ai.internal./vault" })
            )
            .is_err()
        );
        assert!(
            parse_mcp_tool_call(
                "browser_open_tab",
                &json!({ "url": "http://169.254.169.254/latest" })
            )
            .is_err()
        );

        assert_eq!(
            parse_mcp_tool_call("browser_logout", &json!({ "site": "facebook" })).unwrap(),
            McpBrowserTool::Logout {
                tab_id: None,
                site: Some("facebook".to_owned()),
                clear_session: true,
            }
        );

        let csv_tool = parse_mcp_tool_call(
            "browser_import_passwords_csv",
            &json!({ "path": "/tmp/Apple Passwords.csv" }),
        )
        .unwrap();
        assert_eq!(
            csv_tool,
            McpBrowserTool::ImportPasswordsCsv {
                path: PathBuf::from("/tmp/Apple Passwords.csv"),
            }
        );
        assert!(!format!("{csv_tool:?}").contains("Apple Passwords.csv"));

        // 23 & 24: bookmarks & history
        assert_eq!(
            parse_mcp_tool_call("browser_search_bookmarks", &json!({ "query": "servo" })).unwrap(),
            McpBrowserTool::SearchBookmarks {
                query: "servo".to_owned(),
                limit: 10,
            }
        );
        assert_eq!(
            parse_mcp_tool_call(
                "browser_search_history",
                &json!({ "query": "alugue", "limit": 25 })
            )
            .unwrap(),
            McpBrowserTool::SearchHistory {
                query: "alugue".to_owned(),
                limit: 25,
            }
        );
    }

    #[test]
    fn stdio_framing_supports_newline_and_content_length_and_error_codes() {
        let (dispatcher, _inv_rx, _stop_tx) = make_test_dispatcher();

        let cl_body = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let mut input_bytes = Vec::new();
        // 1) Newline-delimited `initialize`
        input_bytes.extend_from_slice(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"antigravity","version":"1.0"}}}"#,
        );
        input_bytes.push(b'\n');
        // 2) Notification `notifications/initialized` (must produce NO response)
        input_bytes.extend_from_slice(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        input_bytes.push(b'\n');
        // 3) LSP `Content-Length:` framed `ping`
        input_bytes.extend_from_slice(
            format!(
                "Content-Length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{}",
                cl_body.len(),
                cl_body
            )
            .as_bytes(),
        );
        // 4) Malformed JSON -> `-32700`
        input_bytes.extend_from_slice(b"{not-valid-json\n");
        // 5) Invalid Request (bad jsonrpc version) -> `-32600`
        input_bytes.extend_from_slice(br#"{"jsonrpc":"1.0","id":5,"method":"ping"}"#);
        input_bytes.push(b'\n');
        // 6) Unknown method -> `-32601`
        input_bytes.extend_from_slice(br#"{"jsonrpc":"2.0","id":6,"method":"unknown/method"}"#);
        input_bytes.push(b'\n');
        // 7) Invalid params on `tools/call` -> `-32602`
        input_bytes.extend_from_slice(
            br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"browser_open_tab","arguments":{"url":"javascript:evil()"}}}"#,
        );
        input_bytes.push(b'\n');

        let mut output_bytes = Vec::new();
        run_mcp_stream_loop(Cursor::new(input_bytes), &mut output_bytes, &dispatcher);

        // Read back all 6 responses using `read_mcp_frame` (proving framing symmetry!).
        let mut out_reader = BufReader::new(Cursor::new(output_bytes));
        let mut scratch = Vec::new();
        let mut frames = Vec::new();
        while let Some((raw, framing)) = read_mcp_frame(&mut out_reader, &mut scratch).unwrap() {
            let val: Value = serde_json::from_slice(&raw).unwrap();
            frames.push((val, framing));
        }

        assert_eq!(frames.len(), 6, "notification must not emit a response");
        assert_eq!(frames[0].1, WireFraming::Newline);
        assert_eq!(frames[0].0["id"], 1);
        assert_eq!(frames[0].0["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(
            frames[0].0["result"]["serverInfo"]["name"],
            "timpim-browser"
        );

        assert_eq!(frames[1].1, WireFraming::ContentLength);
        assert_eq!(frames[1].0["id"], 2);
        assert_eq!(frames[1].0["result"], json!({}));

        assert_eq!(frames[2].0["error"]["code"], JSONRPC_PARSE_ERROR);
        assert_eq!(frames[3].0["error"]["code"], JSONRPC_INVALID_REQUEST);
        assert_eq!(frames[4].0["error"]["code"], JSONRPC_METHOD_NOT_FOUND);
        assert_eq!(frames[5].0["error"]["code"], JSONRPC_INVALID_PARAMS);
    }

    #[test]
    fn oversized_1mib_line_and_128kib_utf8_output_caps_enforced() {
        let (dispatcher, _inv_rx, _stop_tx) = make_test_dispatcher();

        // Build an oversized > 1 MiB newline line followed by a valid `ping`.
        let mut input = vec![b'a'; MAX_MCP_MESSAGE_BYTES + 4096];
        input.push(b'\n');
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#);
        input.push(b'\n');

        let mut output = Vec::new();
        run_mcp_stream_loop(Cursor::new(input), &mut output, &dispatcher);

        let mut reader = BufReader::new(Cursor::new(output));
        let mut scratch = Vec::new();
        let (first_raw, _) = read_mcp_frame(&mut reader, &mut scratch).unwrap().unwrap();
        let first_json: Value = serde_json::from_slice(&first_raw).unwrap();
        assert_eq!(first_json["error"]["code"], JSONRPC_INVALID_REQUEST);

        let (second_raw, _) = read_mcp_frame(&mut reader, &mut scratch).unwrap().unwrap();
        let second_json: Value = serde_json::from_slice(&second_raw).unwrap();
        assert_eq!(second_json["id"], 99);
        assert_eq!(second_json["result"], json!({}));

        // Multi-byte UTF-8 truncation at 128 KiB boundary must never panic or exceed 128 KiB.
        let big_utf8 = "á🚀".repeat(40_000);
        assert!(big_utf8.len() > MAX_MCP_TOOL_OUTPUT_BYTES);
        let capped = truncate_mcp_text(big_utf8);
        assert!(capped.len() <= MAX_MCP_TOOL_OUTPUT_BYTES);
        assert!(capped.ends_with("...[truncated to 128 KiB]"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_full_round_trip_permissions_stale_cleanup_and_shutdown() {
        let _serial = TEST_SERVER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sock_path = unique_temp_socket_path("rt");
        let _ = fs::remove_file(&sock_path);

        // 1. Create a stale unconnected Unix socket file at `sock_path` and verify cleanup!
        {
            let stale_listener = UnixListener::bind(&sock_path).unwrap();
            drop(stale_listener);
            assert!(
                fs::symlink_metadata(&sock_path).is_ok(),
                "stale socket file should remain on disk after dropping raw UnixListener"
            );
        }

        let wake_calls = Arc::new(AtomicUsize::new(0));
        let wake_counter = Arc::clone(&wake_calls);
        let server = McpServerHandle::start_unix_socket(
            sock_path.clone(),
            Arc::new(move || {
                wake_counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .expect("start_unix_socket should clean up stale socket and bind");

        // 2. Verify owner-only `0600` permissions immediately after start!
        let meta = fs::symlink_metadata(&sock_path).expect("socket file must exist");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o600,
            "MCP Unix socket must enforce 0600 owner-only permissions"
        );

        // 3. Verify a second server attempt NEVER clobbers the live running socket!
        let second_attempt = McpServerHandle::start_unix_socket(sock_path.clone(), Arc::new(|| {}));
        assert!(
            second_attempt.is_err(),
            "starting a second server on a live socket must fail without unlinking it"
        );
        assert!(
            fs::symlink_metadata(&sock_path).is_ok(),
            "live socket must still exist after rejected second start"
        );

        // Spawn simulated browser main thread handling `McpToolInvocation`s.
        let server_for_main = server.clone();
        let main_thread = thread::spawn(move || {
            while let Ok(inv) = server_for_main
                .invocations()
                .recv_timeout(Duration::from_secs(5))
            {
                let debug_repr = format!("{inv:?}");
                if inv.tool_name == TOOL_BROWSER_LOGIN {
                    assert!(!debug_repr.contains("alice@example.com"));
                }
                match inv.tool {
                    McpBrowserTool::ListTabs => {
                        inv.reply_text(r#"{"tabs":[{"tab_id":"tab-1","title":"Alugue.io","origin":"https://alugue.io","active":true}],"count":1}"#);
                    },
                    McpBrowserTool::Screenshot { max_width, .. } => {
                        inv.reply(McpToolOutcome::text_with_image(
                            format!(r#"{{"ok":true,"width":{max_width}}}"#),
                            "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
                            "image/gif",
                        ));
                    },
                    McpBrowserTool::Login { .. } => {
                        inv.reply_text(
                            r#"{"ok":true,"step":"credentials_submitted","filled_totp":true}"#,
                        );
                        break;
                    },
                    _ => {
                        inv.reply_error("unexpected tool in test");
                    },
                }
            }
        });

        // 4. Connect a real UnixStream client and execute full MCP `2025-03-26` flow:
        //    `initialize` -> `notifications/initialized` -> `ping` -> `tools/list` -> `tools/call`!
        let mut client = UnixStream::connect(&sock_path).expect("client connect");
        let mut client_reader = BufReader::new(client.try_clone().unwrap());
        let mut scratch = Vec::new();

        // initialize
        writeln!(
            client,
            r#"{{"jsonrpc":"2.0","id":"init-1","method":"initialize","params":{{"protocolVersion":"2025-03-26","capabilities":{{}},"clientInfo":{{"name":"claude-code","version":"1.0"}}}}}}"#
        )
        .unwrap();
        // notifications/initialized
        writeln!(
            client,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        // ping
        writeln!(client, r#"{{"jsonrpc":"2.0","id":2,"method":"ping"}}"#).unwrap();
        // tools/list
        writeln!(
            client,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
        client.flush().unwrap();

        let (r1, _) = read_mcp_frame(&mut client_reader, &mut scratch)
            .unwrap()
            .unwrap();
        let v1: Value = serde_json::from_slice(&r1).unwrap();
        assert_eq!(v1["id"], "init-1");
        assert_eq!(v1["result"]["protocolVersion"], "2025-03-26");

        let (r2, _) = read_mcp_frame(&mut client_reader, &mut scratch)
            .unwrap()
            .unwrap();
        let v2: Value = serde_json::from_slice(&r2).unwrap();
        assert_eq!(v2["id"], 2);
        assert_eq!(v2["result"], json!({}));

        let (r3, _) = read_mcp_frame(&mut client_reader, &mut scratch)
            .unwrap()
            .unwrap();
        let v3: Value = serde_json::from_slice(&r3).unwrap();
        assert_eq!(v3["id"], 3);
        assert_eq!(v3["result"]["tools"].as_array().unwrap().len(), 24);

        // Concurrent second client (`Content-Length:` framing!) calling `browser_list_tabs`
        let mut client2 = UnixStream::connect(&sock_path).expect("second concurrent client");
        let mut client2_reader = BufReader::new(client2.try_clone().unwrap());
        let c2_req = r#"{"jsonrpc":"2.0","id":"c2-1","method":"tools/call","params":{"name":"browser_list_tabs","arguments":{}}}"#;
        write!(
            client2,
            "Content-Length: {}\r\n\r\n{}",
            c2_req.len(),
            c2_req
        )
        .unwrap();
        client2.flush().unwrap();

        let (c2_raw, c2_framing) = read_mcp_frame(&mut client2_reader, &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!(c2_framing, WireFraming::ContentLength);
        let c2_val: Value = serde_json::from_slice(&c2_raw).unwrap();
        assert_eq!(c2_val["id"], "c2-1");
        assert_eq!(c2_val["result"]["isError"], false);
        assert!(
            c2_val["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Alugue.io")
        );

        // Client 1 calls `browser_screenshot` (verifying text + image blocks) and `browser_login`
        writeln!(
            client,
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"browser_screenshot","arguments":{{"max_width":640}}}}}}"#
        )
        .unwrap();
        writeln!(
            client,
            r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"browser_login","arguments":{{"site":"instagram","username":"alice@example.com"}}}}}}"#
        )
        .unwrap();
        client.flush().unwrap();

        let (r4, _) = read_mcp_frame(&mut client_reader, &mut scratch)
            .unwrap()
            .unwrap();
        let v4: Value = serde_json::from_slice(&r4).unwrap();
        assert_eq!(v4["id"], 4);
        assert_eq!(v4["result"]["isError"], false);
        let content4 = v4["result"]["content"].as_array().unwrap();
        assert_eq!(content4.len(), 2);
        assert_eq!(content4[0]["type"], "text");
        assert_eq!(content4[1]["type"], "image");
        assert_eq!(content4[1]["mimeType"], "image/gif");

        let (r5, _) = read_mcp_frame(&mut client_reader, &mut scratch)
            .unwrap()
            .unwrap();
        let v5: Value = serde_json::from_slice(&r5).unwrap();
        assert_eq!(v5["id"], 5);
        assert_eq!(v5["result"]["isError"], false);

        assert!(wake_calls.load(Ordering::SeqCst) >= 3);
        main_thread.join().unwrap();

        // 5. Clean `shutdown()` while both `client` and `client2` are STILL connected & idle!
        server.shutdown();
        assert!(!server.is_running());
        assert!(
            fs::symlink_metadata(&sock_path).is_err(),
            "shutdown() must unlink the Unix domain socket file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stdio_proxy_returns_false_when_absent_and_bridges_when_live() {
        let _serial = TEST_SERVER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let missing_sock = unique_temp_socket_path("missing");
        let _ = fs::remove_file(&missing_sock);
        assert_eq!(try_run_stdio_proxy(&missing_sock).unwrap(), false);

        let live_sock = unique_temp_socket_path("proxy");
        let _ = fs::remove_file(&live_sock);
        let server =
            McpServerHandle::start_unix_socket(live_sock.clone(), Arc::new(|| {})).unwrap();

        let live_stream = UnixStream::connect(&live_sock).unwrap();
        let req = b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n";
        let mut out = Vec::new();
        proxy_streams_bidirectional(Cursor::new(req.to_vec()), &mut out, live_stream, || {})
            .unwrap();

        let resp: Value = serde_json::from_slice(out.as_slice()).unwrap();
        assert_eq!(resp["id"], 42);
        assert_eq!(resp["result"], json!({}));

        server.shutdown();
    }

    #[test]
    fn mcp_config_snippet_and_reply_guard_drop_work_cleanly() {
        let snippet =
            mcp_config_snippet("/Applications/Timpim Browser.app/Contents/MacOS/servoshell");
        let parsed: Value = serde_json::from_str(&snippet).unwrap();
        assert_eq!(
            parsed["mcpServers"]["timpim-browser"]["command"],
            "/Applications/Timpim Browser.app/Contents/MacOS/servoshell"
        );
        assert_eq!(
            parsed["mcpServers"]["timpim-browser"]["args"],
            json!(["--mcp"])
        );

        // Dropping `McpReplyGuard` without calling `send` must deliver `tool_cancelled`.
        let (tx, rx) = crossbeam_channel::bounded(1);
        {
            let (_guard, _done) = McpReplyGuard::new(tx);
        }
        let outcome = rx
            .try_recv()
            .expect("drop guard must send cancellation reply");
        assert!(outcome.is_error);
        assert!(outcome.text.contains("tool_cancelled"));

        // Verify `default_mcp_socket_path()` builds `<temp_dir>/timpim-mcp-<uid>/mcp.sock` on Unix.
        let default_sock = default_mcp_socket_path();
        let file_name = default_sock
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        assert!(
            file_name.ends_with(".sock"),
            "default MCP socket path should end with .sock: {}",
            default_sock.display()
        );
        #[cfg(unix)]
        if std::env::var_os(ENV_TIMPIM_MCP_SOCKET).is_none() {
            assert_eq!(file_name, "mcp.sock");
            let parent_name = default_sock
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            assert_eq!(parent_name, format!("timpim-mcp-{}", current_euid()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn socket_dir_0700_non_socket_protection_proxy_guard_batch_cap_and_idle_timeout() {
        let _serial = TEST_SERVER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // 1. Dedicated socket dir is created with 0700 and tightened if too permissive.
        let pid = std::process::id();
        let seq = TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir_path = PathBuf::from(format!("/tmp/tp-dir-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&dir_path);
        fs::create_dir_all(&dir_path).unwrap();
        fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o755)).unwrap();
        let sock_in_dir = dir_path.join("mcp.sock");

        let server = McpServerHandle::start_unix_socket(sock_in_dir.clone(), Arc::new(|| {}))
            .expect("start_unix_socket must tighten dir permissions to 0700");
        let dir_meta = fs::symlink_metadata(&dir_path).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        server.shutdown();
        let _ = fs::remove_dir_all(&dir_path);

        // 2. prepare_unix_socket_path and try_run_stdio_proxy refuse regular files & symlinks without unlinking.
        let reg_file = PathBuf::from(format!("/tmp/tp-reg-{pid}-{seq}.txt"));
        fs::write(&reg_file, b"important-data").unwrap();
        assert!(McpServerHandle::start_unix_socket(reg_file.clone(), Arc::new(|| {})).is_err());
        assert_eq!(fs::read(&reg_file).unwrap(), b"important-data");
        assert!(try_run_stdio_proxy(&reg_file).is_err());

        let link_path = PathBuf::from(format!("/tmp/tp-lnk-{pid}-{seq}.sock"));
        let _ = fs::remove_file(&link_path);
        std::os::unix::fs::symlink(&reg_file, &link_path).unwrap();
        assert!(try_run_stdio_proxy(&link_path).is_err());
        assert!(McpServerHandle::start_unix_socket(link_path.clone(), Arc::new(|| {})).is_err());
        let _ = fs::remove_file(&link_path);
        let _ = fs::remove_file(&reg_file);

        // 3. JSON-RPC batch > 32 items returns -32600 Invalid Request.
        let (dispatcher, _inv_rx, _stop_tx) = make_test_dispatcher();
        let oversized_batch: Vec<Value> = (0..=MAX_JSONRPC_BATCH_LEN)
            .map(|i| json!({ "jsonrpc": "2.0", "id": i, "method": "ping" }))
            .collect();
        let resp = dispatcher
            .dispatch_frame_bytes(serde_json::to_vec(&oversized_batch).unwrap().as_slice())
            .expect("oversized batch must return error response");
        assert_eq!(resp["error"]["code"], JSONRPC_INVALID_REQUEST);

        // 4. Socket reader idle timeout fires cleanly without hanging.
        let (sock_a, _sock_b) = UnixStream::pair().unwrap();
        let (_wake_a, wake_b) = UnixStream::pair().unwrap();
        let mut idle_reader = InterruptibleReader {
            inner: sock_a,
            target_fd: -1,
            wake_fd: wake_b.as_raw_fd(),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            idle_timeout: Some(Duration::from_millis(25)),
        };
        // Set target_fd from inner UnixStream!
        idle_reader.target_fd = idle_reader.inner.as_raw_fd();
        let mut buf = [0u8; 8];
        let err = idle_reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[cfg(unix)]
    #[test]
    fn global_shutdown_stops_all_active_servers_and_unlinks_sockets() {
        let _serial = TEST_SERVER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sock_path = unique_temp_socket_path("glob");
        let _ = fs::remove_file(&sock_path);
        let server =
            McpServerHandle::start_unix_socket(sock_path.clone(), Arc::new(|| {})).unwrap();
        assert!(server.is_running());
        assert!(fs::symlink_metadata(&sock_path).is_ok());

        shutdown();

        assert!(!server.is_running());
        assert!(
            fs::symlink_metadata(&sock_path).is_err(),
            "global mcp_server::shutdown() must unlink active socket files"
        );
    }
}
