/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Zero-secret Vault Auto-Login, Auto-Logout, and Interactive DOM Snapshot engine
//! shared by Timpim Browser's native MCP server and Timpim AI.
//!
//! # Zero-Secret Guarantee
//! - Plaintext passwords and TOTP codes are wrapped in [`RedactedSecret`], whose
//!   [`fmt::Debug`] implementation always emits `[REDACTED]`, omits `Display`,
//!   `Serialize`, and `Deserialize`, and zeroizes its backing buffer on drop.
//! - Secret literals are only interpolated into ephemeral JavaScript strings
//!   returned by [`build_login_fill_js`] / [`build_login_fill_js_from_credentials`]
//!   and [`build_totp_fill_js`] / [`build_totp_fill_js_redacted`].
//! - No generated JavaScript script ever returns passwords, TOTP codes, cookie
//!   values, storage contents, or raw error messages from login/OTP flows.
//! - Every JavaScript builder evaluates to a `JSON.stringify(...)` string
//!   (`servo::JSValue::String`) without mutating `window.*` globals.

use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};

use serde_json::{Map, Value, json};
use url::{Host, Url};

use crate::browser::timpim_tools::{is_internal_domain, is_tool_allowed_url};

/// Attribute placed on live interactive elements by [`build_snapshot_js`].
pub const REF_ATTR: &str = "data-timpim-ref";

/// Default maximum interactive/heading elements captured by [`build_snapshot_js`].
pub const DEFAULT_SNAPSHOT_MAX_ELEMENTS: usize = 150;
/// Minimum element cap accepted by [`build_snapshot_js`].
pub const MIN_SNAPSHOT_MAX_ELEMENTS: usize = 10;
/// Maximum element cap accepted by [`build_snapshot_js`].
pub const MAX_SNAPSHOT_MAX_ELEMENTS: usize = 400;

/// Maximum character count accepted for `data-timpim-ref` identifiers.
pub const MAX_REF_ID_CHARS: usize = 32;
/// Maximum character count accepted for CSS selectors in [`build_press_key_js`].
pub const MAX_SELECTOR_CHARS: usize = 512;
/// Maximum character count accepted for key names in [`build_press_key_js`].
pub const MAX_KEY_NAME_CHARS: usize = 64;
/// Maximum character count accepted for text typed via [`build_type_ref_js`].
pub const MAX_TYPE_TEXT_CHARS: usize = 16_384;
/// Maximum character count accepted for `<select>` values/labels in [`build_select_ref_js`].
pub const MAX_SELECT_VALUE_CHARS: usize = 1_024;
/// Maximum character count accepted for login username/password inputs.
pub const MAX_CREDENTIAL_CHARS: usize = 4_096;
/// Maximum character count accepted for TOTP/OTP codes.
pub const MAX_TOTP_CHARS: usize = 32;
/// Maximum serialized byte size for finalized auth tool results (64 KiB).
pub const MAX_AUTH_RESULT_BYTES: usize = 64 * 1024;

/// Overwrite `bytes` with zeroes using volatile writes and a compiler fence so
/// the optimizer cannot elide scrubbing sensitive buffers.
#[inline]
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a uniquely borrowed, valid, aligned byte inside `bytes`.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Scrub and clear a mutable [`String`] buffer in place without exposing UTF-8
/// invariants to unchecked writes.
#[inline]
pub fn zeroize_string(secret: &mut String) {
    let mut bytes = std::mem::take(secret).into_bytes();
    zeroize_bytes(&mut bytes);
    bytes.clear();
}

/// Heap-backed UTF-8 secret wrapper that always prints `[REDACTED]` in
/// [`fmt::Debug`], refuses `Display`/`Serialize`/`Deserialize`, and scrubs its
/// backing bytes on drop.
#[derive(Clone)]
pub struct RedactedSecret(Vec<u8>);

impl RedactedSecret {
    /// Wrap an owned or borrowed UTF-8 secret string.
    #[inline]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into().into_bytes())
    }

    /// Wrap a borrowed string slice without keeping a reference to it.
    #[inline]
    pub fn from_str_slice(value: &str) -> Self {
        Self(value.as_bytes().to_vec())
    }

    /// Wrap a `String` directly without reallocating when possible.
    #[inline]
    pub fn from_string(value: String) -> Self {
        Self(value.into_bytes())
    }

    /// Borrow the underlying UTF-8 secret strictly for immediate in-memory use
    /// (e.g., generating an ephemeral JS string literal).
    #[inline]
    pub fn expose(&self) -> &str {
        debug_assert!(std::str::from_utf8(&self.0).is_ok());
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    /// Return `true` when the secret has zero bytes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Byte length of the stored secret.
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Zeroize and empty the buffer immediately.
    #[inline]
    pub fn clear(&mut self) {
        zeroize_bytes(&mut self.0);
        self.0.clear();
    }

    /// Consume the wrapper and return the raw [`String`] for immediate JS
    /// evaluation. Callers must call [`zeroize_string`] once finished.
    #[inline]
    pub fn into_unprotected_string(mut self) -> String {
        let bytes = std::mem::take(&mut self.0);
        String::from_utf8(bytes).unwrap_or_default()
    }
}

impl From<String> for RedactedSecret {
    #[inline]
    fn from(value: String) -> Self {
        Self::from_string(value)
    }
}

impl From<&str> for RedactedSecret {
    #[inline]
    fn from(value: &str) -> Self {
        Self::from_str_slice(value)
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for RedactedSecret {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Vault credential bundle passed into [`build_login_fill_js_from_credentials`].
///
/// Its [`fmt::Debug`] implementation never leaks `username`, `password`, or
/// `totp_code`.
pub struct LoginCredentials {
    pub username: String,
    pub password: RedactedSecret,
    pub totp_code: Option<RedactedSecret>,
}

impl LoginCredentials {
    /// Construct a credential bundle wrapping password and optional TOTP secret.
    pub fn new(
        username: impl Into<String>,
        password: impl Into<RedactedSecret>,
        totp_code: Option<RedactedSecret>,
    ) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
            totp_code,
        }
    }
}

impl fmt::Debug for LoginCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginCredentials")
            .field("has_username", &!self.username.is_empty())
            .field("password", &"[REDACTED]")
            .field("totp_code", &self.totp_code.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Drop for LoginCredentials {
    fn drop(&mut self) {
        zeroize_string(&mut self.username);
    }
}

/// Convert a [`servo::JSValue`] returned by `WebView::evaluate_javascript` into
/// a [`serde_json::Value`].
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

/// Parse a `WebView::evaluate_javascript` callback result produced by any
/// `build_*_js` helper in this module into a [`serde_json::Value`].
pub fn parse_js_json_result<E>(result: Result<servo::JSValue, E>) -> Result<Value, String> {
    match result {
        Ok(servo::JSValue::String(raw_json)) => serde_json::from_str::<Value>(&raw_json)
            .map_err(|err| format!("invalid_js_json: {err}")),
        Ok(other) => Ok(js_value_to_json(&other)),
        Err(_) => Err("js_evaluation_failed".to_owned()),
    }
}

/// Unpack a `WebView::evaluate_javascript` result, optionally attach `tab_id`
/// and sanitized `origin`, and enforce [`MAX_AUTH_RESULT_BYTES`].
pub fn finalize_auth_js_result<E: fmt::Debug>(
    result: Result<servo::JSValue, E>,
    tab_id: Option<&str>,
    origin: Option<&str>,
) -> String {
    let mut payload = match result {
        Ok(servo::JSValue::String(raw_json)) => {
            serde_json::from_str::<Value>(&raw_json).unwrap_or(Value::String(raw_json))
        },
        Ok(other) => js_value_to_json(&other),
        Err(_) => json!({
            "ok": false,
            "error": "js_evaluation_failed",
            "message": "JavaScript evaluation failed"
        }),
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

    truncate_json_result(payload.to_string())
}

/// Return `true` when `ref_id` is a valid non-empty `data-timpim-ref` value.
#[inline]
pub fn is_valid_ref_id(ref_id: &str) -> bool {
    let trimmed = ref_id.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_REF_ID_CHARS
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Map convenient site shorthand names or bare domains to canonical HTTPS login
/// URLs so calls like `browser_login(site: "instagram")` work without manual
/// URL lookups.
///
/// Rejects empty inputs, dangerous schemes (`javascript:`, `file:`, `data:`,
/// `about:`, `chrome:`, `timpim:`), embedded credentials (`user@host`), control
/// characters, and bare single-word unknown identifiers.
pub fn known_login_url_for_site(site: &str) -> Option<String> {
    let trimmed = site.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if has_disallowed_scheme(&lower) {
        return None;
    }

    // Strip optional http(s) scheme for shorthand matching.
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let authority = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_no_port = if authority.starts_with('[') {
        authority
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    let host_only = host_no_port.trim_end_matches('.');

    if host_only.is_empty() || authority.contains('@') || is_internal_domain(host_only) {
        return None;
    }

    let compact_alias = host_only.replace(' ', "");
    let known = match compact_alias.as_str() {
        "facebook" | "fb" | "facebook.com" | "www.facebook.com" | "m.facebook.com" => {
            Some("https://www.facebook.com/login")
        },
        "instagram" | "ig" | "insta" | "instagram.com" | "www.instagram.com" => {
            Some("https://www.instagram.com/accounts/login/")
        },
        "github" | "gh" | "github.com" | "www.github.com" => Some("https://github.com/login"),
        "gitlab" | "gitlab.com" | "www.gitlab.com" => Some("https://gitlab.com/users/sign_in"),
        "linkedin" | "linkedin.com" | "www.linkedin.com" => Some("https://www.linkedin.com/login"),
        "x" | "twitter" | "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com" => {
            Some("https://x.com/i/flow/login")
        },
        "google"
        | "gmail"
        | "google.com"
        | "www.google.com"
        | "accounts.google.com"
        | "mail.google.com" => Some("https://accounts.google.com/"),
        "reddit" | "reddit.com" | "www.reddit.com" => Some("https://www.reddit.com/login/"),
        "amazon" | "amazon.com" | "www.amazon.com" => Some("https://www.amazon.com/ap/signin"),
        "amazonbr" | "amazon.com.br" | "www.amazon.com.br" => {
            Some("https://www.amazon.com.br/ap/signin")
        },
        "mercadolivre" | "meli" | "mercadolivre.com.br" | "www.mercadolivre.com.br" => {
            Some("https://www.mercadolivre.com.br/")
        },
        "microsoft"
        | "outlook"
        | "hotmail"
        | "live.com"
        | "login.live.com"
        | "microsoftonline.com"
        | "login.microsoftonline.com" => Some("https://login.microsoftonline.com/"),
        "apple" | "icloud" | "apple.com" | "icloud.com" | "account.apple.com"
        | "appleid.apple.com" => Some("https://account.apple.com/sign-in"),
        "notion" | "notion.so" | "www.notion.so" => Some("https://www.notion.so/login"),
        "slack" | "slack.com" | "www.slack.com" => Some("https://slack.com/signin"),
        "discord" | "discord.com" | "www.discord.com" => Some("https://discord.com/login"),
        "alugue" | "alugue.io" | "www.alugue.io" | "alugue.se" | "www.alugue.se" => {
            Some("https://alugue.io/login")
        },
        "timpim" | "timpim.ai" | "www.timpim.ai" => Some("https://timpim.ai/login"),
        _ => None,
    };

    if let Some(canonical) = known {
        return Some(canonical.to_owned());
    }

    // Fallback for any valid bare domain (or domain + path without scheme).
    if trimmed.contains(char::is_whitespace) || trimmed.contains('@') {
        return None;
    }

    let candidate_url = if lower.starts_with("https://") || lower.starts_with("http://") {
        // Always upgrade explicit http:// inputs only? Preserve valid https/http,
        // wait: upgrade bare domains to https://, keep explicit https://.
        if lower.starts_with("http://") {
            let rest = &trimmed[7..];
            format!("https://{rest}")
        } else {
            trimmed.to_owned()
        }
    } else if !host_only.contains('.') {
        return None;
    } else {
        format!("https://{trimmed}")
    };

    let parsed = Url::parse(&candidate_url).ok()?;
    if parsed.scheme() != "https" || !is_tool_allowed_url(&parsed) {
        return None;
    }
    let Some(Host::Domain(host)) = parsed.host() else {
        return None;
    };
    if !is_valid_public_domain_host(host) {
        return None;
    }
    Some(parsed.to_string())
}

// ============================================================================
// Shared JS building blocks (zero window.* globals, open shadow DOM aware)
// ============================================================================

/// Shared sensitive-field, OTP, and CAPTCHA helpers embedded inside auth JS IIFEs.
const SHARED_DOM_CORE_JS: &str = r##"
    const REF_ATTR = "data-timpim-ref";
    const SENSITIVE_FIELD_RE = /password|passwd|passcode|pwd|senha|(?:^|[\s_-])cc(?:[\s_-]|$)|cvv|cvc|csc|card|cartao|cartão|codigo.?seguranca|código.?segurança|(?:^|[\s_-])pin(?:[\s_-]|$)|pincode|secret|token|apikey|api_key|otp|totp/i;
    const PASSWORD_ATTR_RE = /password|passwd|passcode|pwd|senha/i;
    const CARD_ATTR_RE = /(?:^|[\s_-])cc(?:[\s_-]|$)|cvv|cvc|csc|card|cartao|cartão|codigo.?seguranca|código.?segurança/i;
    const OTP_ATTR_RE = /(?:^|[\s_-])(?:otp|totp|2fa|mfa)(?:[\s_-]|$)|one[-_\s]?time[-_\s]?code|verification[-_\s]?code|auth[-_\s]?code|security[-_\s]?code|codigo[-_\s]?(?:de[-_\s]?)?(?:verificacao|seguranca|acesso)|código[-_\s]?(?:de[-_\s]?)?(?:verificação|segurança|acesso)|2[-_\s]?step|two[-_\s]?factor/i;
    const OTP_EXCLUDE_RE = /(?:^|[\s_-])(?:zip|cep|postal|phone|telefone|celular|tel|cpf|cnpj|card|cartao|cartão|cc|cvv|cvc|year|ano|day|dia|month|mes|mês|amount|valor|price|preco|preço|search|busca)(?:[\s_-]|$)/i;
    const USERNAME_ATTR_RE = /email|e-mail|user|username|usuario|usuário|login|phone|telefone|celular|identifier|identificador|cpf|account|conta|handle/i;
    const SEARCH_ATTR_RE = /search|busca|pesquis|query|filter|filtro/i;
    const LOGOUT_LABEL_RE = /^(?:log\s?out|sign\s?out|sair(?:\s+da\s+(?:conta|sess[aã]o))?|encerrar\s+sess[aã]o|terminar\s+sess[aã]o|desconectar(?:-se)?|fazer\s+log\s?out)$/i;
    const LOGOUT_LOOSE_RE = /(?:^|[\s_-])(?:log\s?out|sign\s?out|sair|encerrar\s+sess[aã]o|terminar\s+sess[aã]o|desconectar)(?:[\s_-]|$)/i;
    const LOGOUT_ATTR_RE = /logout|log[-_]out|signout|sign[-_]out|encerrar[-_]?sessao|desconectar/i;
    const LOGIN_LINK_RE = /^(?:log\s?in|sign\s?in|login|signin|entrar|fazer\s+log\s?in|acessar(?:\s+conta)?|iniciar\s+sess[aã]o)$/i;
    const ACCOUNT_MENU_RE = /(?:account|profile|avatar|user\s*menu|open\s+user\s+menu|menu\s+da\s+conta|minha\s+conta|perfil|your\s+profile|account\s+menu|settings|configura[cç][oõ]es)/i;
    const NEGATIVE_SUBMIT_RE = /forgot|esqueci|create\s+account|criar\s+conta|sign\s+up|cadastrar|register|cancel|cancelar|back|voltar|show\s+password|hide\s+password|mostrar\s+senha|ocultar\s+senha|use\s+another|trocar\s+conta|privacy|terms|help|ajuda|(?:with|com)\s+(?:google|apple|facebook|github|microsoft|sso)/i;
    const LOGOUT_NON_ACTION_HREF_RE = /\/(?:help|docs|guide|policy|faq|article|blog|support)(?:[/?#]|$)/i;
    const LOGOUT_NON_ACTION_LABEL_RE = /^(?:how\s+to|learn\s+more|about|why|como\s+sair|saiba\s+mais)\b/i;
    const NON_TEXT_INPUT_TYPES = new Set([
      "button", "submit", "reset", "checkbox", "radio", "file", "image", "range", "color", "hidden"
    ]);

    const collectRoots = (startRoot) => {
      const root0 = startRoot || document;
      const roots = [root0];
      const seen = new Set([root0]);
      for (let idx = 0; idx < roots.length && roots.length < 64; idx++) {
        const cur = roots[idx];
        if (!cur || typeof cur.querySelectorAll !== "function") continue;
        let nodes;
        try {
          nodes = cur.querySelectorAll("*");
        } catch (_) {
          continue;
        }
        for (let i = 0; i < nodes.length; i++) {
          const sr = nodes[i] && nodes[i].shadowRoot;
          if (sr && !seen.has(sr)) {
            seen.add(sr);
            roots.push(sr);
          }
        }
      }
      return roots;
    };

    const queryAllDeep = (selector, startRoot) => {
      const out = [];
      const seen = new Set();
      const roots = collectRoots(startRoot);
      for (let r = 0; r < roots.length; r++) {
        const root = roots[r];
        if (!root || typeof root.querySelectorAll !== "function") continue;
        let list;
        try {
          list = root.querySelectorAll(selector);
        } catch (_) {
          continue;
        }
        for (let i = 0; i < list.length; i++) {
          const el = list[i];
          if (el && !seen.has(el)) {
            seen.add(el);
            out.push(el);
          }
        }
      }
      return out;
    };

    const getAttr = (el, name) => {
      if (!el || typeof el.getAttribute !== "function") return "";
      const val = el.getAttribute(name);
      return val == null ? "" : String(val);
    };

    const findElementByRef = (refId) => {
      if (!refId) return null;
      const tagged = queryAllDeep("[" + REF_ATTR + "]");
      for (let i = 0; i < tagged.length; i++) {
        if (getAttr(tagged[i], REF_ATTR) === refId) return tagged[i];
      }
      return null;
    };

    const nextParentAcrossShadow = (el) => {
      if (!el) return null;
      if (el.parentElement) return el.parentElement;
      const parentNode = el.parentNode;
      if (parentNode && parentNode.host) return parentNode.host;
      return null;
    };

    const getActiveElementDeep = () => {
      let cur = document.activeElement || null;
      let guard = 0;
      while (cur && cur.shadowRoot && cur.shadowRoot.activeElement && guard < 16) {
        cur = cur.shadowRoot.activeElement;
        guard += 1;
      }
      return cur;
    };

    const getAssociatedLabelText = (el) => {
      const parts = [];
      const labelledBy = getAttr(el, "aria-labelledby").trim();
      if (labelledBy && typeof document.getElementById === "function") {
        const ids = labelledBy.split(/\s+/);
        for (let i = 0; i < ids.length; i++) {
          const ref = ids[i] ? document.getElementById(ids[i]) : null;
          const txt = ref ? String(ref.innerText || ref.textContent || "").trim() : "";
          if (txt) parts.push(txt);
        }
      }
      if (el.labels && el.labels.length > 0) {
        for (let i = 0; i < el.labels.length; i++) {
          const lbl = el.labels[i];
          const txt = lbl ? String(lbl.innerText || lbl.textContent || "").trim() : "";
          if (txt) parts.push(txt);
        }
      }
      if (typeof el.closest === "function") {
        const parentLabel = el.closest("label");
        if (parentLabel) {
          const txt = String(parentLabel.innerText || parentLabel.textContent || "").trim();
          if (txt) parts.push(txt);
        }
      }
      const idAttr = getAttr(el, "id") || String(el.id || "");
      if (idAttr && typeof document.querySelectorAll === "function") {
        const labels = document.querySelectorAll("label[for]");
        for (let i = 0; i < labels.length; i++) {
          if (getAttr(labels[i], "for") === idAttr) {
            const txt = String(labels[i].innerText || labels[i].textContent || "").trim();
            if (txt) parts.push(txt);
          }
        }
      }
      return parts.join(" ").replace(/\s+/g, " ").trim();
    };

    const isFormOrEditableControl = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const tag = String(el.tagName || "").toUpperCase();
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
      if (el.isContentEditable) return true;
      if (typeof el.hasAttribute === "function" && el.hasAttribute("contenteditable")) {
        const ce = getAttr(el, "contenteditable").trim().toLowerCase();
        if (ce === "" || ce === "true" || ce === "plaintext-only") return true;
      }
      return getAttr(el, "role").trim().toLowerCase() === "textbox";
    };

    const getControlMetadataText = (el) => {
      const acRaw = String(getAttr(el, "autocomplete") || el.autocomplete || "").toLowerCase();
      const nameAttr = String(getAttr(el, "name") || el.name || "");
      const idAttr = String(getAttr(el, "id") || el.id || "");
      const ariaLabel = getAttr(el, "aria-label");
      const placeholderAttr = String(getAttr(el, "placeholder") || el.placeholder || "");
      const testId = getAttr(el, "data-testid");
      const labelText = getAssociatedLabelText(el);
      return {
        typeAttr: String(el.type || getAttr(el, "type") || "").toLowerCase(),
        acRaw,
        nameAttr,
        idAttr,
        ariaLabel,
        placeholderAttr,
        testId,
        labelText,
        combined: [nameAttr, idAttr, acRaw, ariaLabel, placeholderAttr, testId, labelText].join(" ")
      };
    };

    const hasAutocompleteToken = (acRaw, predicate) => {
      if (!acRaw) return false;
      const tokens = acRaw.split(/\s+/);
      for (let i = 0; i < tokens.length; i++) {
        if (predicate(tokens[i])) return true;
      }
      return false;
    };

    const isPasswordInput = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const tag = String(el.tagName || "").toUpperCase();
      if (tag !== "INPUT") return false;
      const meta = getControlMetadataText(el);
      if (meta.typeAttr === "password") return true;
      if (hasAutocompleteToken(meta.acRaw, (t) => t === "current-password" || t === "new-password")) {
        return true;
      }
      return false;
    };

    const isOtpInput = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const tag = String(el.tagName || "").toUpperCase();
      if (tag !== "INPUT") return false;
      const meta = getControlMetadataText(el);
      if (NON_TEXT_INPUT_TYPES.has(meta.typeAttr)) return false;
      if (hasAutocompleteToken(meta.acRaw, (t) => t === "one-time-code")) return true;
      if (OTP_ATTR_RE.test(meta.combined) && !OTP_EXCLUDE_RE.test(meta.nameAttr + " " + meta.idAttr)) {
        return true;
      }
      const inputMode = String(getAttr(el, "inputmode") || el.inputMode || "").toLowerCase();
      const maxLenRaw = getAttr(el, "maxlength");
      const maxLen = maxLenRaw ? parseInt(maxLenRaw, 10) : (typeof el.maxLength === "number" && el.maxLength > 0 ? el.maxLength : 0);
      if (
        (inputMode === "numeric" || meta.typeAttr === "tel" || meta.typeAttr === "number") &&
        (maxLen === 6 || maxLen === 8) &&
        !OTP_EXCLUDE_RE.test(meta.combined)
      ) {
        return true;
      }
      return false;
    };

    const isCardInput = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const meta = getControlMetadataText(el);
      if (hasAutocompleteToken(meta.acRaw, (t) => t === "cc" || t.startsWith("cc-"))) return true;
      return CARD_ATTR_RE.test(meta.combined);
    };

    const hasSensitiveFieldMetadata = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const meta = getControlMetadataText(el);
      if (meta.typeAttr === "password") return true;
      if (
        hasAutocompleteToken(
          meta.acRaw,
          (tok) =>
            tok === "cc" ||
            tok.startsWith("cc-") ||
            tok === "current-password" ||
            tok === "new-password" ||
            tok === "one-time-code"
        )
      ) {
        return true;
      }
      return (
        SENSITIVE_FIELD_RE.test(meta.typeAttr) ||
        SENSITIVE_FIELD_RE.test(meta.combined) ||
        PASSWORD_ATTR_RE.test(meta.combined)
      );
    };

    const isHiddenAncestor = (el) => {
      let cur = el;
      let guard = 0;
      while (cur && cur.nodeType === 1 && guard < 64) {
        if (cur.hidden) return true;
        if (getAttr(cur, "aria-hidden") === "true" || (typeof cur.hasAttribute === "function" && cur.hasAttribute("inert"))) {
          return true;
        }
        if (typeof getComputedStyle === "function") {
          const st = getComputedStyle(cur);
          if (st && (st.display === "none" || st.visibility === "hidden" || st.visibility === "collapse")) {
            return true;
          }
        }
        cur = nextParentAcrossShadow(cur);
        guard += 1;
      }
      return false;
    };

    const isVisible = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const typeAttr = String(el.type || getAttr(el, "type") || "").toLowerCase();
      if (typeAttr === "hidden") return false;
      if (isHiddenAncestor(el)) return false;
      if (typeof el.getBoundingClientRect === "function") {
        const rect = el.getBoundingClientRect();
        if (rect && rect.width <= 0 && rect.height <= 0) return false;
      }
      return true;
    };

    const isEnabled = (el) => {
      if (!el) return false;
      if (el.disabled) return false;
      if (typeof el.hasAttribute === "function" && el.hasAttribute("disabled")) return false;
      if (getAttr(el, "aria-disabled") === "true") return false;
      return true;
    };

    const sanitizeHttpUrl = (rawHref) => {
      if (!rawHref) return "";
      try {
        const base = (document && document.baseURI) || (typeof location !== "undefined" && location.href) || undefined;
        const parsed = new URL(String(rawHref), base);
        if ((parsed.protocol !== "http:" && parsed.protocol !== "https:") || parsed.username || parsed.password) {
          return "";
        }
        return parsed.href.slice(0, 512);
      } catch (_) {
        return "";
      }
    };

    const sanitizeCurrentUrl = () => {
      try {
        const raw = (typeof location !== "undefined" && location.href) || (document && document.URL) || "";
        if (!raw) return { url: "", origin: "" };
        const parsed = new URL(String(raw));
        const origin = (parsed.protocol === "http:" || parsed.protocol === "https:") ? parsed.origin : "";
        parsed.username = "";
        parsed.password = "";
        return { url: parsed.href.slice(0, 1024), origin };
      } catch (_) {
        return { url: "", origin: "" };
      }
    };

    const elementLabel = (el) => {
      if (!el) return "";
      const aria = getAttr(el, "aria-label").trim();
      if (aria) return aria.replace(/\s+/g, " ").trim();
      const assoc = getAssociatedLabelText(el);
      if (assoc) return assoc;
      const tag = String(el.tagName || "").toUpperCase();
      const raw =
        tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT"
          ? String(
              getAttr(el, "title") ||
              getAttr(el, "alt") ||
              ((el.type === "submit" || el.type === "button" || el.type === "reset") ? (el.value || "") : "") ||
              getAttr(el, "placeholder") ||
              ""
            )
          : String(
              el.innerText ||
              el.textContent ||
              getAttr(el, "title") ||
              getAttr(el, "alt") ||
              ""
            );
      return raw.replace(/\s+/g, " ").trim();
    };

    const setNativeValue = (el, nextValue) => {
      const tag = String(el.tagName || "").toUpperCase();
      const proto =
        tag === "TEXTAREA" && typeof HTMLTextAreaElement !== "undefined"
          ? HTMLTextAreaElement.prototype
          : tag === "SELECT" && typeof HTMLSelectElement !== "undefined"
            ? HTMLSelectElement.prototype
            : typeof HTMLInputElement !== "undefined"
              ? HTMLInputElement.prototype
              : Object.getPrototypeOf(el);
      const tracker = el._valueTracker;
      if (tracker && typeof tracker.setValue === "function") {
        tracker.setValue(String(el.value == null ? "" : el.value));
      }
      const desc = proto ? Object.getOwnPropertyDescriptor(proto, "value") : null;
      if (desc && typeof desc.set === "function") {
        desc.set.call(el, nextValue);
      } else {
        el.value = nextValue;
      }
    };

    const dispatchInputEvents = (el, dataText, isReplace) => {
      try {
        if (typeof InputEvent === "function") {
          el.dispatchEvent(
            new InputEvent("input", {
              bubbles: true,
              cancelable: false,
              composed: true,
              data: dataText,
              inputType: isReplace ? "insertReplacementText" : "insertText"
            })
          );
        } else {
          el.dispatchEvent(new Event("input", { bubbles: true }));
        }
      } catch (_) {
        try { el.dispatchEvent(new Event("input", { bubbles: true })); } catch (_e) {}
      }
      try {
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } catch (_) {}
    };

    const dispatchRealisticClick = (el) => {
      if (typeof el.scrollIntoView === "function") {
        try { el.scrollIntoView({ block: "center", inline: "nearest" }); } catch (_) {}
      }
      let cx = 0;
      let cy = 0;
      if (typeof el.getBoundingClientRect === "function") {
        const rect = el.getBoundingClientRect();
        if (rect) {
          cx = Math.round((rect.left || 0) + (rect.width || 0) / 2);
          cy = Math.round((rect.top || 0) + (rect.height || 0) / 2);
        }
      }
      const opts = { bubbles: true, cancelable: true, composed: true, clientX: cx, clientY: cy, button: 0 };
      try {
        if (typeof PointerEvent === "function") {
          el.dispatchEvent(new PointerEvent("pointerover", opts));
          el.dispatchEvent(new PointerEvent("pointerenter", { ...opts, bubbles: false }));
          el.dispatchEvent(new PointerEvent("pointerdown", { ...opts, buttons: 1 }));
        }
      } catch (_) {}
      try {
        if (typeof MouseEvent === "function") {
          el.dispatchEvent(new MouseEvent("mouseover", opts));
          el.dispatchEvent(new MouseEvent("mousedown", { ...opts, buttons: 1 }));
        }
      } catch (_) {}
      if (typeof el.focus === "function") {
        try { el.focus({ preventScroll: true }); } catch (_) {}
      }
      try {
        if (typeof PointerEvent === "function") {
          el.dispatchEvent(new PointerEvent("pointerup", { ...opts, buttons: 0 }));
        }
      } catch (_) {}
      try {
        if (typeof MouseEvent === "function") {
          el.dispatchEvent(new MouseEvent("mouseup", { ...opts, buttons: 0 }));
        }
      } catch (_) {}
      if (typeof el.click === "function") {
        el.click();
      } else if (typeof MouseEvent === "function") {
        el.dispatchEvent(new MouseEvent("click", opts));
      }
    };

    const submitFormOrEnter = (el) => {
      if (!el) return false;
      const form = el.form || (typeof el.closest === "function" ? el.closest("form") : null);
      if (form) {
        try {
          if (typeof form.requestSubmit === "function") {
            form.requestSubmit();
            return true;
          }
          if (typeof form.submit === "function") {
            form.submit();
            return true;
          }
        } catch (_) {}
      }
      try {
        if (typeof KeyboardEvent === "function") {
          el.dispatchEvent(
            new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true, cancelable: true, composed: true })
          );
          el.dispatchEvent(
            new KeyboardEvent("keyup", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true, cancelable: true, composed: true })
          );
          return true;
        }
      } catch (_) {}
      return false;
    };

    const detectCaptcha = () => {
      const CAPTCHA_SELECTOR = [
        "iframe[src*='recaptcha']",
        "iframe[src*='hcaptcha']",
        "iframe[src*='challenges.cloudflare']",
        "iframe[src*='turnstile']",
        "iframe[src*='arkoselabs']",
        "iframe[src*='funcaptcha']",
        "iframe[src*='geetest']",
        "iframe[title*='recaptcha' i]",
        "iframe[title*='hcaptcha' i]",
        "iframe[title*='cloudflare' i]",
        "iframe[title*='turnstile' i]",
        "[data-sitekey]",
        ".g-recaptcha",
        ".h-captcha",
        ".cf-turnstile",
        "#cf-turnstile",
        "#challenge-form",
        "#challenge-running",
        ".px-captcha"
      ].join(",");
      const hits = queryAllDeep(CAPTCHA_SELECTOR);
      for (let i = 0; i < hits.length; i++) {
        if (!isHiddenAncestor(hits[i])) {
          return true;
        }
      }
      const titleLower = String((document && document.title) || "").toLowerCase();
      if (
        titleLower.includes("just a moment...") ||
        titleLower.includes("attention required! | cloudflare")
      ) {
        return true;
      }
      return false;
    };

    const findSplitOtpBoxes = (scopeRoot) => {
      const inputs = queryAllDeep("input", scopeRoot || document).filter((el) => {
        if (!isVisible(el) || !isEnabled(el) || el.readOnly) return false;
        const typeAttr = String(el.type || getAttr(el, "type") || "text").toLowerCase();
        if (NON_TEXT_INPUT_TYPES.has(typeAttr)) return false;
        const maxLenRaw = getAttr(el, "maxlength");
        const maxLen = maxLenRaw ? parseInt(maxLenRaw, 10) : (typeof el.maxLength === "number" ? el.maxLength : -1);
        return maxLen === 1;
      });
      if (inputs.length < 4) return [];
      // Prefer contiguous single-char boxes sharing a parent form or container.
      const groups = new Map();
      for (let i = 0; i < inputs.length; i++) {
        const el = inputs[i];
        const key = el.form || (typeof el.closest === "function" && el.closest("[role='group'], fieldset, form")) || el.parentElement || document;
        if (!groups.has(key)) groups.set(key, []);
        groups.get(key).push(el);
      }
      let best = [];
      groups.forEach((list) => {
        if (list.length >= 4 && list.length <= 8 && list.length > best.length) {
          best = list;
        }
      });
      return best;
    };

    const findOtpTargets = (scopeRoot) => {
      const split = findSplitOtpBoxes(scopeRoot);
      if (split.length >= 4) {
        return { mode: "split", boxes: split, single: null };
      }
      const inputs = queryAllDeep("input", scopeRoot || document).filter(
        (el) => isVisible(el) && isEnabled(el) && !el.readOnly && isOtpInput(el)
      );
      if (inputs.length > 0) {
        return { mode: "single", boxes: [], single: inputs[0] };
      }
      return { mode: "none", boxes: [], single: null };
    };

    const findLoginFields = () => {
      const allInputs = queryAllDeep("input", document).filter(
        (el) => isVisible(el) && isEnabled(el) && !el.readOnly
      );
      let passwordInput = null;
      for (let i = 0; i < allInputs.length; i++) {
        if (isPasswordInput(allInputs[i])) {
          if (!passwordInput || (allInputs[i].form && !passwordInput.form)) {
            passwordInput = allInputs[i];
          }
        }
      }

      const usernamePool = passwordInput && passwordInput.form
        ? allInputs.filter((el) => el.form === passwordInput.form)
        : allInputs;

      let bestUser = null;
      let bestScore = -1;
      for (let i = 0; i < usernamePool.length; i++) {
        const el = usernamePool[i];
        if (el === passwordInput) continue;
        const meta = getControlMetadataText(el);
        if (NON_TEXT_INPUT_TYPES.has(meta.typeAttr)) continue;
        if (meta.typeAttr === "password" || meta.typeAttr === "search") continue;
        if (isOtpInput(el) || isCardInput(el)) continue;
        const maxLenRaw = getAttr(el, "maxlength");
        const maxLen = maxLenRaw ? parseInt(maxLenRaw, 10) : (typeof el.maxLength === "number" ? el.maxLength : -1);
        if (maxLen === 1) continue;
        if (getAttr(el, "role").toLowerCase() === "searchbox") continue;
        if (SEARCH_ATTR_RE.test(meta.nameAttr + " " + meta.idAttr + " " + meta.placeholderAttr)) continue;

        let score = 0;
        if (hasAutocompleteToken(meta.acRaw, (t) => t === "username" || t === "email")) score += 100;
        if (meta.typeAttr === "email") score += 80;
        if (hasAutocompleteToken(meta.acRaw, (t) => t === "tel")) score += 50;
        if (USERNAME_ATTR_RE.test(meta.combined)) score += 60;
        if (passwordInput && el.form && el.form === passwordInput.form) {
          const pwIdx = allInputs.indexOf(passwordInput);
          const elIdx = allInputs.indexOf(el);
          if (elIdx >= 0 && elIdx < pwIdx && (meta.typeAttr === "text" || meta.typeAttr === "tel" || meta.typeAttr === "email" || meta.typeAttr === "")) {
            score += 30 - Math.min(20, pwIdx - elIdx);
          }
        }
        if (score > bestScore && score >= 15) {
          bestScore = score;
          bestUser = el;
        }
      }

      const scope = (passwordInput && passwordInput.form) || (bestUser && bestUser.form) || document;
      const otpTargets = findOtpTargets(scope).mode !== "none"
        ? findOtpTargets(scope)
        : findOtpTargets(document);

      return { passwordInput, usernameInput: bestUser, otpTargets };
    };

    const findSubmitButton = (scopeRoot, mode) => {
      const MODE_RE =
        mode === "next"
          ? /^(?:next|continue|continuar|avan[cç]ar|prosseguir|sign\s?in|log\s?in|entrar|submit|enviar)$/i
          : mode === "otp"
            ? /^(?:verify|verificar|confirm|confirmar|continue|continuar|submit|enviar|next|avan[cç]ar|sign\s?in|log\s?in|entrar|done|concluir)$/i
            : /^(?:log\s?in|sign\s?in|entrar|acessar|continuar|continue|next|avan[cç]ar|prosseguir|submit|enviar|verify|verificar|confirm|confirmar)$/i;

      const root = scopeRoot || document;
      const buttons = queryAllDeep(
        "button, input[type='submit'], input[type='button'], [role='button']",
        root
      ).filter((el) => isVisible(el) && isEnabled(el));

      let best = null;
      let bestScore = -1;
      for (let i = 0; i < buttons.length; i++) {
        const el = buttons[i];
        const tag = String(el.tagName || "").toUpperCase();
        const typeAttr = String(el.type || getAttr(el, "type") || "").toLowerCase();
        const label = elementLabel(el);
        const testId = getAttr(el, "data-testid").toLowerCase();
        if (NEGATIVE_SUBMIT_RE.test(label) || NEGATIVE_SUBMIT_RE.test(testId)) continue;
        if (typeAttr === "reset") continue;

        let score = 0;
        if (tag === "BUTTON" && typeAttr === "submit") score += 70;
        if (tag === "INPUT" && typeAttr === "submit") score += 70;
        if (MODE_RE.test(label)) score += 60;
        else if (/(?:log\s?in|sign\s?in|entrar|acessar|continuar|continue|next|avan[cç]ar|verify|verificar|confirm|confirmar|submit)/i.test(label)) score += 25;
        if (/login|signin|submit|next|continue|verify/.test(testId)) score += 20;
        if (el.form && root !== document && el.form === root) score += 25;
        if (tag === "BUTTON" && !typeAttr && root !== document) score += 10;

        if (score > bestScore && score >= 45) {
          bestScore = score;
          best = el;
        }
      }
      return best;
    };

    const findLogoutControl = () => {
      const forms = queryAllDeep("form[action]", document).filter(
        (f) => LOGOUT_ATTR_RE.test(getAttr(f, "action"))
      );
      const controls = queryAllDeep(
        "a, button, input[type='submit'], input[type='button'], [role='menuitem'], [role='button'], [role='link'], [data-testid]",
        document
      ).filter((el) => isVisible(el) && isEnabled(el));

      let best = null;
      let bestScore = -1;
      for (let i = 0; i < controls.length; i++) {
        const el = controls[i];
        const label = elementLabel(el);
        const href = getAttr(el, "href");
        const testId = getAttr(el, "data-testid");
        if (LOGOUT_NON_ACTION_LABEL_RE.test(label) || LOGOUT_NON_ACTION_HREF_RE.test(href)) continue;
        let score = 0;
        if (LOGOUT_LABEL_RE.test(label)) score += 100;
        else if (label.length <= 40 && LOGOUT_LOOSE_RE.test(label)) score += 50;
        if (LOGOUT_ATTR_RE.test(testId)) score += 80;
        if (LOGOUT_ATTR_RE.test(href)) score += 75;
        if (el.form && LOGOUT_ATTR_RE.test(getAttr(el.form, "action"))) score += 90;
        if (score > bestScore && score >= 50) {
          bestScore = score;
          best = el;
        }
      }
      if (best) {
        return { kind: "control", el: best, label: elementLabel(best).slice(0, 80) };
      }
      for (let i = 0; i < forms.length; i++) {
        const f = forms[i];
        if (!isHiddenAncestor(f)) {
          return { kind: "form", el: f, label: "logout" };
        }
      }
      return null;
    };

    const findLoginLinkHref = () => {
      const links = queryAllDeep("a[href]", document).filter(isVisible);
      for (let i = 0; i < links.length; i++) {
        const a = links[i];
        const label = elementLabel(a);
        const href = getAttr(a, "href");
        if (LOGIN_LINK_RE.test(label) || /\/(?:login|signin|sign-in|accounts\/login)(?:[/?#]|$)/i.test(href)) {
          const clean = sanitizeHttpUrl(a.href || href);
          if (clean) return clean;
        }
      }
      return "";
    };

    const findAccountMenuRef = () => {
      const candidates = queryAllDeep(
        "button, a, [role='button'], [role='menuitem'], [aria-haspopup]",
        document
      ).filter((el) => isVisible(el) && isEnabled(el));
      let target = null;
      for (let i = 0; i < candidates.length; i++) {
        const el = candidates[i];
        const hay = [
          elementLabel(el),
          getAttr(el, "aria-label"),
          getAttr(el, "title"),
          getAttr(el, "data-testid")
        ].join(" ");
        if (ACCOUNT_MENU_RE.test(hay)) {
          target = el;
          break;
        }
      }
      if (!target) return null;
      let ref = getAttr(target, REF_ATTR);
      if (!ref) {
        const existing = queryAllDeep("[" + REF_ATTR + "]", document);
        let maxN = 0;
        for (let i = 0; i < existing.length; i++) {
          const m = /^e(\d+)$/.exec(getAttr(existing[i], REF_ATTR));
          if (m) {
            const n = parseInt(m[1], 10);
            if (n > maxN) maxN = n;
          }
        }
        ref = "e" + String(maxN + 1);
        if (typeof target.setAttribute === "function") {
          target.setAttribute(REF_ATTR, ref);
        }
      }
      return ref;
    };

    const isNavigationHint = (el) => {
      if (!el) return false;
      const tag = String(el.tagName || "").toUpperCase();
      const role = getAttr(el, "role").toLowerCase();
      if (tag === "A") {
        const href = getAttr(el, "href").trim();
        return Boolean(href && !href.startsWith("#") && !/^javascript:/i.test(href));
      }
      if (role === "link") return true;
      const typeAttr = String(el.type || getAttr(el, "type") || "").toLowerCase();
      if (typeAttr === "submit") return true;
      if (tag === "BUTTON" && !typeAttr && el.form) return true;
      return false;
    };

    const isDowngradedFormSubmit = (formEl, submitEl) => {
      if (typeof location === "undefined" || location.protocol !== "https:") return false;
      const isExplicitHttp = (raw) => {
        const trimmed = String(raw || "").trim();
        if (!trimmed) return false;
        try {
          const base = (document && document.baseURI) || location.href;
          return new URL(trimmed, base).protocol === "http:";
        } catch (_) {
          return /^http:/i.test(trimmed);
        }
      };
      if (submitEl && typeof submitEl.getAttribute === "function") {
        const fa = submitEl.getAttribute("formaction");
        if (fa && isExplicitHttp(fa)) return true;
      }
      if (formEl && typeof formEl.getAttribute === "function") {
        const act = formEl.getAttribute("action");
        if (act && isExplicitHttp(act)) return true;
      }
      return false;
    };

    const ensureUniqueRef = (el, state) => {
      const existing = getAttr(el, REF_ATTR);
      if (existing && /^e\d+$/.test(existing) && !state.used.has(existing)) {
        state.used.add(existing);
        return existing;
      }
      let next = "e" + String(state.nextId++);
      while (state.used.has(next)) {
        next = "e" + String(state.nextId++);
      }
      state.used.add(next);
      if (typeof el.setAttribute === "function") {
        el.setAttribute(REF_ATTR, next);
      }
      return next;
    };
"##;

// ============================================================================
// 1. Interactive DOM Snapshot Engine
// ============================================================================

/// Build a self-contained JavaScript expression that walks visible interactive
/// elements and headings (`h1..h3`) across the main DOM and open shadow roots,
/// assigns stable `data-timpim-ref="eN"` attributes, and returns a structured
/// JSON snapshot with password/OTP/card values always redacted.
pub fn build_snapshot_js(max_elements: usize) -> String {
    let clamped = max_elements.clamp(MIN_SNAPSHOT_MAX_ELEMENTS, MAX_SNAPSHOT_MAX_ELEMENTS);
    format!(
        r#"(() => {{
  "use strict";
  try {{
    const MAX_ELEMENTS = {clamped};
{SHARED_DOM_CORE_JS}
    const INTERACTIVE_TAGS = new Set(["A", "BUTTON", "INPUT", "TEXTAREA", "SELECT"]);
    const HEADING_TAGS = new Set(["H1", "H2", "H3"]);
    const INTERACTIVE_ROLES = new Set([
      "button", "link", "textbox", "checkbox", "radio", "switch", "tab", "menuitem"
    ]);

    const isContentEditableEl = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      if (typeof el.hasAttribute === "function" && el.hasAttribute("contenteditable")) {{
        const ce = getAttr(el, "contenteditable").trim().toLowerCase();
        if (ce === "" || ce === "true" || ce === "plaintext-only") return true;
      }}
      return Boolean(el.isContentEditable);
    }};

    const isSnapshotTarget = (el) => {{
      if (!el || el.nodeType !== 1) return false;
      const tag = String(el.tagName || "").toUpperCase();
      if (INTERACTIVE_TAGS.has(tag) || HEADING_TAGS.has(tag)) return true;
      const role = getAttr(el, "role").trim().toLowerCase();
      if (role && INTERACTIVE_ROLES.has(role)) return true;
      return isContentEditableEl(el);
    }};

    const inferRole = (el) => {{
      const explicit = getAttr(el, "role").trim().toLowerCase();
      if (explicit) return explicit;
      const tag = String(el.tagName || "").toUpperCase();
      if (tag === "A") return "link";
      if (tag === "BUTTON") return "button";
      if (tag === "TEXTAREA") return "textbox";
      if (tag === "SELECT") return "combobox";
      if (HEADING_TAGS.has(tag)) return "heading";
      if (tag === "INPUT") {{
        const t = String(el.type || getAttr(el, "type") || "text").toLowerCase();
        if (t === "checkbox") return "checkbox";
        if (t === "radio") return "radio";
        if (t === "submit" || t === "button" || t === "reset") return "button";
        return "textbox";
      }}
      if (isContentEditableEl(el)) return "textbox";
      return tag.toLowerCase();
    }};

    // Collect pre-existing refs first so surviving elements keep stable IDs.
    const existingRefs = queryAllDeep("[" + REF_ATTR + "]", document);
    let maxExisting = 0;
    for (let i = 0; i < existingRefs.length; i++) {{
      const m = /^e(\d+)$/.exec(getAttr(existingRefs[i], REF_ATTR));
      if (m) {{
        const num = parseInt(m[1], 10);
        if (num > maxExisting) maxExisting = num;
      }}
    }}
    const refState = {{ used: new Set(), nextId: maxExisting + 1 }};

    const candidates = [];
    const seen = new Set();
    const visitNode = (el) => {{
      if (!el || el.nodeType !== 1 || seen.has(el) || candidates.length >= MAX_ELEMENTS) return;
      seen.add(el);
      if (isSnapshotTarget(el) && isVisible(el)) {{
        candidates.push(el);
      }}
      const children = el.children;
      if (children && children.length > 0) {{
        for (let i = 0; i < children.length && candidates.length < MAX_ELEMENTS; i++) {{
          visitNode(children[i]);
        }}
      }}
      if (el.shadowRoot && el.shadowRoot.children) {{
        for (let i = 0; i < el.shadowRoot.children.length && candidates.length < MAX_ELEMENTS; i++) {{
          visitNode(el.shadowRoot.children[i]);
        }}
      }}
    }};

    const startNode = document.body || document.documentElement;
    if (startNode) visitNode(startNode);
    if (candidates.length === 0) {{
      const fallback = queryAllDeep(
        "a,button,input,textarea,select,h1,h2,h3,[role='button'],[role='link'],[role='textbox'],[role='checkbox'],[role='radio'],[role='switch'],[role='tab'],[role='menuitem'],[contenteditable=''],[contenteditable='true'],[contenteditable='plaintext-only']",
        document
      );
      for (let i = 0; i < fallback.length && candidates.length < MAX_ELEMENTS; i++) {{
        if (isVisible(fallback[i])) candidates.push(fallback[i]);
      }}
    }}

    const elements = [];
    let hasPasswordInput = false;
    let hasOtpInput = false;
    for (let i = 0; i < candidates.length; i++) {{
      const el = candidates[i];
      const tag = String(el.tagName || "").toLowerCase();
      const upperTag = tag.toUpperCase();
      const inputType = upperTag === "INPUT"
        ? String(el.type || getAttr(el, "type") || "text").toLowerCase()
        : "";
      const role = inferRole(el);
      const isSensitiveField = (node) =>
        isPasswordInput(node) || isOtpInput(node) || isCardInput(node) || (isFormOrEditableControl(node) && hasSensitiveFieldMetadata(node));
      const sensitive = isSensitiveField(el);
      if (isPasswordInput(el)) hasPasswordInput = true;
      if (isOtpInput(el)) hasOtpInput = true;

      const rawText = String(el.innerText || el.textContent || "").replace(/\s+/g, " ").trim();
      let valueRedacted = "";
      if (upperTag === "INPUT" || upperTag === "TEXTAREA" || upperTag === "SELECT") {{
        const rawVal = el.value == null ? "" : String(el.value);
        if (sensitive) {{
          valueRedacted = rawVal.length > 0 ? "[REDACTED]" : "";
        }} else {{
          valueRedacted = rawVal.slice(0, 200);
        }}
      }} else if (isContentEditableEl(el) || role === "textbox") {{
        if (sensitive) {{
          valueRedacted = rawText.length > 0 ? "[REDACTED]" : "";
        }} else {{
          valueRedacted = rawText.slice(0, 200);
        }}
      }}

      const isCheckable =
        inputType === "checkbox" ||
        inputType === "radio" ||
        role === "checkbox" ||
        role === "radio" ||
        role === "switch";
      let checked = null;
      if (isCheckable) {{
        if (typeof el.checked === "boolean") {{
          checked = el.checked;
        }} else {{
          const ariaChecked = getAttr(el, "aria-checked").toLowerCase();
          checked = ariaChecked === "true" ? true : (ariaChecked === "false" ? false : false);
        }}
      }}

      const ref = ensureUniqueRef(el, refState);
      const text =
        upperTag === "INPUT" || upperTag === "TEXTAREA" || upperTag === "SELECT"
          ? ""
          : sensitive
            ? (rawText.length > 0 ? "[REDACTED]" : "")
            : rawText.slice(0, 160);
      const href = upperTag === "A" ? sanitizeHttpUrl(el.href || getAttr(el, "href")) : "";

      elements.push({{
        ref,
        role,
        tag,
        input_type: inputType,
        name: String(getAttr(el, "name") || el.name || "").slice(0, 80),
        label: elementLabel(el).slice(0, 120),
        placeholder: String(getAttr(el, "placeholder") || el.placeholder || "").slice(0, 120),
        text,
        href,
        checked,
        disabled: !isEnabled(el),
        value_redacted: valueRedacted
      }});
    }}

    const loc = sanitizeCurrentUrl();
    const fields = findLoginFields();
    const hasLoginForm = Boolean(fields.passwordInput || (fields.usernameInput && fields.usernameInput.form));

    return JSON.stringify({{
      url: loc.url,
      title: String((document && document.title) || "").trim().slice(0, 256),
      ready_state: String((document && document.readyState) || "unknown"),
      has_login_form: hasLoginForm,
      has_password_input: hasPasswordInput || Boolean(fields.passwordInput),
      has_otp_input: hasOtpInput || fields.otpTargets.mode !== "none",
      elements
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "snapshot_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a JavaScript expression that clicks the live element matching
/// `data-timpim-ref="<ref_id>"` (including inside open shadow roots) using
/// realistic pointer, mouse, focus, and click events.
pub fn build_click_ref_js(ref_id: &str) -> String {
    let trimmed = ref_id.trim();
    if !is_valid_ref_id(trimmed) {
        return r#"(() => { "use strict"; return JSON.stringify({ ok: false, error: "invalid_ref" }); })()"#
            .to_owned();
    }
    let ref_lit = js_string_literal(trimmed);
    format!(
        r#"(() => {{
  "use strict";
  try {{
    const REF_ID = {ref_lit};
{SHARED_DOM_CORE_JS}
    const target = findElementByRef(REF_ID);
    if (!target) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "ref_not_found" }});
    }}
    if (!isVisible(target)) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_hidden" }});
    }}
    if (!isEnabled(target)) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_disabled" }});
    }}
    if (isFormOrEditableControl(target) && (isPasswordInput(target) || isCardInput(target) || hasSensitiveFieldMetadata(target))) {{
      return JSON.stringify({{
        ok: false,
        ref: REF_ID,
        error: "password_field_blocked",
        message: "Sensitive field cannot be interacted with via ordinary click; use browser_login"
      }});
    }}

    const tag = String(target.tagName || "").toLowerCase();
    const label = elementLabel(target).slice(0, 120);
    const navigatedHint = isNavigationHint(target);
    dispatchRealisticClick(target);

    return JSON.stringify({{
      ok: true,
      ref: REF_ID,
      tag,
      text: label,
      navigated_hint: navigatedHint
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "click_ref_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a JavaScript expression that types `text` into the live element
/// matching `data-timpim-ref="<ref_id>"` using the React-compatible native
/// prototype value setter.
///
/// Strictly refuses password, credit-card, OTP, and secret fields so plaintext
/// secrets never pass through ordinary `browser_type` tool calls.
pub fn build_type_ref_js(ref_id: &str, text: &str, clear: bool, submit: bool) -> String {
    let trimmed = ref_id.trim();
    if !is_valid_ref_id(trimmed) {
        return r#"(() => { "use strict"; return JSON.stringify({ ok: false, error: "invalid_ref" }); })()"#
            .to_owned();
    }
    let ref_lit = js_string_literal(trimmed);
    let text_lit = js_string_literal(truncate_str_chars(text, MAX_TYPE_TEXT_CHARS));
    let clear_lit = if clear { "true" } else { "false" };
    let submit_lit = if submit { "true" } else { "false" };

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const REF_ID = {ref_lit};
    const TEXT_TO_TYPE = {text_lit};
    const SHOULD_CLEAR = {clear_lit};
    const SHOULD_SUBMIT = {submit_lit};
{SHARED_DOM_CORE_JS}
    const target = findElementByRef(REF_ID);
    if (!target) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "ref_not_found" }});
    }}
    if (isPasswordInput(target) || isCardInput(target) || isOtpInput(target) || hasSensitiveFieldMetadata(target)) {{
      return JSON.stringify({{
        ok: false,
        ref: REF_ID,
        error: "password_field_blocked",
        message: "Password, card, OTP, and secret fields are blocked in browser_type — use browser_login so credentials stay in the vault."
      }});
    }}
    if (!isVisible(target)) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_hidden" }});
    }}
    if (!isEnabled(target) || target.readOnly) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_disabled_or_readonly" }});
    }}

    const upperTag = String(target.tagName || "").toUpperCase();
    const typeAttr = String(target.type || getAttr(target, "type") || "text").toLowerCase();
    const isContentEditable =
      Boolean(target.isContentEditable) ||
      getAttr(target, "contenteditable") === "" ||
      getAttr(target, "contenteditable") === "true" ||
      getAttr(target, "contenteditable") === "plaintext-only";
    const editable =
      upperTag === "TEXTAREA" ||
      (upperTag === "INPUT" && !NON_TEXT_INPUT_TYPES.has(typeAttr)) ||
      isContentEditable;
    if (!editable) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_not_editable" }});
    }}

    if (typeof target.focus === "function") {{
      try {{ target.focus(); }} catch (_) {{}}
    }}

    if (upperTag === "INPUT" || upperTag === "TEXTAREA") {{
      const prev = target.value == null ? "" : String(target.value);
      const next = SHOULD_CLEAR ? TEXT_TO_TYPE : prev + TEXT_TO_TYPE;
      setNativeValue(target, next);
    }} else {{
      const prev = String(target.textContent || "");
      target.textContent = SHOULD_CLEAR ? TEXT_TO_TYPE : prev + TEXT_TO_TYPE;
    }}

    dispatchInputEvents(target, TEXT_TO_TYPE, SHOULD_CLEAR);

    let submitted = false;
    if (SHOULD_SUBMIT) {{
      submitted = submitFormOrEnter(target);
    }}

    if (typeof target.blur === "function") {{
      try {{ target.blur(); }} catch (_) {{}}
    }}

    return JSON.stringify({{
      ok: true,
      ref: REF_ID,
      tag: upperTag.toLowerCase(),
      cleared: SHOULD_CLEAR,
      submitted,
      length: TEXT_TO_TYPE.length
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "type_ref_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a JavaScript expression that selects an option on a `<select>` element
/// referenced by `data-timpim-ref="<ref_id>"` matching `value_or_label`.
pub fn build_select_ref_js(ref_id: &str, value_or_label: &str) -> String {
    let trimmed_ref = ref_id.trim();
    if !is_valid_ref_id(trimmed_ref) {
        return r#"(() => { "use strict"; return JSON.stringify({ ok: false, error: "invalid_ref" }); })()"#
            .to_owned();
    }
    let ref_lit = js_string_literal(trimmed_ref);
    let val_lit = js_string_literal(truncate_str_chars(
        value_or_label.trim(),
        MAX_SELECT_VALUE_CHARS,
    ));

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const REF_ID = {ref_lit};
    const TARGET = {val_lit};
{SHARED_DOM_CORE_JS}
    const el = findElementByRef(REF_ID);
    if (!el) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "ref_not_found" }});
    }}
    if (String(el.tagName || "").toUpperCase() !== "SELECT") {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_not_select" }});
    }}
    if (hasSensitiveFieldMetadata(el)) {{
      return JSON.stringify({{
        ok: false,
        ref: REF_ID,
        error: "password_field_blocked",
        message: "Sensitive select fields are blocked in browser_select."
      }});
    }}
    if (!isVisible(el) || !isEnabled(el)) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "element_hidden_or_disabled" }});
    }}

    const options = Array.from(el.options || el.querySelectorAll("option") || []);
    const targetLower = TARGET.toLowerCase();
    let matchedIdx = -1;
    for (let i = 0; i < options.length; i++) {{
      const opt = options[i];
      if (!opt || opt.disabled) continue;
      if (String(opt.value) === TARGET) {{
        matchedIdx = i;
        break;
      }}
    }}
    if (matchedIdx === -1) {{
      for (let i = 0; i < options.length; i++) {{
        const opt = options[i];
        if (!opt || opt.disabled) continue;
        const lbl = String(opt.text || opt.textContent || opt.label || "").replace(/\s+/g, " ").trim().toLowerCase();
        if (lbl === targetLower) {{
          matchedIdx = i;
          break;
        }}
      }}
    }}
    if (matchedIdx === -1) {{
      for (let i = 0; i < options.length; i++) {{
        const opt = options[i];
        if (!opt || opt.disabled) continue;
        if (String(opt.value).trim().toLowerCase() === targetLower) {{
          matchedIdx = i;
          break;
        }}
      }}
    }}
    if (matchedIdx === -1) {{
      return JSON.stringify({{ ok: false, ref: REF_ID, error: "option_not_found" }});
    }}

    const matched = options[matchedIdx];
    const matchedVal = String(matched.value);
    const matchedLabel = String(matched.text || matched.textContent || matched.label || "").replace(/\s+/g, " ").trim();
    if (typeof el.focus === "function") {{
      try {{ el.focus(); }} catch (_) {{}}
    }}
    for (let i = 0; i < options.length; i++) {{
      if (options[i]) options[i].selected = i === matchedIdx;
    }}
    setNativeValue(el, matchedVal);
    if ("selectedIndex" in el) {{
      try {{ el.selectedIndex = matchedIdx; }} catch (_) {{}}
    }}
    dispatchInputEvents(el, matchedVal, true);

    return JSON.stringify({{
      ok: true,
      ref: REF_ID,
      tag: "select",
      value: matchedVal,
      label: matchedLabel.slice(0, 120),
      selected_index: matchedIdx
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "select_ref_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a JavaScript expression that dispatches `keydown`, optional `keypress`,
/// and `keyup` events on an optional ref/CSS selector target (or the active
/// element), submitting the enclosing form when `Enter` is pressed inside an
/// input.
pub fn build_press_key_js(key: &str, selector_or_ref: Option<&str>) -> String {
    let trimmed_key = key.trim();
    if trimmed_key.is_empty() || trimmed_key.chars().count() > MAX_KEY_NAME_CHARS {
        return r#"(() => { "use strict"; return JSON.stringify({ ok: false, error: "invalid_key" }); })()"#
            .to_owned();
    }
    let key_lit = js_string_literal(trimmed_key);
    let target_lit = match selector_or_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => js_string_literal(truncate_str_chars(spec, MAX_SELECTOR_CHARS)),
        None => "null".to_owned(),
    };

    format!(
        r#"(() => {{
  "use strict";
  try {{
    const RAW_KEY = {key_lit};
    const TARGET_SPEC = {target_lit};
{SHARED_DOM_CORE_JS}
    const resolveKeySpec = (raw) => {{
      const k = String(raw || "");
      const low = k.toLowerCase();
      const map = {{
        enter: {{ key: "Enter", code: "Enter", keyCode: 13, keypress: true }},
        return: {{ key: "Enter", code: "Enter", keyCode: 13, keypress: true }},
        escape: {{ key: "Escape", code: "Escape", keyCode: 27, keypress: false }},
        esc: {{ key: "Escape", code: "Escape", keyCode: 27, keypress: false }},
        tab: {{ key: "Tab", code: "Tab", keyCode: 9, keypress: false }},
        arrowdown: {{ key: "ArrowDown", code: "ArrowDown", keyCode: 40, keypress: false }},
        down: {{ key: "ArrowDown", code: "ArrowDown", keyCode: 40, keypress: false }},
        arrowup: {{ key: "ArrowUp", code: "ArrowUp", keyCode: 38, keypress: false }},
        up: {{ key: "ArrowUp", code: "ArrowUp", keyCode: 38, keypress: false }},
        arrowleft: {{ key: "ArrowLeft", code: "ArrowLeft", keyCode: 37, keypress: false }},
        left: {{ key: "ArrowLeft", code: "ArrowLeft", keyCode: 37, keypress: false }},
        arrowright: {{ key: "ArrowRight", code: "ArrowRight", keyCode: 39, keypress: false }},
        right: {{ key: "ArrowRight", code: "ArrowRight", keyCode: 39, keypress: false }},
        space: {{ key: " ", code: "Space", keyCode: 32, keypress: true }},
        " ": {{ key: " ", code: "Space", keyCode: 32, keypress: true }},
        backspace: {{ key: "Backspace", code: "Backspace", keyCode: 8, keypress: false }},
        delete: {{ key: "Delete", code: "Delete", keyCode: 46, keypress: false }},
        home: {{ key: "Home", code: "Home", keyCode: 36, keypress: false }},
        end: {{ key: "End", code: "End", keyCode: 35, keypress: false }},
        pageup: {{ key: "PageUp", code: "PageUp", keyCode: 33, keypress: false }},
        pagedown: {{ key: "PageDown", code: "PageDown", keyCode: 34, keypress: false }}
      }};
      if (map[low]) return map[low];
      if (k.length === 1) {{
        const upper = k.toUpperCase();
        const code = /^[A-Z]$/.test(upper)
          ? "Key" + upper
          : /^[0-9]$/.test(k)
            ? "Digit" + k
            : k;
        return {{ key: k, code, keyCode: upper.charCodeAt(0), keypress: true }};
      }}
      return {{ key: k, code: k, keyCode: 0, keypress: false }};
    }};

    let target = null;
    if (TARGET_SPEC) {{
      target = findElementByRef(TARGET_SPEC);
      if (!target) {{
        const roots = collectRoots(document);
        for (let r = 0; r < roots.length && !target; r++) {{
          if (!roots[r] || typeof roots[r].querySelector !== "function") continue;
          try {{
            target = roots[r].querySelector(TARGET_SPEC);
          }} catch (_) {{
            return JSON.stringify({{ ok: false, error: "invalid_selector" }});
          }}
        }}
      }}
      if (!target) {{
        return JSON.stringify({{ ok: false, error: "target_not_found" }});
      }}
    }} else {{
      target = getActiveElementDeep() || document.body || document.documentElement;
    }}
    if (!target) {{
      return JSON.stringify({{ ok: false, error: "target_not_found" }});
    }}

    const spec = resolveKeySpec(RAW_KEY);
    // Block single-character key entry into sensitive fields to prevent vault bypass.
    if (
      spec.key.length === 1 &&
      isFormOrEditableControl(target) &&
      (isPasswordInput(target) || isCardInput(target) || isOtpInput(target) || hasSensitiveFieldMetadata(target))
    ) {{
      return JSON.stringify({{
        ok: false,
        error: "password_field_blocked",
        message: "Refusing to send character keys to a sensitive field — use browser_login."
      }});
    }}

    if (typeof target.focus === "function") {{
      try {{ target.focus({{ preventScroll: true }}); }} catch (_) {{}}
    }}

    const evtOpts = {{
      key: spec.key,
      code: spec.code,
      keyCode: spec.keyCode,
      which: spec.keyCode,
      bubbles: true,
      cancelable: true,
      composed: true
    }};
    let notCanceled = true;
    if (typeof KeyboardEvent === "function") {{
      notCanceled = target.dispatchEvent(new KeyboardEvent("keydown", evtOpts));
      if (spec.keypress) {{
        target.dispatchEvent(new KeyboardEvent("keypress", evtOpts));
      }}
      target.dispatchEvent(new KeyboardEvent("keyup", evtOpts));
    }}

    let submittedForm = false;
    let clicked = false;
    if (spec.key === "Enter" && notCanceled) {{
      const upperTag = String(target.tagName || "").toUpperCase();
      const role = getAttr(target, "role").toLowerCase();
      if (upperTag === "INPUT") {{
        const form = target.form || (typeof target.closest === "function" ? target.closest("form") : null);
        if (form) {{
          try {{
            if (typeof form.requestSubmit === "function") {{
              form.requestSubmit();
              submittedForm = true;
            }} else if (typeof form.submit === "function") {{
              form.submit();
              submittedForm = true;
            }}
          }} catch (_) {{}}
        }}
      }} else if (upperTag === "A" || upperTag === "BUTTON" || role === "button" || role === "link") {{
        dispatchRealisticClick(target);
        clicked = true;
      }}
    }}

    return JSON.stringify({{
      ok: true,
      key: spec.key,
      code: spec.code,
      tag: String(target.tagName || "").toLowerCase(),
      ref: getAttr(target, REF_ATTR) || null,
      submitted_form: submittedForm,
      clicked
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "press_key_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

// ============================================================================
// 2. Zero-Secret Auto-Login Engine
// ============================================================================

/// Build a JavaScript expression that inspects the current page and classifies
/// its authentication state, including CAPTCHA/anti-bot gate detection and
/// optional `"Log in"` / `"Entrar"` navigation link discovery.
pub fn build_login_detect_js() -> String {
    format!(
        r#"(() => {{
  "use strict";
  try {{
{SHARED_DOM_CORE_JS}
    const loc = sanitizeCurrentUrl();
    const hasCaptcha = detectCaptcha();
    const fields = findLoginFields();
    const hasUsernameInput = Boolean(fields.usernameInput);
    const hasPasswordInput = Boolean(fields.passwordInput);
    const hasOtpInput = fields.otpTargets.mode !== "none";
    const logoutHit = findLogoutControl();
    const loginLinkHref = hasUsernameInput || hasPasswordInput || hasOtpInput ? "" : findLoginLinkHref();

    let submitMode = "login";
    let scopeRoot = document;
    if (hasOtpInput && !hasPasswordInput) {{
      submitMode = "otp";
      const otpEl = fields.otpTargets.single || fields.otpTargets.boxes[0];
      scopeRoot = (otpEl && otpEl.form) || document;
    }} else if (hasUsernameInput && !hasPasswordInput) {{
      submitMode = "next";
      scopeRoot = (fields.usernameInput && fields.usernameInput.form) || document;
    }} else if (hasPasswordInput) {{
      scopeRoot = (fields.passwordInput && fields.passwordInput.form) || document;
    }}
    const submitBtn = (hasUsernameInput || hasPasswordInput || hasOtpInput)
      ? findSubmitButton(scopeRoot, submitMode)
      : null;

    let state = "no_login_form";
    if (hasCaptcha) {{
      state = "captcha_or_mfa_gate";
    }} else if (hasOtpInput && !hasPasswordInput) {{
      state = "otp_challenge";
    }} else if (hasUsernameInput && hasPasswordInput) {{
      state = "login_form_full";
    }} else if (hasUsernameInput && !hasPasswordInput) {{
      state = "login_form_username_only";
    }} else if (hasPasswordInput && !hasUsernameInput) {{
      state = "login_form_password_only";
    }} else if (logoutHit) {{
      state = "logged_in_likely";
    }}

    return JSON.stringify({{
      url: loc.url,
      origin: loc.origin,
      title: String((document && document.title) || "").trim().slice(0, 256),
      state,
      has_username_input: hasUsernameInput,
      has_password_input: hasPasswordInput,
      has_otp_input: hasOtpInput,
      has_captcha: hasCaptcha,
      submit_label: submitBtn ? elementLabel(submitBtn).slice(0, 80) : "",
      login_link_href: loginLinkHref
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "login_detect_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build an ephemeral zero-secret JavaScript expression that fills login
/// credentials (single-step, multi-step username→password, and inline OTP/2FA)
/// using React-compatible native prototype setters.
///
/// Immediately refuses to fill or submit if a CAPTCHA/anti-bot gate is
/// detected. Neither `password` nor `totp_code` is ever included in the
/// returned JSON payload.
///
/// Callers should call [`zeroize_string`] on the returned `String` immediately
/// after passing it to `evaluate_javascript`, or prefer
/// [`build_login_fill_js_from_credentials`] which returns a drop-zeroized
/// [`RedactedSecret`].
pub fn build_login_fill_js(
    username: &str,
    password: &str,
    totp_code: Option<&str>,
    submit: bool,
) -> String {
    let pw_secret =
        RedactedSecret::from_str_slice(truncate_str_chars(password, MAX_CREDENTIAL_CHARS));
    let totp_secret = totp_code
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(|code| RedactedSecret::from_str_slice(truncate_str_chars(code, MAX_TOTP_CHARS)));
    let script =
        build_login_fill_js_inner(username, &pw_secret, totp_secret.as_ref(), None, submit);
    script.into_unprotected_string()
}

/// Build an ephemeral login-fill JavaScript script wrapped in [`RedactedSecret`]
/// so the script buffer itself is zeroized on drop, atomically verifying
/// `window.location.origin === expected_origin` and non-downgrading form actions
/// before writing any credential byte.
pub fn build_login_fill_js_from_credentials(
    credentials: &LoginCredentials,
    expected_origin: &str,
    submit: bool,
) -> RedactedSecret {
    let pw_slice = truncate_str_chars(credentials.password.expose(), MAX_CREDENTIAL_CHARS);
    let pw_clamped = RedactedSecret::from_str_slice(pw_slice);
    let totp_clamped = credentials
        .totp_code
        .as_ref()
        .map(|s| s.expose().trim())
        .filter(|s| !s.is_empty())
        .map(|s| RedactedSecret::from_str_slice(truncate_str_chars(s, MAX_TOTP_CHARS)));
    build_login_fill_js_inner(
        &credentials.username,
        &pw_clamped,
        totp_clamped.as_ref(),
        Some(expected_origin),
        submit,
    )
}

fn build_login_fill_js_inner(
    username: &str,
    password: &RedactedSecret,
    totp_code: Option<&RedactedSecret>,
    expected_origin: Option<&str>,
    submit: bool,
) -> RedactedSecret {
    let user_lit = js_string_literal(truncate_str_chars(username, MAX_CREDENTIAL_CHARS));
    let pw_lit = js_secret_string_literal(password);
    let totp_lit = totp_code.map(js_secret_string_literal);
    let origin_lit = match expected_origin {
        Some(origin) => js_string_literal(origin.trim()),
        None => "null".to_owned(),
    };
    let submit_lit = if submit { "true" } else { "false" };

    // Assemble into a pre-sized buffer to minimize heap reallocations while
    // sensitive literals are present in memory.
    let prefix = r#"(() => {
  "use strict";
  try {
    const LOGIN_USER = "#;
    let mid1 = ";\n    const LOGIN_PASS = ";
    let mid2 = ";\n    const LOGIN_TOTP = ";
    let mid3 = ";\n    const EXPECTED_ORIGIN = ";
    let mid4 = ";\n    const SHOULD_SUBMIT = ";
    let mut body = format!(
        r#";
{SHARED_DOM_CORE_JS}
    if (EXPECTED_ORIGIN !== null) {{
      const currentOrigin = typeof location !== "undefined" ? String(location.origin || "") : "";
      if (!EXPECTED_ORIGIN || currentOrigin !== EXPECTED_ORIGIN) {{
        return JSON.stringify({{
          ok: false,
          error: "origin_mismatch",
          origin: currentOrigin,
          message: "Page origin does not match expected credential origin"
        }});
      }}
    }}

    if (detectCaptcha()) {{
      return JSON.stringify({{
        ok: false,
        blocked: "captcha_detected",
        message: "CAPTCHA detected — user must complete manually"
      }});
    }}

    const fillControl = (el, val) => {{
      if (typeof el.focus === "function") {{
        try {{ el.focus(); }} catch (_) {{}}
      }}
      setNativeValue(el, val);
      dispatchInputEvents(el, val, true);
    }};

    const fillOtpTargets = (otpTargets, rawCode) => {{
      const clean = String(rawCode || "").replace(/[\s-]+/g, "");
      if (!clean || otpTargets.mode === "none") return 0;
      if (otpTargets.mode === "split") {{
        let filled = 0;
        for (let i = 0; i < otpTargets.boxes.length && i < clean.length; i++) {{
          fillControl(otpTargets.boxes[i], clean[i]);
          if (typeof otpTargets.boxes[i].blur === "function") {{
            try {{ otpTargets.boxes[i].blur(); }} catch (_) {{}}
          }}
          filled += 1;
        }}
        return filled;
      }}
      if (otpTargets.single) {{
        fillControl(otpTargets.single, clean);
        return clean.length;
      }}
      return 0;
    }};

    const fields = findLoginFields();
    const hasUser = Boolean(fields.usernameInput);
    const hasPass = Boolean(fields.passwordInput);
    const hasOtp = fields.otpTargets.mode !== "none";

    // Case 1: Dedicated OTP/2FA challenge step (no password field visible).
    if (hasOtp && !hasPass) {{
      if (!LOGIN_TOTP) {{
        return JSON.stringify({{
          ok: false,
          blocked: "totp_required",
          step: "awaiting_totp",
          filled_username: false,
          filled_password: false,
          filled_totp: false,
          submitted: false,
          message: "OTP/2FA challenge detected — TOTP code required"
        }});
      }}
      const otpAnchor = fields.otpTargets.single || fields.otpTargets.boxes[fields.otpTargets.boxes.length - 1];
      const otpScope = (otpAnchor && otpAnchor.form) || document;
      const otpBtn = SHOULD_SUBMIT ? findSubmitButton(otpScope, "otp") : null;
      const otpForm = (otpBtn && otpBtn.form) || (otpAnchor && otpAnchor.form) || (otpScope && String(otpScope.tagName || "").toUpperCase() === "FORM" ? otpScope : null);
      if (SHOULD_SUBMIT && isDowngradedFormSubmit(otpForm, otpBtn)) {{
        return JSON.stringify({{
          ok: false,
          error: "origin_mismatch",
          origin: sanitizeCurrentUrl().origin,
          message: "Refusing to submit credentials over downgraded HTTP form action"
        }});
      }}
      const digitsFilled = fillOtpTargets(fields.otpTargets, LOGIN_TOTP);
      let submitted = false;
      let submitLabel = "";
      if (SHOULD_SUBMIT && digitsFilled > 0) {{
        if (otpBtn) {{
          submitLabel = elementLabel(otpBtn).slice(0, 80);
          dispatchRealisticClick(otpBtn);
          submitted = true;
        }} else {{
          submitted = submitFormOrEnter(otpAnchor);
        }}
      }}
      return JSON.stringify({{
        ok: digitsFilled > 0,
        origin: sanitizeCurrentUrl().origin,
        step: submitted ? "totp_submitted" : "totp_filled",
        filled_username: false,
        filled_password: false,
        filled_totp: digitsFilled > 0,
        submitted,
        submit_label: submitLabel
      }});
    }}

    // Case 2: No login form visible.
    if (!hasUser && !hasPass) {{
      return JSON.stringify({{
        ok: false,
        error: "no_login_form",
        step: "no_login_form",
        filled_username: false,
        filled_password: false,
        filled_totp: false,
        submitted: false,
        login_link_href: findLoginLinkHref()
      }});
    }}

    let scope = document;
    let submitMode = "login";
    let step = "credentials_filled";
    if (hasUser && hasPass) {{
      scope = fields.passwordInput.form || fields.usernameInput.form || document;
      step = SHOULD_SUBMIT ? "credentials_submitted" : "credentials_filled";
      submitMode = "login";
    }} else if (hasUser && !hasPass) {{
      scope = fields.usernameInput.form || document;
      step = SHOULD_SUBMIT ? "username_submitted_awaiting_password" : "username_filled";
      submitMode = "next";
    }} else {{
      scope = fields.passwordInput.form || document;
      step = SHOULD_SUBMIT ? "password_submitted" : "password_filled";
      submitMode = "login";
    }}

    const plannedBtn = SHOULD_SUBMIT ? findSubmitButton(scope, submitMode) : null;
    const plannedForm = (plannedBtn && plannedBtn.form) || (scope && String(scope.tagName || "").toUpperCase() === "FORM" ? scope : null);
    if (SHOULD_SUBMIT && isDowngradedFormSubmit(plannedForm, plannedBtn)) {{
      return JSON.stringify({{
        ok: false,
        error: "origin_mismatch",
        origin: sanitizeCurrentUrl().origin,
        message: "Refusing to submit credentials over downgraded HTTP form action"
      }});
    }}

    let filledUsername = false;
    let filledPassword = false;
    let filledTotp = false;
    let lastEl = null;

    if (hasUser && hasPass) {{
      if (LOGIN_USER) {{
        fillControl(fields.usernameInput, LOGIN_USER);
        filledUsername = true;
        lastEl = fields.usernameInput;
      }}
      if (LOGIN_PASS) {{
        fillControl(fields.passwordInput, LOGIN_PASS);
        filledPassword = true;
        lastEl = fields.passwordInput;
      }}
      if (LOGIN_TOTP && hasOtp) {{
        filledTotp = fillOtpTargets(fields.otpTargets, LOGIN_TOTP) > 0;
        if (filledTotp) {{
          lastEl = fields.otpTargets.single || fields.otpTargets.boxes[fields.otpTargets.boxes.length - 1];
        }}
      }}
    }} else if (hasUser && !hasPass) {{
      if (LOGIN_USER) {{
        fillControl(fields.usernameInput, LOGIN_USER);
        filledUsername = true;
        lastEl = fields.usernameInput;
      }}
    }} else {{
      if (LOGIN_PASS) {{
        fillControl(fields.passwordInput, LOGIN_PASS);
        filledPassword = true;
        lastEl = fields.passwordInput;
      }}
      if (LOGIN_TOTP && hasOtp) {{
        filledTotp = fillOtpTargets(fields.otpTargets, LOGIN_TOTP) > 0;
        if (filledTotp) {{
          lastEl = fields.otpTargets.single || fields.otpTargets.boxes[fields.otpTargets.boxes.length - 1];
        }}
      }}
    }}

    let submitted = false;
    let submitLabel = "";
    if (SHOULD_SUBMIT && (filledUsername || filledPassword || filledTotp)) {{
      if (plannedBtn) {{
        submitLabel = elementLabel(plannedBtn).slice(0, 80);
        dispatchRealisticClick(plannedBtn);
        submitted = true;
      }} else {{
        submitted = submitFormOrEnter(lastEl);
      }}
    }}

    return JSON.stringify({{
      ok: filledUsername || filledPassword || filledTotp,
      origin: sanitizeCurrentUrl().origin,
      step,
      filled_username: filledUsername,
      filled_password: filledPassword,
      filled_totp: filledTotp,
      submitted,
      submit_label: submitLabel
    }});
  }} catch (_) {{
    return JSON.stringify({{
      ok: false,
      error: "login_fill_failed",
      message: "failed to execute login fill"
    }});
  }}
}})()"#
    );

    let totp_bytes = totp_lit.as_ref().map_or(4, RedactedSecret::len);
    let total_cap = prefix.len()
        + user_lit.len()
        + mid1.len()
        + pw_lit.len()
        + mid2.len()
        + totp_bytes
        + mid3.len()
        + origin_lit.len()
        + mid4.len()
        + submit_lit.len()
        + body.len();
    let mut out = String::with_capacity(total_cap);
    out.push_str(prefix);
    out.push_str(&user_lit);
    out.push_str(mid1);
    out.push_str(pw_lit.expose());
    out.push_str(mid2);
    match totp_lit.as_ref() {
        Some(lit) => out.push_str(lit.expose()),
        None => out.push_str("null"),
    }
    out.push_str(mid3);
    out.push_str(&origin_lit);
    out.push_str(mid4);
    out.push_str(submit_lit);
    out.push_str(&body);
    zeroize_string(&mut body);
    RedactedSecret::from_string(out)
}

/// Build an ephemeral zero-secret JavaScript expression for filling an OTP/2FA
/// challenge page (supporting both single 6-digit inputs and 4..=8 split
/// single-character OTP boxes).
///
/// Refuses to run if a CAPTCHA/anti-bot gate is detected and never echoes
/// `totp_code` in the returned JSON payload.
pub fn build_totp_fill_js(totp_code: &str, submit: bool) -> String {
    let secret = RedactedSecret::from_str_slice(truncate_str_chars(totp_code, MAX_TOTP_CHARS));
    build_totp_fill_js_inner(&secret, None, submit).into_unprotected_string()
}

/// Drop-zeroized variant of [`build_totp_fill_js`] returning a [`RedactedSecret`],
/// atomically verifying `window.location.origin === expected_origin` and
/// non-downgrading form actions before writing any TOTP digit.
pub fn build_totp_fill_js_redacted(
    totp_code: &RedactedSecret,
    expected_origin: &str,
    submit: bool,
) -> RedactedSecret {
    build_totp_fill_js_inner(totp_code, Some(expected_origin), submit)
}

fn build_totp_fill_js_inner(
    totp_code: &RedactedSecret,
    expected_origin: Option<&str>,
    submit: bool,
) -> RedactedSecret {
    let clean_slice = truncate_str_chars(totp_code.expose().trim(), MAX_TOTP_CHARS);
    let clamped = RedactedSecret::from_str_slice(clean_slice);
    let totp_lit = js_secret_string_literal(&clamped);
    let origin_lit = match expected_origin {
        Some(origin) => js_string_literal(origin.trim()),
        None => "null".to_owned(),
    };
    let submit_lit = if submit { "true" } else { "false" };

    let prefix = r#"(() => {
  "use strict";
  try {
    const TOTP_CODE = "#;
    let mid1 = ";\n    const EXPECTED_ORIGIN = ";
    let mid2 = ";\n    const SHOULD_SUBMIT = ";
    let mut body = format!(
        r#";
{SHARED_DOM_CORE_JS}
    if (EXPECTED_ORIGIN !== null) {{
      const currentOrigin = typeof location !== "undefined" ? String(location.origin || "") : "";
      if (!EXPECTED_ORIGIN || currentOrigin !== EXPECTED_ORIGIN) {{
        return JSON.stringify({{
          ok: false,
          error: "origin_mismatch",
          origin: currentOrigin,
          message: "Page origin does not match expected credential origin"
        }});
      }}
    }}

    if (detectCaptcha()) {{
      return JSON.stringify({{
        ok: false,
        blocked: "captcha_detected",
        message: "CAPTCHA detected — user must complete manually"
      }});
    }}

    const clean = String(TOTP_CODE || "").replace(/[\s-]+/g, "");
    if (!clean) {{
      return JSON.stringify({{
        ok: false,
        error: "empty_totp_code",
        filled_totp: false,
        submitted: false
      }});
    }}

    const fillControl = (el, val) => {{
      if (typeof el.focus === "function") {{
        try {{ el.focus(); }} catch (_) {{}}
      }}
      setNativeValue(el, val);
      dispatchInputEvents(el, val, true);
    }};

    const targets = findOtpTargets(document);
    if (targets.mode === "none") {{
      return JSON.stringify({{
        ok: false,
        error: "otp_input_not_found",
        mode: "none",
        digits_filled: 0,
        filled_totp: false,
        submitted: false
      }});
    }}

    const firstAnchor = targets.mode === "split"
      ? targets.boxes[targets.boxes.length - 1]
      : targets.single;
    const scope = (firstAnchor && firstAnchor.form) || document;
    const plannedBtn = SHOULD_SUBMIT ? findSubmitButton(scope, "otp") : null;
    const plannedForm = (plannedBtn && plannedBtn.form) || (firstAnchor && firstAnchor.form) || (scope && String(scope.tagName || "").toUpperCase() === "FORM" ? scope : null);
    if (SHOULD_SUBMIT && isDowngradedFormSubmit(plannedForm, plannedBtn)) {{
      return JSON.stringify({{
        ok: false,
        error: "origin_mismatch",
        origin: sanitizeCurrentUrl().origin,
        message: "Refusing to submit TOTP over downgraded HTTP form action"
      }});
    }}

    let digitsFilled = 0;
    let anchor = null;
    if (targets.mode === "split") {{
      for (let i = 0; i < targets.boxes.length && i < clean.length; i++) {{
        fillControl(targets.boxes[i], clean[i]);
        if (typeof targets.boxes[i].blur === "function") {{
          try {{ targets.boxes[i].blur(); }} catch (_) {{}}
        }}
        anchor = targets.boxes[i];
        digitsFilled += 1;
      }}
    }} else if (targets.single) {{
      fillControl(targets.single, clean);
      anchor = targets.single;
      digitsFilled = clean.length;
    }}

    let submitted = false;
    let submitLabel = "";
    if (SHOULD_SUBMIT && digitsFilled > 0) {{
      if (plannedBtn) {{
        submitLabel = elementLabel(plannedBtn).slice(0, 80);
        dispatchRealisticClick(plannedBtn);
        submitted = true;
      }} else {{
        submitted = submitFormOrEnter(anchor);
      }}
    }}

    return JSON.stringify({{
      ok: digitsFilled > 0,
      origin: sanitizeCurrentUrl().origin,
      mode: targets.mode,
      digits_filled: digitsFilled,
      filled_totp: digitsFilled > 0,
      submitted,
      submit_label: submitLabel
    }});
  }} catch (_) {{
    return JSON.stringify({{
      ok: false,
      error: "totp_fill_failed",
      message: "failed to execute OTP fill"
    }});
  }}
}})()"#
    );

    let total_cap = prefix.len()
        + totp_lit.len()
        + mid1.len()
        + origin_lit.len()
        + mid2.len()
        + submit_lit.len()
        + body.len();
    let mut out = String::with_capacity(total_cap);
    out.push_str(prefix);
    out.push_str(totp_lit.expose());
    out.push_str(mid1);
    out.push_str(&origin_lit);
    out.push_str(mid2);
    out.push_str(submit_lit);
    out.push_str(&body);
    zeroize_string(&mut body);
    RedactedSecret::from_string(out)
}

// ============================================================================
// 3. Auto-Logout Engine
// ============================================================================

/// Build a JavaScript expression that finds and clicks/submits a visible EN or
/// PT-BR logout control. When none is directly visible, returns a suggested
/// `account_menu_ref` (if present) and `suggest_clear_session: true`.
pub fn build_logout_js() -> String {
    format!(
        r#"(() => {{
  "use strict";
  try {{
{SHARED_DOM_CORE_JS}
    const hit = findLogoutControl();
    if (hit) {{
      if (hit.kind === "form") {{
        try {{
          if (typeof hit.el.requestSubmit === "function") {{
            hit.el.requestSubmit();
          }} else if (typeof hit.el.submit === "function") {{
            hit.el.submit();
          }}
        }} catch (_) {{}}
        return JSON.stringify({{
          ok: true,
          method: "form_submit",
          label: hit.label,
          navigated_hint: true
        }});
      }}
      dispatchRealisticClick(hit.el);
      return JSON.stringify({{
        ok: true,
        method: "ui_click",
        label: hit.label,
        navigated_hint: true
      }});
    }}

    const accountMenuRef = findAccountMenuRef();
    return JSON.stringify({{
      ok: false,
      method: "not_found",
      account_menu_ref: accountMenuRef,
      suggest_clear_session: true
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "logout_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

/// Build a JavaScript expression that clears `localStorage`, `sessionStorage`,
/// and expires non-HttpOnly `document.cookie` entries on the current origin
/// without echoing any stored keys or values.
pub fn build_clear_origin_storage_js() -> String {
    format!(
        r#"(() => {{
  "use strict";
  try {{
{SHARED_DOM_CORE_JS}
    const loc = sanitizeCurrentUrl();
    let localStorageCleared = 0;
    let sessionStorageCleared = 0;
    let cookiesExpired = 0;

    try {{
      if (typeof localStorage !== "undefined" && localStorage) {{
        localStorageCleared = Number(localStorage.length || 0);
        if (typeof localStorage.clear === "function") localStorage.clear();
      }}
    }} catch (_) {{}}

    try {{
      if (typeof sessionStorage !== "undefined" && sessionStorage) {{
        sessionStorageCleared = Number(sessionStorage.length || 0);
        if (typeof sessionStorage.clear === "function") sessionStorage.clear();
      }}
    }} catch (_) {{}}

    try {{
      if (document && typeof document.cookie === "string" && document.cookie.trim()) {{
        const rawPairs = document.cookie.split(";");
        const hostname = (typeof location !== "undefined" && location.hostname) || "";
        const pathname = (typeof location !== "undefined" && location.pathname) || "/";
        const paths = new Set(["/"]);
        const segs = pathname.split("/").filter(Boolean);
        let acc = "";
        for (let i = 0; i < segs.length; i++) {{
          acc += "/" + segs[i];
          paths.add(acc);
        }}
        const domains = [""];
        if (hostname && hostname.includes(".") && !/^\d+\.\d+\.\d+\.\d+$/.test(hostname)) {{
          domains.push(hostname);
          domains.push("." + hostname);
        }}
        for (let i = 0; i < rawPairs.length; i++) {{
          const pair = rawPairs[i];
          const eq = pair.indexOf("=");
          const name = (eq === -1 ? pair : pair.slice(0, eq)).trim();
          if (!name) continue;
          paths.forEach((p) => {{
            for (let d = 0; d < domains.length; d++) {{
              const domainPart = domains[d] ? "; domain=" + domains[d] : "";
              document.cookie = name + "=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=" + p + domainPart;
            }}
          }});
          cookiesExpired += 1;
        }}
      }}
    }} catch (_) {{}}

    return JSON.stringify({{
      ok: true,
      local_storage_cleared: localStorageCleared,
      session_storage_cleared: sessionStorageCleared,
      cookies_expired: cookiesExpired,
      origin: loc.origin
    }});
  }} catch (err) {{
    return JSON.stringify({{
      ok: false,
      error: "clear_storage_failed",
      message: String((err && err.message) || err)
    }});
  }}
}})()"#
    )
}

// ============================================================================
// Internal escaping, validation, and truncation helpers
// ============================================================================

/// Serialize `value` as a safe JavaScript string literal, escaping `\u2028`,
/// `\u2029`, and `</` so it cannot terminate inline scripts or break older JS parsers.
fn js_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    write_escaped_js_string(value, &mut out);
    out
}

/// Single-pass secret-safe JavaScript string literal encoder writing directly
/// into a pre-sized [`RedactedSecret`] with zero reallocations.
fn js_secret_string_literal(secret: &RedactedSecret) -> RedactedSecret {
    let exposed = secret.expose();
    let exact_len = escaped_js_string_len(exposed);
    let mut out = String::with_capacity(exact_len);
    write_escaped_js_string(exposed, &mut out);
    debug_assert_eq!(out.len(), exact_len);
    RedactedSecret::from_string(out)
}

fn escaped_js_string_len(value: &str) -> usize {
    let mut len = 2usize; // opening and closing quotes
    let mut iter = value.chars().peekable();
    while let Some(ch) = iter.next() {
        len += match ch {
            '"' | '\\' | '\u{08}' | '\u{0C}' | '\n' | '\r' | '\t' => 2,
            '\u{2028}' | '\u{2029}' => 6,
            '<' if iter.peek() == Some(&'/') => 2,
            c if (c as u32) <= 0x1F => 6,
            c => c.len_utf8(),
        };
    }
    len
}

fn write_escaped_js_string(value: &str, out: &mut String) {
    out.push('"');
    let mut iter = value.chars().peekable();
    while let Some(ch) = iter.next() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            '<' if iter.peek() == Some(&'/') => out.push_str("<\\"),
            c if (c as u32) <= 0x1F => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            },
            c => out.push(c),
        }
    }
    out.push('"');
}

#[inline]
fn has_disallowed_scheme(lower: &str) -> bool {
    const DISALLOWED: &[&str] = &[
        "javascript:",
        "file:",
        "data:",
        "about:",
        "blob:",
        "chrome:",
        "timpim:",
        "view-source:",
        "ftp:",
        "ws:",
        "wss:",
    ];
    DISALLOWED.iter().any(|prefix| lower.starts_with(prefix))
}

fn is_valid_public_domain_host(host: &str) -> bool {
    let clean = host.trim_end_matches('.');
    if !clean.contains('.') || clean.starts_with('.') || is_internal_domain(clean) {
        return false;
    }
    let labels: Vec<&str> = clean.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let tld = labels[labels.len() - 1];
    if tld.len() < 2
        || !tld.bytes().all(|b| b.is_ascii_alphanumeric())
        || !tld.bytes().any(|b| b.is_ascii_alphabetic())
    {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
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

fn truncate_json_result(json_str: String) -> String {
    if json_str.len() <= MAX_AUTH_RESULT_BYTES {
        return json_str;
    }
    let original_bytes = json_str.len();
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&json_str) {
        map.insert("truncated".to_owned(), Value::Bool(true));
        map.insert("original_bytes".to_owned(), json!(original_bytes));
        if let Some(Value::Array(mut elements)) = map.remove("elements") {
            while elements.len() > 1 {
                let next_len = (elements.len() * 3 / 4).min(elements.len() - 1);
                elements.truncate(next_len);
                map.insert("elements".to_owned(), Value::Array(elements.clone()));
                if let Ok(candidate) = serde_json::to_string(&map)
                    && candidate.len() <= MAX_AUTH_RESULT_BYTES
                {
                    return candidate;
                }
            }
            map.insert("elements".to_owned(), Value::Array(Vec::new()));
        }
        if let Ok(candidate) = serde_json::to_string(&Value::Object(map))
            && candidate.len() <= MAX_AUTH_RESULT_BYTES
        {
            return candidate;
        }
    }
    let mut budget = MAX_AUTH_RESULT_BYTES.saturating_sub(128);
    loop {
        let end = floor_char_boundary(&json_str, budget);
        let candidate = json!({
            "ok": false,
            "truncated": true,
            "original_bytes": original_bytes,
            "preview": &json_str[..end]
        })
        .to_string();
        if candidate.len() <= MAX_AUTH_RESULT_BYTES {
            return candidate;
        }
        if end == 0 {
            return "{\"ok\":false,\"truncated\":true}".to_owned();
        }
        let excess = candidate.len() - MAX_AUTH_RESULT_BYTES;
        budget = end.saturating_sub(excess.max(64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_secret_and_credentials_never_leak_in_debug_and_zeroize_on_clear() {
        let mut secret = RedactedSecret::new("S3cr3t!P@ssw0rd");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert!(!format!("{secret:?}").contains("S3cr3t"));
        assert_eq!(secret.expose(), "S3cr3t!P@ssw0rd");
        secret.clear();
        assert!(secret.is_empty());
        assert_eq!(secret.expose(), "");

        let empty_secret = RedactedSecret::new("");
        assert_eq!(format!("{empty_secret:?}"), "[REDACTED]");

        let creds = LoginCredentials::new(
            "alice@example.com",
            "hunter2-top-secret",
            Some(RedactedSecret::new("492817")),
        );
        let dbg = format!("{creds:?}");
        assert!(!dbg.contains("alice@example.com"));
        assert!(!dbg.contains("hunter2-top-secret"));
        assert!(!dbg.contains("492817"));
        assert!(dbg.contains("[REDACTED]"));

        let mut plain = "ephemeral-secret".to_owned();
        zeroize_string(&mut plain);
        assert!(plain.is_empty());
    }

    #[test]
    fn js_builders_escape_dangerous_literals_and_avoid_window_pollution() {
        let tricky = "a\"b'c\\d\ne\u{2028}f\u{2029}</script>";
        let secret_pw = "pw\"\\</script>\u{2028}";
        let secret_totp = "123456";

        let scripts = [
            build_snapshot_js(999),
            build_snapshot_js(1),
            build_click_ref_js("e12"),
            build_type_ref_js("e3", tricky, true, true),
            build_select_ref_js("e5", tricky),
            build_press_key_js("Enter", Some("e3")),
            build_login_detect_js(),
            build_login_fill_js("alice", secret_pw, Some(secret_totp), true),
            build_totp_fill_js(secret_totp, true),
            build_logout_js(),
            build_clear_origin_storage_js(),
        ];

        for script in &scripts {
            assert!(script.starts_with("(() => {"));
            assert!(script.ends_with("})()"));
            assert!(!script.contains('\u{2028}'), "raw U+2028 leaked");
            assert!(!script.contains('\u{2029}'), "raw U+2029 leaked");
            assert!(!script.contains("</script>"), "raw </script> leaked");
            assert!(!script.contains("window.__"), "window global pollution");
        }

        assert!(scripts[0].contains("const MAX_ELEMENTS = 400;"));
        assert!(scripts[1].contains("const MAX_ELEMENTS = 10;"));
        assert!(scripts[3].contains("<\\/script>"));
        assert!(scripts[3].contains("password_field_blocked"));
        assert!(scripts[7].contains("captcha_detected"));
        assert!(scripts[7].contains("<\\/script>"));
        assert!(scripts[8].contains("captcha_detected"));

        // Verify raw error message is never echoed in login/totp catch blocks
        assert!(!scripts[7].contains("err.message"));
        assert!(!scripts[8].contains("err.message"));
        // Verify JSON output templates never interpolate LOGIN_PASS, LOGIN_TOTP, or TOTP_CODE
        assert!(!scripts[7].contains("value: LOGIN_PASS"));
        assert!(!scripts[7].contains("password: LOGIN_PASS"));
        assert!(!scripts[8].contains("code: TOTP_CODE"));
    }

    #[test]
    fn login_fill_from_credentials_returns_redacted_secret() {
        let creds = LoginCredentials::new(
            "bob@example.com",
            "TopSecretPass!99",
            Some(RedactedSecret::new("654321")),
        );
        let script = build_login_fill_js_from_credentials(&creds, "https://example.com", true);
        assert_eq!(format!("{script:?}"), "[REDACTED]");
        assert!(!format!("{script:?}").contains("TopSecretPass"));
        assert!(script.expose().contains("LOGIN_USER = \"bob@example.com\""));
        assert!(
            script
                .expose()
                .contains("LOGIN_PASS = \"TopSecretPass!99\"")
        );
        assert!(script.expose().contains("LOGIN_TOTP = \"654321\""));
        assert!(
            script
                .expose()
                .contains("EXPECTED_ORIGIN = \"https://example.com\"")
        );
        assert!(script.expose().contains("origin_mismatch"));
        assert!(script.expose().contains("isDowngradedFormSubmit"));

        let totp_secret = RedactedSecret::new("654321");
        let totp_script = build_totp_fill_js_redacted(&totp_secret, "https://example.com", true);
        assert!(
            totp_script
                .expose()
                .contains("EXPECTED_ORIGIN = \"https://example.com\"")
        );
        assert!(totp_script.expose().contains("origin_mismatch"));
        assert!(totp_script.expose().contains("isDowngradedFormSubmit"));
    }

    #[test]
    fn snapshot_redacts_contenteditable_and_unifies_ptbr_sensitive_regex() {
        let snap = build_snapshot_js(100);
        assert!(snap.contains("plaintext-only"));
        assert!(snap.contains("isContentEditableEl"));
        assert!(
            snap.contains("sensitive\n            ? (rawText.length > 0 ? \"[REDACTED]\" : \"\")")
        );
        assert!(snap.contains("senha"));
        assert!(snap.contains("cartao|cartão"));
        assert!(snap.contains("codigo.?seguranca"));
    }

    #[test]
    fn ref_id_and_key_validation_reject_malformed_inputs() {
        assert!(is_valid_ref_id("e1"));
        assert!(is_valid_ref_id("e42"));
        assert!(is_valid_ref_id("ref_1-a"));
        assert!(!is_valid_ref_id(""));
        assert!(!is_valid_ref_id("e1\"][onclick]"));
        assert!(!is_valid_ref_id(&"e".repeat(MAX_REF_ID_CHARS + 1)));

        let bad_click = build_click_ref_js("bad\"selector");
        assert!(bad_click.contains("invalid_ref"));

        let bad_type = build_type_ref_js("", "hello", false, false);
        assert!(bad_type.contains("invalid_ref"));

        let bad_select = build_select_ref_js("e1;drop", "opt");
        assert!(bad_select.contains("invalid_ref"));

        let bad_key = build_press_key_js("", None);
        assert!(bad_key.contains("invalid_key"));
    }

    #[test]
    fn known_login_url_for_site_maps_aliases_and_rejects_unsafe_inputs() {
        assert_eq!(
            known_login_url_for_site("facebook").as_deref(),
            Some("https://www.facebook.com/login")
        );
        assert_eq!(
            known_login_url_for_site("Instagram").as_deref(),
            Some("https://www.instagram.com/accounts/login/")
        );
        assert_eq!(
            known_login_url_for_site("github.com").as_deref(),
            Some("https://github.com/login")
        );
        assert_eq!(
            known_login_url_for_site("linkedin").as_deref(),
            Some("https://www.linkedin.com/login")
        );
        assert_eq!(
            known_login_url_for_site("twitter").as_deref(),
            Some("https://x.com/i/flow/login")
        );
        assert_eq!(
            known_login_url_for_site("gmail").as_deref(),
            Some("https://accounts.google.com/")
        );
        assert_eq!(
            known_login_url_for_site("mercado livre").as_deref(),
            Some("https://www.mercadolivre.com.br/")
        );
        assert_eq!(
            known_login_url_for_site("alugue").as_deref(),
            Some("https://alugue.io/login")
        );
        assert_eq!(
            known_login_url_for_site("timpim").as_deref(),
            Some("https://timpim.ai/login")
        );
        assert_eq!(
            known_login_url_for_site("acme.example.org").as_deref(),
            Some("https://acme.example.org/")
        );
        assert_eq!(
            known_login_url_for_site("http://portal.example.com/signin").as_deref(),
            Some("https://portal.example.com/signin")
        );

        for rejected in [
            "",
            "   ",
            "unknownword",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<script>",
            "about:passwords",
            "chrome://settings",
            "timpim://settings",
            "https://user:pass@github.com/login",
            "not a domain",
            "localhost",
            "-bad.example.com",
            "timpim-ai.internal",
            "timpim-ai.internal.",
            "timpim-ai.internal:443",
            "https://timpim-ai.internal/login",
            "internal",
            "169.254.169.254",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0:8080/",
        ] {
            assert_eq!(
                known_login_url_for_site(rejected),
                None,
                "must reject {rejected:?}"
            );
        }
    }

    #[test]
    fn parse_and_finalize_js_results_handle_json_and_errors_cleanly() {
        let parsed = parse_js_json_result::<&str>(Ok(servo::JSValue::String(
            r#"{"ok":true,"step":"credentials_submitted"}"#.to_owned(),
        )))
        .unwrap();
        assert_eq!(parsed.get("ok"), Some(&Value::Bool(true)));
        assert_eq!(
            parsed.get("step").and_then(Value::as_str),
            Some("credentials_submitted")
        );

        let err_json = finalize_auth_js_result(
            Err("sensitive internal panic containing secret"),
            Some("tab-1"),
            Some("https://example.com"),
        );
        assert!(!err_json.contains("sensitive internal panic"));
        let err_val: Value = serde_json::from_str(&err_json).unwrap();
        assert_eq!(err_val.get("ok"), Some(&Value::Bool(false)));
        assert_eq!(err_val.get("tab_id").and_then(Value::as_str), Some("tab-1"));
        assert_eq!(
            err_val.get("origin").and_then(Value::as_str),
            Some("https://example.com")
        );
    }

    #[test]
    fn truncate_json_result_preserves_valid_json_within_64_kib() {
        let elements: Vec<Value> = (0..400)
            .map(|i| {
                json!({
                    "ref": format!("e{}", i + 1),
                    "role": "link",
                    "label": "🦀".repeat(60),
                    "href": format!("https://example.com/item/{i}")
                })
            })
            .collect();
        let huge = json!({ "url": "https://example.com/", "elements": elements }).to_string();
        assert!(huge.len() > MAX_AUTH_RESULT_BYTES);
        let out = truncate_json_result(huge);
        assert!(out.len() <= MAX_AUTH_RESULT_BYTES);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed.get("truncated"), Some(&Value::Bool(true)));
    }
}
