/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): pure-Rust always-on WebSocket client for Timpim AI
//! (`timpim-browser-ws/v1`).
//!
//! Maintains a persistent bidirectional WebSocket over `async-tungstenite`
//! (`tokio-rustls-webpki-roots`), omitting the `Origin` header and
//! authenticating fail-closed via `Authorization: Bearer <jwt-or-az_-key>`.
//!
//! Responsibilities:
//! - Environment & endpoint resolution (`Homologacao` default, `Production`,
//!   `LocalDev`, `Custom`, plus `TIMPIM_AI_WS_URL` override).
//! - Persistent `device_id` stored in `<config_dir>/timpim-ai-device-id`.
//! - Encrypted token persistence inside `servo_passwords::PasswordVault`
//!   under origin `"https://timpim-ai.internal"` and username `"timpim-ai-token"`.
//! - Always-on background Tokio supervisor with `browser_hello` registration,
//!   `30 s` text `"ping"` / `15 s` `"pong"` keepalive, `>= 500 ms` debounced
//!   origin-only `browser_state` updates (strictly redacting private/internal
//!   tabs to `null`), streaming chat (`MessageDTO` with `deltaFrames: true`),
//!   bidirectional `tool_call_request` / `tool_call_result` (`<= 64 KiB`),
//!   exponential backoff with deterministic jitter (`1s..=30s`), pause-on-auth
//!   (`401` / close `4401` / `auth_required`), and clean shutdown on exit.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_tungstenite::WebSocketStream;
use async_tungstenite::tokio::{ConnectStream, connect_async_with_config};
use async_tungstenite::tungstenite::client::IntoClientRequest;
use async_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue, ORIGIN};
use async_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use async_tungstenite::tungstenite::{Error as WsError, Message};
use crossbeam_channel::{Receiver, Sender, TrySendError};
use futures_util::stream::StreamExt as _;
use http_body_util::{BodyExt as _, Empty, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, header};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use servo_passwords::{FileKeyProvider, PasswordVault};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, Sleep};
use url::{Host, Url};

/// Wire protocol version implemented by this client (`timpim-browser-ws/v1`).
pub const PROTOCOL_VERSION: u32 = 1;

/// Official browser identifier sent in `browser_hello`.
pub const BROWSER_NAME: &str = "timpim-browser";

/// Browser version advertised in `browser_hello`.
pub const BROWSER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default WebSocket URL for Homologação (default environment).
pub const HLG_WS_URL: &str = "wss://aizzy-api.enriquesouza.workers.dev/ws/chat";
/// Default Browser Presence HTTP URL for Homologação.
pub const HLG_STATUS_URL: &str = "https://aizzy-api.enriquesouza.workers.dev/ws/browser/status";

/// WebSocket URL for Production.
pub const PROD_WS_URL: &str = "wss://api.aizzy.ai/ws/chat";
/// Browser Presence HTTP URL for Production.
pub const PROD_STATUS_URL: &str = "https://api.aizzy.ai/ws/browser/status";

/// WebSocket URL for Local Dev.
pub const LOCAL_WS_URL: &str = "ws://127.0.0.1:8080/ws/chat";
/// Browser Presence HTTP URL for Local Dev.
pub const LOCAL_STATUS_URL: &str = "http://127.0.0.1:8080/ws/browser/status";

/// Environment variable that overrides the configured WebSocket endpoint.
pub const ENV_TIMPIM_AI_WS_URL: &str = "TIMPIM_AI_WS_URL";

/// Filename in `<config_dir>` storing the stable per-device identifier.
pub const DEVICE_ID_FILENAME: &str = "timpim-ai-device-id";

/// Internal `PasswordVault` origin under which the Timpim AI token is encrypted.
pub const VAULT_TOKEN_ORIGIN: &str = "https://timpim-ai.internal";

/// Internal `PasswordVault` username under which the Timpim AI token is encrypted.
pub const VAULT_TOKEN_USERNAME: &str = "timpim-ai-token";

/// Default application-level `"ping"` heartbeat interval in seconds (§3).
pub const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// Default server idle timeout reported in `browser_welcome` (§3).
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 200;

/// Deadline to receive `"pong"` after sending text `"ping"` (§3).
pub const PONG_TIMEOUT_SECS: u64 = 15;

/// Minimum debounce delay for outbound `browser_state` frames (§4.3).
pub const STATE_DEBOUNCE_MS: u64 = 500;

/// Maximum reconnect backoff duration in seconds (§3).
pub const MAX_BACKOFF_SECS: u64 = 30;

/// Custom WebSocket close code signaling that the user session ended (§3).
pub const WS_CLOSE_SESSION_ENDED: u16 = 4401;

/// Maximum number of `browser__*` tools advertised in `browser_hello` (§4.1).
pub const MAX_TOOLS: usize = 48;

/// Maximum serialized byte size of a single tool's `parameters` JSON (§4.1).
pub const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;

/// Maximum UTF-8 byte length of a `tool_call_result` `content` field (§4.6).
pub const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

const MAX_DEVICE_ID_BYTES: usize = 96;
const MAX_TAB_ID_BYTES: usize = 96;
const MAX_TAB_TITLE_CHARS: usize = 200;
const MAX_ORIGIN_BYTES: usize = 256;
const MAX_TOOL_NAME_BYTES: usize = 96;
const MIN_TOOL_NAME_BYTES: usize = 10;
const PRESENCE_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PRESENCE_RESPONSE_BYTES: usize = 256 * 1024;
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
const COMMAND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const TRUNCATION_SUFFIX: &str = "\n...[truncated]";

struct ShutdownThread {
    handle: std::thread::JoinHandle<()>,
    done_rx: std::sync::mpsc::Receiver<()>,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CLIENTS: Mutex<Vec<Weak<TimpimWsClientInner>>> = Mutex::new(Vec::new());
static SHUTDOWN_THREADS: Mutex<Vec<ShutdownThread>> = Mutex::new(Vec::new());

/// WebSocket client handshake request type produced by [`build_ws_handshake_request`].
pub type WsClientRequest = async_tungstenite::tungstenite::handshake::client::Request;

/// Standard capability strings advertised by Timpim Browser in `browser_hello` (§4.1).
pub fn default_capabilities() -> Vec<String> {
    [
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
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Target Timpim AI environment (§1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimpimAiEnvironment {
    /// Homologação (`wss://aizzy-api.enriquesouza.workers.dev/ws/chat`) — default.
    #[default]
    Homologacao,
    /// Production (`wss://api.aizzy.ai/ws/chat`).
    Production,
    /// Local developer server (`ws://127.0.0.1:8080/ws/chat`).
    LocalDev,
    /// Custom endpoint (`wss://...`, or `ws://` restricted strictly to localhost/loopback).
    Custom(String),
}

impl TimpimAiEnvironment {
    /// Human-readable environment label for UI settings and diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Homologacao => "Homologação",
            Self::Production => "Production",
            Self::LocalDev => "Local Dev",
            Self::Custom(_) => "Custom",
        }
    }

    /// Validated WebSocket URL for this environment (ignoring `TIMPIM_AI_WS_URL`).
    pub fn ws_url(&self) -> Result<Url, String> {
        match self {
            Self::Homologacao => validate_ws_url(HLG_WS_URL),
            Self::Production => validate_ws_url(PROD_WS_URL),
            Self::LocalDev => validate_ws_url(LOCAL_WS_URL),
            Self::Custom(raw) => validate_ws_url(raw),
        }
    }

    /// Validated HTTP(S) `GET /ws/browser/status` URL for this environment
    /// (ignoring `TIMPIM_AI_WS_URL`).
    pub fn status_url(&self) -> Result<Url, String> {
        match self {
            Self::Homologacao => Url::parse(HLG_STATUS_URL).map_err(|e| e.to_string()),
            Self::Production => Url::parse(PROD_STATUS_URL).map_err(|e| e.to_string()),
            Self::LocalDev => Url::parse(LOCAL_STATUS_URL).map_err(|e| e.to_string()),
            Self::Custom(raw) => status_url_from_ws_url(&validate_ws_url(raw)?),
        }
    }

    /// Resolve the WebSocket URL, honoring `TIMPIM_AI_WS_URL` if non-empty.
    pub fn resolve_ws_url(&self) -> Result<Url, String> {
        let env_override = std::env::var(ENV_TIMPIM_AI_WS_URL).ok();
        self.resolve_ws_url_with_override(env_override.as_deref())
    }

    /// Pure helper backing [`Self::resolve_ws_url`] for deterministic tests.
    pub fn resolve_ws_url_with_override(&self, env_override: Option<&str>) -> Result<Url, String> {
        if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
            return validate_ws_url(raw);
        }
        self.ws_url()
    }

    /// Resolve the Browser Presence HTTP(S) URL, honoring `TIMPIM_AI_WS_URL` if non-empty.
    pub fn resolve_status_url(&self) -> Result<Url, String> {
        let env_override = std::env::var(ENV_TIMPIM_AI_WS_URL).ok();
        self.resolve_status_url_with_override(env_override.as_deref())
    }

    /// Pure helper backing [`Self::resolve_status_url`] for deterministic tests.
    pub fn resolve_status_url_with_override(
        &self,
        env_override: Option<&str>,
    ) -> Result<Url, String> {
        if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
            let ws_url = validate_ws_url(raw)?;
            return status_url_from_ws_url(&ws_url);
        }
        self.status_url()
    }
}

/// Validate a Timpim AI WebSocket URL.
///
/// Permits `wss://` for any host and `ws://` **strictly** for loopback hosts
/// (`127.0.0.1`, `localhost`, `[::1]`). Rejects non-local `ws://`, other schemes,
/// embedded credentials (`user:pass@`), and control characters.
pub fn validate_ws_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("WebSocket URL cannot be empty".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("WebSocket URL must not contain control characters".to_owned());
    }
    let url = Url::parse(trimmed).map_err(|err| format!("invalid WebSocket URL: {err}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("WebSocket URL must not contain embedded credentials".to_owned());
    }
    let Some(host) = url.host() else {
        return Err("WebSocket URL is missing a host".to_owned());
    };

    match url.scheme() {
        "wss" => Ok(url),
        "ws" => {
            if is_loopback_host(&host) {
                Ok(url)
            } else {
                Err(format!(
                    "insecure ws:// is only allowed for localhost/127.0.0.1 (got host '{host}')"
                ))
            }
        },
        other => Err(format!(
            "WebSocket URL must use wss:// or local ws:// (got '{other}://')"
        )),
    }
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn status_url_from_ws_url(ws_url: &Url) -> Result<Url, String> {
    let http_scheme = match ws_url.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => {
            return Err(format!("cannot map scheme '{other}' to HTTP status URL"));
        },
    };
    let mut url = ws_url.clone();
    url.set_scheme(http_scheme)
        .map_err(|()| "failed to convert WebSocket scheme to HTTP(S)".to_owned())?;
    url.set_path("/ws/browser/status");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Return `true` if `id` is a valid protocol `device_id`:
/// `1..=96` ASCII characters in `[A-Za-z0-9._:-]`.
pub fn is_valid_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_DEVICE_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn device_platform_prefix() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_env = "ohos") {
        "ohos"
    } else {
        "dev"
    }
}

fn generate_device_id() -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"timpim-browser-device-id-v1:");
    hasher.update(std::process::id().to_le_bytes());
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    hasher.update(seq.to_le_bytes());
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.update(now_nanos.to_le_bytes());
    #[cfg(unix)]
    if let Ok(mut urandom) = fs::File::open("/dev/urandom") {
        use std::io::Read as _;
        let mut buf = [0u8; 16];
        if urandom.read_exact(&mut buf).is_ok() {
            hasher.update(buf);
        }
    }
    let digest = hasher.finalize();
    let prefix = device_platform_prefix();
    format!(
        "{prefix}-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Load a persisted `device_id` from `<config_dir>/timpim-ai-device-id`, or generate
/// and atomically persist a fresh one (`<os>-<8-hex>`) if missing or invalid.
pub fn load_or_create_device_id(config_dir: Option<&Path>) -> String {
    let Some(dir) = config_dir else {
        return generate_device_id();
    };

    let path = dir.join(DEVICE_ID_FILENAME);
    if let Ok(raw) = fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if is_valid_device_id(trimmed) {
            return trimmed.to_owned();
        }
    }

    let generated = generate_device_id();
    if let Err(err) = persist_device_id(&path, &generated) {
        warn!(
            "Failed to persist Timpim AI device_id to {}: {err}",
            path.display()
        );
    }
    generated
}

/// Load or create the persistent `device_id` using the browser's default config dir
/// (ephemeral in unit tests so tests never touch user profile directories).
pub fn default_device_id() -> String {
    if cfg!(test) {
        return generate_device_id();
    }
    load_or_create_device_id(crate::prefs::default_config_directory().as_deref())
}

fn persist_device_id(path: &Path, device_id: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(device_id.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Configuration used to start [`TimpimWsClient`].
#[derive(Clone)]
pub struct TimpimAiConfig {
    pub environment: TimpimAiEnvironment,
    pub device_id: String,
    pub auth_token: Option<String>,
    pub allow_remote_tools: bool,
    pub capabilities: Vec<String>,
    pub tools: Vec<ToolSchema>,
    pub initial_active_tab: Option<ActiveTabContext>,
    pub ui_wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl TimpimAiConfig {
    /// Construct a default configuration loading/persisting `device_id` inside `config_dir`.
    pub fn with_config_dir(config_dir: Option<&Path>) -> Self {
        Self {
            environment: TimpimAiEnvironment::default(),
            device_id: load_or_create_device_id(config_dir),
            auth_token: None,
            allow_remote_tools: false,
            capabilities: default_capabilities(),
            tools: Vec::new(),
            initial_active_tab: None,
            ui_wake: None,
        }
    }
}

impl Default for TimpimAiConfig {
    fn default() -> Self {
        Self {
            environment: TimpimAiEnvironment::default(),
            device_id: default_device_id(),
            auth_token: None,
            allow_remote_tools: false,
            capabilities: default_capabilities(),
            tools: Vec::new(),
            initial_active_tab: None,
            ui_wake: None,
        }
    }
}

impl fmt::Debug for TimpimAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimpimAiConfig")
            .field("environment", &self.environment)
            .field("device_id", &self.device_id)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .field("allow_remote_tools", &self.allow_remote_tools)
            .field("capabilities", &self.capabilities)
            .field("tools_count", &self.tools.len())
            .field("initial_active_tab", &self.initial_active_tab)
            .field("has_ui_wake", &self.ui_wake.is_some())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Auth Hygiene & Encrypted Token Storage (servo-passwords)
// ---------------------------------------------------------------------------

/// Normalize and validate a JWT or `az_*` API key for `Authorization: Bearer <token>`.
///
/// Strips an optional leading `"Bearer "` prefix (case-insensitive) and rejects
/// empty tokens, whitespace inside the token, or ASCII control characters.
pub fn normalize_bearer_token(raw: &str) -> Option<String> {
    let mut trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("bearer") {
        return None;
    }
    if let Some(prefix) = trimmed.get(..7)
        && prefix.eq_ignore_ascii_case("bearer ")
    {
        trimmed = trimmed[7..].trim();
    }
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn format_auth_header_value(token: &str) -> Result<HeaderValue, String> {
    let normalized =
        normalize_bearer_token(token).ok_or_else(|| "invalid authentication token".to_owned())?;
    let formatted = format!("Bearer {normalized}");
    HeaderValue::from_str(&formatted).map_err(|err| format!("invalid Authorization header: {err}"))
}

/// Build an `async-tungstenite` WebSocket handshake request that omits the `Origin`
/// header and includes `Authorization: Bearer <token>` (§2).
pub fn build_ws_handshake_request(ws_url: &Url, token: &str) -> Result<WsClientRequest, String> {
    let auth_header = format_auth_header_value(token)?;
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .map_err(|err| format!("failed to build WebSocket request: {err}"))?;
    request.headers_mut().remove(ORIGIN);
    request.headers_mut().insert(AUTHORIZATION, auth_header);
    Ok(request)
}

fn default_password_vault_path() -> Option<PathBuf> {
    match std::env::var_os("TIMPIM_PASSWORD_VAULT_PATH") {
        Some(path) => Some(PathBuf::from(path)),
        None => crate::prefs::default_config_directory().map(|dir| dir.join("password-vault.redb")),
    }
}

/// Open the browser's encrypted `PasswordVault` using the same key-provider rules
/// as `RunningAppState`.
pub fn open_default_password_vault() -> Option<PasswordVault> {
    if cfg!(test) {
        return None;
    }
    let vault_path = default_password_vault_path()?;
    let opened = if let Some(key_file) = std::env::var_os("TIMPIM_PASSWORD_VAULT_KEY_FILE") {
        PasswordVault::open(&vault_path, &FileKeyProvider::new(key_file))
    } else {
        #[cfg(target_os = "macos")]
        {
            let in_app_bundle = std::env::current_exe()
                .is_ok_and(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS/"));
            if in_app_bundle {
                PasswordVault::open(
                    &vault_path,
                    &servo_passwords::KeychainKeyProvider::timpim_default(),
                )
            } else {
                PasswordVault::open(
                    &vault_path,
                    &FileKeyProvider::new(vault_path.with_file_name("password-vault.key")),
                )
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            PasswordVault::open(
                &vault_path,
                &FileKeyProvider::new(vault_path.with_file_name("password-vault.key")),
            )
        }
    };
    match opened {
        Ok(vault) => Some(vault),
        Err(error) => {
            warn!("Could not open password vault for Timpim AI token: {error}");
            None
        },
    }
}

/// Load the encrypted Timpim AI auth token from `vault` (`None` if absent).
pub fn load_token_from_vault(vault: &PasswordVault) -> Result<Option<String>, String> {
    let raw = vault
        .get_password(VAULT_TOKEN_ORIGIN, VAULT_TOKEN_USERNAME)
        .map_err(|err| format!("failed to read Timpim AI token from vault: {err}"))?;
    Ok(raw.and_then(|value| normalize_bearer_token(&value)))
}

/// Persist the Timpim AI auth token encrypted inside `vault`.
pub fn save_token_to_vault(vault: &PasswordVault, token: &str) -> Result<(), String> {
    let normalized = normalize_bearer_token(token)
        .ok_or_else(|| "cannot store empty or malformed Timpim AI token".to_owned())?;
    vault
        .put(VAULT_TOKEN_ORIGIN, VAULT_TOKEN_USERNAME, &normalized)
        .map_err(|err| format!("failed to store Timpim AI token in vault: {err}"))
}

/// Remove any stored Timpim AI auth token from `vault`.
pub fn clear_token_from_vault(vault: &PasswordVault) -> Result<bool, String> {
    vault
        .remove(VAULT_TOKEN_ORIGIN, VAULT_TOKEN_USERNAME)
        .map_err(|err| format!("failed to clear Timpim AI token from vault: {err}"))
}

// ---------------------------------------------------------------------------
// Wire Types & Privacy Sanitization (§4, §6)
// ---------------------------------------------------------------------------

/// Origin-only active tab metadata sent in `browser_hello` and `browser_state` (§4.1, §4.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTabContext {
    pub tab_id: String,
    pub title: String,
    pub origin: String,
}

impl ActiveTabContext {
    /// Construct a strictly sanitized [`ActiveTabContext`], returning `None` if
    /// `is_private` is `true` or `raw_url` is not a clean `http(s)://` URL.
    pub fn new_sanitized(
        tab_id: &str,
        title: &str,
        raw_url: &str,
        is_private: bool,
    ) -> Option<Self> {
        sanitize_active_tab(tab_id, title, raw_url, is_private)
    }
}

/// Reduce `raw_url` strictly to `http(s)://host[:port]`, stripping path, query, and
/// fragment. Rejects userinfo, non-`http(s)` schemes (`about:`, `file:`, `timpim:`,
/// `javascript:`, `data:`, `blob:`, `servo:`, `ws:`, etc.), control chars, and
/// oversized values.
pub fn sanitize_origin(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty() {
        return None;
    }
    // `Url::port()` already returns `None` for standard ports (`80` / `443`).
    let origin = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    (origin.len() <= MAX_ORIGIN_BYTES).then_some(origin)
}

fn sanitize_id_token(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn sanitize_title(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

/// Sanitize an active tab context for `browser_hello` / `browser_state`.
///
/// Returns `None` (`"active_tab": null`) whenever `is_private` is `true`, `tab_id`
/// is invalid, or `raw_url` does not resolve to an `http(s)://` origin without
/// embedded credentials.
pub fn sanitize_active_tab(
    tab_id: &str,
    title: &str,
    raw_url: &str,
    is_private: bool,
) -> Option<ActiveTabContext> {
    if is_private {
        return None;
    }
    let clean_id = sanitize_id_token(tab_id, MAX_TAB_ID_BYTES)?;
    let origin = sanitize_origin(raw_url)?;
    Some(ActiveTabContext {
        tab_id: clean_id,
        title: sanitize_title(title, MAX_TAB_TITLE_CHARS),
        origin,
    })
}

fn sanitize_active_tab_context(tab: Option<ActiveTabContext>) -> Option<ActiveTabContext> {
    let tab = tab?;
    sanitize_active_tab(&tab.tab_id, &tab.title, &tab.origin, false)
}

/// Client-advertised `browser__*` tool schema (§4.1, §4.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Return `true` if `name` satisfies the protocol's `browser__*` tool name rules:
/// starts with `"browser__"`, length `10..=96`, bytes in `[A-Za-z0-9_-]`.
pub fn is_valid_browser_tool_name(name: &str) -> bool {
    name.starts_with("browser__")
        && name.len() >= MIN_TOOL_NAME_BYTES
        && name.len() <= MAX_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Filter, deduplicate, and bound `tools` according to §4.1 (`<= 48` tools,
/// valid `browser__*` names, serialized `parameters <= 16 KiB`).
pub fn sanitize_tools(tools: Vec<ToolSchema>) -> Vec<ToolSchema> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(tools.len().min(MAX_TOOLS));
    for tool in tools {
        if out.len() >= MAX_TOOLS {
            break;
        }
        if !is_valid_browser_tool_name(&tool.name) {
            continue;
        }
        let Ok(param_bytes) = serde_json::to_vec(&tool.parameters) else {
            continue;
        };
        if param_bytes.len() > MAX_TOOL_SCHEMA_BYTES {
            continue;
        }
        if seen.insert(tool.name.clone()) {
            out.push(tool);
        }
    }
    out
}

fn sanitize_capabilities(caps: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cap in caps {
        if out.len() >= 32 {
            break;
        }
        if let Some(clean) = sanitize_id_token(&cap, 48) {
            let lower = clean.to_ascii_lowercase();
            if seen.insert(lower.clone()) {
                out.push(lower);
            }
        }
    }
    out
}

/// Outbound `browser_hello` handshake frame (§4.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserHelloPayload {
    pub event: String,
    pub protocol_version: u32,
    pub browser_name: String,
    pub browser_version: String,
    pub device_id: String,
    pub allow_remote_tools: bool,
    pub capabilities: Vec<String>,
    pub active_tab: Option<ActiveTabContext>,
    pub tools: Vec<ToolSchema>,
}

/// Inbound `browser_welcome` acknowledgement frame (§4.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserWelcome {
    pub protocol_version: u32,
    #[serde(default = "default_true")]
    pub official_browser: bool,
    pub device_id: String,
    #[serde(default)]
    pub registered_tools: usize,
    #[serde(default)]
    pub allow_remote_tools: bool,
    #[serde(default = "default_heartbeat_secs")]
    pub heartbeat_interval_secs: u64,
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub server_time_ms: i64,
}

fn default_true() -> bool {
    true
}

fn default_heartbeat_secs() -> u64 {
    DEFAULT_HEARTBEAT_INTERVAL_SECS
}

fn default_idle_timeout_secs() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}

/// Outbound `browser_state` update frame (§4.3).
///
/// `active_tab` is always serialized (`null` when absent/private) so the server
/// clears previously reported tab metadata immediately on private/internal tabs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserStatePayload {
    pub event: String,
    pub active_tab: Option<ActiveTabContext>,
    pub allow_remote_tools: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSchema>>,
}

/// Summary of one connected official Timpim Browser device (§4.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserPresenceDevice {
    pub device_id: String,
    pub browser_name: String,
    pub browser_version: String,
    pub allow_remote_tools: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub tools_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab: Option<ActiveTabContext>,
    #[serde(default)]
    pub connected_at_ms: i64,
    #[serde(default)]
    pub last_seen_ms: i64,
}

/// Snapshot of currently connected official browsers (`browser_presence` / `GET /ws/browser/status`, §4.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserPresence {
    #[serde(default)]
    pub official_browser_connected: bool,
    #[serde(default)]
    pub count: usize,
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    #[serde(default)]
    pub browsers: Vec<BrowserPresenceDevice>,
}

fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

/// One historical turn entry included in `MessageDto::last_messages` (§4.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatHistoryMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Outbound chat turn request (`MessageDTO` with `deltaFrames: true`, §4.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageDto {
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default)]
    pub last_messages: Vec<ChatHistoryMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub delta_frames: bool,
    pub enable_web_search: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_tools: Option<Vec<ToolSchema>>,
}

/// Inbound `tool_call_request` frame from Timpim AI (§4.6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_tool_arguments")]
    pub arguments: String,
    #[serde(default, alias = "messageId")]
    pub message_id: Option<String>,
}

impl ToolCallRequest {
    /// Parse `arguments` as a JSON value (falling back to an empty JSON object if blank).
    pub fn arguments_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        let trimmed = self.arguments.trim();
        if trimmed.is_empty() {
            return Ok(serde_json::Value::Object(serde_json::Map::new()));
        }
        serde_json::from_str(trimmed)
    }
}

fn deserialize_tool_arguments<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Null => Ok("{}".to_owned()),
        other => Ok(other.to_string()),
    }
}

/// Outbound `tool_call_result` frame sent back to Timpim AI (§4.6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallResultPayload {
    pub event: String,
    pub call_id: String,
    pub content: String,
}

impl ToolCallResultPayload {
    /// Build a `tool_call_result` frame, enforcing UTF-8 safe `<= 64 KiB` truncation on `content`.
    pub fn new(call_id: impl Into<String>, content: &str) -> Self {
        Self {
            event: "tool_call_result".to_owned(),
            call_id: call_id.into(),
            content: sanitize_tool_result_content(content),
        }
    }
}

/// Truncate `s` cleanly on a UTF-8 character boundary to at most `max_bytes`.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Enforce the protocol `<= 64 KiB` limit on `tool_call_result.content` cleanly on a
/// UTF-8 character boundary, appending a short truncation marker when shortened.
pub fn sanitize_tool_result_content(content: &str) -> String {
    if content.len() <= MAX_TOOL_RESULT_BYTES {
        return content.to_owned();
    }
    let prefix_budget = MAX_TOOL_RESULT_BYTES.saturating_sub(TRUNCATION_SUFFIX.len());
    let prefix = truncate_utf8_bytes(content, prefix_budget);
    let mut out = String::with_capacity(prefix.len() + TRUNCATION_SUFFIX.len());
    out.push_str(prefix);
    out.push_str(TRUNCATION_SUFFIX);
    out
}

// ---------------------------------------------------------------------------
// Exponential Backoff & Deterministic Jitter (§3)
// ---------------------------------------------------------------------------

/// Base exponential backoff in seconds for `attempt` (`1s -> 2s -> 4s -> 8s -> 16s -> 30s` max).
pub fn base_backoff_secs(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(5);
    (1u64 << shift).min(MAX_BACKOFF_SECS)
}

/// Compute reconnect delay with deterministic per-device jitter, strictly bounded to `<= 30 s`.
pub fn backoff_delay(attempt: u32, device_id: &str) -> Duration {
    let base_secs = base_backoff_secs(attempt);
    let base_ms = base_secs * 1000;
    let max_ms = MAX_BACKOFF_SECS * 1000;

    let mut hasher = Sha256::new();
    hasher.update(device_id.as_bytes());
    hasher.update(b":");
    hasher.update(attempt.to_le_bytes());
    let digest = hasher.finalize();
    let sample = u64::from_le_bytes(digest[..8].try_into().unwrap_or([0; 8]));

    let jittered_ms = if base_ms >= max_ms {
        // Spread around [25.5s, 30.0s] at the cap so devices never herd on 30s.
        25_500 + (sample % 4_501)
    } else {
        let span = (base_ms / 5).max(1);
        (base_ms + (sample % (span + 1))).min(max_ms)
    };
    Duration::from_millis(jittered_ms)
}

// ---------------------------------------------------------------------------
// Live Presence HTTP Check (`GET /ws/browser/status`)
// ---------------------------------------------------------------------------

fn ensure_rustls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

/// Query `GET /ws/browser/status` for `env` using `token` (`Authorization: Bearer ...`).
pub async fn check_presence_http(
    env: &TimpimAiEnvironment,
    token: &str,
) -> Result<BrowserPresence, String> {
    let url = env.resolve_status_url()?;
    check_presence_http_url(&url, token).await
}

/// Query an explicit Browser Presence HTTP(S) `url` using `token`.
///
/// Permits `https://` for any host and `http://` strictly for loopback hosts.
pub async fn check_presence_http_url(url: &Url, token: &str) -> Result<BrowserPresence, String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("presence URL must not contain embedded credentials".to_owned());
    }
    let Some(host) = url.host() else {
        return Err("presence URL is missing a host".to_owned());
    };
    match url.scheme() {
        "https" => {},
        "http" if is_loopback_host(&host) => {},
        other => {
            return Err(format!(
                "presence URL must use https:// or local http:// (got '{other}://')"
            ));
        },
    }

    let auth_header = format_auth_header_value(token)?;
    ensure_rustls_provider();

    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

    let https = HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(provider)
        .map_err(|err| format!("failed to initialize TLS connector: {err}"))?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();

    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new())
        .timer(TokioTimer::new())
        .pool_timer(TokioTimer::new())
        .build(https);

    let request = Request::builder()
        .method(Method::GET)
        .uri(url.as_str())
        .header(header::AUTHORIZATION, auth_header)
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, format!("timpim/{BROWSER_VERSION}"))
        .body(Empty::<Bytes>::new())
        .map_err(|err| format!("failed to build presence request: {err}"))?;

    let response = tokio::time::timeout(PRESENCE_HTTP_TIMEOUT, client.request(request))
        .await
        .map_err(|_| {
            format!(
                "presence check timed out after {}s",
                PRESENCE_HTTP_TIMEOUT.as_secs()
            )
        })?
        .map_err(|err| format!("presence request failed: {err}"))?;

    let status = response.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err("authentication required (HTTP 401)".to_owned());
    }
    if status != StatusCode::OK {
        return Err(format!("presence check returned HTTP {}", status.as_u16()));
    }

    let collected = tokio::time::timeout(
        PRESENCE_HTTP_TIMEOUT,
        Limited::new(response.into_body(), MAX_PRESENCE_RESPONSE_BYTES).collect(),
    )
    .await
    .map_err(|_| "presence response body timed out".to_owned())?
    .map_err(|err| format!("failed to read presence response body: {err}"))?;

    serde_json::from_slice::<BrowserPresence>(&collected.to_bytes())
        .map_err(|err| format!("invalid presence JSON: {err}"))
}

/// Blocking wrapper around [`check_presence_http`] for synchronous callers outside Tokio.
pub fn check_presence_http_blocking(
    env: &TimpimAiEnvironment,
    token: &str,
) -> Result<BrowserPresence, String> {
    if tokio::runtime::Handle::try_current().is_ok() {
        let env = env.clone();
        let token = token.to_owned();
        return std::thread::Builder::new()
            .name("timpim-presence-http".to_owned())
            .spawn(move || check_presence_http_blocking(&env, &token))
            .map_err(|err| format!("failed to spawn presence check thread: {err}"))?
            .join()
            .map_err(|_| "presence check thread panicked".to_owned())?;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to create Tokio runtime for presence check: {err}"))?;
    rt.block_on(check_presence_http(env, token))
}

// ---------------------------------------------------------------------------
// Supervisor State, Commands & UI Events
// ---------------------------------------------------------------------------

/// Live connection state of [`TimpimWsClient`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected {
        device_id: String,
        official_browser: bool,
        registered_tools: usize,
        allow_remote_tools: bool,
        heartbeat_interval_secs: u64,
        idle_timeout_secs: u64,
        server_time_ms: i64,
    },
    Reconnecting {
        attempt: u32,
        backoff_ms: u64,
    },
    AuthRequired {
        reason: String,
    },
    Stopped,
}

impl ConnectionState {
    /// Returns `true` once `browser_welcome` has been acknowledged on the active socket.
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

/// Commands accepted by the [`TimpimWsClient`] background supervisor.
#[derive(Clone)]
pub enum TimpimWsCommand {
    /// Send a streaming chat turn (`MessageDTO` with `deltaFrames: true`).
    SendChat {
        question: String,
        channel_id: Option<String>,
        message_id: Option<String>,
        last_messages: Vec<ChatHistoryMessage>,
        model: Option<String>,
        enable_web_search: bool,
        client_tools: Vec<ToolSchema>,
    },
    /// Cancel the active streaming chat turn (`{"event":"stop-message"}`).
    StopMessage,
    /// Update live active-tab context and remote tool toggle (debounced `>= 500 ms`).
    UpdateState {
        active_tab: Option<ActiveTabContext>,
        allow_remote_tools: bool,
    },
    /// Reply to a [`TimpimWsEvent::ToolCallRequest`] (`<= 64 KiB` UTF-8 safe truncation).
    SendToolResult { call_id: String, content: String },
    /// Replace or clear the authentication token and reconnect immediately if valid.
    SetToken(Option<String>),
    /// Switch target environment and reconnect immediately.
    SetEnvironment(TimpimAiEnvironment),
    /// Atomically update target environment and auth token, reconnecting once if valid.
    SetEnvironmentAndToken {
        environment: TimpimAiEnvironment,
        token: Option<String>,
    },
    /// Replace advertised `browser__*` tools and re-register if connected.
    UpdateTools(Vec<ToolSchema>),
    /// Cancel backoff/auth-pause and reconnect immediately (e.g. OS wake / network change).
    ReconnectNow,
    /// Gracefully close the socket and stop the supervisor loop.
    Shutdown,
}

impl fmt::Debug for TimpimWsCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SendChat {
                question,
                channel_id,
                message_id,
                last_messages,
                model,
                enable_web_search,
                client_tools,
            } => f
                .debug_struct("SendChat")
                .field("question_len", &question.len())
                .field("channel_id", channel_id)
                .field("message_id", message_id)
                .field("last_messages_len", &last_messages.len())
                .field("model", model)
                .field("enable_web_search", enable_web_search)
                .field("client_tools_len", &client_tools.len())
                .finish(),
            Self::StopMessage => f.write_str("StopMessage"),
            Self::UpdateState {
                active_tab,
                allow_remote_tools,
            } => f
                .debug_struct("UpdateState")
                .field("active_tab", active_tab)
                .field("allow_remote_tools", allow_remote_tools)
                .finish(),
            Self::SendToolResult { call_id, content } => f
                .debug_struct("SendToolResult")
                .field("call_id", call_id)
                .field("content_len", &content.len())
                .finish(),
            Self::SetToken(tok) => f
                .debug_tuple("SetToken")
                .field(&tok.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::SetEnvironment(env) => f.debug_tuple("SetEnvironment").field(env).finish(),
            Self::SetEnvironmentAndToken { environment, token } => f
                .debug_struct("SetEnvironmentAndToken")
                .field("environment", environment)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::UpdateTools(tools) => f
                .debug_struct("UpdateTools")
                .field("count", &tools.len())
                .finish(),
            Self::ReconnectNow => f.write_str("ReconnectNow"),
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

/// Events emitted by [`TimpimWsClient`] to the browser UI / tool dispatcher.
#[derive(Clone, Debug, PartialEq)]
pub enum TimpimWsEvent {
    StateChanged(ConnectionState),
    AuthRequired {
        reason: String,
    },
    Welcome(BrowserWelcome),
    Presence(BrowserPresence),
    ChatStatus {
        message_id: Option<String>,
        code: Option<String>,
        content: String,
        count: Option<u32>,
    },
    ChatDelta {
        message_id: Option<String>,
        delta: String,
        delta_offset: usize,
        model: Option<String>,
        is_cumulative: bool,
    },
    ChatEnd {
        message_id: Option<String>,
        data: serde_json::Value,
    },
    ToolCallRequest(ToolCallRequest),
    SearchProgress {
        message_id: Option<String>,
        phase: String,
        raw: serde_json::Value,
    },
    ServerError {
        code: Option<String>,
        message: String,
        content: String,
        message_id: Option<String>,
        turn_stopped: bool,
    },
    Disconnected {
        reason: String,
    },
}

struct TimpimWsClientInner {
    device_id: String,
    state: Arc<RwLock<ConnectionState>>,
    cmd_tx: mpsc::Sender<TimpimWsCommand>,
    event_rx: Receiver<TimpimWsEvent>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    supervisor_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

fn join_pending_shutdown_threads() {
    let pending: Vec<ShutdownThread> = {
        let mut guard = SHUTDOWN_THREADS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    };
    for thread in pending {
        match thread
            .done_rx
            .recv_timeout(SHUTDOWN_WAIT_TIMEOUT + Duration::from_millis(250))
        {
            Ok(()) => {
                let _ = thread.handle.join();
            },
            Err(err) => {
                warn!("Timed out waiting for Timpim AI runtime shutdown helper thread: {err}");
            },
        }
    }
}

impl TimpimWsClientInner {
    fn shutdown_internal(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(TimpimWsCommand::Shutdown);
        self.shutdown_notify.notify_waiters();

        // Guard against deadlocking if somehow invoked from our own Tokio worker thread.
        if std::thread::current().name() == Some("timpim-ai-ws") {
            return;
        }

        // Hold the runtime Mutex while `shutdown_timeout` completes so concurrent callers
        // (e.g. `macos::deinit`) wait until worker threads have actually exited.
        let mut guard = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(runtime) = guard.take() else {
            return;
        };
        let supervisor_handle = self
            .supervisor_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if tokio::runtime::Handle::try_current().is_ok() {
            // Dropping a Tokio runtime inside another Tokio runtime panics; hand off to
            // a short-lived OS thread tracked so `shutdown()` joins it cleanly with bounded wait.
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
            let runtime_slot = Arc::new(Mutex::new(Some((runtime, supervisor_handle))));
            let runtime_for_thread = Arc::clone(&runtime_slot);
            match std::thread::Builder::new()
                .name("timpim-ai-ws-drop".to_owned())
                .spawn(move || {
                    if let Some((rt, handle)) = runtime_for_thread
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                    {
                        if let Some(handle) = handle {
                            rt.block_on(async move {
                                let _ = tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, handle).await;
                            });
                        }
                        rt.shutdown_timeout(SHUTDOWN_WAIT_TIMEOUT);
                    }
                    let _ = done_tx.send(());
                }) {
                Ok(handle) => {
                    let mut threads = SHUTDOWN_THREADS
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    // Reap any already-finished helper threads before pushing a new one.
                    let existing = std::mem::take(&mut *threads);
                    for entry in existing {
                        if entry.done_rx.try_recv().is_ok() {
                            let _ = entry.handle.join();
                        } else {
                            threads.push(entry);
                        }
                    }
                    threads.push(ShutdownThread { handle, done_rx });
                },
                Err(err) => {
                    warn!("Failed to spawn WebSocket runtime shutdown helper: {err}");
                    if let Some((rt, _)) = runtime_slot
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                    {
                        rt.shutdown_background();
                    }
                },
            }
        } else {
            if let Some(handle) = supervisor_handle {
                runtime.block_on(async move {
                    let _ = tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, handle).await;
                });
            }
            runtime.shutdown_timeout(SHUTDOWN_WAIT_TIMEOUT);
        }
        *self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ConnectionState::Stopped;
    }
}

impl Drop for TimpimWsClientInner {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

/// Always-on Timpim AI WebSocket client handle (`Clone`, thread-safe).
#[derive(Clone)]
pub struct TimpimWsClient {
    inner: Arc<TimpimWsClientInner>,
}

impl fmt::Debug for TimpimWsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimpimWsClient")
            .field("device_id", &self.inner.device_id)
            .field("state", &self.connection_state())
            .finish()
    }
}

impl TimpimWsClient {
    /// Start the always-on background WebSocket supervisor on a dedicated Tokio runtime.
    pub fn start(mut config: TimpimAiConfig) -> Result<Self, String> {
        if !is_valid_device_id(&config.device_id) {
            return Err("TimpimAiConfig::device_id must be 1..=96 [A-Za-z0-9._:-]".to_owned());
        }
        config.auth_token = config
            .auth_token
            .as_deref()
            .and_then(normalize_bearer_token);
        config.capabilities = sanitize_capabilities(config.capabilities);
        config.tools = sanitize_tools(config.tools);
        config.initial_active_tab = sanitize_active_tab_context(config.initial_active_tab);

        ensure_rustls_provider();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("timpim-ai-ws")
            .enable_all()
            .build()
            .map_err(|err| format!("failed to start Timpim AI WebSocket runtime: {err}"))?;

        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CHANNEL_CAPACITY);
        let state = Arc::new(RwLock::new(ConnectionState::Disconnected));
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let shutdown_notify = Arc::new(Notify::new());

        let supervisor_ctx = SupervisorContext {
            state: Arc::clone(&state),
            event_tx,
            event_rx: event_rx.clone(),
            ui_wake: config.ui_wake.clone(),
            shutdown_flag: Arc::clone(&shutdown_flag),
            shutdown_notify: Arc::clone(&shutdown_notify),
        };
        let supervisor_state = SupervisorState::from_config(&config);
        let device_id = config.device_id.clone();

        let supervisor_handle =
            runtime.spawn(run_supervisor(supervisor_ctx, supervisor_state, cmd_rx));

        let inner = Arc::new(TimpimWsClientInner {
            device_id,
            state,
            cmd_tx,
            event_rx,
            shutdown_flag,
            shutdown_notify,
            supervisor_handle: Mutex::new(Some(supervisor_handle)),
            runtime: Mutex::new(Some(runtime)),
        });
        register_active_client(&inner);

        Ok(Self { inner })
    }

    /// Snapshot of the current connection state.
    pub fn connection_state(&self) -> ConnectionState {
        self.inner
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns `true` when the WebSocket is connected and `browser_welcome` succeeded.
    pub fn is_connected(&self) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_connected()
    }

    /// Stable `device_id` advertised by this client.
    pub fn device_id(&self) -> &str {
        &self.inner.device_id
    }

    /// Crossbeam receiver yielding [`TimpimWsEvent`]s for the UI / tool dispatcher.
    pub fn events(&self) -> &Receiver<TimpimWsEvent> {
        &self.inner.event_rx
    }

    /// Non-blocking poll for the next pending [`TimpimWsEvent`].
    pub fn try_recv_event(&self) -> Option<TimpimWsEvent> {
        self.inner.event_rx.try_recv().ok()
    }

    /// Enqueue a [`TimpimWsCommand`] to the background supervisor without blocking the UI thread.
    pub fn send_command(&self, cmd: TimpimWsCommand) -> Result<(), String> {
        if self.inner.shutdown_flag.load(Ordering::Acquire) {
            return Err("TimpimWsClient is shut down".to_owned());
        }
        match self.inner.cmd_tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(dropped_cmd)) => {
                warn!(
                    "TimpimWsClient command channel full ({COMMAND_CHANNEL_CAPACITY}); dropping {dropped_cmd:?}"
                );
                Err("TimpimWsClient command queue is full".to_owned())
            },
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err("TimpimWsClient supervisor is no longer running".to_owned())
            },
        }
    }

    /// Send a streaming chat turn (`deltaFrames: true`).
    #[allow(clippy::too_many_arguments)]
    pub fn send_chat(
        &self,
        question: impl Into<String>,
        channel_id: Option<String>,
        message_id: Option<String>,
        last_messages: Vec<ChatHistoryMessage>,
        model: Option<String>,
        enable_web_search: bool,
        client_tools: Vec<ToolSchema>,
    ) -> Result<(), String> {
        self.send_command(TimpimWsCommand::SendChat {
            question: question.into(),
            channel_id,
            message_id,
            last_messages,
            model,
            enable_web_search,
            client_tools,
        })
    }

    /// Cancel an active streaming chat turn (`{"event":"stop-message"}`).
    pub fn stop_message(&self) -> Result<(), String> {
        self.send_command(TimpimWsCommand::StopMessage)
    }

    /// Update active tab context and remote-tool permission (debounced `>= 500 ms`).
    pub fn update_state(
        &self,
        active_tab: Option<ActiveTabContext>,
        allow_remote_tools: bool,
    ) -> Result<(), String> {
        self.send_command(TimpimWsCommand::UpdateState {
            active_tab,
            allow_remote_tools,
        })
    }

    /// Reply to a server `tool_call_request`, truncating `content` UTF-8 safely to `<= 64 KiB`.
    pub fn send_tool_result(
        &self,
        call_id: impl Into<String>,
        content: impl AsRef<str>,
    ) -> Result<(), String> {
        self.send_command(TimpimWsCommand::SendToolResult {
            call_id: call_id.into(),
            content: sanitize_tool_result_content(content.as_ref()),
        })
    }

    /// Cancel reconnect backoff / auth-pause and connect immediately.
    pub fn reconnect_now(&self) -> Result<(), String> {
        self.send_command(TimpimWsCommand::ReconnectNow)
    }

    /// Update (or clear) the auth token and trigger immediate reconnection when valid.
    pub fn set_token(&self, token: Option<String>) -> Result<(), String> {
        self.send_command(TimpimWsCommand::SetToken(token))
    }

    /// Switch the target Timpim AI environment and reconnect immediately.
    pub fn set_environment(&self, environment: TimpimAiEnvironment) -> Result<(), String> {
        self.send_command(TimpimWsCommand::SetEnvironment(environment))
    }

    /// Atomically update the target Timpim AI environment and auth token, reconnecting once if valid.
    pub fn set_environment_and_token(
        &self,
        environment: TimpimAiEnvironment,
        token: Option<String>,
    ) -> Result<(), String> {
        self.send_command(TimpimWsCommand::SetEnvironmentAndToken { environment, token })
    }

    /// Replace advertised `browser__*` tools and re-register if connected.
    pub fn update_tools(&self, tools: Vec<ToolSchema>) -> Result<(), String> {
        self.send_command(TimpimWsCommand::UpdateTools(tools))
    }

    /// Shut down the WebSocket connection and wait cleanly for the background runtime thread
    /// to exit (required on macOS where `deinit` checks `thread_count == 1`).
    pub fn shutdown(&self) {
        self.inner.shutdown_internal();
        join_pending_shutdown_threads();
    }
}

fn register_active_client(client: &Arc<TimpimWsClientInner>) {
    let mut guard = ACTIVE_CLIENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|weak| weak.strong_count() > 0);
    guard.push(Arc::downgrade(client));
}

/// Shut down all active [`TimpimWsClient`] instances before process exit.
pub fn shutdown() {
    let clients: Vec<Arc<TimpimWsClientInner>> = {
        let mut guard = ACTIVE_CLIENTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live: Vec<_> = guard.iter().filter_map(Weak::upgrade).collect();
        guard.clear();
        live
    };
    for client in clients {
        client.shutdown_internal();
    }
    join_pending_shutdown_threads();
}

// ---------------------------------------------------------------------------
// Supervisor Implementation
// ---------------------------------------------------------------------------

struct SupervisorContext {
    state: Arc<RwLock<ConnectionState>>,
    event_tx: Sender<TimpimWsEvent>,
    event_rx: Receiver<TimpimWsEvent>,
    ui_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
}

impl SupervisorContext {
    fn emit(&self, event: TimpimWsEvent) {
        let mut pending = event;
        for _ in 0..2 {
            match self.event_tx.try_send(pending) {
                Ok(()) => break,
                Err(TrySendError::Full(ev)) => {
                    warn!(
                        "Timpim AI event queue full ({EVENT_CHANNEL_CAPACITY}); dropping oldest event"
                    );
                    let _ = self.event_rx.try_recv();
                    pending = ev;
                },
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
        if let Some(wake) = &self.ui_wake {
            wake();
        }
    }

    fn set_state(&self, next: ConnectionState) {
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *guard == next {
                return;
            }
            *guard = next.clone();
        }
        self.emit(TimpimWsEvent::StateChanged(next));
    }

    fn emit_auth_required(&self, reason: impl Into<String>) {
        let reason = reason.into();
        self.set_state(ConnectionState::AuthRequired {
            reason: reason.clone(),
        });
        self.emit(TimpimWsEvent::AuthRequired { reason });
    }

    fn is_shutting_down(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }
}

struct SupervisorState {
    environment: TimpimAiEnvironment,
    device_id: String,
    auth_token: Option<String>,
    allow_remote_tools: bool,
    capabilities: Vec<String>,
    tools: Vec<ToolSchema>,
    active_tab: Option<ActiveTabContext>,
    last_sent_active_tab: Option<ActiveTabContext>,
    last_sent_allow_remote_tools: bool,
    auth_paused: bool,
    reconnect_attempt: u32,
}

impl SupervisorState {
    fn from_config(config: &TimpimAiConfig) -> Self {
        Self {
            environment: config.environment.clone(),
            device_id: config.device_id.clone(),
            auth_token: config.auth_token.clone(),
            allow_remote_tools: config.allow_remote_tools,
            capabilities: config.capabilities.clone(),
            tools: config.tools.clone(),
            active_tab: config.initial_active_tab.clone(),
            last_sent_active_tab: None,
            last_sent_allow_remote_tools: config.allow_remote_tools,
            auth_paused: false,
            reconnect_attempt: 0,
        }
    }

    fn build_hello(&self) -> BrowserHelloPayload {
        BrowserHelloPayload {
            event: "browser_hello".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            browser_name: BROWSER_NAME.to_owned(),
            browser_version: BROWSER_VERSION.to_owned(),
            device_id: self.device_id.clone(),
            allow_remote_tools: self.allow_remote_tools,
            capabilities: self.capabilities.clone(),
            active_tab: sanitize_active_tab_context(self.active_tab.clone()),
            tools: sanitize_tools(self.tools.clone()),
        }
    }

    fn build_state(&self) -> BrowserStatePayload {
        BrowserStatePayload {
            event: "browser_state".to_owned(),
            active_tab: sanitize_active_tab_context(self.active_tab.clone()),
            allow_remote_tools: self.allow_remote_tools,
            tools: None,
        }
    }
}

enum IdleOutcome {
    RetryNow,
    Shutdown,
}

enum ConnectOutcome {
    Connected(WebSocketStream<ConnectStream>),
    AuthPaused(String),
    RetryLater(String),
    RetryNow,
    Shutdown,
}

enum SessionExit {
    Reconnect,
    AuthPaused(String),
    Shutdown,
}

async fn race_shutdown<F, T>(ctx: &SupervisorContext, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    if ctx.is_shutting_down() {
        return None;
    }
    let mut fut = pin!(fut);
    let mut notified = pin!(ctx.shutdown_notify.notified());
    let _ = notified.as_mut().enable();
    if ctx.is_shutting_down() {
        return None;
    }
    std::future::poll_fn(|cx| {
        if ctx.is_shutting_down() {
            return Poll::Ready(None);
        }
        if let Poll::Ready(val) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(val));
        }
        if notified.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    })
    .await
}

async fn run_supervisor(
    ctx: SupervisorContext,
    mut state: SupervisorState,
    mut cmd_rx: mpsc::Receiver<TimpimWsCommand>,
) {
    loop {
        if ctx.is_shutting_down() {
            break;
        }

        if state.auth_paused || state.auth_token.is_none() {
            if !state.auth_paused {
                state.auth_paused = true;
                ctx.emit_auth_required("missing authentication token");
            }
            match park_while_paused(&ctx, &mut state, &mut cmd_rx).await {
                IdleOutcome::RetryNow => continue,
                IdleOutcome::Shutdown => break,
            }
        }

        ctx.set_state(ConnectionState::Connecting);
        match attempt_connect(&ctx, &mut state, &mut cmd_rx).await {
            ConnectOutcome::Connected(ws) => {
                state.reconnect_attempt = 0;
                match run_connected_session(&ctx, &mut state, &mut cmd_rx, ws).await {
                    SessionExit::Reconnect => {
                        state.reconnect_attempt = state.reconnect_attempt.saturating_add(1);
                        let delay = backoff_delay(state.reconnect_attempt, &state.device_id);
                        ctx.set_state(ConnectionState::Reconnecting {
                            attempt: state.reconnect_attempt,
                            backoff_ms: delay.as_millis() as u64,
                        });
                        match wait_backoff_or_command(&ctx, &mut state, &mut cmd_rx, delay).await {
                            IdleOutcome::RetryNow => continue,
                            IdleOutcome::Shutdown => break,
                        }
                    },
                    SessionExit::AuthPaused(reason) => {
                        state.auth_paused = true;
                        ctx.emit_auth_required(reason);
                    },
                    SessionExit::Shutdown => break,
                }
            },
            ConnectOutcome::AuthPaused(reason) => {
                state.auth_paused = true;
                ctx.emit_auth_required(reason);
            },
            ConnectOutcome::RetryNow => {
                state.reconnect_attempt = 0;
            },
            ConnectOutcome::RetryLater(reason) => {
                ctx.emit(TimpimWsEvent::Disconnected { reason });
                state.reconnect_attempt = state.reconnect_attempt.saturating_add(1);
                let delay = backoff_delay(state.reconnect_attempt, &state.device_id);
                ctx.set_state(ConnectionState::Reconnecting {
                    attempt: state.reconnect_attempt,
                    backoff_ms: delay.as_millis() as u64,
                });
                match wait_backoff_or_command(&ctx, &mut state, &mut cmd_rx, delay).await {
                    IdleOutcome::RetryNow => continue,
                    IdleOutcome::Shutdown => break,
                }
            },
            ConnectOutcome::Shutdown => break,
        }
    }

    ctx.set_state(ConnectionState::Stopped);
}

async fn park_while_paused(
    ctx: &SupervisorContext,
    state: &mut SupervisorState,
    cmd_rx: &mut mpsc::Receiver<TimpimWsCommand>,
) -> IdleOutcome {
    loop {
        let Some(maybe_cmd) = race_shutdown(ctx, cmd_rx.recv()).await else {
            return IdleOutcome::Shutdown;
        };
        let Some(cmd) = maybe_cmd else {
            return IdleOutcome::Shutdown;
        };
        match handle_offline_command(ctx, state, cmd) {
            OfflineCmdAction::Continue => {},
            OfflineCmdAction::WakeReconnect => return IdleOutcome::RetryNow,
            OfflineCmdAction::Shutdown => return IdleOutcome::Shutdown,
        }
    }
}

async fn wait_backoff_or_command(
    ctx: &SupervisorContext,
    state: &mut SupervisorState,
    cmd_rx: &mut mpsc::Receiver<TimpimWsCommand>,
    delay: Duration,
) -> IdleOutcome {
    let mut sleep = pin!(tokio::time::sleep(delay));
    let mut shutdown_notified = pin!(ctx.shutdown_notify.notified());
    let _ = shutdown_notified.as_mut().enable();

    enum BackoffWake {
        Timer,
        Command(Option<TimpimWsCommand>),
        Shutdown,
    }

    loop {
        if ctx.is_shutting_down() {
            return IdleOutcome::Shutdown;
        }
        let wake = std::future::poll_fn(|cx| {
            if ctx.is_shutting_down() {
                return Poll::Ready(BackoffWake::Shutdown);
            }
            if shutdown_notified.as_mut().poll(cx).is_ready() {
                return Poll::Ready(BackoffWake::Shutdown);
            }
            if let Poll::Ready(cmd) = cmd_rx.poll_recv(cx) {
                return Poll::Ready(BackoffWake::Command(cmd));
            }
            if sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(BackoffWake::Timer);
            }
            Poll::Pending
        })
        .await;

        match wake {
            BackoffWake::Shutdown => return IdleOutcome::Shutdown,
            BackoffWake::Timer => return IdleOutcome::RetryNow,
            BackoffWake::Command(None) => return IdleOutcome::Shutdown,
            BackoffWake::Command(Some(cmd)) => match handle_offline_command(ctx, state, cmd) {
                OfflineCmdAction::Continue => {},
                OfflineCmdAction::WakeReconnect => return IdleOutcome::RetryNow,
                OfflineCmdAction::Shutdown => return IdleOutcome::Shutdown,
            },
        }
    }
}

enum OfflineCmdAction {
    Continue,
    WakeReconnect,
    Shutdown,
}

fn handle_offline_command(
    ctx: &SupervisorContext,
    state: &mut SupervisorState,
    cmd: TimpimWsCommand,
) -> OfflineCmdAction {
    match cmd {
        TimpimWsCommand::Shutdown => OfflineCmdAction::Shutdown,
        TimpimWsCommand::SetToken(raw_token) => {
            state.auth_token = raw_token.as_deref().and_then(normalize_bearer_token);
            if state.auth_token.is_some() {
                state.auth_paused = false;
                state.reconnect_attempt = 0;
                OfflineCmdAction::WakeReconnect
            } else {
                state.auth_paused = true;
                ctx.emit_auth_required("authentication token cleared");
                OfflineCmdAction::Continue
            }
        },
        TimpimWsCommand::SetEnvironment(env) => {
            state.environment = env;
            if state.auth_token.is_some() {
                state.auth_paused = false;
                state.reconnect_attempt = 0;
                OfflineCmdAction::WakeReconnect
            } else {
                OfflineCmdAction::Continue
            }
        },
        TimpimWsCommand::SetEnvironmentAndToken { environment, token } => {
            state.environment = environment;
            state.auth_token = token.as_deref().and_then(normalize_bearer_token);
            if state.auth_token.is_some() {
                state.auth_paused = false;
                state.reconnect_attempt = 0;
                OfflineCmdAction::WakeReconnect
            } else {
                state.auth_paused = true;
                ctx.emit_auth_required("authentication token cleared");
                OfflineCmdAction::Continue
            }
        },
        TimpimWsCommand::ReconnectNow => {
            if state.auth_token.is_some() {
                state.auth_paused = false;
                state.reconnect_attempt = 0;
                OfflineCmdAction::WakeReconnect
            } else {
                state.auth_paused = true;
                ctx.emit_auth_required("missing authentication token");
                OfflineCmdAction::Continue
            }
        },
        TimpimWsCommand::UpdateState {
            active_tab,
            allow_remote_tools,
        } => {
            state.active_tab = sanitize_active_tab_context(active_tab);
            state.allow_remote_tools = allow_remote_tools;
            OfflineCmdAction::Continue
        },
        TimpimWsCommand::UpdateTools(tools) => {
            state.tools = sanitize_tools(tools);
            OfflineCmdAction::Continue
        },
        TimpimWsCommand::SendChat { message_id, .. } => {
            ctx.emit(TimpimWsEvent::ServerError {
                code: Some("disconnected".to_owned()),
                message: "Cannot send chat message while disconnected from Timpim AI.".to_owned(),
                content: String::new(),
                message_id,
                turn_stopped: false,
            });
            OfflineCmdAction::Continue
        },
        TimpimWsCommand::StopMessage | TimpimWsCommand::SendToolResult { .. } => {
            OfflineCmdAction::Continue
        },
    }
}

async fn attempt_connect(
    ctx: &SupervisorContext,
    state: &mut SupervisorState,
    cmd_rx: &mut mpsc::Receiver<TimpimWsCommand>,
) -> ConnectOutcome {
    let Some(token) = state.auth_token.clone() else {
        return ConnectOutcome::AuthPaused("missing authentication token".to_owned());
    };
    let ws_url = match state.environment.resolve_ws_url() {
        Ok(url) => url,
        Err(err) => return ConnectOutcome::RetryLater(err),
    };
    let request = match build_ws_handshake_request(&ws_url, &token) {
        Ok(req) => req,
        Err(err) => return ConnectOutcome::AuthPaused(err),
    };

    let mut ws_config = WebSocketConfig::default();
    ws_config.read_buffer_size = 32 * 1024;
    ws_config.write_buffer_size = 32 * 1024;
    ws_config.max_message_size = Some(16 * 1024 * 1024);
    ws_config.max_frame_size = Some(4 * 1024 * 1024);

    let mut connect_fut = pin!(connect_async_with_config(request, Some(ws_config)));
    let mut shutdown_notified = pin!(ctx.shutdown_notify.notified());
    let _ = shutdown_notified.as_mut().enable();

    enum ConnectWake {
        Finished(
            Result<
                (
                    WebSocketStream<ConnectStream>,
                    async_tungstenite::tungstenite::handshake::client::Response,
                ),
                WsError,
            >,
        ),
        Command(Option<TimpimWsCommand>),
        Shutdown,
    }

    loop {
        if ctx.is_shutting_down() {
            return ConnectOutcome::Shutdown;
        }
        let wake = std::future::poll_fn(|cx| {
            if ctx.is_shutting_down() {
                return Poll::Ready(ConnectWake::Shutdown);
            }
            if shutdown_notified.as_mut().poll(cx).is_ready() {
                return Poll::Ready(ConnectWake::Shutdown);
            }
            if let Poll::Ready(res) = connect_fut.as_mut().poll(cx) {
                return Poll::Ready(ConnectWake::Finished(res));
            }
            if let Poll::Ready(cmd) = cmd_rx.poll_recv(cx) {
                return Poll::Ready(ConnectWake::Command(cmd));
            }
            Poll::Pending
        })
        .await;

        match wake {
            ConnectWake::Shutdown => return ConnectOutcome::Shutdown,
            ConnectWake::Finished(Ok((ws, _resp))) => return ConnectOutcome::Connected(ws),
            ConnectWake::Finished(Err(WsError::Http(resp))) if resp.status().as_u16() == 401 => {
                return ConnectOutcome::AuthPaused(
                    "authentication rejected by server (HTTP 401)".to_owned(),
                );
            },
            ConnectWake::Finished(Err(err)) => {
                return ConnectOutcome::RetryLater(format!("WebSocket handshake failed: {err}"));
            },
            ConnectWake::Command(None) => return ConnectOutcome::Shutdown,
            ConnectWake::Command(Some(cmd)) => match handle_offline_command(ctx, state, cmd) {
                OfflineCmdAction::Continue => {},
                OfflineCmdAction::WakeReconnect => return ConnectOutcome::RetryNow,
                OfflineCmdAction::Shutdown => return ConnectOutcome::Shutdown,
            },
        }
    }
}

async fn run_connected_session(
    ctx: &SupervisorContext,
    state: &mut SupervisorState,
    cmd_rx: &mut mpsc::Receiver<TimpimWsCommand>,
    mut ws: WebSocketStream<ConnectStream>,
) -> SessionExit {
    if let Err(err) = send_json_frame(&mut ws, &state.build_hello()).await {
        ctx.emit(TimpimWsEvent::Disconnected {
            reason: format!("failed to send browser_hello: {err}"),
        });
        return SessionExit::Reconnect;
    }
    state.last_sent_active_tab = sanitize_active_tab_context(state.active_tab.clone());
    state.last_sent_allow_remote_tools = state.allow_remote_tools;

    let mut heartbeat_interval = Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL_SECS);
    let mut pong_timeout = Duration::from_secs(PONG_TIMEOUT_SECS);
    let mut heartbeat_sleep: std::pin::Pin<&mut Sleep> =
        pin!(tokio::time::sleep(heartbeat_interval));
    let mut pong_sleep: std::pin::Pin<&mut Sleep> = pin!(tokio::time::sleep(pong_timeout));
    let mut debounce_sleep: std::pin::Pin<&mut Sleep> =
        pin!(tokio::time::sleep(Duration::from_millis(STATE_DEBOUNCE_MS)));
    let mut shutdown_notified = pin!(ctx.shutdown_notify.notified());
    let _ = shutdown_notified.as_mut().enable();

    let mut awaiting_pong = false;
    let mut pending_state_update = false;

    enum SessionWake {
        WsFrame(Option<Result<Message, WsError>>),
        Command(Option<TimpimWsCommand>),
        HeartbeatTick,
        PongTimeout,
        DebounceFlush,
        Shutdown,
    }

    loop {
        if ctx.is_shutting_down() {
            let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
            return SessionExit::Shutdown;
        }

        let wake = std::future::poll_fn(|cx| {
            if ctx.is_shutting_down() {
                return Poll::Ready(SessionWake::Shutdown);
            }
            if shutdown_notified.as_mut().poll(cx).is_ready() {
                return Poll::Ready(SessionWake::Shutdown);
            }
            if let Poll::Ready(frame) = ws.poll_next_unpin(cx) {
                return Poll::Ready(SessionWake::WsFrame(frame));
            }
            if let Poll::Ready(cmd) = cmd_rx.poll_recv(cx) {
                return Poll::Ready(SessionWake::Command(cmd));
            }
            if awaiting_pong && pong_sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(SessionWake::PongTimeout);
            }
            if heartbeat_sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(SessionWake::HeartbeatTick);
            }
            if pending_state_update && debounce_sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(SessionWake::DebounceFlush);
            }
            Poll::Pending
        })
        .await;

        match wake {
            SessionWake::Shutdown | SessionWake::Command(None) => {
                let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                return SessionExit::Shutdown;
            },
            SessionWake::HeartbeatTick => {
                heartbeat_sleep
                    .as_mut()
                    .reset(Instant::now() + heartbeat_interval);
                if let Err(err) = ws.send(Message::text("ping")).await {
                    ctx.emit(TimpimWsEvent::Disconnected {
                        reason: format!("keepalive ping send failed: {err}"),
                    });
                    return SessionExit::Reconnect;
                }
                if !awaiting_pong {
                    awaiting_pong = true;
                    pong_sleep.as_mut().reset(Instant::now() + pong_timeout);
                }
            },
            SessionWake::PongTimeout => {
                ctx.emit(TimpimWsEvent::Disconnected {
                    reason: format!("missed pong reply within {}s", pong_timeout.as_secs()),
                });
                let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                return SessionExit::Reconnect;
            },
            SessionWake::DebounceFlush => {
                pending_state_update = false;
                let sanitized_tab = sanitize_active_tab_context(state.active_tab.clone());
                if sanitized_tab != state.last_sent_active_tab
                    || state.allow_remote_tools != state.last_sent_allow_remote_tools
                {
                    let payload = state.build_state();
                    if let Err(err) = send_json_frame(&mut ws, &payload).await {
                        ctx.emit(TimpimWsEvent::Disconnected {
                            reason: format!("failed to send browser_state: {err}"),
                        });
                        return SessionExit::Reconnect;
                    }
                    state.last_sent_active_tab = sanitized_tab;
                    state.last_sent_allow_remote_tools = state.allow_remote_tools;
                }
            },
            SessionWake::WsFrame(None) => {
                ctx.emit(TimpimWsEvent::Disconnected {
                    reason: "WebSocket stream closed by peer".to_owned(),
                });
                return SessionExit::Reconnect;
            },
            SessionWake::WsFrame(Some(Err(err))) => {
                ctx.emit(TimpimWsEvent::Disconnected {
                    reason: format!("WebSocket read error: {err}"),
                });
                return SessionExit::Reconnect;
            },
            SessionWake::WsFrame(Some(Ok(msg))) => match msg {
                Message::Text(text) => {
                    let s = text.as_str();
                    if s == "pong" {
                        awaiting_pong = false;
                        continue;
                    }
                    if s == "ping" {
                        if let Err(err) = ws.send(Message::text("pong")).await {
                            ctx.emit(TimpimWsEvent::Disconnected {
                                reason: format!("failed to reply pong: {err}"),
                            });
                            return SessionExit::Reconnect;
                        }
                        continue;
                    }
                    match handle_inbound_json(ctx, state, s) {
                        InboundAction::Continue {
                            new_heartbeat_secs: Some(secs),
                        } => {
                            let clamped = secs.clamp(1, 300);
                            heartbeat_interval = Duration::from_secs(clamped);
                            pong_timeout = if clamped < 10 {
                                Duration::from_secs((clamped / 2).clamp(1, PONG_TIMEOUT_SECS))
                            } else {
                                Duration::from_secs(PONG_TIMEOUT_SECS)
                            };
                            heartbeat_sleep
                                .as_mut()
                                .reset(Instant::now() + heartbeat_interval);
                        },
                        InboundAction::Continue {
                            new_heartbeat_secs: None,
                        } => {},
                        InboundAction::AuthRequired(reason) => {
                            let _ =
                                tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                            return SessionExit::AuthPaused(reason);
                        },
                    }
                },
                Message::Ping(payload) => {
                    // Tungstenite queues an automatic Pong on read(); flush it promptly.
                    if let Err(err) = ws.send(Message::Pong(payload)).await {
                        ctx.emit(TimpimWsEvent::Disconnected {
                            reason: format!("failed to flush pong control frame: {err}"),
                        });
                        return SessionExit::Reconnect;
                    }
                },
                Message::Close(frame) => {
                    if let Some(CloseFrame { code, reason }) = frame
                        && u16::from(code) == WS_CLOSE_SESSION_ENDED
                    {
                        let msg = if reason.is_empty() {
                            "session ended (WS 4401)".to_owned()
                        } else {
                            format!("session ended (WS 4401): {reason}")
                        };
                        return SessionExit::AuthPaused(msg);
                    }
                    ctx.emit(TimpimWsEvent::Disconnected {
                        reason: "WebSocket closed by server".to_owned(),
                    });
                    return SessionExit::Reconnect;
                },
                Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {},
            },
            SessionWake::Command(Some(cmd)) => match cmd {
                TimpimWsCommand::Shutdown => {
                    let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                    return SessionExit::Shutdown;
                },
                TimpimWsCommand::SendChat {
                    question,
                    channel_id,
                    message_id,
                    last_messages,
                    model,
                    enable_web_search,
                    client_tools,
                } => {
                    let sanitized_tools = sanitize_tools(client_tools);
                    let dto = MessageDto {
                        question,
                        channel_id,
                        message_id,
                        last_messages,
                        model,
                        delta_frames: true,
                        enable_web_search,
                        client_tools: (!sanitized_tools.is_empty()).then_some(sanitized_tools),
                    };
                    if let Err(err) = send_json_frame(&mut ws, &dto).await {
                        ctx.emit(TimpimWsEvent::Disconnected {
                            reason: format!("failed to send chat turn: {err}"),
                        });
                        return SessionExit::Reconnect;
                    }
                },
                TimpimWsCommand::StopMessage => {
                    #[derive(Serialize)]
                    struct StopPayload {
                        event: &'static str,
                    }
                    if let Err(err) = send_json_frame(
                        &mut ws,
                        &StopPayload {
                            event: "stop-message",
                        },
                    )
                    .await
                    {
                        ctx.emit(TimpimWsEvent::Disconnected {
                            reason: format!("failed to send stop-message: {err}"),
                        });
                        return SessionExit::Reconnect;
                    }
                },
                TimpimWsCommand::UpdateState {
                    active_tab,
                    allow_remote_tools,
                } => {
                    state.active_tab = sanitize_active_tab_context(active_tab);
                    state.allow_remote_tools = allow_remote_tools;
                    let cleared_active_tab =
                        state.last_sent_active_tab.is_some() && state.active_tab.is_none();
                    let disabled_remote_tools =
                        state.last_sent_allow_remote_tools && !state.allow_remote_tools;
                    let differs = state.active_tab != state.last_sent_active_tab
                        || state.allow_remote_tools != state.last_sent_allow_remote_tools;
                    if cleared_active_tab || disabled_remote_tools {
                        pending_state_update = false;
                        let payload = state.build_state();
                        if let Err(err) = send_json_frame(&mut ws, &payload).await {
                            ctx.emit(TimpimWsEvent::Disconnected {
                                reason: format!("failed to send browser_state: {err}"),
                            });
                            return SessionExit::Reconnect;
                        }
                        state.last_sent_active_tab = state.active_tab.clone();
                        state.last_sent_allow_remote_tools = state.allow_remote_tools;
                    } else if differs {
                        if !pending_state_update {
                            pending_state_update = true;
                            debounce_sleep
                                .as_mut()
                                .reset(Instant::now() + Duration::from_millis(STATE_DEBOUNCE_MS));
                        }
                    } else {
                        pending_state_update = false;
                    }
                },
                TimpimWsCommand::SendToolResult { call_id, content } => {
                    let payload = ToolCallResultPayload::new(call_id, &content);
                    if let Err(err) = send_json_frame(&mut ws, &payload).await {
                        ctx.emit(TimpimWsEvent::Disconnected {
                            reason: format!("failed to send tool_call_result: {err}"),
                        });
                        return SessionExit::Reconnect;
                    }
                },
                TimpimWsCommand::UpdateTools(tools) => {
                    state.tools = sanitize_tools(tools);
                    if let Err(err) = send_json_frame(&mut ws, &state.build_hello()).await {
                        ctx.emit(TimpimWsEvent::Disconnected {
                            reason: format!("failed to refresh browser_hello tools: {err}"),
                        });
                        return SessionExit::Reconnect;
                    }
                },
                TimpimWsCommand::SetToken(raw_token) => {
                    state.auth_token = raw_token.as_deref().and_then(normalize_bearer_token);
                    let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                    if state.auth_token.is_none() {
                        return SessionExit::AuthPaused("authentication token cleared".to_owned());
                    }
                    state.auth_paused = false;
                    state.reconnect_attempt = 0;
                    return SessionExit::Reconnect;
                },
                TimpimWsCommand::SetEnvironment(env) => {
                    state.environment = env;
                    let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                    return SessionExit::Reconnect;
                },
                TimpimWsCommand::SetEnvironmentAndToken { environment, token } => {
                    state.environment = environment;
                    state.auth_token = token.as_deref().and_then(normalize_bearer_token);
                    let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                    if state.auth_token.is_none() {
                        return SessionExit::AuthPaused("authentication token cleared".to_owned());
                    }
                    state.auth_paused = false;
                    state.reconnect_attempt = 0;
                    return SessionExit::Reconnect;
                },
                TimpimWsCommand::ReconnectNow => {
                    let _ = tokio::time::timeout(GRACEFUL_CLOSE_TIMEOUT, ws.close(None)).await;
                    return SessionExit::Reconnect;
                },
            },
        }
    }
}

async fn send_json_frame<T: Serialize>(
    ws: &mut WebSocketStream<ConnectStream>,
    payload: &T,
) -> Result<(), String> {
    let encoded =
        serde_json::to_string(payload).map_err(|err| format!("JSON serialize error: {err}"))?;
    ws.send(Message::text(encoded))
        .await
        .map_err(|err| err.to_string())
}

enum InboundAction {
    Continue { new_heartbeat_secs: Option<u64> },
    AuthRequired(String),
}

fn handle_inbound_json(
    ctx: &SupervisorContext,
    _state: &mut SupervisorState,
    raw: &str,
) -> InboundAction {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        debug!("Ignoring non-JSON text frame from Timpim AI WebSocket");
        return InboundAction::Continue {
            new_heartbeat_secs: None,
        };
    };

    if let Some(event_name) = value.get("event").and_then(|v| v.as_str()) {
        match event_name {
            "browser_welcome" => match serde_json::from_value::<BrowserWelcome>(value) {
                Ok(welcome) => {
                    let hb = welcome.heartbeat_interval_secs;
                    ctx.set_state(ConnectionState::Connected {
                        device_id: welcome.device_id.clone(),
                        official_browser: welcome.official_browser,
                        registered_tools: welcome.registered_tools,
                        allow_remote_tools: welcome.allow_remote_tools,
                        heartbeat_interval_secs: hb,
                        idle_timeout_secs: welcome.idle_timeout_secs,
                        server_time_ms: welcome.server_time_ms,
                    });
                    ctx.emit(TimpimWsEvent::Welcome(welcome));
                    return InboundAction::Continue {
                        new_heartbeat_secs: Some(hb),
                    };
                },
                Err(err) => warn!("Failed to parse browser_welcome frame: {err}"),
            },
            "browser_presence" => match serde_json::from_value::<BrowserPresence>(value) {
                Ok(presence) => ctx.emit(TimpimWsEvent::Presence(presence)),
                Err(err) => warn!("Failed to parse browser_presence frame: {err}"),
            },
            "status" => {
                let content = value
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let code = value
                    .get("code")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let count = value
                    .get("count")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok());
                let message_id = value
                    .get("message_id")
                    .or_else(|| value.get("messageId"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                ctx.emit(TimpimWsEvent::ChatStatus {
                    message_id,
                    code,
                    content,
                    count,
                });
            },
            "end" => {
                let message_id = value
                    .get("messageId")
                    .or_else(|| value.get("message_id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let data = value
                    .get("data")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                ctx.emit(TimpimWsEvent::ChatEnd { message_id, data });
            },
            "tool_call_request" => match serde_json::from_value::<ToolCallRequest>(value) {
                Ok(req) => ctx.emit(TimpimWsEvent::ToolCallRequest(req)),
                Err(err) => warn!("Failed to parse tool_call_request frame: {err}"),
            },
            "search_progress" => {
                let message_id = value
                    .get("messageId")
                    .or_else(|| value.get("message_id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let phase = value
                    .get("phase")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                ctx.emit(TimpimWsEvent::SearchProgress {
                    message_id,
                    phase,
                    raw: value,
                });
            },
            "error" => {
                let code = value
                    .get("code")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let message = value
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let content = value
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let message_id = value
                    .get("message_id")
                    .or_else(|| value.get("messageId"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let turn_stopped = value
                    .get("turn_stopped")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let is_auth_required = code.as_deref() == Some("auth_required");
                let auth_reason = if !message.is_empty() {
                    message.clone()
                } else {
                    "authentication required".to_owned()
                };
                ctx.emit(TimpimWsEvent::ServerError {
                    code,
                    message,
                    content,
                    message_id,
                    turn_stopped,
                });
                if is_auth_required {
                    return InboundAction::AuthRequired(auth_reason);
                }
            },
            other => {
                debug!("Ignoring unhandled Timpim AI WebSocket event '{other}'");
            },
        }
        return InboundAction::Continue {
            new_heartbeat_secs: None,
        };
    }

    // Content delta frames (`{"delta":...}` or legacy `{"content":...}`) carry no `event` key.
    if let Some(obj) = value.as_object() {
        let message_id = obj
            .get("message_id")
            .or_else(|| obj.get("messageId"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let model = obj.get("model").and_then(|v| v.as_str()).map(str::to_owned);
        let delta_offset = obj
            .get("delta_offset")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);

        if let Some(delta) = obj.get("delta").and_then(|v| v.as_str()) {
            let is_cumulative = obj.contains_key("content");
            ctx.emit(TimpimWsEvent::ChatDelta {
                message_id,
                delta: delta.to_owned(),
                delta_offset,
                model,
                is_cumulative,
            });
        } else if let Some(content) = obj.get("content").and_then(|v| v.as_str()) {
            ctx.emit(TimpimWsEvent::ChatDelta {
                message_id,
                delta: content.to_owned(),
                delta_offset,
                model,
                is_cumulative: true,
            });
        }
    }

    InboundAction::Continue {
        new_heartbeat_secs: None,
    }
}

// ---------------------------------------------------------------------------
// Comprehensive Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use async_tungstenite::tokio::accept_hdr_async;
    use async_tungstenite::tungstenite::handshake::server::{
        ErrorResponse, Request as ServerRequest, Response as ServerResponse,
    };
    use async_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use serde_json::json;
    use servo_passwords::FixedKeyProvider;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "timpim-ws-test-{label}-{}-{seq}",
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

    fn block_on_test<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test tokio runtime")
            .block_on(fut)
    }

    fn wait_for_event<P>(
        rx: &Receiver<TimpimWsEvent>,
        timeout: Duration,
        mut predicate: P,
    ) -> TimpimWsEvent
    where
        P: FnMut(&TimpimWsEvent) -> bool,
    {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for expected TimpimWsEvent"
            );
            match rx.recv_timeout(remaining) {
                Ok(ev) if predicate(&ev) => return ev,
                Ok(_) => continue,
                Err(err) => panic!("timed out receiving TimpimWsEvent: {err}"),
            }
        }
    }

    #[test]
    fn environments_default_and_url_validation() {
        let default_env = TimpimAiEnvironment::default();
        assert_eq!(default_env, TimpimAiEnvironment::Homologacao);
        assert_eq!(default_env.ws_url().unwrap().as_str(), HLG_WS_URL);
        assert_eq!(default_env.status_url().unwrap().as_str(), HLG_STATUS_URL);

        assert_eq!(
            TimpimAiEnvironment::Production.ws_url().unwrap().as_str(),
            PROD_WS_URL
        );
        assert_eq!(
            TimpimAiEnvironment::Production
                .status_url()
                .unwrap()
                .as_str(),
            PROD_STATUS_URL
        );
        assert_eq!(
            TimpimAiEnvironment::LocalDev.ws_url().unwrap().as_str(),
            LOCAL_WS_URL
        );
        assert_eq!(
            TimpimAiEnvironment::LocalDev.status_url().unwrap().as_str(),
            LOCAL_STATUS_URL
        );

        // Custom allows wss:// and localhost/loopback ws://.
        let custom_wss = TimpimAiEnvironment::Custom("wss://edge.timpim.ai/ws/chat".to_owned());
        assert_eq!(
            custom_wss.ws_url().unwrap().as_str(),
            "wss://edge.timpim.ai/ws/chat"
        );
        assert_eq!(
            custom_wss.status_url().unwrap().as_str(),
            "https://edge.timpim.ai/ws/browser/status"
        );

        assert!(
            TimpimAiEnvironment::Custom("ws://localhost:9000/ws/chat".to_owned())
                .ws_url()
                .is_ok()
        );
        assert!(
            TimpimAiEnvironment::Custom("ws://127.0.0.1:9001/ws/chat".to_owned())
                .ws_url()
                .is_ok()
        );
        assert!(
            TimpimAiEnvironment::Custom("ws://[::1]:9002/ws/chat".to_owned())
                .ws_url()
                .is_ok()
        );

        // Rejects insecure non-local ws://, non-WS schemes, and embedded userinfo.
        assert!(
            TimpimAiEnvironment::Custom("ws://api.aizzy.ai/ws/chat".to_owned())
                .ws_url()
                .is_err()
        );
        assert!(
            TimpimAiEnvironment::Custom("ws://192.168.1.20:8080/ws/chat".to_owned())
                .ws_url()
                .is_err()
        );
        assert!(
            TimpimAiEnvironment::Custom("https://api.aizzy.ai/ws/chat".to_owned())
                .ws_url()
                .is_err()
        );
        assert!(
            TimpimAiEnvironment::Custom("wss://user:pass@api.aizzy.ai/ws/chat".to_owned())
                .ws_url()
                .is_err()
        );

        // Env override takes precedence and enforces the exact same security rules.
        assert_eq!(
            default_env
                .resolve_ws_url_with_override(Some("ws://127.0.0.1:7777/ws/chat"))
                .unwrap()
                .as_str(),
            "ws://127.0.0.1:7777/ws/chat"
        );
        assert_eq!(
            default_env
                .resolve_status_url_with_override(Some("ws://127.0.0.1:7777/ws/chat"))
                .unwrap()
                .as_str(),
            "http://127.0.0.1:7777/ws/browser/status"
        );
        assert!(
            default_env
                .resolve_ws_url_with_override(Some("ws://remote.attacker.test/ws/chat"))
                .is_err()
        );
        assert_eq!(
            default_env
                .resolve_ws_url_with_override(Some("   "))
                .unwrap()
                .as_str(),
            HLG_WS_URL
        );
    }

    #[test]
    fn device_id_is_valid_and_persisted() {
        let dir = TestDir::new("device-id");
        let first = load_or_create_device_id(Some(dir.path()));
        assert!(is_valid_device_id(&first));
        let second = load_or_create_device_id(Some(dir.path()));
        assert_eq!(first, second);

        // Invalid persisted value is healed with a fresh valid ID.
        fs::write(dir.path().join(DEVICE_ID_FILENAME), "bad id with spaces!\n").unwrap();
        let healed = load_or_create_device_id(Some(dir.path()));
        assert!(is_valid_device_id(&healed));
        assert_ne!(healed, "bad id with spaces!");
    }

    #[test]
    fn origin_and_active_tab_sanitization_enforces_privacy() {
        assert_eq!(
            sanitize_origin("https://example.com/docs/path?secret=123#frag").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            sanitize_origin("https://example.com:443/path").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            sanitize_origin("https://example.com:8443/path?a=b").as_deref(),
            Some("https://example.com:8443")
        );
        assert_eq!(
            sanitize_origin("http://127.0.0.1:8080/hello").as_deref(),
            Some("http://127.0.0.1:8080")
        );

        // Reject userinfo, private/internal schemes, javascript:, data:, file:, about:, timpim:.
        assert_eq!(sanitize_origin("https://user:pass@example.com/"), None);
        assert_eq!(sanitize_origin("https://user@example.com/"), None);
        assert_eq!(sanitize_origin("file:///Users/test/secret.txt"), None);
        assert_eq!(sanitize_origin("about:blank"), None);
        assert_eq!(sanitize_origin("about:passwords"), None);
        assert_eq!(sanitize_origin("timpim://settings"), None);
        assert_eq!(sanitize_origin("servo:history"), None);
        assert_eq!(sanitize_origin("javascript:alert(1)"), None);
        assert_eq!(sanitize_origin("data:text/html,hi"), None);
        assert_eq!(sanitize_origin("blob:https://example.com/123"), None);

        // Non-private http(s) tab keeps tab_id, sanitized title, and origin only.
        let public_tab = sanitize_active_tab(
            "tab-1",
            "  Example\nDocs  ",
            "https://doc.rust-lang.org/std/index.html?q=vec#methods",
            false,
        )
        .expect("public https tab kept");
        assert_eq!(public_tab.tab_id, "tab-1");
        assert_eq!(public_tab.title, "ExampleDocs");
        assert_eq!(public_tab.origin, "https://doc.rust-lang.org");

        // Private / incognito tab ALWAYS redacts to None (`null`), even on valid https://.
        assert_eq!(
            sanitize_active_tab("tab-2", "Secret", "https://example.com/", true),
            None
        );
        assert_eq!(
            sanitize_active_tab("tab-3", "Settings", "timpim://settings", false),
            None
        );
    }

    #[test]
    fn handshake_omits_origin_and_vault_encrypts_token_without_logging() {
        let url = Url::parse(HLG_WS_URL).unwrap();
        let req = build_ws_handshake_request(&url, "Bearer az_secret_key_123").unwrap();
        assert!(!req.headers().contains_key(ORIGIN));
        assert_eq!(
            req.headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer az_secret_key_123")
        );

        assert!(normalize_bearer_token("").is_none());
        assert!(normalize_bearer_token("Bearer   ").is_none());
        assert!(normalize_bearer_token("tok\r\ninjected: header").is_none());

        // Encrypted storage round-trip in PasswordVault.
        let vault = PasswordVault::open_in_memory(&FixedKeyProvider([0x42; 32])).unwrap();
        assert_eq!(load_token_from_vault(&vault).unwrap(), None);
        save_token_to_vault(&vault, "Bearer az_vault_token_987").unwrap();
        assert_eq!(
            load_token_from_vault(&vault).unwrap().as_deref(),
            Some("az_vault_token_987")
        );
        assert!(clear_token_from_vault(&vault).unwrap());
        assert_eq!(load_token_from_vault(&vault).unwrap(), None);

        // Debug representations must never leak raw secret tokens.
        let cfg = TimpimAiConfig {
            auth_token: Some("az_super_secret_do_not_log".to_owned()),
            ..TimpimAiConfig::default()
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains("az_super_secret_do_not_log"));
        assert!(cfg_dbg.contains("<redacted>"));

        let cmd = TimpimWsCommand::SetToken(Some("jwt.secret.payload".to_owned()));
        let cmd_dbg = format!("{cmd:?}");
        assert!(!cmd_dbg.contains("jwt.secret.payload"));
        assert!(cmd_dbg.contains("<redacted>"));

        let env_cmd = TimpimWsCommand::SetEnvironmentAndToken {
            environment: TimpimAiEnvironment::LocalDev,
            token: Some("az_atomic_secret".to_owned()),
        };
        let env_cmd_dbg = format!("{env_cmd:?}");
        assert!(!env_cmd_dbg.contains("az_atomic_secret"));
        assert!(env_cmd_dbg.contains("<redacted>"));
        assert!(env_cmd_dbg.contains("LocalDev"));
    }

    #[test]
    fn wire_frames_round_trip_and_64kib_utf8_truncation() {
        let valid_tool = ToolSchema {
            name: "browser__read_page".to_owned(),
            description: "Read page text".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        };
        let bad_prefix_tool = ToolSchema {
            name: "shell__exec".to_owned(),
            description: "Invalid".to_owned(),
            parameters: json!({}),
        };
        let oversized_tool = ToolSchema {
            name: "browser__huge".to_owned(),
            description: "Oversized schema".to_owned(),
            parameters: json!({ "pad": "x".repeat(MAX_TOOL_SCHEMA_BYTES + 64) }),
        };
        let filtered = sanitize_tools(vec![valid_tool.clone(), bad_prefix_tool, oversized_tool]);
        assert_eq!(filtered, vec![valid_tool.clone()]);

        let hello = BrowserHelloPayload {
            event: "browser_hello".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            browser_name: BROWSER_NAME.to_owned(),
            browser_version: "0.9.0".to_owned(),
            device_id: "mac-deadbeef".to_owned(),
            allow_remote_tools: true,
            capabilities: default_capabilities(),
            active_tab: sanitize_active_tab("tab-1", "Home", "https://example.com/a?x=1", false),
            tools: filtered.clone(),
        };
        let hello_json = serde_json::to_string(&hello).unwrap();
        let hello_back: BrowserHelloPayload = serde_json::from_str(&hello_json).unwrap();
        assert_eq!(hello_back, hello);

        // `browser_state` explicitly serializes `"active_tab": null` when absent/private.
        let state_null = BrowserStatePayload {
            event: "browser_state".to_owned(),
            active_tab: None,
            allow_remote_tools: false,
            tools: None,
        };
        let state_val = serde_json::to_value(&state_null).unwrap();
        assert_eq!(state_val["event"], "browser_state");
        assert!(state_val.get("active_tab").is_some_and(|v| v.is_null()));
        assert_eq!(state_val["allow_remote_tools"], false);
        assert!(state_val.get("tools").is_none());

        // `MessageDto` preserves exact camelCase wire keys.
        let dto = MessageDto {
            question: "Summarize".to_owned(),
            channel_id: Some("timpim-sidebar-1".to_owned()),
            message_id: Some("msg_123".to_owned()),
            last_messages: vec![ChatHistoryMessage {
                role: "user".to_owned(),
                content: "Prev".to_owned(),
                message_id: None,
                tool_call_id: None,
            }],
            model: Some("auto:best".to_owned()),
            delta_frames: true,
            enable_web_search: false,
            client_tools: Some(vec![valid_tool]),
        };
        let dto_val = serde_json::to_value(&dto).unwrap();
        assert_eq!(dto_val["channelId"], "timpim-sidebar-1");
        assert_eq!(dto_val["messageId"], "msg_123");
        assert_eq!(dto_val["deltaFrames"], true);
        assert_eq!(dto_val["enableWebSearch"], false);
        assert!(dto_val["lastMessages"].is_array());
        assert!(dto_val["clientTools"].is_array());
        let dto_back: MessageDto = serde_json::from_value(dto_val).unwrap();
        assert_eq!(dto_back, dto);

        // Multi-byte UTF-8 tool result truncation strictly stays `<= 64 KiB` on char boundary.
        let huge_emoji = "🚀".repeat(20_000); // 80,000 bytes (> 64 KiB)
        let result = ToolCallResultPayload::new("msg_1:call_1", &huge_emoji);
        assert!(result.content.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(result.content.ends_with(TRUNCATION_SUFFIX));
        let round_trip: ToolCallResultPayload =
            serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
        assert_eq!(round_trip, result);
    }

    #[test]
    fn backoff_schedule_and_deterministic_jitter_bounds() {
        assert_eq!(base_backoff_secs(1), 1);
        assert_eq!(base_backoff_secs(2), 2);
        assert_eq!(base_backoff_secs(3), 4);
        assert_eq!(base_backoff_secs(4), 8);
        assert_eq!(base_backoff_secs(5), 16);
        assert_eq!(base_backoff_secs(6), 30);
        assert_eq!(base_backoff_secs(20), 30);

        for attempt in 1..=12 {
            let d1 = backoff_delay(attempt, "mac-11223344");
            let d2 = backoff_delay(attempt, "mac-11223344");
            assert_eq!(d1, d2, "jitter must be deterministic per device+attempt");
            assert!(d1 >= Duration::from_secs(1));
            assert!(d1 <= Duration::from_secs(MAX_BACKOFF_SECS));
        }
    }

    #[test]
    fn end_to_end_mock_websocket_handshake_keepalive_tools_chat_and_shutdown() {
        let dir = TestDir::new("e2e-ws");
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let server_thread = std::thread::spawn(move || {
            block_on_test(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                addr_tx.send(addr).unwrap();

                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_hdr_async(
                    stream,
                    |req: &ServerRequest,
                     resp: ServerResponse|
                     -> Result<ServerResponse, ErrorResponse> {
                        assert!(
                            !req.headers().contains_key("origin"),
                            "Origin header MUST be omitted"
                        );
                        assert_eq!(
                            req.headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok()),
                            Some("Bearer az_e2e_test_token")
                        );
                        Ok(resp)
                    },
                )
                .await
                .unwrap();

                // 1. Receive `browser_hello`.
                let hello_msg = ws.next().await.unwrap().unwrap();
                let hello: BrowserHelloPayload =
                    serde_json::from_str(hello_msg.to_text().unwrap()).unwrap();
                assert_eq!(hello.event, "browser_hello");
                assert_eq!(hello.protocol_version, 1);
                assert_eq!(hello.browser_name, BROWSER_NAME);
                assert_eq!(hello.device_id, "mac-e2etest01");
                assert!(hello.allow_remote_tools);
                assert_eq!(
                    hello.active_tab.as_ref().map(|t| t.origin.as_str()),
                    Some("https://example.com")
                );
                assert_eq!(hello.tools.len(), 1);
                assert_eq!(hello.tools[0].name, "browser__read_page");

                // 2. Reply with `browser_welcome` (1s heartbeat so test runs fast).
                ws.send(Message::text(
                    json!({
                        "event": "browser_welcome",
                        "protocol_version": 1,
                        "official_browser": true,
                        "device_id": "mac-e2etest01",
                        "registered_tools": 1,
                        "allow_remote_tools": true,
                        "heartbeat_interval_secs": 1,
                        "idle_timeout_secs": 200,
                        "server_time_ms": 1798895000000_i64
                    })
                    .to_string(),
                ))
                .await
                .unwrap();

                // 3. Verify client sends text `"ping"` and respond with `"pong"`.
                let ping_msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
                    .await
                    .expect("expected client ping within 3s")
                    .unwrap()
                    .unwrap();
                assert_eq!(ping_msg.to_text().unwrap(), "ping");
                ws.send(Message::text("pong")).await.unwrap();

                // 4. Server -> Client `tool_call_request`, expect `tool_call_result`.
                ws.send(Message::text(
                    json!({
                        "event": "tool_call_request",
                        "type": "tool_call_request",
                        "call_id": "msg_1:call_1",
                        "name": "browser__read_page",
                        "arguments": "{\"max_chars\":8000}",
                        "message_id": "msg_1"
                    })
                    .to_string(),
                ))
                .await
                .unwrap();

                let tool_res_msg = loop {
                    let msg = ws.next().await.unwrap().unwrap();
                    if msg.to_text().ok() == Some("ping") {
                        ws.send(Message::text("pong")).await.unwrap();
                        continue;
                    }
                    break msg;
                };
                let tool_res: ToolCallResultPayload =
                    serde_json::from_str(tool_res_msg.to_text().unwrap()).unwrap();
                assert_eq!(tool_res.event, "tool_call_result");
                assert_eq!(tool_res.call_id, "msg_1:call_1");
                assert!(tool_res.content.contains("Example text"));

                // 5. Receive `MessageDTO` chat turn from client and stream status + delta + end.
                let chat_msg = loop {
                    let msg = ws.next().await.unwrap().unwrap();
                    if msg.to_text().ok() == Some("ping") {
                        ws.send(Message::text("pong")).await.unwrap();
                        continue;
                    }
                    break msg;
                };
                let chat_dto: MessageDto =
                    serde_json::from_str(chat_msg.to_text().unwrap()).unwrap();
                assert_eq!(chat_dto.question, "Summarize this page");
                assert_eq!(chat_dto.channel_id.as_deref(), Some("timpim-sidebar-1"));
                assert_eq!(chat_dto.message_id.as_deref(), Some("msg_99"));
                assert!(chat_dto.delta_frames);

                ws.send(Message::text(
                    json!({
                        "event": "status",
                        "code": "thinking",
                        "content": "Thinking...",
                        "message_id": "msg_99"
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                ws.send(Message::text(
                    json!({
                        "delta": "Hello ",
                        "delta_offset": 0,
                        "message_id": "msg_99",
                        "model": "auto:best"
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                ws.send(Message::text(
                    json!({
                        "event": "end",
                        "messageId": "msg_99",
                        "data": { "chat_response": { "role": "assistant", "content": "Hello " } }
                    })
                    .to_string(),
                ))
                .await
                .unwrap();

                // 6. Expect debounced `browser_state` with `active_tab: null` for private tab.
                let state_msg = loop {
                    let msg = ws.next().await.unwrap().unwrap();
                    if msg.to_text().ok() == Some("ping") {
                        ws.send(Message::text("pong")).await.unwrap();
                        continue;
                    }
                    break msg;
                };
                let state_val: serde_json::Value =
                    serde_json::from_str(state_msg.to_text().unwrap()).unwrap();
                assert_eq!(state_val["event"], "browser_state");
                assert!(state_val["active_tab"].is_null());
                assert_eq!(state_val["allow_remote_tools"], false);

                // 7. Observe clean shutdown close frame or EOF (keep answering pings).
                let closed_cleanly = loop {
                    match tokio::time::timeout(Duration::from_secs(4), ws.next()).await {
                        Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "ping" => {
                            ws.send(Message::text("pong")).await.unwrap();
                        },
                        Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break true,
                        other => panic!("unexpected post-shutdown message: {other:?}"),
                    }
                };
                assert!(closed_cleanly);
                done_tx.send(()).unwrap();
            });
        });

        let addr = addr_rx.recv().unwrap();
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let wake_hits_cb = Arc::clone(&wake_hits);

        let mut cfg = TimpimAiConfig::with_config_dir(Some(dir.path()));
        cfg.environment = TimpimAiEnvironment::Custom(format!("ws://{addr}/ws/chat"));
        cfg.device_id = "mac-e2etest01".to_owned();
        cfg.auth_token = Some("az_e2e_test_token".to_owned());
        cfg.allow_remote_tools = true;
        cfg.initial_active_tab =
            sanitize_active_tab("tab-1", "Example", "https://example.com/p?tok=x", false);
        cfg.tools = vec![
            ToolSchema {
                name: "browser__read_page".to_owned(),
                description: "Read page".to_owned(),
                parameters: json!({"type": "object", "properties": {}}),
            },
            ToolSchema {
                name: "invalid_tool".to_owned(),
                description: "Should be dropped".to_owned(),
                parameters: json!({}),
            },
        ];
        cfg.ui_wake = Some(Arc::new(move || {
            wake_hits_cb.fetch_add(1, Ordering::Relaxed);
        }));

        let client = TimpimWsClient::start(cfg).unwrap();

        wait_for_event(
            client.events(),
            Duration::from_secs(4),
            |ev| matches!(ev, TimpimWsEvent::Welcome(w) if w.registered_tools == 1),
        );
        assert!(client.is_connected());
        assert!(wake_hits.load(Ordering::Relaxed) >= 1);

        let tool_ev = wait_for_event(client.events(), Duration::from_secs(4), |ev| {
            matches!(ev, TimpimWsEvent::ToolCallRequest(_))
        });
        let TimpimWsEvent::ToolCallRequest(req) = tool_ev else {
            unreachable!();
        };
        assert_eq!(req.name, "browser__read_page");
        client
            .send_tool_result(&req.call_id, r#"{"text":"Example text"}"#)
            .unwrap();

        client
            .send_chat(
                "Summarize this page",
                Some("timpim-sidebar-1".to_owned()),
                Some("msg_99".to_owned()),
                Vec::new(),
                Some("auto:best".to_owned()),
                false,
                Vec::new(),
            )
            .unwrap();

        wait_for_event(
            client.events(),
            Duration::from_secs(4),
            |ev| matches!(ev, TimpimWsEvent::ChatStatus { code: Some(c), .. } if c == "thinking"),
        );
        wait_for_event(
            client.events(),
            Duration::from_secs(4),
            |ev| matches!(ev, TimpimWsEvent::ChatDelta { delta, delta_offset: 0, is_cumulative: false, .. } if delta == "Hello "),
        );
        wait_for_event(
            client.events(),
            Duration::from_secs(4),
            |ev| matches!(ev, TimpimWsEvent::ChatEnd { message_id: Some(id), .. } if id == "msg_99"),
        );

        // Private tab update must emit `active_tab: null` after debounce.
        let private_tab = sanitize_active_tab("tab-priv", "Secret", "https://example.com", true);
        assert!(private_tab.is_none());
        client.update_state(private_tab, false).unwrap();

        // Wait briefly so debounced browser_state (`>= 500 ms`) flushes before shutdown,
        // and verify the connection remained open until explicit shutdown.
        std::thread::sleep(Duration::from_millis(750));
        assert!(
            done_rx.try_recv().is_err(),
            "server should still be waiting for shutdown"
        );
        client.shutdown();
        assert_eq!(client.connection_state(), ConnectionState::Stopped);

        done_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("server must finish cleanly on shutdown");
        server_thread.join().unwrap();
    }

    #[test]
    fn http_401_and_ws_4401_pause_reconnect_until_new_token() {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let connection_count = Arc::new(AtomicUsize::new(0));
        let server_count = Arc::clone(&connection_count);

        let server_thread = std::thread::spawn(move || {
            block_on_test(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();

                // Attempt 1: reject with HTTP 401.
                let (stream1, _) = listener.accept().await.unwrap();
                server_count.fetch_add(1, Ordering::SeqCst);
                let _ = accept_hdr_async(
                    stream1,
                    |_req: &ServerRequest,
                     _resp: ServerResponse|
                     -> Result<ServerResponse, ErrorResponse> {
                        Err(async_tungstenite::tungstenite::http::Response::builder()
                            .status(401)
                            .body(Some("unauthorized".to_owned()))
                            .unwrap())
                    },
                )
                .await;

                // Attempt 2: accept, receive hello, then close with WS 4401 (session ended).
                let (stream2, _) = listener.accept().await.unwrap();
                server_count.fetch_add(1, Ordering::SeqCst);
                let mut ws2 =
                    accept_hdr_async(stream2, |_req: &ServerRequest, resp: ServerResponse| {
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                let _hello = ws2.next().await.unwrap().unwrap();
                ws2.send(Message::Close(Some(CloseFrame {
                    code: CloseCode::from(WS_CLOSE_SESSION_ENDED),
                    reason: "session ended".into(),
                })))
                .await
                .unwrap();
                let _ = ws2.next().await;

                // Attempt 3: accept after fresh token and send browser_welcome.
                let (stream3, _) = listener.accept().await.unwrap();
                server_count.fetch_add(1, Ordering::SeqCst);
                let mut ws3 = accept_hdr_async(
                    stream3,
                    |req: &ServerRequest,
                     resp: ServerResponse|
                     -> Result<ServerResponse, ErrorResponse> {
                        assert_eq!(
                            req.headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok()),
                            Some("Bearer az_refreshed_token")
                        );
                        Ok(resp)
                    },
                )
                .await
                .unwrap();
                let _hello = ws3.next().await.unwrap().unwrap();
                ws3.send(Message::text(
                    json!({
                        "event": "browser_welcome",
                        "protocol_version": 1,
                        "official_browser": true,
                        "device_id": "mac-authpause",
                        "registered_tools": 0,
                        "allow_remote_tools": false,
                        "heartbeat_interval_secs": 30,
                        "idle_timeout_secs": 200,
                        "server_time_ms": 1798895000000_i64
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                let _ = ws3.next().await;
            });
        });

        let addr = addr_rx.recv().unwrap();
        let cfg = TimpimAiConfig {
            environment: TimpimAiEnvironment::Custom(format!("ws://{addr}/ws/chat")),
            device_id: "mac-authpause".to_owned(),
            auth_token: Some("az_expired_token".to_owned()),
            ..TimpimAiConfig::default()
        };
        let client = TimpimWsClient::start(cfg).unwrap();

        // 1. HTTP 401 pauses reconnect.
        wait_for_event(client.events(), Duration::from_secs(3), |ev| {
            matches!(ev, TimpimWsEvent::AuthRequired { .. })
        });
        assert!(matches!(
            client.connection_state(),
            ConnectionState::AuthRequired { .. }
        ));
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            connection_count.load(Ordering::SeqCst),
            1,
            "must NOT spin reconnects after HTTP 401"
        );

        // 2. Refresh token triggers attempt 2 -> receives WS 4401 -> pauses again.
        client
            .set_token(Some("az_session_ended".to_owned()))
            .unwrap();
        wait_for_event(
            client.events(),
            Duration::from_secs(3),
            |ev| matches!(ev, TimpimWsEvent::AuthRequired { reason } if reason.contains("4401")),
        );
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            connection_count.load(Ordering::SeqCst),
            2,
            "must NOT spin reconnects after WS 4401"
        );

        // 3. New valid token connects cleanly.
        client
            .set_token(Some("az_refreshed_token".to_owned()))
            .unwrap();
        wait_for_event(client.events(), Duration::from_secs(3), |ev| {
            matches!(ev, TimpimWsEvent::Welcome(_))
        });
        assert!(client.is_connected());

        client.shutdown();
        server_thread.join().unwrap();
    }

    #[test]
    fn check_presence_http_queries_status_endpoint_with_bearer_token() {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (req_tx, req_rx) = oneshot::channel::<String>();

        let server_thread = std::thread::spawn(move || {
            block_on_test(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = req_tx.send(req_str);

                let body = json!({
                    "official_browser_connected": true,
                    "count": 1,
                    "protocol_version": 1,
                    "browsers": [{
                        "device_id": "mac-11223344",
                        "browser_name": "timpim-browser",
                        "browser_version": "0.9.0",
                        "allow_remote_tools": true,
                        "capabilities": ["tabs", "read_page"],
                        "tools_count": 2,
                        "active_tab": {
                            "tab_id": "tab-1",
                            "title": "Example",
                            "origin": "https://example.com"
                        },
                        "connected_at_ms": 1798895000000_i64,
                        "last_seen_ms": 1798895030000_i64
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            });
        });

        let addr = addr_rx.recv().unwrap();
        let env = TimpimAiEnvironment::Custom(format!("ws://{addr}/ws/chat"));
        let status_url = env.status_url().unwrap();
        let presence = block_on_test(async {
            let presence = if std::env::var_os(ENV_TIMPIM_AI_WS_URL).is_none() {
                check_presence_http(&env, "az_presence_check")
                    .await
                    .unwrap()
            } else {
                check_presence_http_url(&status_url, "az_presence_check")
                    .await
                    .unwrap()
            };
            let raw_req = req_rx.await.unwrap();
            let lower_req = raw_req.to_ascii_lowercase();
            assert!(raw_req.starts_with("GET /ws/browser/status HTTP/1.1\r\n"));
            assert!(lower_req.contains("authorization: bearer az_presence_check\r\n"));
            assert!(!lower_req.contains("\norigin:"));
            presence
        });

        assert!(presence.official_browser_connected);
        assert_eq!(presence.count, 1);
        assert_eq!(presence.browsers[0].device_id, "mac-11223344");
        assert_eq!(
            presence.browsers[0]
                .active_tab
                .as_ref()
                .map(|t| t.origin.as_str()),
            Some("https://example.com")
        );
        server_thread.join().unwrap();
    }

    #[test]
    fn set_environment_and_token_switches_atomically_without_leaking_stale_token() {
        let (old_addr_tx, old_addr_rx) = std::sync::mpsc::channel();
        let (new_addr_tx, new_addr_rx) = std::sync::mpsc::channel();
        let stale_seen_on_new = Arc::new(AtomicBool::new(false));
        let stale_seen_srv = Arc::clone(&stale_seen_on_new);

        let old_server = std::thread::spawn(move || {
            block_on_test(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                old_addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let _ = accept_hdr_async(
                    stream,
                    |_req: &ServerRequest,
                     _resp: ServerResponse|
                     -> Result<ServerResponse, ErrorResponse> {
                        Err(async_tungstenite::tungstenite::http::Response::builder()
                            .status(401)
                            .body(Some("unauthorized".to_owned()))
                            .unwrap())
                    },
                )
                .await;
            });
        });

        let new_server = std::thread::spawn(move || {
            block_on_test(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                new_addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_hdr_async(
                    stream,
                    |req: &ServerRequest,
                     resp: ServerResponse|
                     -> Result<ServerResponse, ErrorResponse> {
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        if auth == "Bearer az_stale_old_token" {
                            stale_seen_srv.store(true, Ordering::SeqCst);
                        }
                        assert_eq!(auth, "Bearer az_fresh_new_token");
                        Ok(resp)
                    },
                )
                .await
                .unwrap();
                let _hello = ws.next().await.unwrap().unwrap();
                ws.send(Message::text(
                    json!({
                        "event": "browser_welcome",
                        "protocol_version": 1,
                        "official_browser": true,
                        "device_id": "mac-atomic-env",
                        "registered_tools": 0,
                        "allow_remote_tools": false,
                        "heartbeat_interval_secs": 30,
                        "idle_timeout_secs": 200,
                        "server_time_ms": 1798895000000_i64
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                let _ = ws.next().await;
            });
        });

        let old_addr = old_addr_rx.recv().unwrap();
        let new_addr = new_addr_rx.recv().unwrap();

        let cfg = TimpimAiConfig {
            environment: TimpimAiEnvironment::Custom(format!("ws://{old_addr}/ws/chat")),
            device_id: "mac-atomic-env".to_owned(),
            auth_token: Some("az_stale_old_token".to_owned()),
            ..TimpimAiConfig::default()
        };
        let client = TimpimWsClient::start(cfg).unwrap();

        wait_for_event(client.events(), Duration::from_secs(3), |ev| {
            matches!(ev, TimpimWsEvent::AuthRequired { .. })
        });

        client
            .set_environment_and_token(
                TimpimAiEnvironment::Custom(format!("ws://{new_addr}/ws/chat")),
                Some("az_fresh_new_token".to_owned()),
            )
            .unwrap();

        wait_for_event(client.events(), Duration::from_secs(3), |ev| {
            matches!(ev, TimpimWsEvent::Welcome(_))
        });
        assert!(!stale_seen_on_new.load(Ordering::SeqCst));
        assert!(client.is_connected());

        client.shutdown();
        old_server.join().unwrap();
        new_server.join().unwrap();
    }

    #[test]
    fn browser_state_flushes_immediately_on_privacy_and_never_starves_bursts() {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (state_tx, state_rx) =
            std::sync::mpsc::channel::<(std::time::Instant, serde_json::Value)>();

        let server_thread = std::thread::spawn(move || {
            block_on_test(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws =
                    accept_hdr_async(stream, |_req: &ServerRequest, resp: ServerResponse| {
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                let _hello = ws.next().await.unwrap().unwrap();
                ws.send(Message::text(
                    json!({
                        "event": "browser_welcome",
                        "protocol_version": 1,
                        "official_browser": true,
                        "device_id": "mac-debounce",
                        "registered_tools": 0,
                        "allow_remote_tools": true,
                        "heartbeat_interval_secs": 30,
                        "idle_timeout_secs": 200,
                        "server_time_ms": 1798895000000_i64
                    })
                    .to_string(),
                ))
                .await
                .unwrap();

                while let Some(Ok(msg)) = ws.next().await {
                    if let Ok(txt) = msg.to_text() {
                        if txt == "ping" {
                            let _ = ws.send(Message::text("pong")).await;
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(txt)
                            && val.get("event").and_then(|e| e.as_str()) == Some("browser_state")
                        {
                            let _ = state_tx.send((std::time::Instant::now(), val));
                        }
                    }
                }
            });
        });

        let addr = addr_rx.recv().unwrap();
        let cfg = TimpimAiConfig {
            environment: TimpimAiEnvironment::Custom(format!("ws://{addr}/ws/chat")),
            device_id: "mac-debounce".to_owned(),
            auth_token: Some("az_debounce_token".to_owned()),
            allow_remote_tools: true,
            initial_active_tab: sanitize_active_tab("tab-1", "One", "https://one.example", false),
            ..TimpimAiConfig::default()
        };
        let client = TimpimWsClient::start(cfg).unwrap();
        wait_for_event(client.events(), Duration::from_secs(3), |ev| {
            matches!(ev, TimpimWsEvent::Welcome(_))
        });

        // 1. Rapid public tab updates must still flush within max-wait STATE_DEBOUNCE_MS without starvation.
        let burst_start = std::time::Instant::now();
        for idx in 2..=10 {
            let tab = sanitize_active_tab(
                &format!("tab-{idx}"),
                &format!("Page {idx}"),
                &format!("https://page{idx}.example"),
                false,
            );
            client.update_state(tab, true).unwrap();
            std::thread::sleep(Duration::from_millis(80));
        }
        let (flushed_at, burst_val) = state_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("rapid UpdateState burst must flush without starvation");
        assert!(
            flushed_at.duration_since(burst_start) < Duration::from_millis(800),
            "burst flush should not be starved indefinitely"
        );
        assert!(burst_val["active_tab"].is_object());

        // Drain any trailing debounced update after the burst loop finished.
        std::thread::sleep(Duration::from_millis(600));
        while state_rx.try_recv().is_ok() {}

        // 2. Switching to private tab (`active_tab: None`) flushes immediately (< 200ms, zero 500ms wait).
        let priv_start = std::time::Instant::now();
        client.update_state(None, true).unwrap();
        let (priv_at, priv_val) = state_rx
            .recv_timeout(Duration::from_millis(250))
            .expect("private tab clear must flush immediately without 500ms debounce");
        assert!(priv_at.duration_since(priv_start) < Duration::from_millis(250));
        assert!(priv_val["active_tab"].is_null());

        // 3. Disabling `allow_remote_tools` (`true` -> `false`) also flushes immediately.
        let disable_start = std::time::Instant::now();
        client.update_state(None, false).unwrap();
        let (disable_at, disable_val) = state_rx
            .recv_timeout(Duration::from_millis(250))
            .expect("disabling allow_remote_tools must flush immediately");
        assert!(disable_at.duration_since(disable_start) < Duration::from_millis(250));
        assert_eq!(disable_val["allow_remote_tools"], false);

        client.shutdown();
        server_thread.join().unwrap();
    }
}
