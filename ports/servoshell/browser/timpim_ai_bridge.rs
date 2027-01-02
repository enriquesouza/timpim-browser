/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust bridge helpers connecting [`crate::browser::timpim_ws`],
//! [`crate::browser::timpim_tools`], [`crate::running_app_state::RunningAppState`],
//! and desktop UI chrome without coupling `browser/` to `egui`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use servo::WebViewId;

use crate::browser::timpim_tools::{
    self, MAX_SCREENSHOT_MAX_WIDTH, MAX_TOOL_RESULT_BYTES, MIN_SCREENSHOT_MAX_WIDTH,
    ParsedBrowserTool, format_tool_error, truncate_tool_result,
};
use crate::browser::timpim_ws::{ActiveTabContext, ConnectionState, TimpimWsClient, ToolSchema};

/// Environment variable providing a runtime-only Timpim AI JWT / `az_*` token
/// for headless automated tests (never written to `settings.json` or logs).
pub const ENV_TIMPIM_AI_TOKEN: &str = "TIMPIM_AI_TOKEN";

/// Environment variable that disables starting the background Timpim AI WS client.
pub const ENV_TIMPIM_AI_DISABLE: &str = "TIMPIM_AI_DISABLE";

/// Deadline before an unconfirmed remote mutating tool request auto-denies (§4.6 / §6.4).
pub const REMOTE_APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum raw base64 payload size targeted for `browser__screenshot` so the
/// complete JSON payload remains strictly `<= 64 KiB` (`65_536` bytes).
const SCREENSHOT_MAX_BASE64_BYTES: usize = 56 * 1024;

/// Maximum number of UI events retained in the bridge ring buffer across redraws.
const MAX_UI_EVENTS_RETAINED: usize = 1024;

/// Pending remote mutating tool call waiting for explicit user confirmation (§6.4).
pub struct PendingRemoteToolCall {
    pub tool: ParsedBrowserTool,
    pub expires_at: Instant,
}

/// Platform-independent snapshot of a pending remote approval for UI rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRemoteApprovalView {
    pub call_id: String,
    pub tool_name: String,
    pub summary: String,
    pub origin: Option<String>,
}

/// Events emitted by [`TimpimAiBridge`] for desktop UI windows (`Gui`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiUiEvent {
    UserMessage {
        id: String,
        content: String,
    },
    ChatStatus {
        message_id: Option<String>,
        content: String,
    },
    ChatDelta {
        message_id: Option<String>,
        delta: String,
        model: Option<String>,
        is_cumulative: bool,
    },
    ChatEnd {
        message_id: Option<String>,
    },
    SearchProgress {
        message_id: Option<String>,
        phase: String,
    },
    ToolActivity {
        id: String,
        tool_name: String,
        summary: String,
    },
    ServerError {
        message: String,
        turn_stopped: bool,
    },
    RemoteApprovalRequested(PendingRemoteApprovalView),
    RemoteApprovalResolved {
        call_id: String,
    },
    ClearChat,
}

/// Drop guard ensuring every async DOM / screenshot tool execution replies to
/// `timpim_ws` even if the WebView closes before the callback fires.
pub struct PendingToolReply {
    client: TimpimWsClient,
    call_id: String,
    replied: bool,
}

impl PendingToolReply {
    pub fn new(client: TimpimWsClient, call_id: String) -> Self {
        Self {
            client,
            call_id,
            replied: false,
        }
    }

    pub fn send(mut self, content: String) {
        self.replied = true;
        let _ = self.client.send_tool_result(&self.call_id, content);
    }
}

impl Drop for PendingToolReply {
    fn drop(&mut self) {
        if !self.replied {
            let _ = self.client.send_tool_result(
                &self.call_id,
                format_tool_error(
                    "tool_cancelled",
                    "Tab closed or evaluation interrupted before tool completion",
                ),
            );
        }
    }
}

/// State container owned by [`crate::running_app_state::RunningAppState`] for
/// the always-on Timpim AI client, UI event stream, and §6.4 remote approvals.
pub struct TimpimAiBridge {
    pub client: Option<TimpimWsClient>,
    pub connection_state: ConnectionState,
    pub remote_browsers_count: usize,
    pub has_token: bool,
    pub env_token: Option<String>,
    pub local_sidebar_turn_active: bool,
    pub active_local_message_id: Option<String>,
    pub pending_remote_calls: FxHashMap<String, PendingRemoteToolCall>,
    last_pushed_state: Option<(Option<ActiveTabContext>, bool)>,
    ui_events: VecDeque<(u64, AiUiEvent)>,
    next_ui_seq: u64,
    next_msg_seq: u64,
}

impl TimpimAiBridge {
    pub fn new(client: Option<TimpimWsClient>, has_token: bool, env_token: Option<String>) -> Self {
        let connection_state = client
            .as_ref()
            .map(TimpimWsClient::connection_state)
            .unwrap_or_default();
        Self {
            client,
            connection_state,
            remote_browsers_count: 0,
            has_token,
            env_token,
            local_sidebar_turn_active: false,
            active_local_message_id: None,
            pending_remote_calls: FxHashMap::default(),
            last_pushed_state: None,
            ui_events: VecDeque::new(),
            next_ui_seq: 1,
            next_msg_seq: 1,
        }
    }

    /// Generate a unique monotonic identifier for sidebar chat messages and turns.
    pub fn next_message_id(&mut self, prefix: &str) -> String {
        let seq = self.next_msg_seq;
        self.next_msg_seq = self.next_msg_seq.wrapping_add(1);
        format!("{prefix}-{seq}")
    }

    /// Push a UI event into the bounded monotonic stream consumed by `Gui`.
    pub fn push_ui_event(&mut self, event: AiUiEvent) {
        let seq = self.next_ui_seq;
        self.next_ui_seq = self.next_ui_seq.wrapping_add(1);
        self.ui_events.push_back((seq, event));
        while self.ui_events.len() > MAX_UI_EVENTS_RETAINED {
            self.ui_events.pop_front();
        }
    }

    /// Drain UI events strictly newer than `*since_seq`, advancing `*since_seq`.
    pub fn drain_ui_events_since(&self, since_seq: &mut u64) -> Vec<AiUiEvent> {
        let mut out = Vec::new();
        for (seq, event) in &self.ui_events {
            if *seq > *since_seq {
                *since_seq = *seq;
                out.push(event.clone());
            }
        }
        out
    }

    /// Send `browser_state` only when `(active_tab, allow_remote_tools)` changes.
    pub fn sync_state_if_changed(
        &mut self,
        active_tab: Option<ActiveTabContext>,
        allow_remote_tools: bool,
    ) {
        let next = (active_tab, allow_remote_tools);
        if self.last_pushed_state.as_ref() == Some(&next) {
            return;
        }
        if let Some(client) = &self.client {
            let _ = client.update_state(next.0.clone(), next.1);
        }
        self.last_pushed_state = Some(next);
    }

    /// Force-clear cached `browser_state` (e.g. after reconnect/auth change).
    pub fn invalidate_last_pushed_state(&mut self) {
        self.last_pushed_state = None;
    }

    /// Earliest deadline among pending §6.4 remote tool confirmations.
    pub fn next_approval_deadline(&self) -> Option<Instant> {
        self.pending_remote_calls
            .values()
            .map(|pending| pending.expires_at)
            .min()
    }

    /// Remove and return all pending remote tool calls whose 30s deadline elapsed.
    pub fn take_expired_remote_calls(&mut self, now: Instant) -> Vec<String> {
        let expired_ids: Vec<String> = self
            .pending_remote_calls
            .iter()
            .filter_map(|(call_id, pending)| (now >= pending.expires_at).then(|| call_id.clone()))
            .collect();
        for call_id in &expired_ids {
            self.pending_remote_calls.remove(call_id);
        }
        expired_ids
    }
}

/// Format a [`WebViewId`] deterministically into an ASCII-safe `tab_id` token
/// matching `timpim-browser-ws/v1` rules (`1..=96` bytes in `[A-Za-z0-9._:-]`).
pub fn format_tab_id(webview_id: WebViewId) -> String {
    format_tab_id_from_display(&webview_id.to_string())
}

fn format_tab_id_from_display(display: &str) -> String {
    let mut out = String::from("tab");
    let mut in_digits = false;
    for byte in display.bytes() {
        if byte.is_ascii_digit() {
            if !in_digits {
                out.push('-');
                in_digits = true;
            }
            out.push(byte as char);
        } else {
            in_digits = false;
        }
    }
    if out.len() > 3 && out.len() <= 96 {
        return out;
    }

    // Defensive fallback if Display format ever changes unexpectedly.
    let mut fallback = String::from("tab-");
    for byte in display.bytes().take(80) {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-') {
            fallback.push(byte as char);
        } else {
            fallback.push('_');
        }
    }
    if fallback.len() <= 4 {
        fallback.push('0');
    }
    fallback
}

/// Deserialize [`timpim_tools::tool_catalog_json`] into typed [`ToolSchema`] entries.
pub fn timpim_tool_schemas() -> Vec<ToolSchema> {
    serde_json::from_value(Value::Array(timpim_tools::tool_catalog_json())).unwrap_or_default()
}

/// Read runtime-only `TIMPIM_AI_TOKEN` from process environment without persisting or logging it.
pub fn load_runtime_env_token() -> Option<String> {
    std::env::var(ENV_TIMPIM_AI_TOKEN)
        .ok()
        .and_then(|raw| crate::browser::timpim_ws::normalize_bearer_token(&raw))
}

/// Return whether the Timpim AI background client is explicitly disabled via env var or test cfg.
pub fn is_timpim_ai_disabled() -> bool {
    if cfg!(test) {
        return true;
    }
    std::env::var(ENV_TIMPIM_AI_DISABLE).is_ok_and(|raw| {
        let trimmed = raw.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

/// Split `"error_code: detailed message"` returned by `timpim_tools` helpers into `(code, msg)`.
pub fn split_tool_error(raw: &str, fallback_code: &str) -> (String, String) {
    if let Some((prefix, rest)) = raw.split_once(": ") {
        let clean_prefix = prefix.trim();
        if !clean_prefix.is_empty()
            && clean_prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return (clean_prefix.to_owned(), rest.trim().to_owned());
        }
    }
    (fallback_code.to_owned(), raw.to_owned())
}

/// Pure-Rust RFC 4648 standard base64 encoder with `=` padding (zero extra crate dependencies).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if input.is_empty() {
        return String::new();
    }
    let out_len = input.len().div_ceil(3) * 4;
    let mut out = String::with_capacity(out_len);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        },
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        },
        _ => {},
    }
    out
}

/// Resize `rgba` down to `<= max_width` and encode as a compact JPEG data-URL JSON
/// payload strictly bounded to `<= 64 KiB` (`browser__screenshot`).
pub fn encode_bounded_screenshot_jpeg(
    rgba: &RgbaImage,
    max_width: u32,
    tab_id: &str,
    origin: &str,
) -> Result<String, String> {
    let orig_w = rgba.width();
    let orig_h = rgba.height();
    if orig_w == 0 || orig_h == 0 {
        return Err("captured screenshot has zero dimensions".to_owned());
    }

    let clamped_max = max_width
        .clamp(MIN_SCREENSHOT_MAX_WIDTH, MAX_SCREENSHOT_MAX_WIDTH)
        .min(orig_w);
    let dyn_img = DynamicImage::ImageRgba8(rgba.clone());

    let mut target_w = clamped_max.max(1);
    let mut best_json: Option<String> = None;

    for _scale_step in 0..8 {
        let target_h =
            ((u64::from(orig_h) * u64::from(target_w)) / u64::from(orig_w)).max(1) as u32;
        let resized = if target_w == orig_w && target_h == orig_h {
            dyn_img.to_rgb8()
        } else {
            dyn_img
                .resize_exact(target_w, target_h, FilterType::Triangle)
                .to_rgb8()
        };

        for quality in [70u8, 50u8, 35u8] {
            let mut jpeg_buf = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, quality);
            encoder
                .encode_image(&resized)
                .map_err(|err| format!("failed to encode JPEG screenshot: {err}"))?;

            let encoded_b64 = encode_base64(&jpeg_buf);
            let data_url = format!("data:image/jpeg;base64,{encoded_b64}");
            let payload = json!({
                "tab_id": tab_id,
                "origin": origin,
                "width": resized.width(),
                "height": resized.height(),
                "mime": "image/jpeg",
                "data_url": data_url,
            })
            .to_string();

            if encoded_b64.len() <= SCREENSHOT_MAX_BASE64_BYTES
                && payload.len() <= MAX_TOOL_RESULT_BYTES
            {
                return Ok(truncate_tool_result(payload));
            }
            if best_json
                .as_ref()
                .is_none_or(|prev| payload.len() < prev.len())
            {
                best_json = Some(payload);
            }
        }

        if target_w <= MIN_SCREENSHOT_MAX_WIDTH {
            break;
        }
        target_w = ((target_w * 3) / 4).max(MIN_SCREENSHOT_MAX_WIDTH);
    }

    match best_json {
        Some(payload) => Ok(truncate_tool_result(payload)),
        None => Err("failed to encode screenshot within size budget".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn rfc4648_base64_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn tool_schemas_deserialize_cleanly() {
        let schemas = timpim_tool_schemas();
        assert_eq!(schemas.len(), 14);
        assert!(
            schemas
                .iter()
                .all(|schema| schema.name.starts_with("browser__"))
        );
    }

    #[test]
    fn screenshot_jpeg_encoder_respects_width_and_64kib_cap() {
        // High-entropy synthetic image larger than max_width to stress compression/downscaling.
        let mut rgba = RgbaImage::new(1600, 1000);
        for (x, y, pixel) in rgba.enumerate_pixels_mut() {
            let r = ((x.wrapping_mul(37) ^ y.wrapping_mul(17)) & 0xFF) as u8;
            let g = ((x.wrapping_mul(13) ^ y.wrapping_mul(53)) & 0xFF) as u8;
            let b = ((x.wrapping_mul(71) ^ y.wrapping_mul(29)) & 0xFF) as u8;
            *pixel = Rgba([r, g, b, 255]);
        }

        let json_str =
            encode_bounded_screenshot_jpeg(&rgba, 800, "tab-1-1-1", "https://example.com")
                .expect("encode screenshot");
        assert!(json_str.len() <= MAX_TOOL_RESULT_BYTES);
        let parsed: Value = serde_json::from_str(&json_str).expect("valid JSON");
        assert_eq!(parsed["tab_id"], "tab-1-1-1");
        assert_eq!(parsed["origin"], "https://example.com");
        assert_eq!(parsed["mime"], "image/jpeg");
        assert!(parsed["width"].as_u64().unwrap_or(0) <= 800);
        assert!(
            parsed["data_url"]
                .as_str()
                .unwrap_or("")
                .starts_with("data:image/jpeg;base64,")
        );
    }

    #[test]
    fn format_tab_id_is_valid_protocol_token() {
        let formatted = format_tab_id_from_display("PainterId: 1, TopLevelBrowsingContext(2,3)");
        assert_eq!(formatted, "tab-1-2-3");
        assert!(!formatted.is_empty() && formatted.len() <= 96);
        assert!(
            formatted
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        );
    }

    #[test]
    fn bridge_ui_event_cursor_tracks_sequence_without_losing_events() {
        let mut bridge = TimpimAiBridge::new(None, false, None);
        bridge.push_ui_event(AiUiEvent::UserMessage {
            id: "u1".to_owned(),
            content: "Oi".to_owned(),
        });
        bridge.push_ui_event(AiUiEvent::ChatDelta {
            message_id: Some("a1".to_owned()),
            delta: "Olá".to_owned(),
            model: None,
            is_cumulative: false,
        });

        let mut cursor_win1 = 0u64;
        let mut cursor_win2 = 0u64;
        assert_eq!(bridge.drain_ui_events_since(&mut cursor_win1).len(), 2);
        assert_eq!(bridge.drain_ui_events_since(&mut cursor_win1).len(), 0);
        assert_eq!(bridge.drain_ui_events_since(&mut cursor_win2).len(), 2);
    }
}
