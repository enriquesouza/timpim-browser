/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! macOS default-browser integration and incoming `kAEGetURL` (`GURL`) AppleEvent
//! handling for `timpim`.
//!
//! Design notes:
//! - `NSAppleEventManager` and `NSAppleEventDescriptor` are messaged through the
//!   `objc2` runtime directly (`AnyClass::get`, `msg_send!`, `sel!`) rather than
//!   the generated `objc2-foundation` wrappers, because those methods are gated
//!   behind `objc2-core-services` which is not part of the workspace.
//! - Default-browser queries and registration use CoreServices LaunchServices
//!   (`LSCopyDefaultHandlerForURLScheme` / `LSSetDefaultHandlerForURLScheme`)
//!   with `objc2-core-foundation`'s `CFString` / `CFRetained` so every returned
//!   `CFStringRef` is released deterministically.
//! - Incoming URLs are strictly validated to `http`, `https`, or `file` schemes
//!   (rejecting `javascript:`, `data:`, and malformed/NUL-containing inputs),
//!   buffered in a bounded thread-safe queue for cold launch, and forwarded to
//!   an optional wakeup callback for warm-running instances.

#![cfg(target_os = "macos")]

use core::ffi::c_char;
use core::ptr::NonNull;
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, ClassType, define_class, msg_send, sel};
use objc2_core_foundation::{CFRetained, CFString};
use url::Url;

/// Bundle identifier registered by `timpim.app` (`CFBundleIdentifier`).
pub const BUNDLE_ID: &str = "app.timpim.browser";

/// Callback invoked whenever a valid external URL arrives via macOS AppleEvents.
pub type UrlCallback = Arc<dyn Fn(Url) + Send + Sync>;

/// FourCC `'GURL'` (`kInternetEventClass`, `<HIServices/InternetConfig.h>`).
const K_INTERNET_EVENT_CLASS: u32 = 0x4755_524C;
/// FourCC `'GURL'` (`kAEGetURL`, `<HIServices/InternetConfig.h>`).
const K_AE_GET_URL: u32 = 0x4755_524C;
/// FourCC `'----'` (`keyDirectObject`, `<AE/AppleEvents.h>`).
const KEY_DIRECT_OBJECT: u32 = 0x2D2D_2D2D;

/// Upper bound on buffered incoming URLs so callers that consume only via the
/// wakeup callback cannot accumulate unbounded queue entries.
const MAX_PENDING_URLS: usize = 256;

/// System Settings URL for Desktop & Dock (where "Default web browser" lives on
/// macOS 13+).
const SYSTEM_DEFAULT_BROWSER_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.Desktop-Settings.extension";

#[link(name = "Foundation", kind = "framework")]
#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn LSCopyDefaultHandlerForURLScheme(in_url_scheme: &CFString) -> Option<NonNull<CFString>>;
    fn LSSetDefaultHandlerForURLScheme(
        in_url_scheme: &CFString,
        in_handler_bundle_id: &CFString,
    ) -> i32;
}

#[derive(Default)]
struct UrlQueueState {
    pending: VecDeque<Url>,
    callback: Option<UrlCallback>,
}

struct UrlQueue {
    state: Mutex<UrlQueueState>,
}

impl UrlQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(UrlQueueState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, UrlQueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn enqueue_raw(&self, raw: &str) -> Option<Url> {
        let url = parse_incoming_url(raw)?;
        self.enqueue(url.clone());
        Some(url)
    }

    fn enqueue(&self, url: Url) {
        let callback = {
            let mut state = self.lock();
            if let Some(callback) = state.callback.clone() {
                Some(callback)
            } else {
                if state.pending.len() >= MAX_PENDING_URLS {
                    state.pending.pop_front();
                }
                state.pending.push_back(url.clone());
                None
            }
        };
        // Invoke outside the mutex so a callback that drains the queue or swaps
        // the callback cannot deadlock.
        if let Some(callback) = callback {
            callback(url);
        }
    }

    fn set_callback(&self, callback: Option<UrlCallback>) {
        self.lock().callback = callback;
    }

    fn set_callback_and_drain(&self, callback: UrlCallback) -> Vec<Url> {
        let mut state = self.lock();
        state.callback = Some(callback);
        state.pending.drain(..).collect()
    }

    fn take_pending(&self) -> Vec<Url> {
        self.lock().pending.drain(..).collect()
    }

    fn pop_pending(&self) -> Option<Url> {
        self.lock().pending.pop_front()
    }
}

fn global_queue() -> &'static UrlQueue {
    static GLOBAL_QUEUE: OnceLock<UrlQueue> = OnceLock::new();
    GLOBAL_QUEUE.get_or_init(UrlQueue::new)
}

/// Process-lifetime retention slot for the registered `UrlEventHandler`.
static REGISTERED_HANDLER: Mutex<Option<Retained<UrlEventHandler>>> = Mutex::new(None);

define_class!(
    // SAFETY:
    // - `NSObject` does not have any subclassing requirements.
    // - `UrlEventHandler` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[name = "TimpimGetURLEventHandler"]
    struct UrlEventHandler;

    unsafe impl NSObjectProtocol for UrlEventHandler {}

    impl UrlEventHandler {
        // `- (void)handleGetURLEvent:(NSAppleEventDescriptor *)event
        //             withReplyEvent:(NSAppleEventDescriptor *)replyEvent;`
        #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
        fn handle_get_url_event(
            &self,
            event: Option<&AnyObject>,
            _reply_event: Option<&AnyObject>,
        ) {
            let Some(event) = event else {
                return;
            };
            // SAFETY: `event` is an `NSAppleEventDescriptor` delivered by
            // `NSAppleEventManager`; `paramDescriptorForKeyword:` takes an
            // `AEKeyword` (`u32`) and returns `NSAppleEventDescriptor * _Nullable`.
            let param: Option<Retained<AnyObject>> =
                unsafe { msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT] };
            let Some(param) = param else {
                return;
            };
            // SAFETY: `param` is an `NSAppleEventDescriptor`; `stringValue`
            // returns `NSString * _Nullable`.
            let url_nsstring: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*param, stringValue] };
            let Some(url_nsstring) = url_nsstring else {
                return;
            };
            // SAFETY: `url_nsstring` is a valid `NSString` returned by `stringValue`.
            let Some(raw) = (unsafe { nsstring_to_rust_string(&url_nsstring) }) else {
                return;
            };
            if enqueue_raw_url(&raw).is_none() {
                log::warn!(
                    "Ignoring incoming macOS GetURL AppleEvent with unsupported or invalid URL"
                );
            }
        }
    }
);

/// Convert an Objective-C `NSString` (typed as `AnyObject` to avoid requiring extra
/// `objc2-foundation` feature flags) into an owned Rust `String`.
///
/// # Safety
///
/// `ns_string` must be a valid instance of `NSString`.
unsafe fn nsstring_to_rust_string(ns_string: &AnyObject) -> Option<String> {
    // `NSUTF8StringEncoding` (`NSStringEncoding` is `NSUInteger`, i.e. `usize`).
    const NS_UTF8_STRING_ENCODING: usize = 4;

    autoreleasepool(|_| {
        // SAFETY: Caller guarantees `ns_string` is an `NSString`.
        // `lengthOfBytesUsingEncoding:` returns the exact UTF-8 byte count
        // (excluding the trailing NUL) and `UTF8String` returns a NUL-terminated
        // UTF-8 buffer alive for the duration of the enclosing autorelease pool.
        let len: usize =
            unsafe { msg_send![ns_string, lengthOfBytesUsingEncoding: NS_UTF8_STRING_ENCODING] };
        let ptr: *const c_char = unsafe { msg_send![ns_string, UTF8String] };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is non-null and points to at least `len` initialized
        // UTF-8 bytes valid until this autorelease pool exits.
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        std::str::from_utf8(bytes).ok().map(str::to_owned)
    })
}

/// Validate and parse a raw external URL string received from macOS.
///
/// Accepts only `http`, `https`, and `file` URLs (case-insensitive scheme),
/// rejecting `javascript:`, `data:`, `about:`, `blob:`, `ftp:`, empty strings,
/// and strings containing interior NUL bytes.
pub fn parse_incoming_url(raw: &str) -> Option<Url> {
    if raw.is_empty() || raw.as_bytes().contains(&0) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    match url.scheme() {
        "http" | "https" if url.has_host() => Some(url),
        "file" => Some(url),
        _ => None,
    }
}

/// Register `timpim`'s `kAEGetURL` (`'GURL'`) AppleEvent handler with
/// `NSAppleEventManager.sharedAppleEventManager()`.
///
/// Safe to call multiple times (subsequent calls are no-ops and return `true`).
/// Call early during application startup, before the event loop processes launch
/// events, so cold-launch URLs are captured into the pending queue.
pub fn install_url_event_handler() -> bool {
    let mut slot = REGISTERED_HANDLER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_some() {
        return true;
    }

    let Some(manager_class) = AnyClass::get(c"NSAppleEventManager") else {
        log::warn!("NSAppleEventManager class not found; cannot register macOS URL handler");
        return false;
    };

    // SAFETY: `+[NSAppleEventManager sharedAppleEventManager]` returns the
    // process singleton `NSAppleEventManager`.
    let manager: Option<Retained<AnyObject>> =
        unsafe { msg_send![manager_class, sharedAppleEventManager] };
    let Some(manager) = manager else {
        log::warn!("NSAppleEventManager.sharedAppleEventManager returned nil");
        return false;
    };

    // SAFETY: `UrlEventHandler` subclasses `NSObject` with `AnyThread` and no
    // ivars, so `+[UrlEventHandler new]` returns a valid initialized object.
    let handler: Retained<UrlEventHandler> = unsafe { msg_send![UrlEventHandler::class(), new] };

    // SAFETY:
    // - `manager` is a valid `NSAppleEventManager`.
    // - `handler` is retained in `REGISTERED_HANDLER` for as long as it remains
    //   registered.
    // - `handleGetURLEvent:withReplyEvent:` is defined on `UrlEventHandler` with
    //   matching parameter and return types.
    // - `K_INTERNET_EVENT_CLASS` and `K_AE_GET_URL` are `AEEventClass`/`AEEventID` (`u32`).
    unsafe {
        let _: () = msg_send![
            &*manager,
            setEventHandler: &*handler,
            andSelector: sel!(handleGetURLEvent:withReplyEvent:),
            forEventClass: K_INTERNET_EVENT_CLASS,
            andEventID: K_AE_GET_URL,
        ];
    }

    *slot = Some(handler);
    true
}

/// Remove the `kAEGetURL` AppleEvent handler from `NSAppleEventManager` and
/// release the retained Objective-C receiver.
pub fn uninstall_url_event_handler() {
    let mut slot = REGISTERED_HANDLER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        return;
    }

    if let Some(manager_class) = AnyClass::get(c"NSAppleEventManager") {
        // SAFETY: `+[NSAppleEventManager sharedAppleEventManager]` returns the
        // process singleton.
        let manager: Option<Retained<AnyObject>> =
            unsafe { msg_send![manager_class, sharedAppleEventManager] };
        if let Some(manager) = manager {
            // SAFETY: `removeEventHandlerForEventClass:andEventID:` takes
            // `(AEEventClass, AEEventID)` (`u32`, `u32`).
            unsafe {
                let _: () = msg_send![
                    &*manager,
                    removeEventHandlerForEventClass: K_INTERNET_EVENT_CLASS,
                    andEventID: K_AE_GET_URL,
                ];
            }
        }
    }

    *slot = None;
}

/// Validate `raw` and either dispatch it to the registered wakeup callback or
/// push it into the thread-safe pending URL queue when no callback is installed.
/// Returns `None` if rejected.
pub fn enqueue_raw_url(raw: &str) -> Option<Url> {
    global_queue().enqueue_raw(raw)
}

/// Register or clear the wakeup callback invoked whenever a valid external URL
/// arrives.
///
/// When a callback is registered, incoming URLs are delivered directly to the
/// callback (with the queue mutex released beforehand) without also being
/// buffered in the pending queue, preserving exactly-once handoff with
/// [`set_url_callback_and_drain`]. When no callback is registered, URLs are
/// buffered in the bounded pending queue until drained via [`take_pending_urls`]
/// or [`pop_pending_url`].
pub fn set_url_callback(callback: Option<UrlCallback>) {
    global_queue().set_callback(callback);
}

/// Atomically install a warm-running wakeup callback and return all URLs that
/// were buffered during cold launch, leaving zero race window between startup
/// drain and live callback dispatch.
pub fn set_url_callback_and_drain(callback: UrlCallback) -> Vec<Url> {
    global_queue().set_callback_and_drain(callback)
}

/// Drain and return all queued incoming URLs in FIFO order.
pub fn take_pending_urls() -> Vec<Url> {
    global_queue().take_pending()
}

/// Pop and return the oldest queued incoming URL, if any.
pub fn pop_pending_url() -> Option<Url> {
    global_queue().pop_pending()
}

/// Return the bundle identifier currently registered as the default macOS
/// handler for `scheme` (e.g. `"https"`), or `None` if none is configured.
pub fn default_handler_for_url_scheme(scheme: &str) -> Option<String> {
    let cf_scheme = CFString::from_str(scheme);
    // SAFETY: `cf_scheme` is a valid immutable `CFStringRef`.
    // `LSCopyDefaultHandlerForURLScheme` follows the CoreFoundation Copy rule
    // and returns either NULL or a +1 retained `CFStringRef`.
    let raw = unsafe { LSCopyDefaultHandlerForURLScheme(&cf_scheme) }?;
    // SAFETY: `raw` is non-null and owned (+1 retain count); `CFRetained`
    // balances it with `CFRelease` on drop.
    let handler = unsafe { CFRetained::from_raw(raw) };
    Some(handler.to_string())
}

/// Returns `true` if `timpim` (`app.timpim.browser`) is currently macOS's
/// default handler for `https` URLs (case-insensitive bundle ID match).
pub fn is_default_http_browser() -> bool {
    default_handler_for_url_scheme("https")
        .is_some_and(|bundle_id| bundle_id.eq_ignore_ascii_case(BUNDLE_ID))
}

/// Ask macOS LaunchServices to set `timpim` (`app.timpim.browser`) as the
/// default handler for both `http` and `https` URLs.
///
/// On modern macOS this triggers the native system confirmation sheet asking
/// the user to confirm switching their default web browser.
pub fn request_set_as_default_browser() -> Result<(), String> {
    let bundle_id = CFString::from_static_str(BUNDLE_ID);
    for scheme in ["http", "https"] {
        let cf_scheme = CFString::from_static_str(scheme);
        // SAFETY: Both arguments are valid immutable `CFStringRef`s for the
        // duration of the call.
        let status = unsafe { LSSetDefaultHandlerForURLScheme(&cf_scheme, &bundle_id) };
        if status != 0 {
            return Err(format!(
                "LSSetDefaultHandlerForURLScheme({scheme:?}) failed with OSStatus {status}"
            ));
        }
    }
    Ok(())
}

/// Reveal `path` in macOS Finder without launching or executing it.
pub fn reveal_in_finder(path: &Path) -> std::io::Result<()> {
    if path.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot reveal an empty path in Finder",
        ));
    }
    // Resolve relative paths against the current working directory so the
    // argument passed to `/usr/bin/open -R` always begins with `/` and can
    // never be misinterpreted as an option flag (`-...`) or a URL scheme.
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let status = Command::new("/usr/bin/open")
        .arg("-R")
        .arg(&absolute)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "/usr/bin/open -R failed for {} (status: {status})",
            absolute.display()
        )))
    }
}

/// Open macOS System Settings directly to Desktop & Dock (where the system
/// "Default web browser" setting lives on macOS 13+).
pub fn open_system_default_browser_settings() -> std::io::Result<()> {
    let status = Command::new("/usr/bin/open")
        .arg(SYSTEM_DEFAULT_BROWSER_SETTINGS_URL)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "/usr/bin/open failed to open System Settings (status: {status})"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use url::Url;

    use super::{MAX_PENDING_URLS, UrlQueue, parse_incoming_url, reveal_in_finder};

    #[test]
    fn accepts_http_https_and_file_urls() {
        let https = parse_incoming_url("https://example.com/path?a=1#frag")
            .expect("https URL must be accepted");
        assert_eq!(https.as_str(), "https://example.com/path?a=1#frag");

        let http = parse_incoming_url("  HTTP://LocalHost:8080/hello  ")
            .expect("mixed-case http URL must be accepted");
        assert_eq!(http.scheme(), "http");
        assert_eq!(http.host_str(), Some("localhost"));
        assert_eq!(http.port(), Some(8080));

        let file = parse_incoming_url("file:///Users/test/document.html")
            .expect("file URL must be accepted");
        assert_eq!(file.scheme(), "file");
        assert_eq!(file.path(), "/Users/test/document.html");
    }

    #[test]
    fn rejects_javascript_data_and_disallowed_schemes() {
        let disallowed = [
            "",
            "   ",
            "not a url",
            "https://",
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "  javascript:alert('xss')",
            "java\tscript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "DATA:text/plain;base64,SGVsbG8=",
            "vbscript:msgbox(1)",
            "about:blank",
            "blob:https://example.com/1234",
            "ftp://example.com/file.zip",
            "mailto:user@example.com",
            "https://example.com/\0evil",
        ];
        for raw in disallowed {
            assert!(
                parse_incoming_url(raw).is_none(),
                "expected {raw:?} to be rejected"
            );
        }
    }

    #[test]
    fn cold_start_buffering_preserves_fifo_order() {
        let queue = UrlQueue::new();
        assert!(queue.enqueue_raw("https://first.example/").is_some());
        assert!(queue.enqueue_raw("http://second.example/page").is_some());
        assert!(queue.enqueue_raw("javascript:alert(1)").is_none());
        assert!(queue.enqueue_raw("file:///tmp/third.html").is_some());

        let first = queue.pop_pending().expect("first URL should pop");
        assert_eq!(first.as_str(), "https://first.example/");

        let remaining: Vec<String> = queue
            .take_pending()
            .into_iter()
            .map(|url| url.into())
            .collect();
        assert_eq!(
            remaining,
            vec!["http://second.example/page", "file:///tmp/third.html"]
        );
        assert!(queue.take_pending().is_empty());
    }

    #[test]
    fn warm_callback_dispatch_invokes_immediately_and_rejects_javascript() {
        let queue = Arc::new(UrlQueue::new());
        let received: Arc<Mutex<Vec<Url>>> = Arc::new(Mutex::new(Vec::new()));

        let received_for_cb = Arc::clone(&received);
        let queue_for_cb = Arc::clone(&queue);
        queue.set_callback(Some(Arc::new(move |url| {
            // Draining inside the callback must not deadlock and must not see
            // the live-dispatched URL duplicated in `pending`.
            assert!(queue_for_cb.take_pending().is_empty());
            received_for_cb.lock().unwrap().push(url);
        })));

        assert!(queue.enqueue_raw("javascript:alert(1)").is_none());
        assert!(queue.enqueue_raw("data:text/html,hi").is_none());
        assert!(received.lock().unwrap().is_empty());

        let accepted = queue
            .enqueue_raw("https://timpim.app/welcome")
            .expect("valid https URL should be accepted");
        assert_eq!(accepted.as_str(), "https://timpim.app/welcome");

        let seen = received.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].as_str(), "https://timpim.app/welcome");
        assert!(queue.take_pending().is_empty());
    }

    #[test]
    fn set_callback_and_drain_bridges_cold_and_warm_urls() {
        let queue = UrlQueue::new();
        assert!(queue.enqueue_raw("https://cold.example/1").is_some());
        assert!(queue.enqueue_raw("https://cold.example/2").is_some());

        let warm_received: Arc<Mutex<Vec<Url>>> = Arc::new(Mutex::new(Vec::new()));
        let warm_for_cb = Arc::clone(&warm_received);
        let cold = queue.set_callback_and_drain(Arc::new(move |url| {
            warm_for_cb.lock().unwrap().push(url);
        }));

        assert_eq!(
            cold.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec!["https://cold.example/1", "https://cold.example/2"]
        );
        assert!(warm_received.lock().unwrap().is_empty());

        assert!(queue.enqueue_raw("https://warm.example/3").is_some());
        let warm = warm_received.lock().unwrap();
        assert_eq!(warm.len(), 1);
        assert_eq!(warm[0].as_str(), "https://warm.example/3");
        // Warm URLs delivered to the callback must not linger in `pending`.
        assert!(queue.take_pending().is_empty());
    }

    #[test]
    fn queue_caps_capacity_and_keeps_newest_urls() {
        let queue = UrlQueue::new();
        let total = MAX_PENDING_URLS + 5;
        for index in 0..total {
            assert!(
                queue
                    .enqueue_raw(&format!("https://example.com/{index}"))
                    .is_some()
            );
        }
        let drained = queue.take_pending();
        assert_eq!(drained.len(), MAX_PENDING_URLS);
        assert_eq!(drained[0].as_str(), "https://example.com/5");
        assert_eq!(
            drained[MAX_PENDING_URLS - 1].as_str(),
            format!("https://example.com/{}", total - 1)
        );
    }

    #[test]
    fn reveal_in_finder_rejects_empty_path() {
        let err = reveal_in_finder(Path::new("")).expect_err("empty path must error");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
