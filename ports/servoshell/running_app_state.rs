/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Shared state and methods for desktop and EGL implementations.

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::fs;
use std::io::{BufWriter, Write as _};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use euclid::Rect;
#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
use gilrs::Event;
use image::{DynamicImage, ImageFormat, RgbaImage};
#[cfg(all(
    any(coverage, llvm_pgo),
    any(target_os = "android", target_env = "ohos")
))]
use libc::c_char;
use log::{error, info, warn};
use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
use servo::GamepadIndex;
use servo::user_contents::UserStyleSheet;
use servo::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, CSSPixel,
    ConsoleLogLevel, CreateNewWebViewRequest, CredentialMediationRequirement, Cursor, CursorId,
    DeviceIntPoint, DeviceIntSize, DownloadRequest, EmbedderControl, EmbedderControlId,
    EventLoopWaker, GenericSender, InputEvent, InputEventId, InputEventResult, JSValue, LoadStatus,
    LoginFormSubmission, PasswordCredentialRequest, PermissionRequest, PrefValue, Preferences,
    ScreenshotCaptureError, Servo, ServoDelegate, ServoError, StorageType, UserContentManager,
    WebDriverCommandMsg, WebDriverJSResult, WebDriverLoadStatusMessage, WebDriverScriptCommand,
    WebDriverSenders, WebView, WebViewDelegate, WebViewId, pref,
};
use servo_passwords::PasswordVault;
use url::Url;

use crate::browser::bookmarks::{BookmarkEntry, BookmarkStore};
use crate::browser::downloads::{
    DownloadId, DownloadItem, DownloadManager, default_downloads_dir, open_downloaded_file,
    reserve_unique_destination, reveal_in_file_manager,
};
use crate::browser::extensions::{AppliedExtensionContent, ExtensionManager, InstalledExtension};
use crate::browser::history::{HistoryEntry, HistoryStore, OmniboxSuggestion};
use crate::browser::mcp_auth::{self, RedactedSecret};
use crate::browser::mcp_bridge::{
    self, FillStepDecision, InitialDetectDecision, LOGIN_JOB_DEADLINE, LOGOUT_SETTLE_DELAY,
    LoginPhase, LogoutPhase, MAX_LOGIN_NAV_WAIT, MAX_MCP_INVOCATIONS_PER_TICK,
    MIN_LOAD_SETTLE_DELAY, MULTI_STEP_SETTLE_DELAY, McpBridge, McpJsEvent, PendingLoginJob,
    PendingLogoutJob, PendingWaitJob, SecondStepDetectDecision, TotpDetectDecision,
};
use crate::browser::mcp_server::{
    McpBrowserTool, McpReplyGuard, McpToolInvocation, McpToolOutcome,
};
use crate::browser::session::{ClosedTab, SavedTab, SavedWindow, SessionStore, is_persistable_url};
use crate::browser::settings::BrowserSettings;
use crate::browser::timpim_ai_bridge::{
    AiUiEvent, PendingRemoteApprovalView, PendingRemoteToolCall, PendingToolReply,
    REMOTE_APPROVAL_TIMEOUT, TimpimAiBridge, encode_bounded_screenshot_jpeg,
    format_ai_chat_wire_question, format_tab_id, is_timpim_ai_disabled, load_runtime_env_token,
    split_tool_error, timpim_tool_schemas,
};
use crate::browser::timpim_tools::{
    self, ParsedBrowserTool, SanitizedTabInfo, build_click_js, build_find_in_page_js,
    build_read_page_js, build_sanitized_tab_info, build_scroll_js, build_type_js,
    describe_tool_for_confirmation, execute_search_bookmarks, execute_search_history,
    finalize_dom_tool_result, format_tool_error, is_tool_allowed_url, parse_tool_call,
    requires_remote_confirmation, sanitize_origin as sanitize_tool_origin, serialize_active_tab,
    serialize_list_tabs, truncate_tool_result, validate_tab_access,
};
use crate::browser::timpim_ws::{
    self, ActiveTabContext, ChatHistoryMessage, ConnectionState, TimpimAiConfig,
    TimpimAiEnvironment, TimpimWsClient, TimpimWsEvent,
};
use crate::browser::updater::{self, UpdateStatus};
#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
pub(crate) use crate::desktop::gamepad::ServoshellGamepadDelegate;
use crate::prefs::{EXPERIMENTAL_PREFS, ServoShellPreferences};
use crate::webdriver::WebDriverEmbedderControls;
use crate::window::{
    PlatformWindow, ServoShellWindow, ServoShellWindowId, TopLevelWebViewCreationRequest,
};

#[cfg(all(
    any(coverage, llvm_pgo),
    any(target_os = "android", target_env = "ohos")
))]
unsafe extern "C" {
    fn __llvm_profile_set_filename(file: *const c_char);
    fn __llvm_profile_write_file();
}

/// How long a [`WebView`] stays alive after it was hidden, before the embedder asks the
/// constellation to discard it. Chrome uses a similar delay for discarding inactive tabs:
/// keeping the document alive for a while makes quickly switching back to the tab cheap,
/// while discarding it after the delay frees the memory of tabs the user left behind.
const WEBVIEW_DISCARD_DELAY: Duration = Duration::from_secs(60);

/// Fork (alugue-main): how long after asking for a discard the allocator is asked to give
/// the freed pages back. Closing the pipelines of a large page takes a moment.
const PURGE_AFTER_DISCARD_DELAY: Duration = Duration::from_secs(3);

/// Maximum decoded byte size accepted for inline `data:` URL downloads (64 MiB).
const MAX_DATA_URL_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Threshold above which `data:` URL download decoding and file writing runs on a worker thread.
const INLINE_DATA_URL_WRITE_THRESHOLD: usize = 256 * 1024;

/// JavaScript snippet that cleanly unwraps all Find-in-Page `<mark>` highlights without
/// touching unrelated sibling text nodes (avoiding `parent.normalize()` DOM reconciliation
/// damage in React/Vue apps) and removes the highlight stylesheet.
pub(crate) const CLEAR_FIND_IN_PAGE_JS: &str = "(function() {\
    try {\
        var marks = document.querySelectorAll('mark.__timpim-find-hit');\
        for (var i = 0; i < marks.length; i++) {\
            var m = marks[i];\
            var p = m.parentNode;\
            if (!p) continue;\
            var text = m.textContent || '';\
            var sp = m.classList.contains('__timpim-find-sp');\
            var sn = m.classList.contains('__timpim-find-sn');\
            var prev = m.previousSibling;\
            var next = m.nextSibling;\
            if (sp && prev && prev.nodeType === 3) {\
                prev.nodeValue = (prev.nodeValue || '') + text;\
                p.removeChild(m);\
                if (sn && next && next.nodeType === 3) {\
                    prev.nodeValue = (prev.nodeValue || '') + (next.nodeValue || '');\
                    p.removeChild(next);\
                }\
            } else if (sn && next && next.nodeType === 3) {\
                next.nodeValue = text + (next.nodeValue || '');\
                p.removeChild(m);\
            } else {\
                p.replaceChild(document.createTextNode(text), m);\
            }\
        }\
        var style = document.getElementById('__timpim-find-style');\
        if (style && style.parentNode) style.parentNode.removeChild(style);\
    } catch (_) {}\
})()";

#[derive(Default)]
pub struct WebViewCollection {
    /// List of top-level browsing contexts.
    /// Modified by EmbedderMsg::WebViewOpened and EmbedderMsg::WebViewClosed,
    /// and we exit if it ever becomes empty.
    webviews: FxHashMap<WebViewId, WebView>,

    /// The order in which the webviews were created.
    pub(crate) creation_order: Vec<WebViewId>,

    /// The [`WebView`] that is currently active. This is the [`WebView`] that is shown and has
    /// input focus.
    active_webview_id: Option<WebViewId>,

    /// Whether or not the active WebView in this collection has system focus.
    has_system_focus: bool,

    /// When each hidden [`WebView`] was hidden. A [`WebView`] that has been hidden for at
    /// least [`WEBVIEW_DISCARD_DELAY`] is a candidate for being discarded, which frees its
    /// memory while keeping its session history intact.
    hidden_since: FxHashMap<WebViewId, Instant>,
}

impl WebViewCollection {
    pub fn add(&mut self, webview: WebView) {
        let id = webview.id();
        self.creation_order.push(id);
        self.webviews.insert(id, webview);
    }

    /// Removes a webview from the collection by [`WebViewId`]. If the removed [`WebView`] was the active
    /// [`WebView`] then the next newest [`WebView`] will be activated.
    pub fn remove(&mut self, id: WebViewId) -> Option<WebView> {
        self.creation_order.retain(|&webview_id| webview_id != id);
        self.hidden_since.remove(&id);
        let removed_webview = self.webviews.remove(&id);

        if self.webviews.is_empty() {
            self.webviews.shrink_to_fit();
            self.creation_order.shrink_to_fit();
            self.hidden_since.shrink_to_fit();
        } else {
            if self.webviews.capacity() > 32 && self.webviews.len() * 4 < self.webviews.capacity() {
                self.webviews.shrink_to_fit();
            }
            if self.creation_order.capacity() > 32 &&
                self.creation_order.len() * 4 < self.creation_order.capacity()
            {
                self.creation_order.shrink_to_fit();
            }
            if self.hidden_since.capacity() > 32 &&
                self.hidden_since.len() * 4 < self.hidden_since.capacity()
            {
                self.hidden_since.shrink_to_fit();
            }
        }

        if self.active_webview_id == Some(id) {
            self.active_webview_id = None;
            if let Some(&newest) = self.creation_order.last() {
                self.activate_webview(newest);
            }
        }

        removed_webview
    }

    pub fn get(&self, id: WebViewId) -> Option<&WebView> {
        self.webviews.get(&id)
    }

    pub fn active(&self) -> Option<&WebView> {
        self.active_webview_id.and_then(|id| self.webviews.get(&id))
    }

    pub fn active_id(&self) -> Option<WebViewId> {
        self.active_webview_id
    }

    /// Gets a reference to the most recently created webview, if any.
    pub fn newest(&self) -> Option<&WebView> {
        self.creation_order
            .last()
            .and_then(|id| self.webviews.get(id))
    }

    pub fn all_in_creation_order(&self) -> impl Iterator<Item = (WebViewId, &WebView)> {
        self.creation_order
            .iter()
            .filter_map(move |id| self.webviews.get(id).map(|webview| (*id, webview)))
    }

    /// Returns an iterator over all webview references (in arbitrary order).
    pub fn values(&self) -> impl Iterator<Item = &WebView> {
        self.webviews.values()
    }

    /// Returns the number of webviews in the collection.
    #[inline]
    pub fn len(&self) -> usize {
        self.webviews.len()
    }

    /// Returns true if the collection contains no webviews.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.webviews.is_empty()
    }

    /// Removes all webviews and releases backing collection capacity.
    pub fn clear(&mut self) {
        self.webviews.clear();
        self.webviews.shrink_to_fit();
        self.creation_order.clear();
        self.creation_order.shrink_to_fit();
        self.hidden_since.clear();
        self.hidden_since.shrink_to_fit();
        self.active_webview_id = None;
    }

    pub(crate) fn activate_webview(&mut self, id_to_activate: WebViewId) {
        assert!(self.creation_order.contains(&id_to_activate));

        self.active_webview_id = Some(id_to_activate);
        self.hidden_since.remove(&id_to_activate);
        let Self {
            webviews,
            creation_order,
            has_system_focus,
            hidden_since,
            ..
        } = self;
        let has_focus = *has_system_focus;
        for &webview_id in creation_order.iter() {
            let Some(webview) = webviews.get(&webview_id) else {
                continue;
            };
            if id_to_activate == webview_id {
                if has_focus {
                    webview.set_focused(true);
                }
                webview.show();
            } else {
                if has_focus {
                    webview.set_focused(false);
                }
                webview.hide();
                // Track when this WebView was hidden, so that it can be discarded once it
                // has been hidden for [`WEBVIEW_DISCARD_DELAY`]. Already hidden WebViews
                // keep their original timestamp.
                hidden_since.entry(webview_id).or_insert_with(Instant::now);
            }
        }
    }

    /// Removes the [`WebView`]s that have been hidden for at least [`WEBVIEW_DISCARD_DELAY`]
    /// from the hidden tracking and returns them, so that the caller can ask the
    /// constellation to discard them.
    pub(crate) fn take_webviews_to_discard(&mut self) -> Vec<WebView> {
        let mut webview_ids_to_discard = Vec::new();
        self.hidden_since.retain(|webview_id, hidden_since| {
            if hidden_since.elapsed() >= WEBVIEW_DISCARD_DELAY {
                webview_ids_to_discard.push(*webview_id);
                return false;
            }
            true
        });
        webview_ids_to_discard
            .into_iter()
            .filter_map(|webview_id| self.webviews.get(&webview_id).cloned())
            .collect()
    }

    /// Immediately removes all currently tracked hidden [`WebView`]s (regardless of how long
    /// they have been hidden) so they can be discarded on an OS memory-pressure warning.
    pub(crate) fn take_all_hidden_webviews(&mut self) -> Vec<WebView> {
        let active_id = self.active_webview_id;
        let mut hidden = Vec::with_capacity(self.hidden_since.len());
        for (webview_id, _) in self.hidden_since.drain() {
            if Some(webview_id) != active_id &&
                let Some(webview) = self.webviews.get(&webview_id)
            {
                hidden.push(webview.clone());
            }
        }
        self.hidden_since.shrink_to_fit();
        hidden
    }

    /// The earliest instant at which one of the hidden [`WebView`]s will be discarded, if
    /// any. The embedder can wake up at this instant to run the discard check.
    pub(crate) fn next_discard_deadline(&self) -> Option<Instant> {
        self.hidden_since
            .values()
            .map(|hidden_since| *hidden_since + WEBVIEW_DISCARD_DELAY)
            .min()
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.has_system_focus = focused;
        if let Some(active) = self.active() {
            active.set_focused(focused);
        }
    }
}

/// A command received via the user interacting with the user interface.
#[allow(clippy::large_enum_variant)]
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) enum UserInterfaceCommand {
    Go(String),
    Back,
    Forward,
    Reload,
    ReloadAll,
    Stop,
    NewWebView,
    CloseWebView(WebViewId),
    NewWindow {
        creation_request: TopLevelWebViewCreationRequest,
        is_private: bool,
    },
    SavePendingPassword,
    DismissPendingPassword,
    ClosePasswordManager,
    DeleteStoredPassword(String, String),
    RevealStoredPassword(String, String),
    HideRevealedPassword,
    OpenUrlInNewTab(Url),
    OpenUrlInPrivateWindow(Url),
    NewPrivateWindow,
    ReopenClosedTab,
    ToggleBookmarkCurrent,
    BookmarkAdd {
        url: String,
        title: String,
    },
    BookmarkRemove(String),
    BookmarkRename {
        url: String,
        new_title: String,
    },
    BookmarkMoveToFolder {
        url: String,
        folder: String,
    },
    BookmarkExportHtml,
    ToggleBookmarksBar,
    SetBookmarksManagerOpen(bool),
    SetHistoryPanelOpen(bool),
    HistoryDeleteUrl(String),
    HistoryClearSince(u64),
    HistoryClearAll,
    SetDownloadsPanelOpen(bool),
    StartDownload {
        url: Url,
        suggested_filename: Option<String>,
    },
    DownloadCancel(u64),
    DownloadOpen(u64),
    DownloadReveal(u64),
    DownloadRetry(u64),
    DownloadRemove(u64),
    DownloadClearFinished,
    SetFindBarOpen(bool),
    FindInPage {
        query: String,
        case_sensitive: bool,
        backwards: bool,
        reset: bool,
    },
    ClearFindInPage,
    SetSettingsPanelOpen(bool),
    ApplySettings(crate::browser::settings::BrowserSettings),
    SetAsDefaultBrowser,
    CheckForUpdates,
    ToggleAdblock,
    ToggleAdblockForHost(String),
    ToggleAccessibility,
    SetExtensionsPanelOpen(bool),
    ExtensionSetEnabled {
        id: String,
        enabled: bool,
    },
    ExtensionUninstall(String),
    ExtensionInstallFromPicker,
    ExtensionReloadAll,
    PrintPage,
    ViewPageSource,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    SelectPasswordCredential(Option<String>),
    SetAiSidebarOpen(bool),
    ToggleAiSidebar,
    AiApproveRemoteTool(String),
    AiDenyRemoteTool(String),
}

/// A mediated `navigator.credentials.get({password: true})` request awaiting
/// user selection from the password account chooser modal.
struct PendingCredentialChooser {
    window_id: ServoShellWindowId,
    origin: String,
    usernames: Vec<String>,
    request: PasswordCredentialRequest,
}

pub(crate) struct RunningAppState {
    /// The gamepad provider, used for handling gamepad events and set on each WebView.
    /// May be `None` if gamepad support is disabled or failed to initialize.
    #[cfg(all(
        feature = "gamepad",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    gamepad_delegate: Option<Rc<ServoshellGamepadDelegate>>,

    /// The [`WebDriverSenders`] used to reply to pending WebDriver requests.
    pub(crate) webdriver_senders: RefCell<WebDriverSenders>,

    /// When running in WebDriver mode, [`WebDriverEmbedderControls`] is a virtual container
    /// for all embedder controls. This overrides the normal behavior where these controls
    /// are shown in the GUI or not processed at all in headless mode.
    pub(crate) webdriver_embedder_controls: WebDriverEmbedderControls,

    /// A [`FxHashMap`] of pending WebDriver events. It is the WebDriver embedder's responsibility
    /// to inform the WebDriver server when the event has been fully handled. This map is used
    /// to report back to WebDriver when that happens.
    pub(crate) pending_webdriver_events: RefCell<FxHashMap<InputEventId, (WebViewId, Sender<()>)>>,

    /// A [`Receiver`] for receiving commands from a running WebDriver server, if WebDriver
    /// was enabled.
    pub(crate) webdriver_receiver: Option<Receiver<WebDriverCommandMsg>>,

    /// servoshell specific preferences created during startup of the application.
    pub(crate) servoshell_preferences: ServoShellPreferences,

    /// A handle to the Servo instance.
    pub(crate) servo: Servo,

    /// Whether or not the application has achieved stable image output. This is used
    /// for the `exit_after_stable_image` option.
    pub(crate) achieved_stable_image: Rc<Cell<bool>>,

    /// The [`UserContentManager`] for all `WebView`s created.
    pub(crate) user_content_manager: Rc<UserContentManager>,

    /// Whether or not program exit has been triggered. This means that all windows
    /// will be destroyed and shutdown will start at the end of the current event loop.
    exit_scheduled: Cell<bool>,

    /// When the allocator is next asked to give the pages of discarded WebViews back to the
    /// system. Discarding closes the pipelines asynchronously, so the purge waits for them.
    purge_after_discard: Cell<Option<Instant>>,

    /// Fork (timpim): how many more times to ask the allocator for the pages
    /// of discarded WebViews. Pipeline closing is asynchronous, so a single
    /// purge can fire before a busy script thread has actually exited;
    /// repeating it a few times catches those late exits.
    purge_attempts_left: Cell<u8>,

    /// The encrypted password vault, opened lazily on first use so startup never pays for it.
    password_vault: RefCell<Option<PasswordVault>>,

    /// Whether opening the password vault has been attempted; a failure is not retried
    /// on every page load.
    password_vault_tried: Cell<bool>,

    /// A submitted login form waiting for the user to accept or dismiss the save prompt,
    /// scoped to the window in which the form was submitted.
    pending_password_save: RefCell<Option<(ServoShellWindowId, LoginFormSubmission)>>,

    /// Origins whose pages called `navigator.credentials.preventSilentAccess()` in normal
    /// windows; silent credential requests from them are answered with no credential.
    silent_credential_access_prevented: RefCell<FxHashSet<String>>,

    /// Origins whose pages called `navigator.credentials.preventSilentAccess()` in private
    /// windows; kept strictly isolated from normal browsing and purged when the last private
    /// window closes.
    private_silent_credential_access_prevented: RefCell<FxHashSet<String>>,

    /// Whether the `about:passwords` manager window is open.
    pub(crate) password_manager_open: Cell<bool>,

    /// The `(origin, username)` pairs shown by the manager window, refreshed when it
    /// opens and after a deletion, so drawing never queries the vault per frame.
    pub(crate) password_manager_entries: RefCell<Vec<(String, String)>>,

    /// The one password the user asked to reveal in the manager window:
    /// `(origin, username, password)`. Cleared when the window closes.
    pub(crate) revealed_password: RefCell<Option<(String, String, String)>>,

    /// Completed result from the background biometric authentication worker thread:
    /// `(generation, origin, username, approved)`.
    pending_biometric_reveal: Arc<Mutex<Option<(u64, String, String, bool)>>>,

    /// Set by the biometric authentication worker thread when a reveal result is ready.
    biometric_reveal_dirty: Arc<AtomicBool>,

    /// Monotonic generation counter for biometric reveal requests so stale completions
    /// cannot reveal a password after the manager closes or the user hides/deletes an entry.
    biometric_reveal_generation: Cell<u64>,

    /// Prevents spawning overlapping OS biometric prompts when the user double-clicks Reveal.
    biometric_reveal_in_flight: Arc<AtomicBool>,

    /// The running storage SQL conformance check, joined before exiting.
    #[cfg(feature = "storage-sql-conformance")]
    storage_sql_check: Cell<Option<std::thread::JoinHandle<()>>>,

    /// Whether the user has enabled experimental preferences.
    experimental_preferences_enabled: Cell<bool>,

    /// Event loop waker shared with background downloads and update checks.
    event_loop_waker: Box<dyn EventLoopWaker>,

    /// Pure-Rust persistent bookmark store (`bookmarks.redb`).
    bookmark_store: BookmarkStore,

    /// Pure-Rust persistent browsing history & omnibox frecency store (`history.redb`).
    history_store: HistoryStore,

    /// Pure-Rust session persistence (`session.json`) and closed-tab stack.
    session_store: RefCell<SessionStore>,

    /// Suppresses intermediate `session.json` rewrites while restoring saved windows/tabs at startup.
    restoring_session: Cell<bool>,

    /// Pure-Rust streaming download manager for normal windows (`downloads.json`).
    download_manager: DownloadManager,

    /// Ephemeral in-memory download manager for private browsing windows, purged when the
    /// last private window closes and never written to `downloads.json`.
    private_download_manager: RefCell<DownloadManager>,

    /// Set from background normal download tasks when progress or status changes.
    downloads_dirty: Arc<AtomicBool>,

    /// Set from background private download tasks when progress or status changes.
    private_downloads_dirty: Arc<AtomicBool>,

    /// Pure-Rust MV3 Extensions and `.user.js` manager (`extensions/`).
    extension_manager: RefCell<ExtensionManager>,

    /// Active extension `UserScript` / `UserStyleSheet` handles registered in `user_content_manager`.
    applied_extensions: RefCell<AppliedExtensionContent>,

    /// Live persistent browser settings (`settings.json`).
    browser_settings: RefCell<BrowserSettings>,

    /// Registered adblock cosmetic-hiding stylesheet in `user_content_manager`.
    adblock_cosmetic_stylesheet: RefCell<Option<Rc<UserStyleSheet>>>,

    /// Latest status from the background GitHub Releases update checker.
    update_status: Arc<Mutex<UpdateStatus>>,

    /// Set by the background update checker thread when status transitions.
    update_status_dirty: Arc<AtomicBool>,

    /// Cached default-browser check result (refreshed when Settings opens or changes).
    default_browser_cached: Cell<bool>,

    /// Chrome panel open flags (window-shared panels).
    bookmarks_manager_open: Cell<bool>,
    history_panel_open: Cell<bool>,
    settings_panel_open: Cell<bool>,
    extensions_panel_open: Cell<bool>,

    /// Monotonic UI cache invalidation counters bumped on bookmark/history/extension mutations.
    bookmarks_generation: Cell<u64>,
    history_generation: Cell<u64>,
    extensions_generation: Cell<u64>,

    /// Pending mediated password credential request waiting for user account selection.
    pending_credential_chooser: RefCell<Option<PendingCredentialChooser>>,

    /// The set of [`ServoShellWindow`]s that currently exist for this instance of servoshell.
    ///
    /// These are stored in creation order to ensure consistent focus behavior.
    // This is the last field of the struct to ensure that windows are dropped *after* all
    // other references to the relevant rendering contexts have been destroyed.
    // See https://github.com/servo/servo/issues/36711.
    windows: RefCell<Vec<Rc<ServoShellWindow>>>,

    /// The currently focused [`ServoShellWindow`], if one is focused.
    focused_window: RefCell<Option<Rc<ServoShellWindow>>>,

    /// Most recently focused window (used as fallback when the app loses OS focus).
    last_active_window: RefCell<Option<Weak<ServoShellWindow>>>,

    /// Always-on Timpim AI WebSocket bridge, UI event stream, and §6.4 remote approvals.
    timpim_ai: RefCell<TimpimAiBridge>,

    /// Native pure-Rust MCP browser server (Unix socket and/or stdio) and async tool jobs.
    mcp_bridge: RefCell<McpBridge>,

    /// Last password CSV import summary status shown in `about:settings` (never holds secrets).
    password_import_status: RefCell<Option<String>>,

    /// Whether accessibility is active in servoshell.
    ///
    /// Set by the platform via AccessKit, and forwarded to existing and new WebViews via
    /// [`WebView::set_accessibility_active()`], in [`Self::set_accessibility_active()`] and
    /// and [`ServoShellWindow::create_toplevel_webview()`].
    accessibility_active: Cell<bool>,
}

impl RunningAppState {
    pub(crate) fn new(
        servo: Servo,
        servoshell_preferences: ServoShellPreferences,
        event_loop_waker: Box<dyn EventLoopWaker>,
        user_content_manager: Rc<UserContentManager>,
        default_preferences: Preferences,
        #[cfg(all(
            feature = "gamepad",
            not(any(target_os = "android", target_env = "ohos"))
        ))]
        gamepad_delegate: Option<Rc<ServoshellGamepadDelegate>>,
    ) -> Self {
        servo.set_delegate(Rc::new(ServoShellServoDelegate {
            mcp_mode: servoshell_preferences.mcp_mode,
        }));

        // Logging is set up by now on all platforms.
        #[cfg(feature = "storage-sql-conformance")]
        let storage_sql_check = servoshell_preferences
            .check_storage_sql_conformance
            .then(|| servo.check_storage_sql_conformance());

        let webdriver_receiver = servoshell_preferences.webdriver_port.get().map(|port| {
            let (embedder_sender, embedder_receiver) = unbounded();
            webdriver_server::start_server(
                port,
                embedder_sender,
                event_loop_waker.clone_box(),
                default_preferences.clone(),
            );
            embedder_receiver
        });

        let experimental_preferences_enabled =
            Cell::new(servoshell_preferences.experimental_preferences_enabled);

        let config_dir = servoshell_preferences.config_dir.as_deref();
        let bookmark_store = BookmarkStore::open(config_dir);
        let history_store = HistoryStore::open(config_dir);
        let session_store = RefCell::new(SessionStore::load(config_dir));
        let download_manager = DownloadManager::open(config_dir);
        let extension_manager = RefCell::new(ExtensionManager::load(config_dir));
        let mut applied_extensions = AppliedExtensionContent::new();
        applied_extensions.sync(&extension_manager.borrow(), &user_content_manager);

        let mut browser_settings = servoshell_preferences.browser_settings.clone();
        browser_settings.adblock_enabled = default_preferences.network_adblock_enabled;
        browser_settings.accessibility_enabled = default_preferences.accessibility_enabled;
        browser_settings.hardware_video_decode =
            default_preferences.media_hardware_video_decoding_enabled;
        browser_settings.rust_media_player = default_preferences.media_rust_player_enabled;

        if let Some(dir) = config_dir &&
            let Err(error) = servo::adblock::load_user_rules_from_dir(dir)
        {
            warn!("Could not load user adblock rules: {error}");
        }

        let adblock_cosmetic_stylesheet = if browser_settings.adblock_enabled {
            let css = servo::adblock::cosmetic_hide_css();
            if !css.trim().is_empty() {
                let sheet = Rc::new(UserStyleSheet::new(
                    css,
                    Url::parse("about:blank").expect("about:blank is always valid"),
                ));
                user_content_manager.add_stylesheet(sheet.clone());
                Some(sheet)
            } else {
                None
            }
        } else {
            None
        };

        #[cfg(target_os = "macos")]
        let default_browser_cached = !servoshell_preferences.headless &&
            !cfg!(test) &&
            crate::platform::macos::url_handler::is_default_http_browser();
        #[cfg(not(target_os = "macos"))]
        let default_browser_cached = false;

        let env_token = load_runtime_env_token();
        let mut initial_vault: Option<PasswordVault> = None;
        let mut initial_vault_tried = false;
        let mut initial_token = env_token.clone();
        let mut has_persisted_token = false;
        if initial_token.is_none() && Self::password_vault_exists_for(config_dir) {
            initial_vault_tried = true;
            initial_vault = Self::open_password_vault_with_config_dir(config_dir).ok();
            if let Some(vault) = initial_vault.as_ref() {
                match timpim_ws::load_token_from_vault(vault) {
                    Ok(Some(token)) => {
                        has_persisted_token = true;
                        initial_token = Some(token);
                    },
                    Ok(None) => {},
                    Err(error) => warn!("Could not load Timpim AI token from vault: {error}"),
                }
            }
        }
        let has_initial_token = initial_token.is_some();

        let mcp_wake = event_loop_waker.clone_box();
        let mcp_bridge = RefCell::new(McpBridge::new(
            servoshell_preferences.mcp_mode,
            servoshell_preferences.mcp_socket.clone(),
            browser_settings.mcp_server_enabled,
            Arc::new(move || {
                mcp_wake.wake();
            }),
        ));

        let ai_client = if !is_timpim_ai_disabled() {
            let wake_waker = event_loop_waker.clone_box();
            let ai_config = TimpimAiConfig {
                environment: browser_settings.timpim_ai_ws_environment(),
                device_id: timpim_ws::load_or_create_device_id(config_dir),
                auth_token: initial_token,
                allow_remote_tools: browser_settings.timpim_ai_allow_remote_tools,
                capabilities: timpim_tools::CAPABILITIES
                    .iter()
                    .map(|cap| (*cap).to_owned())
                    .collect(),
                tools: timpim_tool_schemas(),
                initial_active_tab: None,
                ui_wake: Some(Arc::new(move || {
                    wake_waker.wake();
                })),
            };
            match TimpimWsClient::start(ai_config) {
                Ok(client) => Some(client),
                Err(error) => {
                    warn!("Could not start Timpim AI WebSocket client: {error}");
                    None
                },
            }
        } else {
            None
        };
        let timpim_ai = RefCell::new(TimpimAiBridge::new(
            ai_client,
            has_initial_token,
            has_persisted_token,
            env_token,
        ));

        Self {
            windows: Default::default(),
            focused_window: Default::default(),
            last_active_window: Default::default(),
            timpim_ai,
            mcp_bridge,
            password_import_status: RefCell::new(None),
            #[cfg(all(
                feature = "gamepad",
                not(any(target_os = "android", target_env = "ohos"))
            ))]
            gamepad_delegate,
            webdriver_senders: RefCell::default(),
            webdriver_embedder_controls: Default::default(),
            pending_webdriver_events: Default::default(),
            webdriver_receiver,
            servoshell_preferences,
            servo,
            achieved_stable_image: Default::default(),
            exit_scheduled: Default::default(),
            purge_after_discard: Default::default(),
            purge_attempts_left: Default::default(),
            password_vault: RefCell::new(initial_vault),
            password_vault_tried: Cell::new(initial_vault_tried),
            pending_password_save: Default::default(),
            silent_credential_access_prevented: Default::default(),
            private_silent_credential_access_prevented: Default::default(),
            password_manager_open: Default::default(),
            password_manager_entries: Default::default(),
            revealed_password: Default::default(),
            pending_biometric_reveal: Arc::new(Mutex::new(None)),
            biometric_reveal_dirty: Arc::new(AtomicBool::new(false)),
            biometric_reveal_generation: Cell::new(0),
            biometric_reveal_in_flight: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "storage-sql-conformance")]
            storage_sql_check: Cell::new(storage_sql_check),
            user_content_manager,
            experimental_preferences_enabled,
            event_loop_waker,
            bookmark_store,
            history_store,
            session_store,
            restoring_session: Cell::new(false),
            download_manager,
            private_download_manager: RefCell::new(DownloadManager::in_memory()),
            downloads_dirty: Arc::new(AtomicBool::new(false)),
            private_downloads_dirty: Arc::new(AtomicBool::new(false)),
            extension_manager,
            applied_extensions: RefCell::new(applied_extensions),
            browser_settings: RefCell::new(browser_settings),
            adblock_cosmetic_stylesheet: RefCell::new(adblock_cosmetic_stylesheet),
            update_status: Arc::new(Mutex::new(UpdateStatus::Idle)),
            update_status_dirty: Arc::new(AtomicBool::new(false)),
            default_browser_cached: Cell::new(default_browser_cached),
            bookmarks_manager_open: Cell::new(false),
            history_panel_open: Cell::new(false),
            settings_panel_open: Cell::new(false),
            extensions_panel_open: Cell::new(false),
            bookmarks_generation: Cell::new(1),
            history_generation: Cell::new(1),
            extensions_generation: Cell::new(1),
            pending_credential_chooser: RefCell::new(None),
            accessibility_active: Cell::new(false),
        }
    }

    /// Returns a [`WebViewDelegate`] holding a [`Weak`] reference to `self`, breaking the
    /// `RunningAppState -> ServoShellWindow -> WebViewCollection -> WebView -> RunningAppState`
    /// strong reference cycle so `Servo` and all threads drop cleanly on exit.
    pub(crate) fn webview_delegate(self: &Rc<Self>) -> Rc<dyn WebViewDelegate> {
        Rc::new(WeakRunningAppStateDelegate(Rc::downgrade(self)))
    }

    pub(crate) fn open_window(
        self: &Rc<Self>,
        platform_window: Rc<dyn PlatformWindow>,
        creation_request: TopLevelWebViewCreationRequest,
    ) -> Rc<ServoShellWindow> {
        self.open_window_with_privacy(platform_window, creation_request, false)
    }

    pub(crate) fn open_window_with_privacy(
        self: &Rc<Self>,
        platform_window: Rc<dyn PlatformWindow>,
        creation_request: TopLevelWebViewCreationRequest,
        is_private: bool,
    ) -> Rc<ServoShellWindow> {
        let window = Rc::new(if is_private {
            ServoShellWindow::new_private(platform_window.clone())
        } else {
            ServoShellWindow::new(platform_window.clone())
        });
        self.windows.borrow_mut().push(window.clone());
        window.create_and_activate_toplevel_webview(self.clone(), creation_request);

        // If the window already has platform focus, mark it as focused in our application state.
        if platform_window.has_platform_focus() {
            self.set_window_has_focus(window.clone(), true);
        }

        if !is_private {
            self.persist_session_if_non_empty();
        }
        *self.last_active_window.borrow_mut() = Some(Rc::downgrade(&window));
        self.notify_active_tab_changed();

        window
    }

    pub(crate) fn windows<'a>(&'a self) -> Ref<'a, Vec<Rc<ServoShellWindow>>> {
        self.windows.borrow()
    }

    pub(crate) fn focused_window(&self) -> Option<Rc<ServoShellWindow>> {
        self.focused_window.borrow().clone()
    }

    pub(crate) fn set_window_has_focus(&self, window: Rc<ServoShellWindow>, has_focus: bool) {
        let mut focused_window = self.focused_window.borrow_mut();

        // If another window had focus before and this new window is gaining it, then
        // ensure that the old window is explicitly unfocused.
        if let Some(previously_focused_window) = &*focused_window &&
            !Rc::ptr_eq(previously_focused_window, &window) &&
            has_focus
        {
            previously_focused_window
                .webview_collection_mut()
                .set_focused(false);
        }

        window.webview_collection_mut().set_focused(has_focus);

        if let Some(previously_focused_window) = &*focused_window &&
            Rc::ptr_eq(previously_focused_window, &window) &&
            !has_focus
        {
            *focused_window = None;
        } else if has_focus {
            *self.last_active_window.borrow_mut() = Some(Rc::downgrade(&window));
            *focused_window = Some(window);
        }
        drop(focused_window);
        self.notify_active_tab_changed();
    }

    pub(crate) fn window(&self, id: ServoShellWindowId) -> Option<Rc<ServoShellWindow>> {
        self.windows
            .borrow()
            .iter()
            .find(|window| window.id() == id)
            .cloned()
    }

    pub(crate) fn webview_by_id(&self, webview_id: WebViewId) -> Option<WebView> {
        self.windows()
            .iter()
            .find_map(|window| window.webview_by_id(webview_id))
    }

    pub(crate) fn webdriver_receiver(&self) -> Option<&Receiver<WebDriverCommandMsg>> {
        self.webdriver_receiver.as_ref()
    }

    pub(crate) fn servo(&self) -> &Servo {
        &self.servo
    }

    #[cfg(all(
        feature = "gamepad",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    pub(crate) fn gamepad_delegate(&self) -> Option<Rc<ServoshellGamepadDelegate>> {
        self.gamepad_delegate.clone()
    }

    pub(crate) fn schedule_exit(&self) {
        updater::shutdown();
        self.shutdown_timpim_ai();
        self.shutdown_mcp();
        self.persist_session_if_non_empty();
        crate::flush_perfetto_trace();
        // When explicitly required to shutdown, unset webdriver port
        // which allows normal shutdown.
        // Note that when not explicitly required to shutdown, we still keep Servo alive
        // when all tabs are closed when `webdriver_port` enabled, which is necessary
        // to run wpt test using servodriver.
        self.servoshell_preferences.webdriver_port.set(None);
        self.exit_scheduled.set(true);

        #[cfg(all(
            any(coverage, llvm_pgo),
            any(target_os = "android", target_env = "ohos")
        ))]
        {
            use std::ffi::CString;

            use crate::prefs::default_config_directory;

            let mut profile_path = default_config_directory().expect("Need a config dir");
            profile_path.push("profiles/");
            let filename = format!(
                "{}/profile-%h-%p.profraw",
                profile_path.to_str().expect("Should be unicode")
            );
            let c_filename = CString::new(filename).expect("Need a valid cstring");
            unsafe {
                __llvm_profile_set_filename(c_filename.as_ptr() as *const c_char);
                __llvm_profile_write_file()
            }
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn experimental_preferences_enabled(&self) -> bool {
        self.experimental_preferences_enabled.get()
    }

    /// Run `f` with the password vault, opening it on first use. Returns `None` if the
    /// vault could not be opened (the failure is logged once and not retried).
    fn with_password_vault<R>(&self, f: impl FnOnce(&PasswordVault) -> R) -> Option<R> {
        if !self.password_vault_tried.get() {
            self.password_vault_tried.set(true);
            *self.password_vault.borrow_mut() = match Self::open_password_vault_with_config_dir(
                self.servoshell_preferences.config_dir.as_deref(),
            ) {
                Ok(vault) => Some(vault),
                Err(error) => {
                    warn!("Could not open the password vault: {error}");
                    None
                },
            };
        }
        self.password_vault.borrow().as_ref().map(f)
    }

    fn password_vault_exists(&self) -> bool {
        Self::password_vault_exists_for(self.servoshell_preferences.config_dir.as_deref())
    }

    pub(crate) fn password_vault_exists_for(config_dir: Option<&std::path::Path>) -> bool {
        Self::password_vault_path_for(config_dir).is_some_and(|path| {
            // A user upgrading from the SQLite vault only has the legacy
            // `password-vault.sqlite3` until the redb vault is migrated on
            // first open; count it as an existing vault so listing/autofill
            // open the vault and trigger the migration.
            path.exists() || path.with_extension("sqlite3").exists()
        })
    }

    pub(crate) fn password_vault_path_for(config_dir: Option<&std::path::Path>) -> Option<PathBuf> {
        match std::env::var_os("TIMPIM_PASSWORD_VAULT_PATH") {
            Some(path) => Some(PathBuf::from(path)),
            None => config_dir
                .map(|dir| dir.join("password-vault.redb"))
                .or_else(|| {
                    crate::prefs::default_config_directory()
                        .map(|dir| dir.join("password-vault.redb"))
                }),
        }
    }

    pub(crate) fn open_password_vault_with_config_dir(
        config_dir: Option<&std::path::Path>,
    ) -> Result<PasswordVault, String> {
        use servo_passwords::FileKeyProvider;

        let vault_path = Self::password_vault_path_for(config_dir)
            .ok_or_else(|| "could not determine password vault directory".to_owned())?;
        let opened = if let Some(key_file) = std::env::var_os("TIMPIM_PASSWORD_VAULT_KEY_FILE") {
            PasswordVault::open(&vault_path, &FileKeyProvider::new(key_file))
        } else {
            #[cfg(target_os = "macos")]
            {
                // Only the shipped .app may use the login Keychain. A loose dev or
                // test binary has a fresh ad-hoc code hash on every rebuild, so
                // every launch re-triggered the macOS Keychain access prompt; the
                // .app is signed with a stable identity, so "Always Allow" holds.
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
        opened.map_err(|error| error.to_string())
    }

    fn store_credential(&self, submission: &LoginFormSubmission) {
        let result = self.with_password_vault(|vault| {
            vault.put(
                &submission.origin,
                &submission.username,
                &submission.password,
            )
        });
        match result {
            Some(Ok(())) => {
                self.silent_credential_access_prevented
                    .borrow_mut()
                    .remove(&submission.origin);
                info!("Saved password for {}", submission.origin);
            },
            Some(Err(error)) => warn!("Could not save the password: {error}"),
            None => {},
        }
    }

    fn is_silent_access_blocked(&self, origin: &str, is_private: bool) -> bool {
        if is_private {
            return self
                .private_silent_credential_access_prevented
                .borrow()
                .contains(origin);
        }
        if self
            .silent_credential_access_prevented
            .borrow()
            .contains(origin)
        {
            return true;
        }
        if !self.password_vault_exists() {
            return false;
        }
        self.with_password_vault(|vault| vault.is_silent_access_blocked(origin).unwrap_or(false))
            .unwrap_or(false)
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn pending_password_save_for_window(
        &self,
        window_id: ServoShellWindowId,
    ) -> Option<(String, String)> {
        self.pending_password_save
            .borrow()
            .as_ref()
            .filter(|(owner_id, _)| *owner_id == window_id)
            .map(|(_, submission)| (submission.origin.clone(), submission.username.clone()))
    }

    /// Accept the pending save prompt for `window_id`: store the credential and clear the prompt.
    pub(crate) fn save_pending_password(&self, window_id: ServoShellWindowId) {
        let should_take = self
            .pending_password_save
            .borrow()
            .as_ref()
            .is_some_and(|(owner_id, _)| *owner_id == window_id);
        if !should_take {
            return;
        }
        if let Some((_, submission)) = self.pending_password_save.borrow_mut().take() {
            self.store_credential(&submission);
        }
        if let Some(window) = self.window(window_id) {
            window.set_needs_update();
            window.set_needs_repaint();
        }
    }

    /// Dismiss the pending save prompt for `window_id` without storing anything.
    pub(crate) fn dismiss_pending_password(&self, window_id: ServoShellWindowId) {
        let should_take = self
            .pending_password_save
            .borrow()
            .as_ref()
            .is_some_and(|(owner_id, _)| *owner_id == window_id);
        if !should_take {
            return;
        }
        self.pending_password_save.borrow_mut().take();
        if let Some(window) = self.window(window_id) {
            window.set_needs_update();
            window.set_needs_repaint();
        }
    }

    /// Open or close the `about:passwords` manager window. Opening refreshes the
    /// entry list; closing forgets any revealed password and invalidates any in-flight
    /// biometric reveal request.
    pub(crate) fn set_password_manager_open(&self, open: bool) {
        self.password_manager_open.set(open);
        if open {
            self.refresh_password_manager_entries();
        } else {
            self.biometric_reveal_generation
                .set(self.biometric_reveal_generation.get().wrapping_add(1));
            self.revealed_password.borrow_mut().take();
            let mut entries = self.password_manager_entries.borrow_mut();
            entries.clear();
            entries.shrink_to_fit();
        }
        self.mark_all_windows_needs_update();
    }

    fn refresh_password_manager_entries(&self) {
        let entries = if self.password_vault_exists() {
            self.with_password_vault(|vault| vault.list_stored().unwrap_or_default())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        *self.password_manager_entries.borrow_mut() = entries;
    }

    /// Delete one stored credential from the manager window and refresh the list.
    pub(crate) fn delete_stored_password(&self, origin: &str, username: &str) {
        self.biometric_reveal_generation
            .set(self.biometric_reveal_generation.get().wrapping_add(1));
        let removed = self.with_password_vault(|vault| vault.remove(origin, username));
        match removed {
            Some(Ok(true)) => info!("Deleted saved password for {username} on {origin}"),
            Some(Ok(false)) => {},
            Some(Err(error)) => warn!("Could not delete the saved password: {error}"),
            None => {},
        }
        if self.revealed_password.borrow().as_ref().is_some_and(
            |(revealed_origin, revealed_username, _)| {
                revealed_origin == origin && revealed_username == username
            },
        ) {
            self.revealed_password.borrow_mut().take();
        }
        self.refresh_password_manager_entries();
        self.mark_all_windows_needs_update();
    }

    /// Initiate biometric authentication on a background worker thread before decrypting
    /// a stored password for display in the manager window, so the UI runloop never freezes.
    pub(crate) fn reveal_stored_password(&self, origin: &str, username: &str) {
        if self.biometric_reveal_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let generation = self.biometric_reveal_generation.get().wrapping_add(1);
        self.biometric_reveal_generation.set(generation);

        let origin_owned = origin.to_owned();
        let username_owned = username.to_owned();
        let slot = self.pending_biometric_reveal.clone();
        let dirty = self.biometric_reveal_dirty.clone();
        let in_flight = self.biometric_reveal_in_flight.clone();
        let waker = self.event_loop_waker.clone_box();

        let spawn_result = std::thread::Builder::new()
            .name("timpim-biometric-auth".to_owned())
            .spawn(move || {
                let approved = match servo_passwords::authenticate_biometric(
                    "Mostrar senha salva no timpim",
                ) {
                    Ok(true) => true,
                    Ok(false) => {
                        info!("Biometric authentication cancelled; keeping stored password hidden");
                        false
                    },
                    Err(error) => {
                        warn!("Biometric authentication failed: {error}");
                        false
                    },
                };
                *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some((generation, origin_owned, username_owned, approved));
                in_flight.store(false, Ordering::Release);
                dirty.store(true, Ordering::Release);
                waker.wake();
            });

        if let Err(error) = spawn_result {
            self.biometric_reveal_in_flight
                .store(false, Ordering::Release);
            warn!("Could not spawn biometric authentication worker thread: {error}");
        }
    }

    /// Complete an asynchronous biometric authentication result delivered from the worker
    /// thread: decrypt and reveal the password on the UI thread only if approved and still
    /// current.
    fn poll_pending_biometric_reveal(&self) {
        let pending = self
            .pending_biometric_reveal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some((generation, origin, username, approved)) = pending else {
            return;
        };
        if !approved ||
            !self.password_manager_open.get() ||
            generation != self.biometric_reveal_generation.get()
        {
            return;
        }
        let password = self
            .with_password_vault(|vault| vault.get_password(&origin, &username).unwrap_or_default())
            .flatten();
        *self.revealed_password.borrow_mut() =
            password.map(|password| (origin, username, password));
        self.mark_all_windows_needs_update();
    }

    /// Resolve a pending mediated password credential chooser owned by `window_id` with the
    /// selected `username` (or `None` when the user dismissed the chooser).
    pub(crate) fn select_password_credential(
        &self,
        window_id: ServoShellWindowId,
        selected_username: Option<String>,
    ) {
        let is_owner = self
            .pending_credential_chooser
            .borrow()
            .as_ref()
            .is_some_and(|pending| pending.window_id == window_id);
        if !is_owner {
            return;
        }
        let Some(pending) = self.pending_credential_chooser.borrow_mut().take() else {
            return;
        };
        let credential = selected_username.and_then(|username| {
            if !pending
                .usernames
                .iter()
                .any(|candidate| candidate == &username)
            {
                return None;
            }
            let password = self
                .with_password_vault(|vault| {
                    vault
                        .get_password(&pending.origin, &username)
                        .unwrap_or_default()
                })
                .flatten()?;
            Some(LoginFormSubmission {
                origin: pending.origin,
                username,
                password,
            })
        });
        pending.request.answer(credential);
        if let Some(window) = self.window(window_id) {
            window.set_needs_update();
            window.set_needs_repaint();
        }
    }

    /// Stop showing the revealed password in the manager window.
    pub(crate) fn hide_revealed_password(&self) {
        self.biometric_reveal_generation
            .set(self.biometric_reveal_generation.get().wrapping_add(1));
        self.revealed_password.borrow_mut().take();
        self.mark_all_windows_needs_update();
    }

    /// If the vault holds a credential for this page's origin, fill the first login form.
    /// The values travel as JSON string literals, so quotes and control characters in a
    /// stored password cannot break out of the injected script.
    fn maybe_autofill_passwords(&self, webview: &WebView) {
        if webview.is_private() || !pref!(password_manager_enabled) {
            return;
        }
        let Some(url) = webview.url() else {
            return;
        };
        // Nothing can be filled before the first save created the vault, so don't
        // create (or unlock) one just because a page finished loading.
        if !self.password_vault_exists() {
            return;
        }
        let origin = url.origin().ascii_serialization();
        let credentials = self
            .with_password_vault(|vault| vault.get_for_origin(&origin).unwrap_or_default())
            .unwrap_or_default();
        let Some(credential) = credentials.into_iter().next() else {
            return;
        };
        let username =
            serde_json::to_string(&credential.username).expect("Serializing a string cannot fail");
        let mut password =
            serde_json::to_string(&credential.password).expect("Serializing a string cannot fail");
        let mut script = format!(
            "(function() {{ \
                var pw = document.querySelector('input[type=password]'); \
                if (!pw || pw.value) return; \
                function fill(el, value) {{ \
                    if (!el || !value) return; \
                    el.value = value; \
                    el.dispatchEvent(new Event('input', {{ bubbles: true }})); \
                    el.dispatchEvent(new Event('change', {{ bubbles: true }})); \
                }} \
                var user = null; \
                if (pw.form) {{ \
                    var els = pw.form.querySelectorAll('input'); \
                    for (var i = 0; i < els.length && els[i] !== pw; i++) {{ \
                        var t = (els[i].type || 'text').toLowerCase(); \
                        if (['text', 'email', 'tel', 'search'].indexOf(t) >= 0) user = els[i]; \
                    }} \
                }} \
                fill(user, {username}); \
                fill(pw, {password}); \
            }})()"
        );
        webview.evaluate_javascript(&script, |_| {});
        mcp_auth::zeroize_string(&mut password);
        mcp_auth::zeroize_string(&mut script);
    }

    #[cfg_attr(target_env = "ohos", expect(dead_code))]
    pub(crate) fn set_experimental_preferences_enabled(&self, new_value: bool) {
        let old_value = self.experimental_preferences_enabled.replace(new_value);
        if old_value == new_value {
            return;
        }
        for pref in EXPERIMENTAL_PREFS {
            self.servo.set_preference(pref, PrefValue::Bool(new_value));
        }
    }

    /// Close any [`ServoShellWindow`] that doesn't have an open [`WebView`].
    fn close_empty_windows(&self) {
        let mut move_focus = false;
        let mut closed_window_ids: Vec<ServoShellWindowId> = Vec::new();
        let mut closed_webview_ids: Vec<WebViewId> = Vec::new();
        let mut closed_private_window = false;
        self.windows.borrow_mut().retain(|window| {
            if !self.exit_scheduled.get() && !window.should_close() {
                return true;
            }

            closed_window_ids.push(window.id());
            closed_webview_ids.extend(window.webview_ids());
            window.clear_all_webviews();
            if window.is_private() {
                closed_private_window = true;
            }

            if let Some(focused_window) = self.focused_window() &&
                Rc::ptr_eq(window, &focused_window)
            {
                *self.focused_window.borrow_mut() = None;
                move_focus = !focused_window.platform_window().platform_manages_focus();
            }
            false
        });

        for webview_id in closed_webview_ids {
            self.cleanup_webdriver_state_for_webview(webview_id);
        }

        let any_window_closed = !closed_window_ids.is_empty();
        for closed_id in closed_window_ids {
            if self
                .pending_credential_chooser
                .borrow()
                .as_ref()
                .is_some_and(|pending| pending.window_id == closed_id) &&
                let Some(pending) = self.pending_credential_chooser.borrow_mut().take()
            {
                pending.request.answer(None);
            }
            if self
                .pending_password_save
                .borrow()
                .as_ref()
                .is_some_and(|(owner_id, _)| *owner_id == closed_id)
            {
                self.pending_password_save.borrow_mut().take();
            }
        }

        if closed_private_window &&
            !self
                .windows
                .borrow()
                .iter()
                .any(|window| window.is_private())
        {
            self.purge_private_session_state();
        }

        if any_window_closed {
            self.schedule_allocator_purge();
            self.notify_active_tab_changed();
        }

        // If the platform doesn't manage focus, then focus the most recently opened
        // window.
        if move_focus &&
            let Some(newly_focused_window) = self
                .windows()
                .iter()
                .rev()
                .find(|window| !window.platform_window().platform_manages_focus())
                .cloned()
        {
            self.set_window_has_focus(newly_focused_window, true);
        }
    }

    /// Purge all ephemeral private-browsing state (private downloads and private
    /// `preventSilentAccess` entries) once the last private window closes.
    fn purge_private_session_state(&self) {
        {
            let private_mgr = self.private_download_manager.borrow();
            for item in private_mgr.list() {
                if item.is_active() {
                    private_mgr.cancel(item.id);
                }
            }
        }
        *self.private_download_manager.borrow_mut() = DownloadManager::in_memory();
        self.private_downloads_dirty.store(false, Ordering::Release);
        let mut prevented = self.private_silent_credential_access_prevented.borrow_mut();
        prevented.clear();
        prevented.shrink_to_fit();
    }

    fn cleanup_webdriver_state_for_webview(&self, webview_id: WebViewId) {
        {
            let mut senders = self.webdriver_senders.borrow_mut();
            senders.load_status_senders.remove(&webview_id);
            if senders.load_status_senders.is_empty() {
                senders.load_status_senders.shrink_to_fit();
            }
        }
        self.webdriver_embedder_controls
            .dismiss_for_webview(webview_id);
        {
            let mut pending = self.pending_webdriver_events.borrow_mut();
            pending.retain(|_, (pending_webview_id, _)| *pending_webview_id != webview_id);
            if pending.is_empty() {
                pending.shrink_to_fit();
            }
        }
    }

    /// Reclaim allocator pages immediately and schedule follow-up purges as async script/layout
    /// pipelines finish tearing down.
    pub(crate) fn schedule_allocator_purge(&self) {
        let _ = servo_allocator::purge_freed_pages();
        let purge_due = Instant::now() + PURGE_AFTER_DISCARD_DELAY;
        self.purge_after_discard.set(Some(purge_due));
        self.purge_attempts_left.set(3);
    }

    /// Clean up WebDriver/embedder bookkeeping for a closed [`WebView`] and return freed pages
    /// to the OS.
    pub(crate) fn cleanup_closed_webview(&self, webview_id: WebViewId) {
        self.cleanup_webdriver_state_for_webview(webview_id);
        self.schedule_allocator_purge();
    }

    /// Earliest instant at which either an allocator purge or a hidden-tab discard is due.
    pub(crate) fn next_discard_or_purge_deadline(&self) -> Option<Instant> {
        let mut next_deadline = self.purge_after_discard.get();
        if pref!(webview_discard_on_hide) {
            for window in self.windows.borrow().iter() {
                if let Some(deadline) = window.webview_collection().next_discard_deadline() {
                    next_deadline = Some(next_deadline.map_or(deadline, |d| d.min(deadline)));
                }
            }
        }
        if let Some(ai_deadline) = self.timpim_ai.borrow().next_approval_deadline() {
            next_deadline = Some(next_deadline.map_or(ai_deadline, |d| d.min(ai_deadline)));
        }
        if let Some(mcp_deadline) = self.mcp_bridge.borrow().next_deadline() {
            next_deadline = Some(next_deadline.map_or(mcp_deadline, |d| d.min(mcp_deadline)));
        }
        next_deadline
    }

    /// Respond to an OS memory-pressure warning by discarding all hidden tabs, clearing HTTP
    /// caches and idle UI caches, and purging freed allocator pages back to the OS.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn handle_memory_warning(&self) {
        let windows: Vec<_> = self.windows.borrow().iter().cloned().collect();
        for window in windows {
            let hidden_webviews = window.webview_collection_mut().take_all_hidden_webviews();
            for webview in hidden_webviews {
                info!(
                    "Discarding hidden WebView {:?} due to system memory warning",
                    webview.id()
                );
                webview.discard();
            }
        }
        if !self.password_manager_open.get() {
            let mut entries = self.password_manager_entries.borrow_mut();
            entries.clear();
            entries.shrink_to_fit();
        }
        self.servo.notify_memory_pressure();
        self.schedule_allocator_purge();
    }

    /// Deterministically tear down windows, WebViews, caches, and background workers on process
    /// exit for both `AppState::Running` and `AppState::Teardown`.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn teardown_for_exit(&self, store_http_cache: bool) {
        updater::shutdown();
        self.shutdown_timpim_ai();
        self.shutdown_mcp();
        self.persist_session_if_non_empty();
        self.servoshell_preferences.webdriver_port.set(None);
        self.exit_scheduled.set(true);

        if store_http_cache {
            self.servo.network_manager().store_http_cache_to_disk();
        }

        if let Some(pending) = self.pending_credential_chooser.borrow_mut().take() {
            pending.request.answer(None);
        }
        self.pending_password_save.borrow_mut().take();
        self.revealed_password.borrow_mut().take();
        {
            let mut entries = self.password_manager_entries.borrow_mut();
            entries.clear();
            entries.shrink_to_fit();
        }
        {
            let mut pending = self.pending_webdriver_events.borrow_mut();
            pending.clear();
            pending.shrink_to_fit();
        }
        self.webdriver_embedder_controls.clear();
        {
            let mut senders = self.webdriver_senders.borrow_mut();
            senders.load_status_senders.clear();
            senders.load_status_senders.shrink_to_fit();
            senders.script_evaluation_interrupt_sender = None;
        }

        self.purge_private_session_state();
        *self.focused_window.borrow_mut() = None;
        let drained_windows: Vec<_> = self.windows.borrow_mut().drain(..).collect();
        for window in drained_windows {
            window.clear_all_webviews();
        }

        crate::browser::downloads::shutdown();
        crate::flush_perfetto_trace();
    }

    /// Discards every [`WebView`] that has been hidden for at least [`WEBVIEW_DISCARD_DELAY`],
    /// if the `webview_discard_on_hide` preference is enabled. Discarding a hidden [`WebView`]
    /// destroys its pipelines in the constellation, freeing its memory while keeping the
    /// session history intact, so that activating the tab again reloads it.
    ///
    /// Returns the next instant at which a hidden [`WebView`] should be discarded, so that
    /// the embedder can wake up for the next check, or `None` when there is nothing pending.
    pub(crate) fn maybe_discard_hidden_webviews(self: &Rc<Self>) -> Option<Instant> {
        // Fork (alugue-main): the memory a discarded WebView held stays with the allocator
        // until it is purged (see `servo_allocator::purge_freed_pages`).
        let mut next_deadline: Option<Instant> = None;
        if let Some(due) = self.purge_after_discard.get() {
            if Instant::now() >= due {
                let error = servo_allocator::purge_freed_pages();
                if error != 0 {
                    warn!(
                        "Could not ask the allocator for the pages of discarded WebViews: error {error}"
                    );
                }
                let attempts_left = self.purge_attempts_left.get().saturating_sub(1);
                self.purge_attempts_left.set(attempts_left);
                if attempts_left > 0 {
                    let next_purge = Instant::now() + PURGE_AFTER_DISCARD_DELAY;
                    self.purge_after_discard.set(Some(next_purge));
                    next_deadline = Some(next_purge);
                } else {
                    self.purge_after_discard.set(None);
                }
            } else {
                next_deadline = Some(due);
            }
        }

        if !pref!(webview_discard_on_hide) {
            if let Some(ai_deadline) = self.timpim_ai.borrow().next_approval_deadline() {
                next_deadline = Some(next_deadline.map_or(ai_deadline, |d| d.min(ai_deadline)));
            }
            if let Some(mcp_deadline) = self.mcp_bridge.borrow().next_deadline() {
                next_deadline = Some(next_deadline.map_or(mcp_deadline, |d| d.min(mcp_deadline)));
            }
            return next_deadline;
        }

        // Clone the window list here to avoid a double borrow, since the
        // `WebViewCollection` of each window is borrowed mutably below.
        let windows: Vec<_> = self.windows.borrow().iter().cloned().collect();
        for window in windows {
            let webviews_to_discard = window.webview_collection_mut().take_webviews_to_discard();
            let deadline = window.webview_collection_mut().next_discard_deadline();
            next_deadline = match (next_deadline, deadline) {
                (Some(existing), Some(new)) => Some(existing.min(new)),
                (Some(existing), None) => Some(existing),
                (None, new) => new,
            };
            for webview in webviews_to_discard {
                info!(
                    "Discarding WebView {:?} after being hidden for a while",
                    webview.id()
                );
                webview.discard();
                let purge_due = Instant::now() + PURGE_AFTER_DISCARD_DELAY;
                self.purge_after_discard.set(Some(purge_due));
                self.purge_attempts_left.set(3);
                next_deadline = Some(next_deadline.map_or(purge_due, |d| d.min(purge_due)));
            }
        }
        if let Some(ai_deadline) = self.timpim_ai.borrow().next_approval_deadline() {
            next_deadline = Some(next_deadline.map_or(ai_deadline, |d| d.min(ai_deadline)));
        }
        if let Some(mcp_deadline) = self.mcp_bridge.borrow().next_deadline() {
            next_deadline = Some(next_deadline.map_or(mcp_deadline, |d| d.min(mcp_deadline)));
        }
        next_deadline
    }

    pub(crate) fn mark_all_windows_needs_update(&self) {
        for window in self.windows.borrow().iter() {
            window.set_needs_update();
            window.set_needs_repaint();
        }
    }

    fn mark_windows_needs_update_for_privacy(&self, is_private: bool) {
        for window in self.windows.borrow().iter() {
            if window.is_private() == is_private {
                window.set_needs_update();
                window.set_needs_repaint();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Shared UI contract getters & pure-Rust browser services
    // -----------------------------------------------------------------------

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_url_bookmarked(&self, url: &str) -> bool {
        self.bookmark_store.is_bookmarked(url)
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn bookmarks_snapshot(&self) -> Vec<BookmarkEntry> {
        self.bookmark_store.entries()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn bookmark_folders(&self) -> Vec<String> {
        self.bookmark_store.folders()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn history_recent(&self, limit: usize) -> Vec<HistoryEntry> {
        self.history_store.recent(limit)
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn omnibox_suggestions(&self, query: &str, limit: usize) -> Vec<OmniboxSuggestion> {
        let bookmarks = self.bookmark_store.entries();
        self.history_store.suggest_omnibox(query, &bookmarks, limit)
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn downloads_snapshot(&self, is_private: bool) -> Vec<DownloadItem> {
        if is_private {
            self.private_download_manager.borrow().list()
        } else {
            self.download_manager.list()
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn active_downloads_count(&self, is_private: bool) -> usize {
        if is_private {
            self.private_download_manager.borrow().active_count()
        } else {
            self.download_manager.active_count()
        }
    }

    pub(crate) fn browser_settings(&self) -> BrowserSettings {
        self.browser_settings.borrow().clone()
    }

    #[inline]
    pub(crate) fn browser_settings_ref(&self) -> Ref<'_, BrowserSettings> {
        self.browser_settings.borrow()
    }

    #[inline]
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn bookmarks_generation(&self) -> u64 {
        self.bookmarks_generation.get()
    }

    #[inline]
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn history_generation(&self) -> u64 {
        self.history_generation.get()
    }

    #[inline]
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn extensions_generation(&self) -> u64 {
        self.extensions_generation.get()
    }

    fn bump_bookmarks_generation(&self) {
        self.bookmarks_generation
            .set(self.bookmarks_generation.get().wrapping_add(1));
    }

    fn bump_history_generation(&self) {
        self.history_generation
            .set(self.history_generation.get().wrapping_add(1));
    }

    fn bump_extensions_generation(&self) {
        self.extensions_generation
            .set(self.extensions_generation.get().wrapping_add(1));
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn update_status(&self) -> UpdateStatus {
        self.update_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn extensions_snapshot(&self) -> Vec<InstalledExtension> {
        self.extension_manager.borrow().list().to_vec()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn with_extensions<R>(&self, f: impl FnOnce(&[InstalledExtension]) -> R) -> R {
        let mgr = self.extension_manager.borrow();
        f(mgr.list())
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_bookmarks_manager_open(&self) -> bool {
        self.bookmarks_manager_open.get()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_history_panel_open(&self) -> bool {
        self.history_panel_open.get()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_settings_panel_open(&self) -> bool {
        self.settings_panel_open.get()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_extensions_panel_open(&self) -> bool {
        self.extensions_panel_open.get()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn adblock_total_blocked(&self) -> u64 {
        servo::adblock::total_blocked()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn adblock_blocked_for_host(&self, host: &str) -> u64 {
        servo::adblock::blocked_for_host(host)
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_default_browser_cached(&self) -> bool {
        self.default_browser_cached.get()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn pending_credential_chooser(
        &self,
        window_id: ServoShellWindowId,
    ) -> Option<(String, Vec<String>)> {
        self.pending_credential_chooser
            .borrow()
            .as_ref()
            .filter(|pending| pending.window_id == window_id)
            .map(|pending| (pending.origin.clone(), pending.usernames.clone()))
    }

    pub(crate) fn resolve_omnibox_url(&self, input: &str) -> Url {
        let trimmed = input.trim();
        if trimmed.starts_with('/') &&
            let Ok(url) = Url::from_file_path(trimmed)
        {
            return url;
        }
        self.browser_settings
            .borrow()
            .search_engine
            .resolve_omnibox_input(trimmed)
    }

    // -----------------------------------------------------------------------
    // Panel toggles
    // -----------------------------------------------------------------------

    pub(crate) fn set_bookmarks_manager_open(&self, open: bool) {
        self.bookmarks_manager_open.set(open);
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn set_history_panel_open(&self, open: bool) {
        self.history_panel_open.set(open);
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn set_settings_panel_open(&self, open: bool) {
        self.settings_panel_open.set(open);
        if open {
            self.refresh_default_browser_cached();
        } else {
            *self.password_import_status.borrow_mut() = None;
        }
        self.mark_all_windows_needs_update();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_mcp_server_running(&self) -> bool {
        self.mcp_bridge.borrow().is_running()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn mcp_socket_display_path(&self) -> String {
        self.mcp_bridge.borrow().socket_display_path()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn password_import_status(&self) -> Option<String> {
        self.password_import_status.borrow().clone()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn import_passwords_csv_file(&self, path: &std::path::Path) {
        let status = match self.with_password_vault(|vault| vault.import_csv_file(path)) {
            Some(Ok(summary)) => {
                if self.password_manager_open.get() {
                    self.refresh_password_manager_entries();
                }
                format!(
                    "Importadas: {}, atualizadas: {}, 2FA/TOTP: {}, ignoradas: {}",
                    summary.imported, summary.updated, summary.totp_imported, summary.skipped
                )
            },
            Some(Err(err)) => format!("Erro ao importar CSV: {err}"),
            None => "Erro: não foi possível abrir o cofre de senhas.".to_owned(),
        };
        *self.password_import_status.borrow_mut() = Some(status);
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn set_extensions_panel_open(&self, open: bool) {
        self.extensions_panel_open.set(open);
        self.mark_all_windows_needs_update();
    }

    // -----------------------------------------------------------------------
    // Bookmarks actions
    // -----------------------------------------------------------------------

    pub(crate) fn toggle_bookmark(&self, url: &str, title: &str) {
        if self.bookmark_store.is_bookmarked(url) {
            if let Err(error) = self.bookmark_store.remove(url) {
                warn!("Could not remove bookmark for {url:?}: {error}");
            }
        } else if let Err(error) = self.bookmark_store.add(url, title, None) {
            warn!("Could not add bookmark for {url:?}: {error}");
        }
        self.bump_bookmarks_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn bookmark_add(&self, url: &str, title: &str) {
        if let Err(error) = self.bookmark_store.add(url, title, None) {
            warn!("Could not add bookmark for {url:?}: {error}");
        }
        self.bump_bookmarks_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn bookmark_remove(&self, url: &str) {
        if let Err(error) = self.bookmark_store.remove(url) {
            warn!("Could not remove bookmark for {url:?}: {error}");
        }
        self.bump_bookmarks_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn bookmark_rename(&self, url: &str, new_title: &str) {
        if let Err(error) = self.bookmark_store.rename(url, new_title) {
            warn!("Could not rename bookmark for {url:?}: {error}");
        }
        self.bump_bookmarks_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn bookmark_move_to_folder(&self, url: &str, folder: &str) {
        if let Err(error) = self.bookmark_store.move_to_folder(url, folder) {
            warn!("Could not move bookmark for {url:?}: {error}");
        }
        self.bump_bookmarks_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn export_bookmarks_html(&self) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        {
            if self.servoshell_preferences.headless {
                return;
            }
            let html = self.bookmark_store.export_html();
            let Some(mut path) = rfd::FileDialog::new()
                .set_title("Exportar favoritos")
                .set_file_name("timpim-bookmarks.html")
                .add_filter("HTML", &["html", "htm"])
                .save_file()
            else {
                return;
            };
            if path.extension().is_none() {
                path.set_extension("html");
            }
            if let Err(error) = std::fs::write(&path, html) {
                warn!(
                    "Could not write exported bookmarks to {}: {error}",
                    path.display()
                );
            } else {
                info!("Exported bookmarks to {}", path.display());
            }
        }
    }

    pub(crate) fn toggle_bookmarks_bar(&self) {
        let mut updated = self.browser_settings();
        updated.show_bookmarks_bar = !updated.show_bookmarks_bar;
        self.apply_settings(updated);
    }

    // -----------------------------------------------------------------------
    // History actions
    // -----------------------------------------------------------------------

    pub(crate) fn history_delete_url(&self, url: &str) {
        if let Err(error) = self.history_store.delete_url(url) {
            warn!("Could not delete history entry {url:?}: {error}");
        }
        self.bump_history_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn history_clear_since(&self, since_ms: u64) {
        if let Err(error) = self.history_store.clear_since(since_ms) {
            warn!("Could not clear history since {since_ms}: {error}");
        }
        self.bump_history_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn history_clear_all(&self) {
        if let Err(error) = self.history_store.clear_all() {
            warn!("Could not clear all history: {error}");
        }
        self.bump_history_generation();
        self.mark_all_windows_needs_update();
    }

    // -----------------------------------------------------------------------
    // Session persistence & recently closed tabs
    // -----------------------------------------------------------------------

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn set_restoring_session(&self, restoring: bool) {
        self.restoring_session.set(restoring);
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn session_restore_windows(&self) -> Vec<SavedWindow> {
        self.session_store.borrow().restore_windows().to_vec()
    }

    pub(crate) fn record_closed_tab_from_webview(
        &self,
        window_is_private: bool,
        webview: &WebView,
    ) {
        let is_private = window_is_private || webview.is_private();
        if is_private {
            return;
        }
        let Some(url) = webview.url() else {
            return;
        };
        let title = webview.page_title().unwrap_or_default();
        self.session_store
            .borrow_mut()
            .record_closed_tab(url.as_str(), &title, false);
    }

    pub(crate) fn pop_closed_tab(&self) -> Option<ClosedTab> {
        self.session_store.borrow_mut().pop_closed_tab()
    }

    pub(crate) fn persist_session_if_non_empty(&self) {
        if self.restoring_session.get() ||
            self.servoshell_preferences.headless ||
            self.servoshell_preferences.webdriver_port.get().is_some() ||
            self.servoshell_preferences.config_dir.is_none()
        {
            return;
        }

        let mut saved_windows = Vec::new();
        for window in self.windows.borrow().iter() {
            if window.is_private() {
                continue;
            }
            let active_id = window.webview_collection().active_id();
            let mut tabs = Vec::new();
            let mut active_tab_index = 0usize;

            for (webview_id, webview) in window.webviews() {
                if webview.is_private() {
                    continue;
                }
                let Some(url) = webview.url() else {
                    continue;
                };
                if !is_persistable_url(url.as_str()) {
                    continue;
                }
                if Some(webview_id) == active_id {
                    active_tab_index = tabs.len();
                }
                tabs.push(SavedTab {
                    url: url.into(),
                    title: webview.page_title().unwrap_or_default(),
                    pinned: false,
                });
            }

            if tabs.is_empty() {
                continue;
            }

            let rect = window.platform_window().window_rect();
            saved_windows.push(SavedWindow {
                tabs,
                active_tab_index,
                width: u32::try_from(rect.width()).ok().filter(|&w| w > 0),
                height: u32::try_from(rect.height()).ok().filter(|&h| h > 0),
            });
        }

        if saved_windows.is_empty() {
            return;
        }

        let mut store = self.session_store.borrow_mut();
        if store.restore_windows() == saved_windows.as_slice() {
            return;
        }
        if let Err(error) = store.save_windows(saved_windows) {
            warn!("Could not persist browser session: {error}");
        }
    }

    // -----------------------------------------------------------------------
    // Downloads actions
    // -----------------------------------------------------------------------

    fn download_wake_callback(&self, is_private: bool) -> Arc<dyn Fn() + Send + Sync> {
        let dirty = if is_private {
            self.private_downloads_dirty.clone()
        } else {
            self.downloads_dirty.clone()
        };
        let waker = self.event_loop_waker.clone_box();
        Arc::new(move || {
            dirty.store(true, Ordering::Release);
            waker.wake();
        })
    }

    /// Start a download. Inline `data:` URLs (including `blob:` URLs resolved by script)
    /// are decoded and written atomically before handing off to the HTTP `DownloadManager`,
    /// returning `false`; HTTP/HTTPS downloads are tracked in the normal or private-session
    /// `DownloadManager` and return `true`.
    pub(crate) fn start_download(
        &self,
        url: Url,
        suggested_filename: Option<String>,
        is_private: bool,
    ) -> bool {
        let downloads_dir = self
            .browser_settings
            .borrow()
            .effective_downloads_dir()
            .unwrap_or_else(default_downloads_dir);
        if url.scheme() == "data" {
            save_data_url_download(url, suggested_filename, downloads_dir);
            return false;
        }
        let wake_cb = Some(self.download_wake_callback(is_private));
        let id = if is_private {
            self.private_download_manager.borrow().start_download(
                url,
                suggested_filename,
                downloads_dir,
                true,
                wake_cb,
            )
        } else {
            self.download_manager.start_download(
                url,
                suggested_filename,
                downloads_dir,
                false,
                wake_cb,
            )
        };
        info!("Started download #{}", id.0);
        self.mark_windows_needs_update_for_privacy(is_private);
        true
    }

    pub(crate) fn download_cancel(&self, id: u64, is_private: bool) {
        if is_private {
            self.private_download_manager
                .borrow()
                .cancel(DownloadId(id));
        } else {
            self.download_manager.cancel(DownloadId(id));
        }
        self.mark_windows_needs_update_for_privacy(is_private);
    }

    pub(crate) fn download_open(&self, id: u64, is_private: bool) {
        let item = if is_private {
            self.private_download_manager.borrow().get(DownloadId(id))
        } else {
            self.download_manager.get(DownloadId(id))
        };
        let Some(item) = item else {
            return;
        };
        if let Err(error) = open_downloaded_file(&item.save_path) {
            warn!(
                "Could not open downloaded file {}: {error}",
                item.save_path.display()
            );
        }
    }

    pub(crate) fn download_reveal(&self, id: u64, is_private: bool) {
        let item = if is_private {
            self.private_download_manager.borrow().get(DownloadId(id))
        } else {
            self.download_manager.get(DownloadId(id))
        };
        let Some(item) = item else {
            return;
        };
        if let Err(error) = reveal_in_file_manager(&item.save_path) {
            warn!(
                "Could not reveal downloaded file {}: {error}",
                item.save_path.display()
            );
        }
    }

    pub(crate) fn download_retry(&self, id: u64, is_private: bool) {
        let item = if is_private {
            self.private_download_manager.borrow().get(DownloadId(id))
        } else {
            self.download_manager.get(DownloadId(id))
        };
        let Some(item) = item else {
            return;
        };
        match Url::parse(&item.url) {
            Ok(url) => {
                self.start_download(url, Some(item.filename), is_private);
            },
            Err(error) => warn!("Could not retry download #{id} with invalid URL: {error}"),
        }
    }

    pub(crate) fn download_remove(&self, id: u64, is_private: bool) {
        if is_private {
            self.private_download_manager
                .borrow()
                .remove(DownloadId(id));
        } else {
            self.download_manager.remove(DownloadId(id));
        }
        self.mark_windows_needs_update_for_privacy(is_private);
    }

    pub(crate) fn download_clear_finished(&self, is_private: bool) {
        if is_private {
            self.private_download_manager.borrow().clear_finished();
        } else {
            self.download_manager.clear_finished();
        }
        self.mark_windows_needs_update_for_privacy(is_private);
    }

    // -----------------------------------------------------------------------
    // Settings, Adblock, Accessibility, Default Browser & Updater
    // -----------------------------------------------------------------------

    fn sync_adblock_cosmetic_stylesheet(&self, enabled: bool) {
        if let Some(existing) = self.adblock_cosmetic_stylesheet.borrow_mut().take() {
            self.user_content_manager.remove_stylesheet(existing);
        }
        if !enabled {
            return;
        }
        let css = servo::adblock::cosmetic_hide_css();
        if css.trim().is_empty() {
            return;
        }
        let sheet = Rc::new(UserStyleSheet::new(
            css,
            Url::parse("about:blank").expect("about:blank is always valid"),
        ));
        self.user_content_manager.add_stylesheet(sheet.clone());
        *self.adblock_cosmetic_stylesheet.borrow_mut() = Some(sheet);
    }

    pub(crate) fn apply_settings(&self, mut settings: BrowserSettings) {
        settings.set_default_zoom_percent(settings.default_zoom_percent);

        self.servo.set_preference(
            "accessibility_enabled",
            PrefValue::Bool(settings.accessibility_enabled),
        );
        self.servo.set_preference(
            "network_adblock_enabled",
            PrefValue::Bool(settings.adblock_enabled),
        );
        self.servo.set_preference(
            "media_hardware_video_decoding_enabled",
            PrefValue::Bool(settings.hardware_video_decode),
        );
        self.servo.set_preference(
            "media_rust_player_enabled",
            PrefValue::Bool(settings.rust_media_player),
        );

        self.sync_adblock_cosmetic_stylesheet(settings.adblock_enabled);

        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        if !settings.accessibility_enabled {
            self.set_accessibility_active(false);
        }

        if let Some(config_dir) = self.servoshell_preferences.config_dir.as_deref() &&
            let Err(error) = settings.save(Some(config_dir))
        {
            warn!("Could not save browser settings: {error}");
        }

        let mcp_enabled = settings.mcp_server_enabled;
        *self.browser_settings.borrow_mut() = settings;
        self.mcp_bridge
            .borrow_mut()
            .set_unix_socket_enabled(mcp_enabled);
        self.notify_active_tab_changed();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn toggle_adblock(&self) {
        let mut settings = self.browser_settings();
        settings.adblock_enabled = !settings.adblock_enabled;
        self.apply_settings(settings);
    }

    pub(crate) fn toggle_adblock_for_host(&self, host: &str) {
        if servo::adblock::is_site_allowed(host) {
            servo::adblock::disallow_site(host);
        } else {
            servo::adblock::allow_site(host);
        }
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn toggle_accessibility(&self) {
        let mut settings = self.browser_settings();
        settings.accessibility_enabled = !settings.accessibility_enabled;
        let enabled = settings.accessibility_enabled;
        self.apply_settings(settings);
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        self.set_accessibility_active(enabled);
        #[cfg(any(target_os = "android", target_env = "ohos"))]
        let _ = enabled;
    }

    pub(crate) fn refresh_default_browser_cached(&self) {
        #[cfg(target_os = "macos")]
        {
            if !self.servoshell_preferences.headless {
                self.default_browser_cached
                    .set(crate::platform::macos::url_handler::is_default_http_browser());
            }
        }
    }

    pub(crate) fn request_set_as_default_browser(&self) {
        #[cfg(target_os = "macos")]
        {
            if self.servoshell_preferences.headless {
                return;
            }
            if let Err(error) =
                crate::platform::macos::url_handler::request_set_as_default_browser()
            {
                warn!(
                    "Could not set timpim as default browser directly ({error}); \
                     opening System Settings"
                );
                let _ = crate::platform::macos::url_handler::open_system_default_browser_settings();
            }
            self.refresh_default_browser_cached();
            self.mark_all_windows_needs_update();
        }
    }

    pub(crate) fn trigger_update_check(&self) {
        if self.servoshell_preferences.headless ||
            self.servoshell_preferences.webdriver_port.get().is_some() ||
            updater::is_shutting_down()
        {
            return;
        }
        {
            let mut status = self
                .update_status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(*status, UpdateStatus::Checking) {
                return;
            }
            *status = UpdateStatus::Checking;
        }
        self.mark_all_windows_needs_update();

        let status_slot = self.update_status.clone();
        let dirty = self.update_status_dirty.clone();
        let waker = self.event_loop_waker.clone_box();
        let spawned = crate::browser::downloads::spawn_background_future(async move {
            let result = updater::check_for_updates(crate::TIMPIM_VERSION).await;
            if !updater::is_shutting_down() {
                *status_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
                dirty.store(true, Ordering::Release);
                waker.wake();
            }
        });

        if let Err(err) = spawned {
            *self
                .update_status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                UpdateStatus::Error(format!("Could not start background runtime for update check: {err}"));
            self.mark_all_windows_needs_update();
        }
    }

    // -----------------------------------------------------------------------
    // Extensions actions
    // -----------------------------------------------------------------------

    fn sync_extensions_to_user_content(&self) {
        self.applied_extensions
            .borrow_mut()
            .sync(&self.extension_manager.borrow(), &self.user_content_manager);
        self.bump_extensions_generation();
        self.mark_all_windows_needs_update();
    }

    pub(crate) fn extension_set_enabled(&self, id: &str, enabled: bool) {
        if let Err(error) = self.extension_manager.borrow_mut().set_enabled(id, enabled) {
            warn!("Could not update extension '{id}' enabled={enabled}: {error}");
            return;
        }
        self.sync_extensions_to_user_content();
    }

    pub(crate) fn extension_uninstall(&self, id: &str) {
        if let Err(error) = self.extension_manager.borrow_mut().uninstall(id) {
            warn!("Could not uninstall extension '{id}': {error}");
            return;
        }
        self.sync_extensions_to_user_content();
    }

    pub(crate) fn extension_install_from_picker(&self) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        {
            if self.servoshell_preferences.headless {
                return;
            }
            #[cfg(target_os = "macos")]
            let picked = rfd::FileDialog::new()
                .set_title("Selecionar extensão MV3 (pasta) ou script (.user.js)")
                .pick_file_or_folder();
            #[cfg(not(target_os = "macos"))]
            let picked = rfd::FileDialog::new()
                .set_title("Selecionar manifest.json ou script (.user.js)")
                .add_filter("Extensão MV3 ou UserScript", &["json", "js"])
                .pick_file();

            let Some(picked_path) = picked else {
                return;
            };
            let install_path = if picked_path.file_name().and_then(|name| name.to_str()) ==
                Some("manifest.json")
            {
                picked_path
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or(picked_path)
            } else {
                picked_path
            };

            let install_result = self
                .extension_manager
                .borrow_mut()
                .install_from_path(&install_path);
            match install_result {
                Ok(ext) => {
                    info!("Installed extension '{}' ({})", ext.name, ext.id);
                    self.sync_extensions_to_user_content();
                },
                Err(error) => {
                    warn!(
                        "Could not install extension from {}: {error}",
                        install_path.display()
                    );
                },
            }
        }
    }

    pub(crate) fn extension_reload_all(&self) {
        self.extension_manager.borrow_mut().reload();
        self.sync_extensions_to_user_content();
    }

    // -----------------------------------------------------------------------
    // Find-in-page helpers
    // -----------------------------------------------------------------------

    pub(crate) fn find_in_page(
        &self,
        window: &Rc<ServoShellWindow>,
        webview: &WebView,
        query: String,
        case_sensitive: bool,
        backwards: bool,
        reset: bool,
    ) {
        let (prev_query, prev_case) = window.find_last_query();
        let prev_webview = window.find_highlighted_webview();
        let (effective_query, effective_case) = if query.is_empty() && !reset {
            if prev_query.is_empty() {
                window.reset_find_state();
                window.set_needs_update();
                window.set_needs_repaint();
                return;
            }
            (prev_query.clone(), prev_case)
        } else {
            (query, case_sensitive)
        };

        if effective_query.is_empty() {
            self.clear_find_in_page(window);
            return;
        }

        window.clear_find_highlights_if_different(Some(webview.id()));

        let needs_rebuild = reset ||
            prev_webview != Some(webview.id()) ||
            prev_query != effective_query ||
            prev_case != effective_case;

        window.set_find_last_query(effective_query.clone(), effective_case);
        window.set_find_highlighted_webview(Some(webview.id()));
        let generation = window.next_find_generation();

        let query_json =
            serde_json::to_string(&effective_query).unwrap_or_else(|_| "\"\"".to_owned());
        let script = format!(
            "(function(q, cs, back, needsRebuild) {{\
                try {{\
                    if (!document.body) return [0, 0];\
                    function unwrapAll() {{\
                        var marks = document.querySelectorAll('mark.__timpim-find-hit');\
                        for (var i = 0; i < marks.length; i++) {{\
                            var m = marks[i];\
                            var p = m.parentNode;\
                            if (!p) continue;\
                            var text = m.textContent || '';\
                            var sp = m.classList.contains('__timpim-find-sp');\
                            var sn = m.classList.contains('__timpim-find-sn');\
                            var prev = m.previousSibling;\
                            var next = m.nextSibling;\
                            if (sp && prev && prev.nodeType === 3) {{\
                                prev.nodeValue = (prev.nodeValue || '') + text;\
                                p.removeChild(m);\
                                if (sn && next && next.nodeType === 3) {{\
                                    prev.nodeValue = (prev.nodeValue || '') + (next.nodeValue || '');\
                                    p.removeChild(next);\
                                }}\
                            }} else if (sn && next && next.nodeType === 3) {{\
                                next.nodeValue = text + (next.nodeValue || '');\
                                p.removeChild(m);\
                            }} else {{\
                                p.replaceChild(document.createTextNode(text), m);\
                            }}\
                        }}\
                    }}\
                    function ensureStyle() {{\
                        if (document.getElementById('__timpim-find-style')) return;\
                        var s = document.createElement('style');\
                        s.id = '__timpim-find-style';\
                        s.textContent = 'mark.__timpim-find-hit{{background:#ffe066!important;color:#111!important;padding:0!important;margin:0!important;border-radius:2px!important;}}mark.__timpim-find-hit.__timpim-find-active{{background:#ff922b!important;color:#111!important;outline:1px solid #d9480f!important;}}';\
                        (document.head || document.documentElement).appendChild(s);\
                    }}\
                    var hits = needsRebuild ? [] : Array.prototype.slice.call(document.querySelectorAll('mark.__timpim-find-hit'));\
                    var activeIdx = -1;\
                    if (needsRebuild || !hits.length) {{\
                        unwrapAll();\
                        ensureStyle();\
                        var needle = cs ? q : q.toLowerCase();\
                        var nlen = needle.length;\
                        if (!nlen) return [0, 0];\
                        var skip = {{\
                            SCRIPT:1, STYLE:1, NOSCRIPT:1, TEXTAREA:1, IFRAME:1, TEMPLATE:1,\
                            SELECT:1, OPTION:1, OPTGROUP:1, INPUT:1, OBJECT:1, EMBED:1,\
                            AUDIO:1, VIDEO:1, CANVAS:1, SVG:1, MATH:1\
                        }};\
                        var walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);\
                        var nodes = [];\
                        var node;\
                        while ((node = walker.nextNode())) {{\
                            var p = node.parentElement;\
                            if (!p) continue;\
                            if (p.namespaceURI !== 'http://www.w3.org/1999/xhtml') continue;\
                            if (skip[p.tagName] || p.isContentEditable) continue;\
                            if (p.closest && p.closest('[contenteditable]:not([contenteditable=\"false\"]), select, option')) continue;\
                            if (p.classList && p.classList.contains('__timpim-find-hit')) continue;\
                            var val = node.nodeValue;\
                            if (!val) continue;\
                            var hay = cs ? val : val.toLowerCase();\
                            if (hay.indexOf(needle) !== -1) nodes.push(node);\
                        }}\
                        hits = [];\
                        var maxHits = 2000;\
                        for (var ni = 0; ni < nodes.length && hits.length < maxHits; ni++) {{\
                            var tn = nodes[ni];\
                            var txt = tn.nodeValue || '';\
                            var hay = cs ? txt : txt.toLowerCase();\
                            var matches = [];\
                            if (cs || hay.length === txt.length) {{\
                                var pos = 0;\
                                var idx = hay.indexOf(needle, pos);\
                                while (idx !== -1 && hits.length + matches.length < maxHits) {{\
                                    matches.push([idx, idx + nlen]);\
                                    pos = idx + nlen;\
                                    idx = hay.indexOf(needle, pos);\
                                }}\
                            }} else {{\
                                var map = [];\
                                var fold = '';\
                                for (var ci = 0; ci < txt.length; ) {{\
                                    var cp = txt.codePointAt(ci);\
                                    var chLen = cp > 0xFFFF ? 2 : 1;\
                                    var low = txt.slice(ci, ci + chLen).toLowerCase();\
                                    for (var k = 0; k < low.length; k++) map.push(ci);\
                                    fold += low;\
                                    ci += chLen;\
                                }}\
                                map.push(txt.length);\
                                var fpos = 0;\
                                var lastOrigEnd = 0;\
                                var fidx = fold.indexOf(needle, fpos);\
                                while (fidx !== -1 && hits.length + matches.length < maxHits) {{\
                                    var fend = fidx + nlen;\
                                    while (fend < fold.length && map[fend] === map[fend - 1]) fend++;\
                                    var origStart = map[fidx];\
                                    var origEnd = map[fend];\
                                    if (origStart >= lastOrigEnd && origEnd > origStart) {{\
                                        matches.push([origStart, origEnd]);\
                                        lastOrigEnd = origEnd;\
                                    }}\
                                    fpos = fend > fidx ? fend : fidx + 1;\
                                    fidx = fold.indexOf(needle, fpos);\
                                }}\
                            }}\
                            if (!matches.length) continue;\
                            var parent = tn.parentNode;\
                            if (!parent) continue;\
                            var origPos = 0;\
                            var firstStart = matches[0][0];\
                            var frag = document.createDocumentFragment();\
                            var reusedTn = false;\
                            if (firstStart > 0) {{\
                                tn.nodeValue = txt.slice(0, firstStart);\
                                origPos = firstStart;\
                                reusedTn = true;\
                            }}\
                            for (var mi = 0; mi < matches.length; mi++) {{\
                                var mStart = matches[mi][0];\
                                var mEnd = matches[mi][1];\
                                if (mStart > origPos) frag.appendChild(document.createTextNode(txt.slice(origPos, mStart)));\
                                var sp = (mi > 0) || (firstStart > 0);\
                                var sn = (mi === matches.length - 1 && mEnd < txt.length) || (mi < matches.length - 1 && matches[mi + 1][0] > mEnd);\
                                var mark = document.createElement('mark');\
                                mark.className = '__timpim-find-hit' + (sp ? ' __timpim-find-sp' : '') + (sn ? ' __timpim-find-sn' : '');\
                                mark.textContent = txt.slice(mStart, mEnd);\
                                frag.appendChild(mark);\
                                hits.push(mark);\
                                origPos = mEnd;\
                            }}\
                            if (origPos < txt.length) {{\
                                if (!reusedTn) {{\
                                    tn.nodeValue = txt.slice(origPos);\
                                    parent.insertBefore(frag, tn);\
                                    reusedTn = true;\
                                }} else {{\
                                    frag.appendChild(document.createTextNode(txt.slice(origPos)));\
                                }}\
                            }}\
                            if (reusedTn) {{\
                                if (firstStart > 0) parent.insertBefore(frag, tn.nextSibling);\
                            }} else {{\
                                parent.replaceChild(frag, tn);\
                            }}\
                        }}\
                        activeIdx = hits.length ? (back ? hits.length - 1 : 0) : -1;\
                    }} else {{\
                        for (var hi = 0; hi < hits.length; hi++) {{\
                            if (hits[hi].classList.contains('__timpim-find-active')) {{\
                                activeIdx = hi;\
                                hits[hi].classList.remove('__timpim-find-active');\
                                break;\
                            }}\
                        }}\
                        activeIdx = activeIdx < 0 ? (back ? hits.length - 1 : 0) : (activeIdx + (back ? -1 : 1) + hits.length) % hits.length;\
                    }}\
                    if (hits.length && activeIdx >= 0) {{\
                        var active = hits[activeIdx];\
                        active.classList.add('__timpim-find-active');\
                        try {{ active.scrollIntoView({{ block: 'center', inline: 'nearest' }}); }} catch (_) {{}}\
                        return [activeIdx + 1, hits.length];\
                    }}\
                    return [0, 0];\
                }} catch (_) {{ return [0, 0]; }}\
            }})({query_json}, {effective_case}, {backwards}, {needs_rebuild})"
        );

        let counts = window.find_match_counts_cell();
        let gen_cell = window.find_request_generation_cell();
        let window_clone = window.clone();
        webview.evaluate_javascript(script, move |result| {
            if gen_cell.get() != generation {
                return;
            }
            let parsed = match result {
                Ok(JSValue::Array(items)) if items.len() == 2 => match (&items[0], &items[1]) {
                    (JSValue::Number(active), JSValue::Number(total)) => {
                        ((*active).max(0.0) as usize, (*total).max(0.0) as usize)
                    },
                    _ => (0, 0),
                },
                _ => (0, 0),
            };
            counts.set(parsed);
            window_clone.set_needs_update();
            window_clone.set_needs_repaint();
        });
    }

    pub(crate) fn clear_find_in_page(&self, window: &Rc<ServoShellWindow>) {
        if let Some(highlighted_id) = window.find_highlighted_webview() &&
            let Some(webview) = window.webview_by_id(highlighted_id)
        {
            webview.evaluate_javascript(CLEAR_FIND_IN_PAGE_JS, |_| {});
        }
        window.reset_find_state();
        window.set_needs_update();
        window.set_needs_repaint();
    }

    /// Open an externally delivered URL (e.g. macOS `kAEGetURL`) in a new tab of a
    /// non-private window, creating a new non-private window if only private windows exist.
    #[cfg(not(any(target_os = "android", target_env = "ohos")))]
    pub(crate) fn open_external_url(
        self: &Rc<Self>,
        url: Url,
        create_platform_window: &dyn Fn(Url) -> Rc<dyn PlatformWindow>,
    ) {
        let target_window = self
            .focused_window()
            .filter(|window| !window.is_private())
            .or_else(|| {
                self.windows
                    .borrow()
                    .iter()
                    .find(|window| !window.is_private())
                    .cloned()
            });

        if let Some(window) = target_window {
            window.create_and_activate_toplevel_webview(
                self.clone(),
                TopLevelWebViewCreationRequest::WithUrl(url),
            );
            self.persist_session_if_non_empty();
        } else {
            let platform_window = create_platform_window(url.clone());
            self.open_window_with_privacy(
                platform_window,
                TopLevelWebViewCreationRequest::WithUrl(url),
                false,
            );
        }
    }

    /// Spins the internal application event loop.
    ///
    /// - Notifies Servo about incoming gamepad events
    /// - Spin the Servo event loop, which will update Servo's embedding layer and trigger
    ///   delegate methods.
    ///
    /// Returns true if the event loop should continue spinning and false if it should exit.
    pub(crate) fn spin_event_loop(
        self: &Rc<Self>,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) -> bool {
        self.handle_webdriver_messages(create_platform_window);

        self.servo.spin_event_loop();

        if self.biometric_reveal_dirty.swap(false, Ordering::AcqRel) {
            self.poll_pending_biometric_reveal();
        }

        if self.downloads_dirty.swap(false, Ordering::AcqRel) {
            self.mark_windows_needs_update_for_privacy(false);
        }

        if self.private_downloads_dirty.swap(false, Ordering::AcqRel) {
            self.mark_windows_needs_update_for_privacy(true);
        }

        if self.update_status_dirty.swap(false, Ordering::AcqRel) {
            self.mark_all_windows_needs_update();
        }

        self.pump_timpim_ai_events(create_platform_window);
        self.pump_mcp_invocations(create_platform_window);

        if self.servoshell_preferences.mcp_mode && self.mcp_bridge.borrow().is_stdio_eof() {
            self.schedule_exit();
        }

        for window in self.windows.borrow().iter() {
            window.update_and_request_repaint_if_necessary(self);
        }

        // Only clone the window list when at least one window has queued interface commands.
        if self
            .windows
            .borrow()
            .iter()
            .any(|window| window.has_pending_commands())
        {
            let windows: Vec<_> = self.windows.borrow().iter().cloned().collect();
            for window in windows {
                window.handle_interface_commands(self, create_platform_window);
            }
        }

        if self.servoshell_preferences.exit_after_stable_image && self.achieved_stable_image.get() {
            self.schedule_exit();
        }

        self.close_empty_windows();
        self.notify_active_tab_changed();

        // Run a second update/repaint pass after interface commands so newly queued chrome
        // updates (panel toggles, Find-in-Page, downloads, password prompts, tab switches)
        // trigger a redraw immediately instead of parking in `ControlFlow::Wait`.
        for window in self.windows.borrow().iter() {
            window.update_and_request_repaint_if_necessary(self);
        }

        // When no more windows are open, exit the application. Do not do this when
        // running WebDriver or headless standalone MCP, which expect to keep running
        // even if all tabs/windows are temporarily closed.
        if self.servoshell_preferences.webdriver_port.get().is_none()
            && !(self.servoshell_preferences.mcp_mode && self.servoshell_preferences.headless)
            && self.windows.borrow().is_empty()
        {
            self.schedule_exit()
        }

        // Wait for the check, so that `-x` does not cut it off.
        #[cfg(feature = "storage-sql-conformance")]
        if self.exit_scheduled.get() &&
            let Some(check) = self.storage_sql_check.take() &&
            check.join().is_err()
        {
            error!("The storage SQL conformance check panicked");
        }

        !self.exit_scheduled.get()
    }

    fn maybe_window_for_webview(&self, webview: &WebView) -> Option<Rc<ServoShellWindow>> {
        // Look up the ServoShellWindow by RenderingContext. This method can be called while a
        // WebView is being constructed, which means that it may not fully be associated with a
        // ServoShellWindow yet.
        let rendering_context = webview.rendering_context();
        self.windows()
            .iter()
            .find(|window| {
                Rc::ptr_eq(
                    &window.platform_window().rendering_context(),
                    &rendering_context,
                )
            })
            .cloned()
    }

    pub(crate) fn window_for_webview(&self, webview: &WebView) -> Rc<ServoShellWindow> {
        self.maybe_window_for_webview(webview)
            .unwrap_or_else(|| panic!("Looking for unexpected WebView: {:?}", webview.id()))
    }

    pub(crate) fn platform_window_for_webview(&self, webview: &WebView) -> Rc<dyn PlatformWindow> {
        self.window_for_webview(webview).platform_window()
    }

    fn maybe_platform_window_for_webview(
        &self,
        webview: &WebView,
    ) -> Option<Rc<dyn PlatformWindow>> {
        self.maybe_window_for_webview(webview)
            .map(|window| window.platform_window())
    }

    /// If we are exiting after achieving a stable image or we want to save the display of the
    /// [`WebView`] to an image file, request a screenshot of the [`WebView`].
    fn maybe_request_screenshot(&self, webview: WebView) {
        let output_path = self.servoshell_preferences.output_image_path.clone();
        if !self.servoshell_preferences.exit_after_stable_image && output_path.is_none() {
            return;
        }

        // Never request more than a single screenshot for now.
        let achieved_stable_image = self.achieved_stable_image.clone();
        if achieved_stable_image.get() {
            return;
        }

        webview.take_screenshot(None, move |image| {
            achieved_stable_image.set(true);

            let Some(output_path) = output_path else {
                return;
            };

            let image = match image {
                Ok(image) => image,
                Err(error) => {
                    error!("Could not take screenshot: {error:?}");
                    return;
                },
            };

            let image_format = ImageFormat::from_path(&output_path).unwrap_or(ImageFormat::Png);
            if let Err(error) =
                DynamicImage::ImageRgba8(image).save_with_format(output_path, image_format)
            {
                error!("Failed to save screenshot: {error}.");
            }
        });
    }

    pub(crate) fn set_load_status_sender(
        &self,
        webview_id: WebViewId,
        sender: GenericSender<WebDriverLoadStatusMessage>,
    ) {
        self.webdriver_senders
            .borrow_mut()
            .load_status_senders
            .insert(webview_id, sender);
    }

    pub(crate) fn remove_load_status_sender(&self, webview_id: WebViewId) {
        let mut senders = self.webdriver_senders.borrow_mut();
        senders.load_status_senders.remove(&webview_id);
        if senders.load_status_senders.is_empty() {
            senders.load_status_senders.shrink_to_fit();
        }
    }

    fn set_script_command_interrupt_sender(
        &self,
        sender: Option<GenericSender<WebDriverJSResult>>,
    ) {
        self.webdriver_senders
            .borrow_mut()
            .script_evaluation_interrupt_sender = sender;
    }

    pub(crate) fn handle_webdriver_input_event(
        &self,
        webview_id: WebViewId,
        input_event: InputEvent,
        response_sender: Option<Sender<()>>,
    ) {
        if let Some(webview) = self.webview_by_id(webview_id) {
            let event_id = webview.notify_input_event(input_event);
            if let Some(response_sender) = response_sender {
                self.pending_webdriver_events
                    .borrow_mut()
                    .insert(event_id, (webview_id, response_sender));
            }
        } else {
            error!("Could not find WebView ({webview_id:?}) for WebDriver event: {input_event:?}");
        };
    }

    pub(crate) fn handle_webdriver_screenshot(
        &self,
        webview_id: WebViewId,
        rect: Option<Rect<f32, CSSPixel>>,
        result_sender: Sender<Result<RgbaImage, ScreenshotCaptureError>>,
    ) {
        if let Some(webview) = self.webview_by_id(webview_id) {
            let rect = rect.map(|rect| rect.to_box2d().into());
            webview.take_screenshot(rect, move |result| {
                if let Err(error) = result_sender.send(result) {
                    warn!("Failed to send response to TakeScreenshot: {error}");
                }
            });
        } else if let Err(error) =
            result_sender.send(Err(ScreenshotCaptureError::WebViewDoesNotExist))
        {
            error!("Failed to send response to TakeScreenshot: {error}");
        }
    }

    pub(crate) fn handle_webdriver_script_command(&self, script_command: &WebDriverScriptCommand) {
        match script_command {
            WebDriverScriptCommand::ExecuteScriptWithCallback(_webview_id, response_sender) => {
                // Give embedder a chance to interrupt the script command.
                // Webdriver only handles 1 script command at a time, so we can
                // safely set a new interrupt sender and remove the previous one here.
                self.set_script_command_interrupt_sender(Some(response_sender.clone()));
            },
            _ => {
                self.set_script_command_interrupt_sender(None);
            },
        }
    }

    pub(crate) fn handle_webdriver_load_url(&self, webview_id: WebViewId, url: Url) {
        let Some(webview) = self.webview_by_id(webview_id) else {
            return;
        };

        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.dismiss_embedder_controls_for_webview(webview_id);
        }

        info!("Loading URL in webview {}: {}", webview_id, url);
        webview.load(url);
    }

    #[cfg(all(
        feature = "gamepad",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    pub(crate) fn handle_gamepad_events(
        &self,
        event: Event,
        gamepad_name: String,
        gamepad_index: GamepadIndex,
    ) {
        let Some(gamepad_delegate) = self.gamepad_delegate.as_ref() else {
            return;
        };
        let Some(active_webview) = self
            .focused_window()
            .and_then(|window| window.active_webview())
        else {
            return;
        };
        gamepad_delegate.handle_gamepad_events(event, gamepad_name, gamepad_index, active_webview);
    }

    /// Interrupt any ongoing WebDriver-based script evaluation.
    ///
    /// From <https://w3c.github.io/webdriver/#dfn-execute-a-function-body>:
    /// > The rules to execute a function body are as follows. The algorithm returns
    /// > an ECMAScript completion record.
    /// >
    /// > If at any point during the algorithm a user prompt appears, immediately return
    /// > Completion { Type: normal, Value: null, Target: empty }, but continue to run the
    /// >  other steps of this algorithm in parallel.
    fn interrupt_webdriver_script_evaluation(&self) {
        if let Some(sender) = &self
            .webdriver_senders
            .borrow()
            .script_evaluation_interrupt_sender
        {
            sender.send(Ok(JSValue::Null)).unwrap_or_else(|err| {
                info!(
                    "Notify dialog appear failed. Maybe the channel to webdriver is closed: {err}"
                );
            });
        }
    }

    #[cfg(not(any(target_os = "android", target_env = "ohos")))]
    pub(crate) fn set_accessibility_active(&self, active: bool) {
        let was_active = self.accessibility_active.replace(active);
        if active == was_active {
            return;
        }

        for window in self.windows().iter() {
            window.set_accessibility_active(active);
        }
    }

    pub(crate) fn accessibility_active(&self) -> bool {
        self.accessibility_active.get()
    }

    // -----------------------------------------------------------------------
    // Timpim AI WebSocket bridge & 14 browser__* tool executors
    // -----------------------------------------------------------------------

    /// Shut down the active `TimpimWsClient` and global Timpim AI WS registry cleanly.
    pub(crate) fn shutdown_timpim_ai(&self) {
        let (client, pending_calls) = {
            let mut bridge = self.timpim_ai.borrow_mut();
            let mut pending: Vec<String> = bridge
                .pending_remote_calls
                .drain()
                .map(|(id, _)| id)
                .collect();
            pending.extend(bridge.drain_in_flight_tools());
            bridge.local_sidebar_turn_active = false;
            bridge.active_local_message_id = None;
            (bridge.client.take(), pending)
        };
        if let Some(ws) = client {
            for call_id in pending_calls {
                let _ = ws.send_tool_result(
                    call_id,
                    format_tool_error("browser_shutting_down", "Browser is shutting down"),
                );
            }
            ws.shutdown();
        }
        timpim_ws::shutdown();
    }

    /// Return the currently active browser window (preferring OS-focused window, then
    /// the most recently focused open window, then the newest open window).
    fn active_browser_window(&self) -> Option<Rc<ServoShellWindow>> {
        if let Some(focused) = self.focused_window() {
            return Some(focused);
        }
        let open_windows = self.windows.borrow();
        if let Some(last_active) = self
            .last_active_window
            .borrow()
            .as_ref()
            .and_then(Weak::upgrade)
            && open_windows.iter().any(|w| Rc::ptr_eq(w, &last_active))
        {
            return Some(last_active);
        }
        open_windows.last().cloned()
    }

    /// Build the strictly sanitized `ActiveTabContext` for `browser_state` (`None` if
    /// active tab is private, blank, or non-`http(s)`).
    pub(crate) fn active_non_private_tab_context(&self) -> Option<ActiveTabContext> {
        let window = self.active_browser_window()?;
        if window.is_private() {
            return None;
        }
        let webview = window.active_webview()?;
        if webview.is_private() {
            return None;
        }
        let url = webview.url()?;
        let tab_id = format_tab_id(webview.id());
        let title = webview.page_title().unwrap_or_default();
        timpim_ws::sanitize_active_tab(&tab_id, &title, url.as_str(), false)
    }

    /// Notify `TimpimWsClient` whenever the active tab's presence/title/URL/privacy
    /// or `timpim_ai_allow_remote_tools` changes (no-op if unchanged).
    pub(crate) fn notify_active_tab_changed(&self) {
        let active_tab = self.active_non_private_tab_context();
        let allow_remote = self.browser_settings.borrow().timpim_ai_allow_remote_tools;
        self.timpim_ai
            .borrow_mut()
            .sync_state_if_changed(active_tab, allow_remote);
    }

    fn resolve_target_tab(
        &self,
        tab_id: Option<&str>,
    ) -> Result<(Rc<ServoShellWindow>, WebView), (String, String)> {
        if let Some(requested_id) = tab_id {
            let trimmed = requested_id.trim();
            for window in self.windows.borrow().iter() {
                for (id, webview) in window.webviews() {
                    if format_tab_id(id) == trimmed {
                        return Ok((window.clone(), webview));
                    }
                }
            }
            return Err((
                "tab_not_found".to_owned(),
                format!("Nenhuma aba aberta encontrada com id '{trimmed}'."),
            ));
        }

        let Some(window) = self.active_browser_window() else {
            return Err((
                "no_active_tab".to_owned(),
                "Nenhuma janela do navegador está aberta.".to_owned(),
            ));
        };
        let Some(webview) = window.active_webview() else {
            return Err((
                "no_active_tab".to_owned(),
                "Nenhuma aba ativa encontrada na janela atual.".to_owned(),
            ));
        };
        Ok((window, webview))
    }

    fn find_non_private_window(&self) -> Option<Rc<ServoShellWindow>> {
        self.active_browser_window()
            .filter(|window| !window.is_private())
            .or_else(|| {
                self.windows
                    .borrow()
                    .iter()
                    .find(|window| !window.is_private())
                    .cloned()
            })
    }

    /// Snapshot `(connection_state, remote_browsers_count, has_session_token, has_persisted_token)`
    /// for UI sync.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn timpim_ai_ui_snapshot(&self) -> (ConnectionState, usize, bool, bool) {
        let bridge = self.timpim_ai.borrow();
        (
            bridge.connection_state.clone(),
            bridge.remote_browsers_count,
            bridge.has_token,
            bridge.has_persisted_token,
        )
    }

    /// Drain Timpim AI UI events newer than `*since_seq` without removing them for other windows.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn drain_timpim_ai_ui_events(&self, since_seq: &mut u64) -> Vec<AiUiEvent> {
        self.timpim_ai.borrow().drain_ui_events_since(since_seq)
    }

    /// Send a chat turn from the browser AI sidebar (`MessageDTO` with `deltaFrames: true`).
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn send_timpim_ai_chat(
        &self,
        question: String,
        include_active_tab: bool,
        enable_web_search: bool,
        last_messages: Vec<ChatHistoryMessage>,
    ) -> Option<String> {
        let trimmed = question.trim();
        if trimmed.is_empty() {
            return None;
        }
        let user_question = trimmed.to_owned();
        let active_ctx = if include_active_tab {
            self.active_non_private_tab_context()
        } else {
            None
        };
        let wire_question = format_ai_chat_wire_question(&user_question, active_ctx.as_ref());

        let mut bridge = self.timpim_ai.borrow_mut();
        let user_msg_id = bridge.next_message_id("user");
        let turn_msg_id = bridge.next_message_id("msg");
        bridge.push_ui_event(AiUiEvent::UserMessage {
            id: user_msg_id,
            content: user_question,
        });

        let Some(client) = bridge.client.clone() else {
            bridge.local_sidebar_turn_active = false;
            bridge.active_local_message_id = None;
            bridge.push_ui_event(AiUiEvent::ServerError {
                message: "Cliente Timpim AI não está inicializado.".to_owned(),
                turn_stopped: true,
            });
            self.mark_all_windows_needs_update();
            return None;
        };

        bridge.local_sidebar_turn_active = true;
        bridge.active_local_message_id = Some(turn_msg_id.clone());
        drop(bridge);

        if let Err(err) = client.send_chat(
            wire_question,
            Some("timpim-sidebar-1".to_owned()),
            Some(turn_msg_id.clone()),
            last_messages,
            Some("auto:best".to_owned()),
            enable_web_search,
            timpim_tool_schemas(),
        ) {
            let mut bridge = self.timpim_ai.borrow_mut();
            bridge.local_sidebar_turn_active = false;
            bridge.active_local_message_id = None;
            bridge.push_ui_event(AiUiEvent::ServerError {
                message: format!("Falha ao enviar mensagem: {err}"),
                turn_stopped: true,
            });
            self.mark_all_windows_needs_update();
            return None;
        }

        self.mark_all_windows_needs_update();
        Some(turn_msg_id)
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn stop_timpim_ai_generation(&self) {
        let mut bridge = self.timpim_ai.borrow_mut();
        bridge.local_sidebar_turn_active = false;
        bridge.active_local_message_id = None;
        if let Some(client) = &bridge.client {
            let _ = client.stop_message();
        }
        self.mark_all_windows_needs_update();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn clear_timpim_ai_chat(&self) {
        self.timpim_ai
            .borrow_mut()
            .push_ui_event(AiUiEvent::ClearChat);
        self.mark_all_windows_needs_update();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn connect_timpim_ai_with_token(
        &self,
        token: String,
        env_key: &str,
        custom_url: String,
    ) -> bool {
        let Some(normalized) = timpim_ws::normalize_bearer_token(&token) else {
            let mut bridge = self.timpim_ai.borrow_mut();
            bridge.push_ui_event(AiUiEvent::ServerError {
                message: "Token inválido ou vazio.".to_owned(),
                turn_stopped: false,
            });
            self.mark_all_windows_needs_update();
            return false;
        };

        let mut updated = self.browser_settings();
        updated.timpim_ai_environment = env_key.to_owned();
        updated.timpim_ai_custom_ws_url = custom_url;
        let ws_env = updated.timpim_ai_ws_environment();
        self.apply_settings(updated);

        let persisted = match self
            .with_password_vault(|vault| timpim_ws::save_token_to_vault(vault, &normalized))
        {
            Some(Ok(())) => true,
            Some(Err(err)) => {
                warn!("Could not persist Timpim AI token in password vault: {err}");
                false
            },
            None => {
                warn!(
                    "Password vault unavailable; Timpim AI token will stay in memory for this session"
                );
                false
            },
        };

        let mut bridge = self.timpim_ai.borrow_mut();
        bridge.has_token = true;
        bridge.has_persisted_token = persisted;
        bridge.env_token = Some(normalized.clone());
        bridge.invalidate_last_pushed_state();
        if let Some(client) = &bridge.client {
            let _ = client.set_environment_and_token(ws_env, Some(normalized));
        }
        drop(bridge);
        self.notify_active_tab_changed();
        self.mark_all_windows_needs_update();
        true
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn reconnect_timpim_ai(&self) {
        let mut restored_token = self.timpim_ai.borrow().env_token.clone();
        let mut loaded_from_vault = false;
        if restored_token.is_none()
            && self.password_vault_exists()
            && let Some(Some(vault_token)) = self
                .with_password_vault(|vault| timpim_ws::load_token_from_vault(vault).ok().flatten())
        {
            restored_token = Some(vault_token);
            loaded_from_vault = true;
        }
        let ws_env = self.browser_settings.borrow().timpim_ai_ws_environment();
        let mut bridge = self.timpim_ai.borrow_mut();
        bridge.has_token = restored_token.is_some();
        if loaded_from_vault {
            bridge.has_persisted_token = true;
        }
        if let Some(client) = &bridge.client {
            if let Some(token) = restored_token {
                let _ = client.set_environment_and_token(ws_env, Some(token));
            } else {
                let _ = client.reconnect_now();
            }
        }
        self.mark_all_windows_needs_update();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn disconnect_timpim_ai(&self) {
        let mut bridge = self.timpim_ai.borrow_mut();
        bridge.local_sidebar_turn_active = false;
        bridge.active_local_message_id = None;
        if let Some(client) = &bridge.client {
            let _ = client.set_token(None);
        }
        self.mark_all_windows_needs_update();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn clear_timpim_ai_token(&self) {
        let cleared_vault = if self.password_vault_exists() {
            match self.with_password_vault(timpim_ws::clear_token_from_vault) {
                Some(Ok(_)) => true,
                Some(Err(err)) => {
                    warn!("Could not clear Timpim AI token from password vault: {err}");
                    false
                },
                None => false,
            }
        } else {
            true
        };
        let mut bridge = self.timpim_ai.borrow_mut();
        bridge.has_token = false;
        if cleared_vault {
            bridge.has_persisted_token = false;
        }
        bridge.env_token = None;
        bridge.local_sidebar_turn_active = false;
        bridge.active_local_message_id = None;
        if let Some(client) = &bridge.client {
            let _ = client.set_token(None);
        }
        self.mark_all_windows_needs_update();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn update_timpim_ai_environment_settings(&self, env_key: &str, custom_url: String) {
        let mut updated = self.browser_settings();
        updated.timpim_ai_environment = env_key.to_owned();
        updated.timpim_ai_custom_ws_url = custom_url;
        self.apply_settings(updated);
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn set_timpim_ai_environment(&self, env_key: &str, custom_url: String) {
        let mut updated = self.browser_settings();
        updated.timpim_ai_environment = env_key.to_owned();
        updated.timpim_ai_custom_ws_url = custom_url;
        let ws_env = updated.timpim_ai_ws_environment();
        let should_push_env = match &ws_env {
            TimpimAiEnvironment::Custom(raw) => !raw.trim().is_empty(),
            _ => true,
        };
        self.apply_settings(updated);

        if should_push_env && let Some(client) = &self.timpim_ai.borrow().client {
            let _ = client.set_environment(ws_env);
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn set_timpim_ai_allow_remote_tools(&self, allow: bool) {
        let mut updated = self.browser_settings();
        updated.timpim_ai_allow_remote_tools = allow;
        self.apply_settings(updated);
    }

    pub(crate) fn resolve_remote_tool_approval(
        self: &Rc<Self>,
        call_id: &str,
        approved: bool,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let (pending, client) = {
            let mut bridge = self.timpim_ai.borrow_mut();
            let removed = bridge.pending_remote_calls.remove(call_id);
            if removed.is_some() {
                bridge.push_ui_event(AiUiEvent::RemoteApprovalResolved {
                    call_id: call_id.to_owned(),
                });
            }
            (removed, bridge.client.clone())
        };

        let Some(pending) = pending else {
            return;
        };
        let Some(ai_ws) = client else {
            return;
        };

        if approved {
            let activity_id = {
                let mut bridge = self.timpim_ai.borrow_mut();
                let id = bridge.next_message_id("tool");
                bridge.push_ui_event(AiUiEvent::ToolActivity {
                    id: id.clone(),
                    tool_name: pending.tool.tool_name().to_owned(),
                    summary: describe_tool_for_confirmation(&pending.tool),
                });
                id
            };
            let _ = activity_id;
            self.execute_parsed_browser_tool(
                &ai_ws,
                call_id.to_owned(),
                pending.tool,
                create_platform_window,
            );
        } else {
            let _ = ai_ws.send_tool_result(
                call_id,
                format_tool_error("user_denied", "Ação remota recusada pelo usuário."),
            );
        }
        self.mark_all_windows_needs_update();
    }

    fn pump_timpim_ai_events(
        self: &Rc<Self>,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        const MAX_AI_EVENTS_PER_TICK: usize = 64;

        let client = self.timpim_ai.borrow().client.clone();
        let mut ui_changed = false;
        let mut tool_requests = Vec::new();
        let mut processed_events = 0usize;

        if let Some(ai_ws) = client.as_ref() {
            while processed_events < MAX_AI_EVENTS_PER_TICK {
                let Some(event) = ai_ws.try_recv_event() else {
                    break;
                };
                processed_events += 1;
                match event {
                    TimpimWsEvent::StateChanged(next_state) => {
                        let mut bridge = self.timpim_ai.borrow_mut();
                        bridge.connection_state = next_state.clone();
                        if matches!(
                            next_state,
                            ConnectionState::AuthRequired { .. }
                                | ConnectionState::Disconnected
                                | ConnectionState::Stopped
                        ) {
                            bridge.local_sidebar_turn_active = false;
                            bridge.active_local_message_id = None;
                        }
                        if next_state.is_connected() {
                            bridge.invalidate_last_pushed_state();
                        }
                        ui_changed = true;
                    },
                    TimpimWsEvent::AuthRequired { .. } => {
                        let mut bridge = self.timpim_ai.borrow_mut();
                        bridge.local_sidebar_turn_active = false;
                        bridge.active_local_message_id = None;
                        ui_changed = true;
                    },
                    TimpimWsEvent::Welcome(_) => {
                        let mut bridge = self.timpim_ai.borrow_mut();
                        bridge.invalidate_last_pushed_state();
                        ui_changed = true;
                    },
                    TimpimWsEvent::Presence(presence) => {
                        let count = presence.count.max(presence.browsers.len());
                        self.timpim_ai.borrow_mut().remote_browsers_count = count;
                        ui_changed = true;
                    },
                    TimpimWsEvent::ChatStatus {
                        message_id,
                        content,
                        ..
                    } => {
                        self.timpim_ai
                            .borrow_mut()
                            .push_ui_event(AiUiEvent::ChatStatus {
                                message_id,
                                content,
                            });
                        ui_changed = true;
                    },
                    TimpimWsEvent::ChatDelta {
                        message_id,
                        delta,
                        model,
                        is_cumulative,
                        ..
                    } => {
                        self.timpim_ai
                            .borrow_mut()
                            .push_ui_event(AiUiEvent::ChatDelta {
                                message_id,
                                delta,
                                model,
                                is_cumulative,
                            });
                        ui_changed = true;
                    },
                    TimpimWsEvent::ChatEnd { message_id, .. } => {
                        let mut bridge = self.timpim_ai.borrow_mut();
                        bridge.local_sidebar_turn_active = false;
                        bridge.active_local_message_id = None;
                        bridge.push_ui_event(AiUiEvent::ChatEnd { message_id });
                        ui_changed = true;
                    },
                    TimpimWsEvent::SearchProgress {
                        message_id, phase, ..
                    } => {
                        self.timpim_ai
                            .borrow_mut()
                            .push_ui_event(AiUiEvent::SearchProgress { message_id, phase });
                        ui_changed = true;
                    },
                    TimpimWsEvent::ServerError {
                        message,
                        content,
                        turn_stopped,
                        ..
                    } => {
                        let display_msg = if !message.trim().is_empty() {
                            message
                        } else {
                            content
                        };
                        let mut bridge = self.timpim_ai.borrow_mut();
                        bridge.local_sidebar_turn_active = false;
                        bridge.active_local_message_id = None;
                        bridge.push_ui_event(AiUiEvent::ServerError {
                            message: display_msg,
                            turn_stopped,
                        });
                        ui_changed = true;
                    },
                    TimpimWsEvent::Disconnected { reason } => {
                        let mut bridge = self.timpim_ai.borrow_mut();
                        let was_turn_active = bridge.local_sidebar_turn_active;
                        bridge.local_sidebar_turn_active = false;
                        bridge.active_local_message_id = None;
                        if was_turn_active {
                            bridge.push_ui_event(AiUiEvent::ServerError {
                                message: format!("Conexão interrompida: {reason}"),
                                turn_stopped: true,
                            });
                        }
                        ui_changed = true;
                    },
                    TimpimWsEvent::ToolCallRequest(req) => {
                        tool_requests.push(req);
                    },
                }
            }

            for req in tool_requests {
                self.dispatch_timpim_tool_request(ai_ws, req, create_platform_window);
                ui_changed = true;
            }
            if processed_events == MAX_AI_EVENTS_PER_TICK && !ai_ws.events().is_empty() {
                self.event_loop_waker.wake();
            }
        }

        // Expire pending §6.4 remote tool confirmations after 30 seconds so the server never hangs.
        let now = Instant::now();
        let expired_ids = self.timpim_ai.borrow_mut().take_expired_remote_calls(now);
        if !expired_ids.is_empty() {
            ui_changed = true;
            let mut bridge = self.timpim_ai.borrow_mut();
            let ws_ref = bridge.client.clone();
            for call_id in expired_ids {
                if let Some(ws) = ws_ref.as_ref() {
                    let _ = ws.send_tool_result(
                        &call_id,
                        format_tool_error(
                            "user_denied",
                            "Confirmação remota expirada após 30 segundos (denied).",
                        ),
                    );
                }
                bridge.push_ui_event(AiUiEvent::RemoteApprovalResolved { call_id });
            }
        }

        // Enforce strict 30s execution timeout for in-flight evaluate_javascript / take_screenshot calls.
        let expired_in_flight = self
            .timpim_ai
            .borrow_mut()
            .take_expired_in_flight_tools(now);
        if !expired_in_flight.is_empty() {
            ui_changed = true;
            let ws_ref = self.timpim_ai.borrow().client.clone();
            if let Some(ws) = ws_ref.as_ref() {
                for call_id in expired_in_flight {
                    let _ = ws.send_tool_result(
                        &call_id,
                        format_tool_error(
                            "tool_timeout",
                            "A execução da ferramenta no navegador excedeu o limite de 30 segundos.",
                        ),
                    );
                }
            }
        }

        if ui_changed {
            self.mark_all_windows_needs_update();
        }
    }

    fn validate_remote_tool_target(
        &self,
        parsed: &ParsedBrowserTool,
    ) -> Result<Option<String>, (String, String)> {
        match parsed {
            ParsedBrowserTool::ListTabs
            | ParsedBrowserTool::GetActiveTab
            | ParsedBrowserTool::SearchBookmarks { .. }
            | ParsedBrowserTool::SearchHistory { .. }
            | ParsedBrowserTool::OpenTab { .. } => Ok(None),
            ParsedBrowserTool::Navigate { tab_id, .. } => {
                let (window, webview) = self.resolve_target_tab(tab_id.as_deref())?;
                if window.is_private() || webview.is_private() {
                    return Err((
                        "private_tab_blocked".to_owned(),
                        "browser__* tools cannot navigate private/incognito tabs".to_owned(),
                    ));
                }
                let url = webview.url();
                if let Some(current_url) = url.as_ref() {
                    let is_allowed_source = is_tool_allowed_url(current_url)
                        || matches!(
                            current_url.as_str(),
                            "about:blank" | "servo:newtab" | "about:newtab"
                        );
                    if !is_allowed_source {
                        return Err((
                            "disallowed_tab_scheme".to_owned(),
                            format!(
                                "browser__* tools cannot navigate away from '{}' internal pages",
                                current_url.scheme()
                            ),
                        ));
                    }
                }
                Ok(url.as_ref().and_then(sanitize_tool_origin))
            },
            ParsedBrowserTool::ReadPage { .. }
            | ParsedBrowserTool::FindInPage { .. }
            | ParsedBrowserTool::Screenshot { .. }
            | ParsedBrowserTool::SwitchTab { .. }
            | ParsedBrowserTool::CloseTab { .. }
            | ParsedBrowserTool::Click { .. }
            | ParsedBrowserTool::Type { .. }
            | ParsedBrowserTool::Scroll { .. } => {
                let (window, webview) = self.resolve_target_tab(parsed.target_tab_id())?;
                let is_private = window.is_private() || webview.is_private();
                let origin = validate_tab_access(is_private, webview.url().as_ref())
                    .map_err(|err| split_tool_error(&err, "access_denied"))?;
                Ok(Some(origin))
            },
        }
    }

    fn dispatch_timpim_tool_request(
        self: &Rc<Self>,
        ai_ws: &TimpimWsClient,
        req: timpim_ws::ToolCallRequest,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let args_str = match req.arguments_json() {
            Ok(val) => val.to_string(),
            Err(err) => {
                let _ = ai_ws.send_tool_result(
                    &req.call_id,
                    format_tool_error("invalid_arguments", &err.to_string()),
                );
                return;
            },
        };
        let parsed = match parse_tool_call(&req.name, &args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                let _ = ai_ws
                    .send_tool_result(&req.call_id, format_tool_error("invalid_arguments", &err));
                return;
            },
        };

        let is_local_turn = {
            let bridge = self.timpim_ai.borrow();
            bridge.local_sidebar_turn_active
                && req
                    .message_id
                    .as_deref()
                    .is_some_and(|mid| bridge.active_local_message_id.as_deref() == Some(mid))
        };

        if !is_local_turn {
            let allow_remote = self.browser_settings.borrow().timpim_ai_allow_remote_tools;
            if !allow_remote {
                let _ = ai_ws.send_tool_result(
                    &req.call_id,
                    format_tool_error(
                        "remote_tools_disabled",
                        "O usuário desativou ferramentas remotas do Timpim AI neste navegador.",
                    ),
                );
                return;
            }

            let target_tab_origin = match self.validate_remote_tool_target(&parsed) {
                Ok(origin) => origin,
                Err((code, msg)) => {
                    let _ = ai_ws.send_tool_result(&req.call_id, format_tool_error(&code, &msg));
                    return;
                },
            };

            if requires_remote_confirmation(&parsed, target_tab_origin.as_deref()) {
                let summary = describe_tool_for_confirmation(&parsed);
                let origin = parsed.target_origin().or(target_tab_origin);
                let tool_name = parsed.tool_name().to_owned();
                {
                    let mut bridge = self.timpim_ai.borrow_mut();
                    bridge.pending_remote_calls.insert(
                        req.call_id.clone(),
                        PendingRemoteToolCall {
                            tool: parsed,
                            expires_at: Instant::now() + REMOTE_APPROVAL_TIMEOUT,
                        },
                    );
                    bridge.push_ui_event(AiUiEvent::RemoteApprovalRequested(
                        PendingRemoteApprovalView {
                            call_id: req.call_id,
                            tool_name,
                            summary,
                            origin,
                        },
                    ));
                }
                if let Some(window) = self.active_browser_window() {
                    window.set_ai_sidebar_open(true);
                } else {
                    for window in self.windows.borrow().iter() {
                        window.set_ai_sidebar_open(true);
                    }
                }
                return;
            }
        } else {
            let mut bridge = self.timpim_ai.borrow_mut();
            let id = bridge.next_message_id("tool");
            bridge.push_ui_event(AiUiEvent::ToolActivity {
                id,
                tool_name: parsed.tool_name().to_owned(),
                summary: describe_tool_for_confirmation(&parsed),
            });
        }

        self.execute_parsed_browser_tool(ai_ws, req.call_id, parsed, create_platform_window);
    }

    fn execute_parsed_browser_tool(
        self: &Rc<Self>,
        ai_ws: &TimpimWsClient,
        call_id: String,
        tool: ParsedBrowserTool,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        match tool {
            ParsedBrowserTool::ListTabs => {
                let active_window = self.active_browser_window();
                let mut tabs: Vec<SanitizedTabInfo> = Vec::new();
                for window in self.windows.borrow().iter() {
                    if window.is_private() {
                        continue;
                    }
                    let window_is_active = active_window
                        .as_ref()
                        .is_some_and(|active| Rc::ptr_eq(active, window));
                    let active_id = window.webview_collection().active_id();
                    for (webview_id, webview) in window.webviews() {
                        let is_active = window_is_active && active_id == Some(webview_id);
                        let title = webview.page_title().unwrap_or_default();
                        let url = webview.url();
                        if let Some(info) = build_sanitized_tab_info(
                            &format_tab_id(webview_id),
                            &title,
                            webview.is_private(),
                            url.as_ref(),
                            is_active,
                        ) {
                            tabs.push(info);
                        }
                    }
                }
                let _ = ai_ws.send_tool_result(call_id, serialize_list_tabs(&tabs));
            },
            ParsedBrowserTool::GetActiveTab => {
                let info = self.active_browser_window().and_then(|window| {
                    if window.is_private() {
                        return None;
                    }
                    let webview = window.active_webview()?;
                    let title = webview.page_title().unwrap_or_default();
                    let url = webview.url();
                    build_sanitized_tab_info(
                        &format_tab_id(webview.id()),
                        &title,
                        webview.is_private(),
                        url.as_ref(),
                        true,
                    )
                });
                let _ = ai_ws.send_tool_result(call_id, serialize_active_tab(info.as_ref()));
            },
            ParsedBrowserTool::SearchBookmarks { query, limit } => {
                let payload = execute_search_bookmarks(&self.bookmark_store, &query, limit);
                let _ = ai_ws.send_tool_result(call_id, payload);
            },
            ParsedBrowserTool::SearchHistory { query, limit } => {
                let payload = execute_search_history(&self.history_store, &query, limit);
                let _ = ai_ws.send_tool_result(call_id, payload);
            },
            ParsedBrowserTool::OpenTab { url } => {
                if !is_tool_allowed_url(&url) {
                    let _ = ai_ws.send_tool_result(
                        call_id,
                        format_tool_error(
                            "disallowed_url",
                            "Apenas URLs http(s):// públicas são permitidas.",
                        ),
                    );
                    return;
                }
                let webview = if let Some(window) = self.find_non_private_window() {
                    window.create_and_activate_toplevel_webview(
                        self.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url.clone()),
                    )
                } else if let Some(create_platform_window) = create_platform_window {
                    let platform_window = create_platform_window(url.clone());
                    let new_win = self.open_window_with_privacy(
                        platform_window,
                        TopLevelWebViewCreationRequest::WithUrl(url.clone()),
                        false,
                    );
                    let Some(wv) = new_win.active_webview() else {
                        let _ = ai_ws.send_tool_result(
                            call_id,
                            format_tool_error("open_tab_failed", "Falha ao criar aba."),
                        );
                        return;
                    };
                    wv
                } else {
                    let _ = ai_ws.send_tool_result(
                        call_id,
                        format_tool_error(
                            "no_public_window",
                            "Nenhuma janela não privada disponível para abrir a aba.",
                        ),
                    );
                    return;
                };
                self.persist_session_if_non_empty();
                self.notify_active_tab_changed();
                let payload = truncate_tool_result(
                    serde_json::json!({
                        "ok": true,
                        "tab_id": format_tab_id(webview.id()),
                        "origin": sanitize_tool_origin(&url).unwrap_or_default(),
                    })
                    .to_string(),
                );
                let _ = ai_ws.send_tool_result(call_id, payload);
            },
            ParsedBrowserTool::SwitchTab { tab_id } => {
                let (window, webview) = match self.resolve_target_tab(Some(&tab_id)) {
                    Ok(pair) => pair,
                    Err((code, msg)) => {
                        let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                        return;
                    },
                };
                let is_private = window.is_private() || webview.is_private();
                if is_private {
                    let _ = ai_ws.send_tool_result(
                        call_id,
                        format_tool_error(
                            "private_tab_blocked",
                            "browser__* tools cannot access private/incognito tabs",
                        ),
                    );
                    return;
                }
                let origin = match validate_tab_access(false, webview.url().as_ref()) {
                    Ok(orig) => orig,
                    Err(err) => {
                        let (code, msg) = split_tool_error(&err, "access_denied");
                        let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                        return;
                    },
                };
                window.activate_webview(webview.id());
                if !window.platform_window().platform_manages_focus() {
                    self.set_window_has_focus(window.clone(), true);
                }
                self.notify_active_tab_changed();
                let payload = truncate_tool_result(
                    serde_json::json!({
                        "ok": true,
                        "tab_id": format_tab_id(webview.id()),
                        "title": webview.page_title().unwrap_or_default(),
                        "origin": origin,
                    })
                    .to_string(),
                );
                let _ = ai_ws.send_tool_result(call_id, payload);
            },
            ParsedBrowserTool::CloseTab { tab_id } => {
                let (window, webview) = match self.resolve_target_tab(Some(&tab_id)) {
                    Ok(pair) => pair,
                    Err((code, msg)) => {
                        let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                        return;
                    },
                };
                let is_private = window.is_private() || webview.is_private();
                if let Err(err) = validate_tab_access(is_private, webview.url().as_ref()) {
                    let (code, msg) = split_tool_error(&err, "access_denied");
                    let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                    return;
                }
                let webview_id = webview.id();
                self.record_closed_tab_from_webview(false, &webview);
                window.close_webview(webview_id);
                self.cleanup_closed_webview(webview_id);
                self.persist_session_if_non_empty();
                self.notify_active_tab_changed();
                let payload = truncate_tool_result(
                    serde_json::json!({
                        "ok": true,
                        "tab_id": format_tab_id(webview_id),
                        "closed": true,
                    })
                    .to_string(),
                );
                let _ = ai_ws.send_tool_result(call_id, payload);
            },
            ParsedBrowserTool::Navigate { url, tab_id } => {
                if !is_tool_allowed_url(&url) {
                    let _ = ai_ws.send_tool_result(
                        call_id,
                        format_tool_error(
                            "disallowed_url",
                            "Apenas URLs http(s):// públicas são permitidas.",
                        ),
                    );
                    return;
                }
                let (window, webview) = match self.resolve_target_tab(tab_id.as_deref()) {
                    Ok(pair) => pair,
                    Err((code, msg)) => {
                        let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                        return;
                    },
                };
                if window.is_private() || webview.is_private() {
                    let _ = ai_ws.send_tool_result(
                        call_id,
                        format_tool_error(
                            "private_tab_blocked",
                            "browser__* tools cannot navigate private/incognito tabs",
                        ),
                    );
                    return;
                }
                if let Some(current_url) = webview.url() {
                    let is_allowed_source = is_tool_allowed_url(&current_url)
                        || matches!(
                            current_url.as_str(),
                            "about:blank" | "servo:newtab" | "about:newtab"
                        );
                    if !is_allowed_source {
                        let _ = ai_ws.send_tool_result(
                            call_id,
                            format_tool_error(
                                "disallowed_tab_scheme",
                                &format!(
                                    "browser__* tools cannot navigate away from '{}' internal pages",
                                    current_url.scheme()
                                ),
                            ),
                        );
                        return;
                    }
                }
                webview.load(url.clone());
                self.notify_active_tab_changed();
                let payload = truncate_tool_result(
                    serde_json::json!({
                        "ok": true,
                        "tab_id": format_tab_id(webview.id()),
                        "origin": sanitize_tool_origin(&url).unwrap_or_default(),
                    })
                    .to_string(),
                );
                let _ = ai_ws.send_tool_result(call_id, payload);
            },
            ParsedBrowserTool::ReadPage {
                tab_id,
                max_chars,
                include_links,
            } => {
                self.execute_dom_js_tool(
                    ai_ws,
                    call_id,
                    tab_id.as_deref(),
                    build_read_page_js(max_chars, include_links),
                );
            },
            ParsedBrowserTool::FindInPage {
                query,
                tab_id,
                max_matches,
            } => {
                self.execute_dom_js_tool(
                    ai_ws,
                    call_id,
                    tab_id.as_deref(),
                    build_find_in_page_js(&query, max_matches),
                );
            },
            ParsedBrowserTool::Click {
                selector,
                text,
                tab_id,
            } => {
                self.execute_dom_js_tool(
                    ai_ws,
                    call_id,
                    tab_id.as_deref(),
                    build_click_js(selector.as_deref(), text.as_deref()),
                );
            },
            ParsedBrowserTool::Type {
                selector,
                text,
                clear,
                submit,
                tab_id,
            } => {
                self.execute_dom_js_tool(
                    ai_ws,
                    call_id,
                    tab_id.as_deref(),
                    build_type_js(selector.as_deref(), &text, clear, submit),
                );
            },
            ParsedBrowserTool::Scroll {
                delta_x,
                delta_y,
                position,
                tab_id,
            } => {
                self.execute_dom_js_tool(
                    ai_ws,
                    call_id,
                    tab_id.as_deref(),
                    build_scroll_js(delta_x, delta_y, position.map(|pos| pos.as_str())),
                );
            },
            ParsedBrowserTool::Screenshot { tab_id, max_width } => {
                let (window, webview) = match self.resolve_target_tab(tab_id.as_deref()) {
                    Ok(pair) => pair,
                    Err((code, msg)) => {
                        let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                        return;
                    },
                };
                let is_private = window.is_private() || webview.is_private();
                let origin = match validate_tab_access(is_private, webview.url().as_ref()) {
                    Ok(orig) => orig,
                    Err(err) => {
                        let (code, msg) = split_tool_error(&err, "access_denied");
                        let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                        return;
                    },
                };
                let tab_id_str = format_tab_id(webview.id());
                let (reply, completed) = PendingToolReply::new(ai_ws.clone(), call_id.clone());
                self.timpim_ai
                    .borrow_mut()
                    .register_in_flight_tool(call_id, completed);
                webview.take_screenshot(None, move |result| {
                    let payload = match result {
                        Ok(rgba) => match encode_bounded_screenshot_jpeg(
                            &rgba,
                            max_width,
                            &tab_id_str,
                            &origin,
                        ) {
                            Ok(json_str) => json_str,
                            Err(err) => format_tool_error("screenshot_failed", &err),
                        },
                        Err(err) => format_tool_error("screenshot_failed", &format!("{err:?}")),
                    };
                    reply.send(payload);
                });
            },
        }
    }

    fn execute_dom_js_tool(
        &self,
        ai_ws: &TimpimWsClient,
        call_id: String,
        tab_id: Option<&str>,
        script: String,
    ) {
        let (window, webview) = match self.resolve_target_tab(tab_id) {
            Ok(pair) => pair,
            Err((code, msg)) => {
                let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                return;
            },
        };
        let is_private = window.is_private() || webview.is_private();
        let origin = match validate_tab_access(is_private, webview.url().as_ref()) {
            Ok(orig) => orig,
            Err(err) => {
                let (code, msg) = split_tool_error(&err, "access_denied");
                let _ = ai_ws.send_tool_result(call_id, format_tool_error(&code, &msg));
                return;
            },
        };
        let tab_id_str = format_tab_id(webview.id());
        let (reply, completed) = PendingToolReply::new(ai_ws.clone(), call_id.clone());
        self.timpim_ai
            .borrow_mut()
            .register_in_flight_tool(call_id, completed);
        webview.evaluate_javascript(script, move |result| {
            let content = finalize_dom_tool_result(result, Some(&tab_id_str), Some(&origin));
            reply.send(content);
        });
    }

    // -----------------------------------------------------------------------
    // Native MCP Browser Server (`mcp_server.rs` / `mcp_auth.rs` / `mcp_bridge.rs`)
    // -----------------------------------------------------------------------

    /// Shut down the active native MCP transports, cancel in-flight MCP jobs, and unlink sockets.
    pub(crate) fn shutdown_mcp(&self) {
        self.mcp_bridge.borrow_mut().shutdown();
    }

    fn pump_mcp_invocations(
        self: &Rc<Self>,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let invocations = self
            .mcp_bridge
            .borrow()
            .pop_invocations(MAX_MCP_INVOCATIONS_PER_TICK);
        for invocation in invocations {
            self.dispatch_mcp_invocation(invocation, create_platform_window);
        }

        let now = Instant::now();
        self.mcp_bridge
            .borrow_mut()
            .sweep_expired_in_flight_ops(now);
        self.advance_pending_mcp_waits(now);

        let js_events = self.mcp_bridge.borrow().drain_js_events();
        for event in js_events {
            if self
                .mcp_bridge
                .borrow()
                .pending_logins
                .contains_key(&event.job_id)
            {
                self.handle_mcp_login_js_event(event);
            } else if self
                .mcp_bridge
                .borrow()
                .pending_logouts
                .contains_key(&event.job_id)
            {
                self.handle_mcp_logout_js_event(event);
            }
        }

        self.advance_pending_mcp_logins(now);
        self.advance_pending_mcp_logouts(now);
    }

    fn resolve_non_private_mcp_tab(
        &self,
        tab_id: Option<&str>,
    ) -> Result<(Rc<ServoShellWindow>, WebView), McpToolOutcome> {
        let (window, webview) = self
            .resolve_target_tab(tab_id)
            .map_err(|(code, msg)| mcp_bridge::error_tuple_to_outcome(&code, &msg))?;
        if window.is_private() || webview.is_private() {
            return Err(McpToolOutcome::error_code(
                "private_tab_blocked",
                "MCP browser tools cannot access private/incognito tabs",
            ));
        }
        Ok((window, webview))
    }

    fn resolve_validated_mcp_tab(
        &self,
        tab_id: Option<&str>,
    ) -> Result<(Rc<ServoShellWindow>, WebView, String), McpToolOutcome> {
        let (window, webview) = self.resolve_non_private_mcp_tab(tab_id)?;
        let origin = validate_tab_access(false, webview.url().as_ref())
            .map_err(|err| mcp_bridge::outcome_from_tool_err(&err, "access_denied"))?;
        Ok((window, webview, origin))
    }

    fn dispatch_mcp_invocation(
        self: &Rc<Self>,
        invocation: McpToolInvocation,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let McpToolInvocation { tool, reply_tx, .. } = invocation;
        match tool {
            McpBrowserTool::ListTabs => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let active_window = self.active_browser_window();
                let mut tabs: Vec<SanitizedTabInfo> = Vec::new();
                for window in self.windows.borrow().iter() {
                    if window.is_private() {
                        continue;
                    }
                    let window_is_active = active_window
                        .as_ref()
                        .is_some_and(|active| Rc::ptr_eq(active, window));
                    let active_id = window.webview_collection().active_id();
                    for (webview_id, webview) in window.webviews() {
                        let is_active = window_is_active && active_id == Some(webview_id);
                        let title = webview.page_title().unwrap_or_default();
                        let url = webview.url();
                        if let Some(info) = build_sanitized_tab_info(
                            &format_tab_id(webview_id),
                            &title,
                            webview.is_private(),
                            url.as_ref(),
                            is_active,
                        ) {
                            tabs.push(info);
                        }
                    }
                }
                reply.send_text(serialize_list_tabs(&tabs));
            },
            McpBrowserTool::GetActiveTab => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let info = self.active_browser_window().and_then(|window| {
                    if window.is_private() {
                        return None;
                    }
                    let webview = window.active_webview()?;
                    let title = webview.page_title().unwrap_or_default();
                    let url = webview.url();
                    build_sanitized_tab_info(
                        &format_tab_id(webview.id()),
                        &title,
                        webview.is_private(),
                        url.as_ref(),
                        true,
                    )
                });
                reply.send_text(serialize_active_tab(info.as_ref()));
            },
            McpBrowserTool::OpenTab { url, active } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                if !is_tool_allowed_url(&url) {
                    reply.send_error_code(
                        "disallowed_url",
                        "Only public http:// or https:// URLs are permitted",
                    );
                    return;
                }
                let webview = if let Some(window) = self.find_non_private_window() {
                    if active || window.webview_count() == 0 {
                        window.create_and_activate_toplevel_webview(
                            self.clone(),
                            TopLevelWebViewCreationRequest::WithUrl(url.clone()),
                        )
                    } else {
                        let wv = window.create_toplevel_webview(
                            self.clone(),
                            TopLevelWebViewCreationRequest::WithUrl(url.clone()),
                        );
                        wv.hide();
                        wv
                    }
                } else if let Some(create_platform_window) = create_platform_window {
                    let platform_window = create_platform_window(url.clone());
                    let new_win = self.open_window_with_privacy(
                        platform_window,
                        TopLevelWebViewCreationRequest::WithUrl(url.clone()),
                        false,
                    );
                    let Some(wv) = new_win.active_webview() else {
                        reply.send_error_code("open_tab_failed", "Failed to create tab");
                        return;
                    };
                    wv
                } else {
                    reply.send_error_code(
                        "no_public_window",
                        "No non-private window available to open tab",
                    );
                    return;
                };
                self.persist_session_if_non_empty();
                self.notify_active_tab_changed();
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": format_tab_id(webview.id()),
                    "origin": sanitize_tool_origin(&url).unwrap_or_default(),
                })));
            },
            McpBrowserTool::SwitchTab { tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let (window, webview, origin) = match self.resolve_validated_mcp_tab(Some(&tab_id))
                {
                    Ok(v) => v,
                    Err(outcome) => {
                        reply.send(outcome);
                        return;
                    },
                };
                window.activate_webview(webview.id());
                if !window.platform_window().platform_manages_focus() {
                    self.set_window_has_focus(window.clone(), true);
                }
                self.notify_active_tab_changed();
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": format_tab_id(webview.id()),
                    "title": webview.page_title().unwrap_or_default(),
                    "origin": origin,
                })));
            },
            McpBrowserTool::CloseTab { tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let (window, webview, _origin) = match self.resolve_validated_mcp_tab(Some(&tab_id))
                {
                    Ok(v) => v,
                    Err(outcome) => {
                        reply.send(outcome);
                        return;
                    },
                };
                let webview_id = webview.id();
                self.record_closed_tab_from_webview(false, &webview);
                window.close_webview(webview_id);
                self.cleanup_closed_webview(webview_id);
                self.persist_session_if_non_empty();
                self.notify_active_tab_changed();
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": format_tab_id(webview_id),
                    "closed": true,
                })));
            },
            McpBrowserTool::Navigate { url, tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                if !is_tool_allowed_url(&url) {
                    reply.send_error_code(
                        "disallowed_url",
                        "Only public http:// or https:// URLs are permitted",
                    );
                    return;
                }
                let (_window, webview) = match self.resolve_non_private_mcp_tab(tab_id.as_deref()) {
                    Ok(pair) => pair,
                    Err(outcome) => {
                        reply.send(outcome);
                        return;
                    },
                };
                if let Some(current_url) = webview.url() {
                    let is_allowed_source = is_tool_allowed_url(&current_url)
                        || matches!(
                            current_url.as_str(),
                            "about:blank" | "servo:newtab" | "about:newtab"
                        );
                    if !is_allowed_source {
                        reply.send_error_code(
                            "disallowed_tab_scheme",
                            &format!(
                                "MCP tools cannot navigate away from '{}' internal pages",
                                current_url.scheme()
                            ),
                        );
                        return;
                    }
                }
                let tab_id_str = format_tab_id(webview.id());
                webview.load(url.clone());
                self.notify_active_tab_changed();
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": tab_id_str,
                    "origin": sanitize_tool_origin(&url).unwrap_or_default(),
                })));
            },
            McpBrowserTool::Back { tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let (_window, webview, origin) =
                    match self.resolve_validated_mcp_tab(tab_id.as_deref()) {
                        Ok(v) => v,
                        Err(outcome) => {
                            reply.send(outcome);
                            return;
                        },
                    };
                let can_go_back = webview.can_go_back();
                if can_go_back {
                    webview.go_back(1);
                }
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": format_tab_id(webview.id()),
                    "origin": origin,
                    "navigated": can_go_back,
                })));
            },
            McpBrowserTool::Forward { tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let (_window, webview, origin) =
                    match self.resolve_validated_mcp_tab(tab_id.as_deref()) {
                        Ok(v) => v,
                        Err(outcome) => {
                            reply.send(outcome);
                            return;
                        },
                    };
                let can_go_forward = webview.can_go_forward();
                if can_go_forward {
                    webview.go_forward(1);
                }
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": format_tab_id(webview.id()),
                    "origin": origin,
                    "navigated": can_go_forward,
                })));
            },
            McpBrowserTool::Reload { tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let (_window, webview, origin) =
                    match self.resolve_validated_mcp_tab(tab_id.as_deref()) {
                        Ok(v) => v,
                        Err(outcome) => {
                            reply.send(outcome);
                            return;
                        },
                    };
                webview.reload();
                reply.send(McpToolOutcome::json(&serde_json::json!({
                    "ok": true,
                    "tab_id": format_tab_id(webview.id()),
                    "origin": origin,
                    "reloaded": true,
                })));
            },
            McpBrowserTool::Snapshot {
                tab_id,
                max_elements,
            } => {
                self.execute_mcp_dom_js_tool(
                    tab_id.as_deref(),
                    mcp_auth::build_snapshot_js(max_elements),
                    reply_tx,
                );
            },
            McpBrowserTool::ReadPage {
                tab_id,
                max_chars,
                include_links,
            } => {
                self.execute_mcp_dom_js_tool(
                    tab_id.as_deref(),
                    build_read_page_js(max_chars, include_links),
                    reply_tx,
                );
            },
            McpBrowserTool::FindInPage {
                query,
                tab_id,
                max_matches,
            } => {
                self.execute_mcp_dom_js_tool(
                    tab_id.as_deref(),
                    build_find_in_page_js(&query, max_matches),
                    reply_tx,
                );
            },
            McpBrowserTool::Screenshot { tab_id, max_width } => {
                let (reply, completed) = McpReplyGuard::new(reply_tx.clone());
                let (_window, webview, origin) =
                    match self.resolve_validated_mcp_tab(tab_id.as_deref()) {
                        Ok(v) => v,
                        Err(outcome) => {
                            reply.send(outcome);
                            return;
                        },
                    };
                let tab_id_str = format_tab_id(webview.id());
                self.mcp_bridge
                    .borrow_mut()
                    .register_in_flight_op(completed, reply_tx);
                webview.take_screenshot(None, move |result| {
                    let outcome = mcp_bridge::encode_screenshot_outcome(
                        result,
                        max_width,
                        &tab_id_str,
                        &origin,
                    );
                    reply.send(outcome);
                });
            },
            McpBrowserTool::Click {
                tab_id,
                ref_id,
                selector,
                text,
            } => {
                let script = match ref_id.as_deref() {
                    Some(r) => mcp_auth::build_click_ref_js(r),
                    None => build_click_js(selector.as_deref(), text.as_deref()),
                };
                self.execute_mcp_dom_js_tool(tab_id.as_deref(), script, reply_tx);
            },
            McpBrowserTool::Type {
                text,
                tab_id,
                ref_id,
                selector,
                clear,
                submit,
            } => {
                let script = match ref_id.as_deref() {
                    Some(r) => mcp_auth::build_type_ref_js(r, &text, clear, submit),
                    None => build_type_js(selector.as_deref(), &text, clear, submit),
                };
                self.execute_mcp_dom_js_tool(tab_id.as_deref(), script, reply_tx);
            },
            McpBrowserTool::PressKey {
                key,
                tab_id,
                ref_id,
                selector,
            } => {
                let target = ref_id.as_deref().or(selector.as_deref());
                self.execute_mcp_dom_js_tool(
                    tab_id.as_deref(),
                    mcp_auth::build_press_key_js(&key, target),
                    reply_tx,
                );
            },
            McpBrowserTool::Scroll {
                tab_id,
                delta_x,
                delta_y,
                position,
            } => {
                self.execute_mcp_dom_js_tool(
                    tab_id.as_deref(),
                    build_scroll_js(delta_x, delta_y, position.map(|p| p.as_str())),
                    reply_tx,
                );
            },
            McpBrowserTool::Wait { ms, tab_id } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                let (webview_id, resolved_tab_id) = if let Some(requested_id) = tab_id.as_deref() {
                    match self.resolve_non_private_mcp_tab(Some(requested_id)) {
                        Ok((_win, wv)) => (Some(wv.id()), Some(format_tab_id(wv.id()))),
                        Err(outcome) => {
                            reply.send(outcome);
                            return;
                        },
                    }
                } else if let Some(win) = self.active_browser_window() {
                    if win.is_private() {
                        reply.send_error_code(
                            "private_tab_blocked",
                            "MCP browser tools cannot access private/incognito tabs",
                        );
                        return;
                    }
                    match win.active_webview() {
                        Some(wv) if wv.is_private() => {
                            reply.send_error_code(
                                "private_tab_blocked",
                                "MCP browser tools cannot access private/incognito tabs",
                            );
                            return;
                        },
                        Some(wv) => (Some(wv.id()), Some(format_tab_id(wv.id()))),
                        None => (None, None),
                    }
                } else {
                    (None, None)
                };

                let delay = Duration::from_millis(ms);
                let mut bridge = self.mcp_bridge.borrow_mut();
                bridge.pending_waits.push(PendingWaitJob {
                    webview_id,
                    tab_id: resolved_tab_id,
                    deadline: Instant::now() + delay,
                    waited_ms: ms,
                    reply: Some(reply),
                });
                bridge.schedule_wakeup(delay);
            },
            McpBrowserTool::ListSavedAccounts { query } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                if !self.password_vault_exists() {
                    reply.send(McpToolOutcome::json(&serde_json::json!({
                        "accounts": [],
                        "count": 0,
                    })));
                    return;
                }
                match self
                    .with_password_vault(|vault| vault.list_accounts_summary(query.as_deref()))
                {
                    Some(Ok(accounts)) => {
                        let count = accounts.len();
                        reply.send(McpToolOutcome::json(&serde_json::json!({
                            "accounts": accounts,
                            "count": count,
                        })));
                    },
                    Some(Err(err)) => {
                        reply.send_error_code("vault_error", &err.to_string());
                    },
                    None => {
                        reply.send_error_code(
                            "vault_unavailable",
                            "PasswordVault could not be opened",
                        );
                    },
                }
            },
            McpBrowserTool::ImportPasswordsCsv { path } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                            reply.send_error_code(
                                "csv_import_failed",
                                "CSV path must be a regular file",
                            );
                            return;
                        }
                    },
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        reply.send_error_code("csv_not_found", "CSV file does not exist");
                        return;
                    },
                    Err(err) => {
                        reply.send_error_code(
                            "csv_import_failed",
                            &format!("CSV import failed: {err}"),
                        );
                        return;
                    },
                }
                match self.with_password_vault(|vault| vault.import_csv_file(&path)) {
                    Some(Ok(summary)) => {
                        if self.password_manager_open.get() {
                            self.refresh_password_manager_entries();
                        }
                        self.mark_all_windows_needs_update();
                        reply.send(McpToolOutcome::json(&serde_json::json!({
                            "ok": true,
                            "imported": summary.imported,
                            "updated": summary.updated,
                            "totp_imported": summary.totp_imported,
                            "skipped": summary.skipped,
                            "warnings": summary.warnings,
                        })));
                    },
                    Some(Err(servo_passwords::PasswordError::Io(io_err)))
                        if io_err.kind() == std::io::ErrorKind::NotFound =>
                    {
                        reply.send_error_code("csv_not_found", "CSV file does not exist");
                    },
                    Some(Err(err)) => {
                        reply.send_error_code(
                            "csv_import_failed",
                            &format!("CSV import failed: {err}"),
                        );
                    },
                    None => {
                        reply.send_error_code(
                            "vault_unavailable",
                            "PasswordVault could not be opened",
                        );
                    },
                }
            },
            McpBrowserTool::Login {
                site,
                username,
                tab_id,
                submit,
                use_totp,
            } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                self.start_mcp_login_job(
                    site,
                    username,
                    tab_id,
                    submit,
                    use_totp,
                    reply,
                    create_platform_window,
                );
            },
            McpBrowserTool::Logout {
                tab_id,
                site,
                clear_session,
            } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                self.start_mcp_logout_job(tab_id, site, clear_session, reply);
            },
            McpBrowserTool::SearchBookmarks { query, limit } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                reply.send_text(execute_search_bookmarks(
                    &self.bookmark_store,
                    &query,
                    limit,
                ));
            },
            McpBrowserTool::SearchHistory { query, limit } => {
                let (reply, _) = McpReplyGuard::new(reply_tx);
                reply.send_text(execute_search_history(&self.history_store, &query, limit));
            },
        }
    }

    fn execute_mcp_dom_js_tool(
        &self,
        tab_id: Option<&str>,
        script: String,
        reply_tx: crossbeam_channel::Sender<McpToolOutcome>,
    ) {
        let (reply, completed) = McpReplyGuard::new(reply_tx.clone());
        let (_window, webview, origin) = match self.resolve_validated_mcp_tab(tab_id) {
            Ok(v) => v,
            Err(outcome) => {
                reply.send(outcome);
                return;
            },
        };
        let tab_id_str = format_tab_id(webview.id());
        self.mcp_bridge
            .borrow_mut()
            .register_in_flight_op(completed, reply_tx);
        webview.evaluate_javascript(script, move |result| {
            let outcome =
                mcp_bridge::format_mcp_js_outcome(result, Some(&tab_id_str), Some(&origin));
            reply.send(outcome);
        });
    }

    fn advance_pending_mcp_waits(&self, now: Instant) {
        let ready: Vec<PendingWaitJob> = {
            let mut bridge = self.mcp_bridge.borrow_mut();
            let mut due = Vec::new();
            let mut remaining = Vec::with_capacity(bridge.pending_waits.len());
            for wait in bridge.pending_waits.drain(..) {
                if now >= wait.deadline {
                    due.push(wait);
                } else {
                    remaining.push(wait);
                }
            }
            bridge.pending_waits = remaining;
            due
        };

        for mut wait in ready {
            let Some(reply) = wait.reply.take() else {
                continue;
            };
            let mut payload = serde_json::json!({
                "ok": true,
                "waited_ms": wait.waited_ms,
                "tab_id": wait.tab_id,
            });
            if let Some(wv_id) = wait.webview_id {
                if let Some(webview) = self.webview_by_id(wv_id) {
                    let is_private = webview.is_private()
                        || self
                            .maybe_window_for_webview(&webview)
                            .is_some_and(|w| w.is_private());
                    if !is_private
                        && let Some(url) = webview.url()
                        && is_tool_allowed_url(&url)
                    {
                        if let Some(orig) = sanitize_tool_origin(&url) {
                            payload["origin"] = serde_json::json!(orig);
                        }
                        let clean_url = mcp_bridge::sanitize_url_without_credentials(&url);
                        if !clean_url.is_empty() {
                            payload["url"] = serde_json::json!(clean_url);
                        }
                        if let Some(title) = webview.page_title() {
                            payload["title"] = serde_json::json!(title);
                        }
                    }
                } else {
                    payload["tab_closed"] = serde_json::json!(true);
                }
            }
            reply.send(McpToolOutcome::json(&payload));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_mcp_login_job(
        self: &Rc<Self>,
        site: String,
        username: Option<String>,
        tab_id: Option<String>,
        submit: bool,
        use_totp: bool,
        reply: McpReplyGuard,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let Some(target_url) = mcp_bridge::resolve_login_target_url(&site) else {
            reply.send_error_code(
                "invalid_site",
                "Could not resolve site to a valid public http(s) login URL",
            );
            return;
        };
        let target_origin = sanitize_tool_origin(&target_url).unwrap_or_default();

        if !self.password_vault_exists() {
            reply.send_error_code(
                "no_saved_credentials",
                &format!(
                    "No saved credentials found for {target_origin}. Import an Apple Passwords / Chrome / Bitwarden CSV via browser_import_passwords_csv or `timpim --import-passwords <path>`."
                ),
            );
            return;
        }

        let mut creds = match self
            .with_password_vault(|vault| vault.find_credentials_for_url(target_url.as_str()))
        {
            Some(Ok(list)) => list,
            Some(Err(err)) => {
                reply.send_error_code("vault_error", &err.to_string());
                return;
            },
            None => {
                reply.send_error_code("vault_unavailable", "PasswordVault could not be opened");
                return;
            },
        };

        let picked_idx = if let Some(ref wanted_user) = username {
            let trimmed = wanted_user.trim();
            creds
                .iter()
                .position(|c| c.username.eq_ignore_ascii_case(trimmed))
        } else if !creds.is_empty() {
            Some(0)
        } else {
            None
        };

        let mut chosen_origin = String::new();
        let mut chosen_username = String::new();
        let mut chosen_password: Option<RedactedSecret> = None;
        let mut chosen_totp: Option<RedactedSecret> = None;

        for (idx, cred) in creds.iter_mut().enumerate() {
            if Some(idx) == picked_idx {
                chosen_origin = std::mem::take(&mut cred.origin);
                chosen_username = std::mem::take(&mut cred.username);
                chosen_password = Some(RedactedSecret::from_string(std::mem::take(
                    &mut cred.password,
                )));
                chosen_totp = cred.totp_uri.take().map(RedactedSecret::from_string);
            } else {
                mcp_auth::zeroize_string(&mut cred.username);
                mcp_auth::zeroize_string(&mut cred.password);
                if let Some(ref mut totp) = cred.totp_uri {
                    mcp_auth::zeroize_string(totp);
                }
            }
            if let Some(ref mut notes) = cred.notes {
                mcp_auth::zeroize_string(notes);
            }
        }
        drop(creds);

        let Some(chosen_password) = chosen_password else {
            let hint = if username.is_some() {
                format!(
                    "No matching saved credential found for the requested username on {target_origin}."
                )
            } else {
                format!(
                    "No saved credentials found for {target_origin}. Import an Apple Passwords / Chrome / Bitwarden CSV via browser_import_passwords_csv or `timpim --import-passwords <path>`."
                )
            };
            reply.send_error_code("no_saved_credentials", &hint);
            return;
        };

        let Ok(cred_origin) = Url::parse(&chosen_origin) else {
            reply.send_error_code("origin_mismatch", "Saved credential has an invalid origin");
            return;
        };
        if !mcp_bridge::is_login_origin_authorized(&target_url, &cred_origin) {
            reply.send_error_code(
                "origin_mismatch",
                "Target login URL does not match authorized credential origin",
            );
            return;
        }

        let (webview, created_on_target) = if let Some(req_tab_id) = tab_id.as_deref() {
            match self.resolve_non_private_mcp_tab(Some(req_tab_id)) {
                Ok((_win, wv)) => {
                    if let Some(current_url) = wv.url() {
                        let allowed = is_tool_allowed_url(&current_url)
                            || matches!(
                                current_url.as_str(),
                                "about:blank" | "servo:newtab" | "about:newtab"
                            );
                        if !allowed {
                            reply.send_error_code(
                                "disallowed_tab_scheme",
                                &format!(
                                    "Cannot use internal '{}' tab for browser_login",
                                    current_url.scheme()
                                ),
                            );
                            return;
                        }
                    }
                    (wv, false)
                },
                Err(outcome) => {
                    reply.send(outcome);
                    return;
                },
            }
        } else if let Some(active_win) = self.active_browser_window() {
            if active_win.is_private() {
                reply.send_error_code(
                    "private_tab_blocked",
                    "MCP browser tools cannot access private/incognito tabs",
                );
                return;
            }
            if let Some(wv) = active_win.active_webview() {
                if wv.is_private() {
                    reply.send_error_code(
                        "private_tab_blocked",
                        "MCP browser tools cannot access private/incognito tabs",
                    );
                    return;
                }
                let can_reuse = wv.url().is_none_or(|u| {
                    is_tool_allowed_url(&u)
                        || matches!(u.as_str(), "about:blank" | "servo:newtab" | "about:newtab")
                });
                if can_reuse {
                    (wv, false)
                } else {
                    let new_wv = active_win.create_and_activate_toplevel_webview(
                        self.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(target_url.clone()),
                    );
                    self.persist_session_if_non_empty();
                    self.notify_active_tab_changed();
                    (new_wv, true)
                }
            } else {
                let new_wv = active_win.create_and_activate_toplevel_webview(
                    self.clone(),
                    TopLevelWebViewCreationRequest::WithUrl(target_url.clone()),
                );
                self.persist_session_if_non_empty();
                self.notify_active_tab_changed();
                (new_wv, true)
            }
        } else if let Some(create_platform_window) = create_platform_window {
            let pw = create_platform_window(target_url.clone());
            let new_win = self.open_window_with_privacy(
                pw,
                TopLevelWebViewCreationRequest::WithUrl(target_url.clone()),
                false,
            );
            let Some(new_wv) = new_win.active_webview() else {
                reply.send_error_code("open_tab_failed", "Failed to create tab for login");
                return;
            };
            (new_wv, true)
        } else {
            reply.send_error_code(
                "no_public_window",
                "No non-private window available for browser_login",
            );
            return;
        };

        let now = Instant::now();
        let tab_id_str = format_tab_id(webview.id());
        let already_on_site = !created_on_target
            && webview.url().as_ref().is_some_and(|cur| {
                mcp_bridge::is_same_site_for_login(cur, &target_url)
                    && mcp_bridge::is_login_origin_authorized(cur, &cred_origin)
            });

        let mut navigated_to_target = created_on_target;
        if !already_on_site && !created_on_target {
            webview.load(target_url.clone());
            navigated_to_target = true;
            self.notify_active_tab_changed();
        }

        let job_id = self.mcp_bridge.borrow_mut().next_job_id();
        let needs_load_wait = created_on_target
            || !already_on_site
            || !matches!(webview.load_status(), LoadStatus::Complete);

        let mut job = PendingLoginJob {
            job_id,
            step_seq: 1,
            webview_id: webview.id(),
            tab_id: tab_id_str,
            target_url,
            cred_origin,
            username: chosen_username,
            password: chosen_password,
            totp_uri: chosen_totp,
            submit,
            use_totp,
            phase: if needs_load_wait {
                LoginPhase::WaitingForLoad {
                    saw_started: false,
                    min_wait_until: now + MIN_LOAD_SETTLE_DELAY,
                    step_deadline: now + MAX_LOGIN_NAV_WAIT,
                }
            } else {
                LoginPhase::DetectingInitial
            },
            navigated_to_target,
            followed_login_link: false,
            filled_username: false,
            filled_password: false,
            filled_totp: false,
            submitted: false,
            last_step: String::new(),
            overall_deadline: now + LOGIN_JOB_DEADLINE,
            reply: Some(reply),
        };

        if needs_load_wait {
            let mut bridge = self.mcp_bridge.borrow_mut();
            bridge.schedule_wakeup(Duration::from_millis(250));
            bridge.pending_logins.insert(job_id, job);
        } else {
            self.dispatch_login_detect(&mut job, &webview, LoginPhase::DetectingInitial);
            if job.reply.is_some() {
                self.mcp_bridge
                    .borrow_mut()
                    .pending_logins
                    .insert(job_id, job);
            }
        }
    }

    fn verify_login_webview_origin(
        &self,
        job: &mut PendingLoginJob,
        webview: &WebView,
    ) -> Option<String> {
        let Some(current_url) = webview.url() else {
            job.finish(McpToolOutcome::error_code(
                "origin_mismatch",
                "Current tab URL is unavailable for login origin verification",
            ));
            return None;
        };
        if !mcp_bridge::is_login_origin_authorized(&current_url, &job.cred_origin)
            || (job.target_url.scheme() == "https" && current_url.scheme() != "https")
        {
            let cur_origin = sanitize_tool_origin(&current_url).unwrap_or_default();
            job.finish(mcp_bridge::origin_mismatch_abort_outcome(
                &cur_origin,
                &job.tab_id,
            ));
            return None;
        }
        let origin = current_url.origin().ascii_serialization();
        if origin == "null" || origin.is_empty() {
            job.finish(mcp_bridge::origin_mismatch_abort_outcome("", &job.tab_id));
            return None;
        }
        Some(origin)
    }

    fn dispatch_login_detect(
        &self,
        job: &mut PendingLoginJob,
        webview: &WebView,
        phase: LoginPhase,
    ) {
        if self.verify_login_webview_origin(job, webview).is_none() {
            return;
        }
        let step_seq = job.next_step_seq();
        job.phase = phase;
        let guard = self
            .mcp_bridge
            .borrow()
            .spawn_js_guard(job.job_id, step_seq);
        webview.evaluate_javascript(mcp_auth::build_login_detect_js(), move |res| {
            guard.resolve(res);
        });
    }

    fn dispatch_login_fill(&self, job: &mut PendingLoginJob, webview: &WebView, second_step: bool) {
        let Some(expected_origin) = self.verify_login_webview_origin(job, webview) else {
            return;
        };
        let step_seq = job.next_step_seq();
        job.phase = LoginPhase::FillingCredentials { second_step };
        let guard = self
            .mcp_bridge
            .borrow()
            .spawn_js_guard(job.job_id, step_seq);
        let creds = job.to_login_credentials(mcp_bridge::unix_now_secs());
        let script =
            mcp_auth::build_login_fill_js_from_credentials(&creds, &expected_origin, job.submit);
        webview.evaluate_javascript(script.expose(), move |res| {
            guard.resolve(res);
        });
        drop(script);
        drop(creds);
    }

    fn dispatch_login_totp_fill(&self, job: &mut PendingLoginJob, webview: &WebView) {
        let Some(expected_origin) = self.verify_login_webview_origin(job, webview) else {
            return;
        };
        let Some(totp_code) = job.generate_live_totp(mcp_bridge::unix_now_secs()) else {
            job.finish(McpToolOutcome::error_code(
                "totp_required",
                "OTP/2FA challenge detected, but no valid TOTP secret is saved for this account",
            ));
            return;
        };
        let step_seq = job.next_step_seq();
        job.phase = LoginPhase::FillingTotp;
        let guard = self
            .mcp_bridge
            .borrow()
            .spawn_js_guard(job.job_id, step_seq);
        let script =
            mcp_auth::build_totp_fill_js_redacted(&totp_code, &expected_origin, job.submit);
        webview.evaluate_javascript(script.expose(), move |res| {
            guard.resolve(res);
        });
        drop(script);
        drop(totp_code);
    }

    fn build_login_success_outcome(
        &self,
        job: &PendingLoginJob,
        webview: &WebView,
    ) -> McpToolOutcome {
        let (final_url, origin) = match webview.url() {
            Some(u) => (
                mcp_bridge::sanitize_url_without_credentials(&u),
                sanitize_tool_origin(&u)
                    .unwrap_or_else(|| sanitize_tool_origin(&job.target_url).unwrap_or_default()),
            ),
            None => (
                String::new(),
                sanitize_tool_origin(&job.target_url).unwrap_or_default(),
            ),
        };
        let final_title = webview.page_title().unwrap_or_default();
        let step = if job.last_step.is_empty() {
            "credentials_submitted".to_owned()
        } else {
            job.last_step.clone()
        };
        McpToolOutcome::json(&serde_json::json!({
            "ok": true,
            "origin": origin,
            "username": job.username,
            "tab_id": job.tab_id,
            "step": step,
            "filled_username": job.filled_username,
            "filled_password": job.filled_password,
            "filled_totp": job.filled_totp,
            "submitted": job.submitted,
            "final_url": final_url,
            "final_title": final_title,
        }))
    }

    fn handle_mcp_login_js_event(&self, event: McpJsEvent) {
        let Some(mut job) = self
            .mcp_bridge
            .borrow_mut()
            .pending_logins
            .remove(&event.job_id)
        else {
            return;
        };
        if job.step_seq != event.step_seq {
            self.mcp_bridge
                .borrow_mut()
                .pending_logins
                .insert(event.job_id, job);
            return;
        }
        let Some(webview) = self.webview_by_id(job.webview_id) else {
            job.finish(McpToolOutcome::error_code(
                "tab_closed",
                "Target tab closed during browser_login",
            ));
            return;
        };

        let val = match event.result {
            Ok(v) => v,
            Err(err) => {
                job.finish(McpToolOutcome::error_code("js_evaluation_failed", &err));
                return;
            },
        };

        let target_origin = sanitize_tool_origin(&job.target_url).unwrap_or_default();
        let mut keep_running = true;

        match job.phase {
            LoginPhase::DetectingInitial => {
                if self
                    .verify_login_webview_origin(&mut job, &webview)
                    .is_none()
                {
                    return;
                }
                match mcp_bridge::decide_initial_detect_action(
                    &val,
                    &job.target_url,
                    &job.cred_origin,
                    job.followed_login_link,
                ) {
                    InitialDetectDecision::AbortOriginMismatch { origin } => {
                        job.finish(mcp_bridge::origin_mismatch_abort_outcome(
                            &origin,
                            &job.tab_id,
                        ));
                        keep_running = false;
                    },
                    InitialDetectDecision::AbortCaptcha { origin } => {
                        job.finish(mcp_bridge::captcha_abort_outcome(&origin, &job.tab_id));
                        keep_running = false;
                    },
                    InitialDetectDecision::AlreadyLoggedIn { origin } => {
                        let final_url = webview
                            .url()
                            .as_ref()
                            .map(mcp_bridge::sanitize_url_without_credentials)
                            .unwrap_or_default();
                        let final_title = webview
                            .url()
                            .as_ref()
                            .filter(|u| is_tool_allowed_url(u))
                            .and_then(|_| webview.page_title())
                            .unwrap_or_default();
                        job.finish(McpToolOutcome::json(&serde_json::json!({
                            "ok": true,
                            "already_logged_in": true,
                            "origin": origin,
                            "username": job.username,
                            "tab_id": job.tab_id,
                            "final_url": final_url,
                            "final_title": final_title,
                        })));
                        keep_running = false;
                    },
                    InitialDetectDecision::NavigateToLoginLink { url } => {
                        if !mcp_bridge::is_login_origin_authorized(&url, &job.cred_origin)
                            || (job.target_url.scheme() == "https" && url.scheme() != "https")
                        {
                            job.finish(mcp_bridge::origin_mismatch_abort_outcome(
                                &sanitize_tool_origin(&url).unwrap_or_default(),
                                &job.tab_id,
                            ));
                            keep_running = false;
                        } else {
                            let now = Instant::now();
                            job.followed_login_link = true;
                            job.phase = LoginPhase::WaitingForLoad {
                                saw_started: false,
                                min_wait_until: now + MIN_LOAD_SETTLE_DELAY,
                                step_deadline: now + MAX_LOGIN_NAV_WAIT,
                            };
                            webview.load(url);
                            self.mcp_bridge
                                .borrow_mut()
                                .schedule_wakeup(Duration::from_millis(250));
                        }
                    },
                    InitialDetectDecision::FailNoLoginForm => {
                        if !job.navigated_to_target
                            && webview.url().as_ref() != Some(&job.target_url)
                        {
                            let now = Instant::now();
                            job.navigated_to_target = true;
                            job.phase = LoginPhase::WaitingForLoad {
                                saw_started: false,
                                min_wait_until: now + MIN_LOAD_SETTLE_DELAY,
                                step_deadline: now + MAX_LOGIN_NAV_WAIT,
                            };
                            webview.load(job.target_url.clone());
                            self.mcp_bridge
                                .borrow_mut()
                                .schedule_wakeup(Duration::from_millis(250));
                        } else {
                            job.finish(McpToolOutcome::error_code(
                                "no_login_form",
                                "No login form detected on target page",
                            ));
                            keep_running = false;
                        }
                    },
                    InitialDetectDecision::ProceedToFill => {
                        self.dispatch_login_fill(&mut job, &webview, false);
                        keep_running = job.reply.is_some();
                    },
                }
            },
            LoginPhase::FillingCredentials { second_step } => {
                job.record_fill_outcome(&val);
                match mcp_bridge::decide_fill_action(
                    &val,
                    job.submit,
                    job.use_totp,
                    job.totp_uri.is_some(),
                    second_step,
                    &job.cred_origin,
                    &target_origin,
                ) {
                    FillStepDecision::AbortCaptcha { origin } => {
                        job.finish(mcp_bridge::captcha_abort_outcome(&origin, &job.tab_id));
                        keep_running = false;
                    },
                    FillStepDecision::WaitForSecondStep => {
                        let delay = MULTI_STEP_SETTLE_DELAY;
                        job.phase = LoginPhase::WaitingSecondStep {
                            ready_at: Instant::now() + delay,
                        };
                        self.mcp_bridge.borrow_mut().schedule_wakeup(delay);
                    },
                    FillStepDecision::WaitForTotpCheck => {
                        let delay = MULTI_STEP_SETTLE_DELAY;
                        job.phase = LoginPhase::WaitingTotpStep {
                            ready_at: Instant::now() + delay,
                        };
                        self.mcp_bridge.borrow_mut().schedule_wakeup(delay);
                    },
                    FillStepDecision::FinishSuccess => {
                        let outcome = self.build_login_success_outcome(&job, &webview);
                        job.finish(outcome);
                        keep_running = false;
                    },
                    FillStepDecision::Fail { error, message } => {
                        job.finish(McpToolOutcome::error(
                            serde_json::json!({
                                "ok": false,
                                "error": error,
                                "message": message,
                                "origin": target_origin,
                                "tab_id": job.tab_id,
                                "step": job.last_step,
                            })
                            .to_string(),
                        ));
                        keep_running = false;
                    },
                }
            },
            LoginPhase::DetectingSecondStep => {
                if self
                    .verify_login_webview_origin(&mut job, &webview)
                    .is_none()
                {
                    return;
                }
                match mcp_bridge::decide_second_step_detect_action(
                    &val,
                    &job.cred_origin,
                    &target_origin,
                ) {
                    SecondStepDetectDecision::AbortOriginMismatch { origin } => {
                        job.finish(mcp_bridge::origin_mismatch_abort_outcome(
                            &origin,
                            &job.tab_id,
                        ));
                        keep_running = false;
                    },
                    SecondStepDetectDecision::AbortCaptcha { origin } => {
                        job.finish(mcp_bridge::captcha_abort_outcome(&origin, &job.tab_id));
                        keep_running = false;
                    },
                    SecondStepDetectDecision::AlreadyLoggedIn { origin } => {
                        let final_url = webview
                            .url()
                            .as_ref()
                            .map(mcp_bridge::sanitize_url_without_credentials)
                            .unwrap_or_default();
                        let final_title = webview
                            .url()
                            .as_ref()
                            .filter(|u| is_tool_allowed_url(u))
                            .and_then(|_| webview.page_title())
                            .unwrap_or_default();
                        job.finish(McpToolOutcome::json(&serde_json::json!({
                            "ok": true,
                            "already_logged_in": true,
                            "origin": origin,
                            "username": job.username,
                            "tab_id": job.tab_id,
                            "final_url": final_url,
                            "final_title": final_title,
                        })));
                        keep_running = false;
                    },
                    SecondStepDetectDecision::ProceedToFillPassword => {
                        self.dispatch_login_fill(&mut job, &webview, true);
                        keep_running = job.reply.is_some();
                    },
                    SecondStepDetectDecision::ProceedToOtpOnly => {
                        if job.use_totp && job.totp_uri.is_some() {
                            self.dispatch_login_totp_fill(&mut job, &webview);
                            keep_running = job.reply.is_some();
                        } else {
                            job.finish(McpToolOutcome::error_code(
                                "totp_required",
                                "OTP/2FA challenge detected — TOTP secret required",
                            ));
                            keep_running = false;
                        }
                    },
                    SecondStepDetectDecision::Fail { error, message } => {
                        job.finish(McpToolOutcome::error_code(&error, &message));
                        keep_running = false;
                    },
                }
            },
            LoginPhase::DetectingTotpStep => {
                if self
                    .verify_login_webview_origin(&mut job, &webview)
                    .is_none()
                {
                    return;
                }
                match mcp_bridge::decide_totp_detect_action(&val, &job.cred_origin, &target_origin)
                {
                    TotpDetectDecision::AbortOriginMismatch { origin } => {
                        job.finish(mcp_bridge::origin_mismatch_abort_outcome(
                            &origin,
                            &job.tab_id,
                        ));
                        keep_running = false;
                    },
                    TotpDetectDecision::AbortCaptcha { origin } => {
                        job.finish(mcp_bridge::captcha_abort_outcome(&origin, &job.tab_id));
                        keep_running = false;
                    },
                    TotpDetectDecision::ProceedToFillTotp => {
                        self.dispatch_login_totp_fill(&mut job, &webview);
                        keep_running = job.reply.is_some();
                    },
                    TotpDetectDecision::FinishWithoutOtp => {
                        let outcome = self.build_login_success_outcome(&job, &webview);
                        job.finish(outcome);
                        keep_running = false;
                    },
                }
            },
            LoginPhase::FillingTotp => {
                if val.get("blocked").and_then(serde_json::Value::as_str)
                    == Some("captcha_detected")
                {
                    job.finish(mcp_bridge::captcha_abort_outcome(
                        &target_origin,
                        &job.tab_id,
                    ));
                } else {
                    job.record_fill_outcome(&val);
                    if val.get("ok") == Some(&serde_json::Value::Bool(true)) {
                        let outcome = self.build_login_success_outcome(&job, &webview);
                        job.finish(outcome);
                    } else {
                        let error = val
                            .get("error")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("totp_fill_failed");
                        let message = val
                            .get("message")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("Could not fill TOTP verification code on page");
                        job.finish(McpToolOutcome::error(
                            serde_json::json!({
                                "ok": false,
                                "error": error,
                                "message": message,
                                "origin": target_origin,
                                "tab_id": job.tab_id,
                                "step": job.last_step,
                            })
                            .to_string(),
                        ));
                    }
                }
                keep_running = false;
            },
            LoginPhase::WaitingForLoad { .. }
            | LoginPhase::WaitingSecondStep { .. }
            | LoginPhase::WaitingTotpStep { .. } => {},
        }

        if keep_running && job.reply.is_some() {
            self.mcp_bridge
                .borrow_mut()
                .pending_logins
                .insert(job.job_id, job);
        }
    }

    fn advance_pending_mcp_logins(&self, now: Instant) {
        let job_ids: Vec<u64> = self
            .mcp_bridge
            .borrow()
            .pending_logins
            .keys()
            .copied()
            .collect();

        for job_id in job_ids {
            let Some(mut job) = self.mcp_bridge.borrow_mut().pending_logins.remove(&job_id) else {
                continue;
            };

            if now >= job.overall_deadline {
                job.finish(McpToolOutcome::error_code(
                    "login_timeout",
                    "browser_login exceeded the 60 second overall deadline",
                ));
                continue;
            }

            let Some(webview) = self.webview_by_id(job.webview_id) else {
                job.finish(McpToolOutcome::error_code(
                    "tab_closed",
                    "Target tab closed during browser_login",
                ));
                continue;
            };

            match job.phase {
                LoginPhase::WaitingForLoad {
                    saw_started,
                    min_wait_until,
                    step_deadline,
                } => {
                    let ready = (now >= min_wait_until
                        && (saw_started || webview.url().as_ref() == Some(&job.target_url))
                        && matches!(
                            webview.load_status(),
                            LoadStatus::Complete | LoadStatus::Stopped
                        ))
                        || now >= step_deadline;
                    if ready {
                        self.dispatch_login_detect(
                            &mut job,
                            &webview,
                            LoginPhase::DetectingInitial,
                        );
                    }
                },
                LoginPhase::WaitingSecondStep { ready_at } => {
                    if now >= ready_at {
                        self.dispatch_login_detect(
                            &mut job,
                            &webview,
                            LoginPhase::DetectingSecondStep,
                        );
                    }
                },
                LoginPhase::WaitingTotpStep { ready_at } => {
                    if now >= ready_at {
                        self.dispatch_login_detect(
                            &mut job,
                            &webview,
                            LoginPhase::DetectingTotpStep,
                        );
                    }
                },
                LoginPhase::DetectingInitial
                | LoginPhase::FillingCredentials { .. }
                | LoginPhase::DetectingSecondStep
                | LoginPhase::DetectingTotpStep
                | LoginPhase::FillingTotp => {},
            }

            if job.reply.is_some() {
                self.mcp_bridge
                    .borrow_mut()
                    .pending_logins
                    .insert(job.job_id, job);
            }
        }
    }

    fn start_mcp_logout_job(
        &self,
        tab_id: Option<String>,
        site: Option<String>,
        clear_session: bool,
        reply: McpReplyGuard,
    ) {
        let target_tab: Option<(Rc<ServoShellWindow>, WebView, Url, String)> =
            if let Some(req_id) = tab_id.as_deref() {
                match self.resolve_validated_mcp_tab(Some(req_id)) {
                    Ok((win, wv, origin)) => wv.url().map(|u| (win, wv, u, origin)),
                    Err(outcome) => {
                        reply.send(outcome);
                        return;
                    },
                }
            } else if let Some(site_hint) = site.as_deref() {
                let Some(hint_url) = mcp_bridge::resolve_login_target_url(site_hint) else {
                    reply.send_error_code(
                        "invalid_site",
                        "Could not resolve site hint to a valid public http(s) URL",
                    );
                    return;
                };
                let mut found = None;
                for win in self.windows.borrow().iter() {
                    if win.is_private() {
                        continue;
                    }
                    for (_id, wv) in win.webviews() {
                        if wv.is_private() {
                            continue;
                        }
                        if let Some(u) = wv.url()
                            && mcp_bridge::url_matches_site_for_logout(&u, &hint_url)
                            && let Some(origin) = sanitize_tool_origin(&u)
                        {
                            found = Some((win.clone(), wv, u, origin));
                            break;
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                if found.is_none() {
                    if clear_session {
                        self.clear_site_data_for_url(&hint_url);
                        reply.send(McpToolOutcome::json(&serde_json::json!({
                            "ok": true,
                            "origin": sanitize_tool_origin(&hint_url).unwrap_or_default(),
                            "ui_logout_clicked": false,
                            "session_cleared": true,
                        })));
                    } else {
                        reply.send_error_code(
                            "tab_not_found",
                            "No open non-private tab found matching the specified site",
                        );
                    }
                    return;
                }
                found
            } else {
                match self.resolve_validated_mcp_tab(None) {
                    Ok((win, wv, origin)) => wv.url().map(|u| (win, wv, u, origin)),
                    Err(outcome) => {
                        reply.send(outcome);
                        return;
                    },
                }
            };

        let Some((_window, webview, tab_url, origin)) = target_tab else {
            reply.send_error_code(
                "tab_url_unavailable",
                "Target tab has no active http(s) URL",
            );
            return;
        };

        let job_id = self.mcp_bridge.borrow_mut().next_job_id();
        let tab_id_str = format_tab_id(webview.id());
        let guard = self.mcp_bridge.borrow().spawn_js_guard(job_id, 1);
        let job = PendingLogoutJob {
            job_id,
            step_seq: 1,
            webview_id: webview.id(),
            tab_id: tab_id_str,
            origin,
            tab_url,
            clear_session,
            phase: LogoutPhase::RunningUiLogout,
            deadline: Instant::now() + crate::browser::mcp_server::DEFAULT_TOOL_CALL_TIMEOUT,
            reply: Some(reply),
        };
        self.mcp_bridge
            .borrow_mut()
            .pending_logouts
            .insert(job_id, job);
        webview.evaluate_javascript(mcp_auth::build_logout_js(), move |res| {
            guard.resolve(res);
        });
    }

    fn handle_mcp_logout_js_event(&self, event: McpJsEvent) {
        let Some(mut job) = self
            .mcp_bridge
            .borrow_mut()
            .pending_logouts
            .remove(&event.job_id)
        else {
            return;
        };
        if job.step_seq != event.step_seq {
            self.mcp_bridge
                .borrow_mut()
                .pending_logouts
                .insert(event.job_id, job);
            return;
        }

        match job.phase {
            LogoutPhase::RunningUiLogout => {
                let ui_logout_clicked = matches!(
                    event.result,
                    Ok(ref val) if val.get("ok") == Some(&serde_json::Value::Bool(true))
                );
                if job.clear_session {
                    if ui_logout_clicked {
                        let delay = LOGOUT_SETTLE_DELAY;
                        job.phase = LogoutPhase::WaitingBeforeSessionClear {
                            ready_at: (Instant::now() + delay).min(job.deadline),
                            ui_logout_clicked: true,
                        };
                        self.mcp_bridge.borrow_mut().schedule_wakeup(delay);
                        self.mcp_bridge
                            .borrow_mut()
                            .pending_logouts
                            .insert(job.job_id, job);
                    } else {
                        self.execute_logout_session_clear(job, false);
                    }
                } else {
                    let mut payload = serde_json::json!({
                        "ok": ui_logout_clicked,
                        "origin": job.origin,
                        "tab_id": job.tab_id,
                        "ui_logout_clicked": ui_logout_clicked,
                        "session_cleared": false,
                    });
                    if ui_logout_clicked {
                        job.finish(McpToolOutcome::json(&payload));
                    } else {
                        if let Ok(ref val) = event.result {
                            if let Some(menu_ref) = val
                                .get("account_menu_ref")
                                .and_then(serde_json::Value::as_str)
                            {
                                payload["account_menu_ref"] = serde_json::json!(menu_ref);
                            }
                            if let Some(err) = val.get("error").and_then(serde_json::Value::as_str)
                            {
                                payload["error"] = serde_json::json!(err);
                            }
                        }
                        job.finish(McpToolOutcome::error(payload.to_string()));
                    }
                }
            },
            LogoutPhase::ClearingOriginStorage { ui_logout_clicked } => match event.result {
                Ok(ref val) if val.get("ok") == Some(&serde_json::Value::Bool(true)) => {
                    job.finish(McpToolOutcome::json(&serde_json::json!({
                        "ok": true,
                        "origin": job.origin,
                        "tab_id": job.tab_id,
                        "ui_logout_clicked": ui_logout_clicked,
                        "session_cleared": true,
                    })));
                },
                Ok(ref val) => {
                    let err_code = val
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("clear_storage_failed");
                    let err_msg = val
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("Failed to clear origin storage");
                    job.finish(McpToolOutcome::error(
                        serde_json::json!({
                            "ok": false,
                            "error": err_code,
                            "message": err_msg,
                            "origin": job.origin,
                            "tab_id": job.tab_id,
                            "ui_logout_clicked": ui_logout_clicked,
                            "session_cleared": false,
                        })
                        .to_string(),
                    ));
                },
                Err(err) => {
                    job.finish(McpToolOutcome::error(
                        serde_json::json!({
                            "ok": false,
                            "error": "clear_storage_failed",
                            "message": err,
                            "origin": job.origin,
                            "tab_id": job.tab_id,
                            "ui_logout_clicked": ui_logout_clicked,
                            "session_cleared": false,
                        })
                        .to_string(),
                    ));
                },
            },
            LogoutPhase::WaitingBeforeSessionClear { .. } => {},
        }
    }

    fn execute_logout_session_clear(&self, mut job: PendingLogoutJob, ui_logout_clicked: bool) {
        self.clear_site_data_for_url(&job.tab_url);
        if let Some(webview) = self.webview_by_id(job.webview_id)
            && !webview.is_private()
            && webview
                .url()
                .as_ref()
                .is_some_and(|u| mcp_bridge::url_matches_site_for_logout(u, &job.tab_url))
        {
            let step_seq = job.next_step_seq();
            job.phase = LogoutPhase::ClearingOriginStorage { ui_logout_clicked };
            let guard = self
                .mcp_bridge
                .borrow()
                .spawn_js_guard(job.job_id, step_seq);
            self.mcp_bridge
                .borrow_mut()
                .pending_logouts
                .insert(job.job_id, job);
            webview.evaluate_javascript(mcp_auth::build_clear_origin_storage_js(), move |res| {
                guard.resolve(res);
            });
            return;
        }
        job.finish(McpToolOutcome::json(&serde_json::json!({
            "ok": true,
            "origin": job.origin,
            "tab_id": job.tab_id,
            "ui_logout_clicked": ui_logout_clicked,
            "session_cleared": true,
        })));
    }

    fn advance_pending_mcp_logouts(&self, now: Instant) {
        let job_ids: Vec<u64> = self
            .mcp_bridge
            .borrow()
            .pending_logouts
            .keys()
            .copied()
            .collect();
        for id in job_ids {
            let Some(mut job) = self.mcp_bridge.borrow_mut().pending_logouts.remove(&id) else {
                continue;
            };
            if now >= job.deadline {
                job.finish(McpToolOutcome::error_code(
                    "logout_timeout",
                    "browser_logout exceeded timeout",
                ));
                continue;
            }
            match job.phase {
                LogoutPhase::WaitingBeforeSessionClear {
                    ready_at,
                    ui_logout_clicked,
                } if now >= ready_at => {
                    self.execute_logout_session_clear(job, ui_logout_clicked);
                },
                LogoutPhase::RunningUiLogout
                | LogoutPhase::WaitingBeforeSessionClear { .. }
                | LogoutPhase::ClearingOriginStorage { .. } => {
                    self.mcp_bridge
                        .borrow_mut()
                        .pending_logouts
                        .insert(job.job_id, job);
                },
            }
        }
    }

    fn clear_site_data_for_url(&self, url: &Url) {
        let mut sites = mcp_bridge::extract_site_descriptors_for_url(url);
        if let Some(host) = url.host_str()
            && !cfg!(test)
        {
            for site_data in self.servo.site_data_manager().site_data(StorageType::all()) {
                let name = site_data.name();
                if mcp_bridge::host_matches_site_descriptor(host, &name)
                    && mcp_bridge::is_allowed_site_descriptor(&name)
                    && servo::is_reg_domain(&name)
                    && !sites.contains(&name)
                {
                    sites.push(name);
                }
            }
        }
        if !sites.is_empty() {
            let site_refs: Vec<&str> = sites.iter().map(String::as_str).collect();
            self.servo
                .site_data_manager()
                .clear_public_site_data(&site_refs, StorageType::all());
        }
    }
}

struct WeakRunningAppStateDelegate(Weak<RunningAppState>);

impl WebViewDelegate for WeakRunningAppStateDelegate {
    fn screen_geometry(&self, webview: WebView) -> Option<servo::ScreenGeometry> {
        self.0.upgrade()?.screen_geometry(webview)
    }

    fn notify_status_text_changed(&self, webview: WebView, status: Option<String>) {
        if let Some(state) = self.0.upgrade() {
            state.notify_status_text_changed(webview, status);
        }
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        if let Some(state) = self.0.upgrade() {
            state.notify_url_changed(webview, url);
        }
    }

    fn notify_history_changed(&self, webview: WebView, entries: Vec<Url>, current: usize) {
        if let Some(state) = self.0.upgrade() {
            state.notify_history_changed(webview, entries, current);
        }
    }

    fn notify_page_title_changed(&self, webview: WebView, title: Option<String>) {
        if let Some(state) = self.0.upgrade() {
            state.notify_page_title_changed(webview, title);
        }
    }

    fn request_download(&self, webview: WebView, request: DownloadRequest) {
        if let Some(state) = self.0.upgrade() {
            state.request_download(webview, request);
        }
    }

    fn request_move_to(&self, webview: WebView, new_position: DeviceIntPoint) {
        if let Some(state) = self.0.upgrade() {
            state.request_move_to(webview, new_position);
        }
    }

    fn request_resize_to(&self, webview: WebView, requested_outer_size: DeviceIntSize) {
        if let Some(state) = self.0.upgrade() {
            state.request_resize_to(webview, requested_outer_size);
        }
    }

    fn request_authentication(
        &self,
        webview: WebView,
        authentication_request: AuthenticationRequest,
    ) {
        if let Some(state) = self.0.upgrade() {
            state.request_authentication(webview, authentication_request);
        }
    }

    fn request_create_new(&self, parent_webview: WebView, request: CreateNewWebViewRequest) {
        if let Some(state) = self.0.upgrade() {
            state.request_create_new(parent_webview, request);
        }
    }

    fn notify_closed(&self, webview: WebView) {
        if let Some(state) = self.0.upgrade() {
            state.notify_closed(webview);
        }
    }

    fn notify_input_event_handled(
        &self,
        webview: WebView,
        id: InputEventId,
        result: InputEventResult,
    ) {
        if let Some(state) = self.0.upgrade() {
            state.notify_input_event_handled(webview, id, result);
        }
    }

    fn notify_cursor_changed(&self, webview: WebView, cursor: Cursor) {
        if let Some(state) = self.0.upgrade() {
            state.notify_cursor_changed(webview, cursor);
        }
    }

    fn notify_custom_cursors_removed(&self, webview: WebView, cursors: &[CursorId]) {
        if let Some(state) = self.0.upgrade() {
            state.notify_custom_cursors_removed(webview, cursors);
        }
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        if let Some(state) = self.0.upgrade() {
            state.notify_load_status_changed(webview, status);
        }
    }

    fn notify_login_form_submitted(&self, webview: WebView, submission: LoginFormSubmission) {
        if let Some(state) = self.0.upgrade() {
            state.notify_login_form_submitted(webview, submission);
        }
    }

    fn request_password_credential(&self, webview: WebView, request: PasswordCredentialRequest) {
        if let Some(state) = self.0.upgrade() {
            state.request_password_credential(webview, request);
        } else {
            request.answer(None);
        }
    }

    fn prevent_silent_credential_access(&self, webview: WebView, origin: String) {
        if let Some(state) = self.0.upgrade() {
            state.prevent_silent_credential_access(webview, origin);
        }
    }

    fn notify_fullscreen_state_changed(&self, webview: WebView, fullscreen_state: bool) {
        if let Some(state) = self.0.upgrade() {
            state.notify_fullscreen_state_changed(webview, fullscreen_state);
        }
    }

    fn show_bluetooth_device_dialog(
        &self,
        webview: WebView,
        request: BluetoothDeviceSelectionRequest,
    ) {
        if let Some(state) = self.0.upgrade() {
            state.show_bluetooth_device_dialog(webview, request);
        }
    }

    fn request_permission(&self, webview: WebView, permission_request: PermissionRequest) {
        if let Some(state) = self.0.upgrade() {
            state.request_permission(webview, permission_request);
        }
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        if let Some(state) = self.0.upgrade() {
            state.notify_new_frame_ready(webview);
        }
    }

    fn show_embedder_control(&self, webview: WebView, embedder_control: EmbedderControl) {
        if let Some(state) = self.0.upgrade() {
            state.show_embedder_control(webview, embedder_control);
        }
    }

    fn hide_embedder_control(&self, webview: WebView, embedder_control_id: EmbedderControlId) {
        if let Some(state) = self.0.upgrade() {
            state.hide_embedder_control(webview, embedder_control_id);
        }
    }

    fn notify_favicon_changed(&self, webview: WebView) {
        if let Some(state) = self.0.upgrade() {
            state.notify_favicon_changed(webview);
        }
    }

    fn notify_crashed(&self, webview: WebView, reason: String, backtrace: Option<String>) {
        if let Some(state) = self.0.upgrade() {
            state.notify_crashed(webview, reason, backtrace);
        }
    }

    fn show_console_message(&self, webview: WebView, level: ConsoleLogLevel, message: String) {
        if let Some(state) = self.0.upgrade() {
            state.show_console_message(webview, level, message);
        }
    }

    fn notify_accessibility_tree_update(
        &self,
        webview: WebView,
        tree_update: accesskit::TreeUpdate,
    ) {
        if let Some(state) = self.0.upgrade() {
            state.notify_accessibility_tree_update(webview, tree_update);
        }
    }
}

impl WebViewDelegate for RunningAppState {
    fn screen_geometry(&self, webview: WebView) -> Option<servo::ScreenGeometry> {
        self.maybe_platform_window_for_webview(&webview)
            .map(|platform_window| platform_window.screen_geometry())
    }

    fn notify_status_text_changed(&self, webview: WebView, _status: Option<String>) {
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.set_needs_update();
        }
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        if !webview.is_private() {
            let title = webview.page_title().unwrap_or_default();
            self.history_store.record_visit(url.as_str(), &title, false);
            self.bump_history_generation();
            self.persist_session_if_non_empty();
        }
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.on_webview_navigated(webview.id());
            window.set_needs_update();
        }
        self.notify_active_tab_changed();
    }

    fn notify_history_changed(&self, webview: WebView, _entries: Vec<Url>, _current: usize) {
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.set_needs_update();
        }
    }

    fn notify_page_title_changed(&self, webview: WebView, title: Option<String>) {
        if !webview.is_private() {
            if let (Some(url), Some(title)) = (webview.url(), title) {
                self.history_store.update_title(url.as_str(), &title, false);
                self.bump_history_generation();
            }
            self.persist_session_if_non_empty();
        }
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.set_needs_update();
            window.set_needs_repaint();
        }
        self.notify_active_tab_changed();
    }

    fn request_download(&self, webview: WebView, request: DownloadRequest) {
        let Some(window) = self.maybe_window_for_webview(&webview) else {
            return;
        };
        let is_private = webview.is_private() || window.is_private();
        let tracked = self.start_download(request.url, request.suggested_filename, is_private);
        if tracked && !self.servoshell_preferences.headless {
            window.set_downloads_panel_open(true);
        }
        window.set_needs_update();
        window.set_needs_repaint();
    }

    fn request_move_to(&self, webview: WebView, new_position: DeviceIntPoint) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.set_position(new_position);
        }
    }

    fn request_resize_to(&self, webview: WebView, requested_outer_size: DeviceIntSize) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.request_resize(&webview, requested_outer_size);
        }
    }

    fn request_authentication(
        &self,
        webview: WebView,
        authentication_request: AuthenticationRequest,
    ) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.show_http_authentication_dialog(webview.id(), authentication_request);
        }
    }

    fn request_create_new(&self, parent_webview: WebView, request: CreateNewWebViewRequest) {
        let Some(window) = self.maybe_window_for_webview(&parent_webview) else {
            return;
        };
        let is_private = parent_webview.is_private() || window.is_private();

        // When WebDriver wants to open a new WebView, do this in a new window. Normally, servoshell
        // throttles WebViews that are hidden, but WebDriver expects all opened WebViews to stay
        // active. Using a separate window ensures this.
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            window.queue_user_interface_command(UserInterfaceCommand::NewWindow {
                creation_request: TopLevelWebViewCreationRequest::WithCreateRequest(request),
                is_private,
            });
            return;
        }

        let platform_window = window.platform_window();
        #[allow(unused_mut)]
        let mut builder = request
            .builder(platform_window.rendering_context())
            .hidpi_scale_factor(platform_window.hidpi_scale_factor())
            .user_content_manager(self.user_content_manager.clone())
            .is_private(is_private)
            .delegate(parent_webview.delegate());

        #[cfg(all(
            feature = "gamepad",
            not(any(target_os = "android", target_env = "ohos"))
        ))]
        if let Some(gamepad_delegate) = self.gamepad_delegate() {
            builder = builder.gamepad_delegate(gamepad_delegate);
        }

        #[cfg(target_os = "macos")]
        {
            builder =
                builder.geolocation_delegate(crate::geolocation::CoreLocationDelegate::shared());
        }

        let webview = builder.build();
        let default_zoom =
            (self.browser_settings.borrow().default_zoom_percent as f32 / 100.0).clamp(0.25, 3.0);
        if (default_zoom - 1.0).abs() > f32::EPSILON {
            webview.set_page_zoom(default_zoom);
        }
        if self.accessibility_active() {
            webview.set_accessibility_active(true);
        }

        window.add_webview(webview.clone());
        window.activate_webview(webview.id());
        if !is_private {
            self.persist_session_if_non_empty();
        }
        self.notify_active_tab_changed();
    }

    fn notify_closed(&self, webview: WebView) {
        let webview_id = webview.id();
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            if window.webview_by_id(webview_id).is_some() {
                self.record_closed_tab_from_webview(window.is_private(), &webview);
            }
            window.close_webview(webview_id);
        }
        self.cleanup_closed_webview(webview_id);
        self.persist_session_if_non_empty();
        self.notify_active_tab_changed();
    }

    fn notify_input_event_handled(
        &self,
        webview: WebView,
        id: InputEventId,
        result: InputEventResult,
    ) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.notify_input_event_handled(&webview, id, result);
        }

        let mut pending = self.pending_webdriver_events.borrow_mut();
        pending.remove(&id);
        if pending.is_empty() && pending.capacity() > 32 {
            pending.shrink_to_fit();
        }
    }

    fn notify_cursor_changed(&self, webview: WebView, cursor: Cursor) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.set_cursor(cursor);
        }
    }

    fn notify_custom_cursors_removed(&self, webview: WebView, cursors: &[CursorId]) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.clear_custom_cursors(cursors);
        }
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.set_needs_update();
        }

        if matches!(status, LoadStatus::Complete) {
            self.maybe_autofill_passwords(&webview);
        }
        if !self.mcp_bridge.borrow().pending_logins.is_empty() {
            let webview_id = webview.id();
            let mut wake_needed = false;
            for job in self.mcp_bridge.borrow_mut().pending_logins.values_mut() {
                if job.webview_id == webview_id
                    && let LoginPhase::WaitingForLoad { saw_started, .. } = &mut job.phase
                    && matches!(
                        status,
                        LoadStatus::Started
                            | LoadStatus::HeadParsed
                            | LoadStatus::Complete
                            | LoadStatus::Stopped
                    )
                {
                    *saw_started = true;
                    if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
                        wake_needed = true;
                    }
                }
            }
            if wake_needed {
                self.event_loop_waker.wake();
            }
        }
        if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
            // Fork (timpim): a load leaves freed heap behind; ask the allocator to give
            // those pages back once the page settles, as discarding a tab already does.
            let purge_due = Instant::now() + PURGE_AFTER_DISCARD_DELAY;
            self.purge_after_discard.set(Some(purge_due));
            self.purge_attempts_left.set(3);
            self.maybe_request_screenshot(webview);
        }
        self.notify_active_tab_changed();
    }

    fn notify_login_form_submitted(&self, webview: WebView, submission: LoginFormSubmission) {
        let Some(window) = self.maybe_window_for_webview(&webview) else {
            return;
        };
        if webview.is_private() || window.is_private() {
            return;
        }
        // Headless test hook: save without showing the prompt.
        if std::env::var_os("TIMPIM_PASSWORD_AUTO_SAVE").is_some() {
            self.store_credential(&submission);
            return;
        }
        let previous_window_id = self
            .pending_password_save
            .borrow_mut()
            .replace((window.id(), submission))
            .map(|(owner_id, _)| owner_id);
        if let Some(prev_id) = previous_window_id &&
            prev_id != window.id() &&
            let Some(prev_window) = self.window(prev_id)
        {
            prev_window.set_needs_update();
            prev_window.set_needs_repaint();
        }
        window.set_needs_update();
        window.set_needs_repaint();
    }

    fn request_password_credential(&self, webview: WebView, request: PasswordCredentialRequest) {
        if !pref!(password_manager_enabled) || !self.password_vault_exists() {
            request.answer(None);
            return;
        }
        let Some(window) = self.maybe_window_for_webview(&webview) else {
            request.answer(None);
            return;
        };

        let origin = request.origin().to_owned();
        let metas = self
            .with_password_vault(|vault| vault.list_for_origin(&origin).unwrap_or_default())
            .unwrap_or_default();
        if metas.is_empty() {
            request.answer(None);
            return;
        }

        let is_private = webview.is_private() || window.is_private();
        let silent_blocked = self.is_silent_access_blocked(&origin, is_private);
        let can_answer_silently = !is_private && !silent_blocked && metas.len() == 1;

        match request.mediation() {
            CredentialMediationRequirement::Silent => {
                let credential = if can_answer_silently {
                    let username = metas[0].username.clone();
                    self.with_password_vault(|vault| {
                        vault.get_password(&origin, &username).unwrap_or_default()
                    })
                    .flatten()
                    .map(|password| LoginFormSubmission {
                        origin,
                        username,
                        password,
                    })
                } else {
                    None
                };
                request.answer(credential);
            },
            CredentialMediationRequirement::Optional if can_answer_silently => {
                let username = metas[0].username.clone();
                let credential = self
                    .with_password_vault(|vault| {
                        vault.get_password(&origin, &username).unwrap_or_default()
                    })
                    .flatten()
                    .map(|password| LoginFormSubmission {
                        origin,
                        username,
                        password,
                    });
                request.answer(credential);
            },
            CredentialMediationRequirement::Optional |
            CredentialMediationRequirement::Required |
            CredentialMediationRequirement::Conditional => {
                if self.servoshell_preferences.headless {
                    request.answer(None);
                    return;
                }
                let usernames: Vec<String> = metas.into_iter().map(|meta| meta.username).collect();
                let previous = self.pending_credential_chooser.borrow_mut().replace(
                    PendingCredentialChooser {
                        window_id: window.id(),
                        origin,
                        usernames,
                        request,
                    },
                );
                if let Some(previous) = previous {
                    previous.request.answer(None);
                    if previous.window_id != window.id() &&
                        let Some(prev_window) = self.window(previous.window_id)
                    {
                        prev_window.set_needs_update();
                        prev_window.set_needs_repaint();
                    }
                }
                window.set_needs_update();
                window.set_needs_repaint();
            },
        }
    }

    fn prevent_silent_credential_access(&self, webview: WebView, origin: String) {
        let is_private = webview.is_private() ||
            self.maybe_window_for_webview(&webview)
                .is_some_and(|window| window.is_private());
        if is_private {
            self.private_silent_credential_access_prevented
                .borrow_mut()
                .insert(origin);
            return;
        }
        self.silent_credential_access_prevented
            .borrow_mut()
            .insert(origin.clone());
        if self.password_vault_exists() {
            if let Some(Err(error)) =
                self.with_password_vault(|vault| vault.set_silent_access_blocked(&origin, true))
            {
                warn!("Could not persist preventSilentAccess for {origin}: {error}");
            }
        }
    }

    fn notify_fullscreen_state_changed(&self, webview: WebView, fullscreen_state: bool) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.set_fullscreen(fullscreen_state);
        }
    }

    fn show_bluetooth_device_dialog(
        &self,
        webview: WebView,
        request: BluetoothDeviceSelectionRequest,
    ) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.show_bluetooth_device_dialog(webview.id(), request);
        }
    }

    fn request_permission(&self, webview: WebView, permission_request: PermissionRequest) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.show_permission_dialog(webview.id(), permission_request);
        }
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.set_needs_repaint();
        }
    }

    fn show_embedder_control(&self, webview: WebView, embedder_control: EmbedderControl) {
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            if matches!(&embedder_control, EmbedderControl::SimpleDialog(..)) {
                self.interrupt_webdriver_script_evaluation();

                // Dialogs block the page load, so need need to notify WebDriver
                if let Some(sender) = self
                    .webdriver_senders
                    .borrow_mut()
                    .load_status_senders
                    .get(&webview.id())
                {
                    let _ = sender.send(WebDriverLoadStatusMessage {
                        webview_id: webview.id(),
                        status: LoadStatus::Stopped,
                    });
                };
            }

            self.webdriver_embedder_controls
                .show_embedder_control(webview.id(), embedder_control);
            return;
        }

        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.show_embedder_control(webview, embedder_control);
        }
    }

    fn hide_embedder_control(&self, webview: WebView, embedder_control_id: EmbedderControlId) {
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            self.webdriver_embedder_controls
                .hide_embedder_control(webview.id(), embedder_control_id);
            return;
        }

        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.hide_embedder_control(webview, embedder_control_id);
        }
    }

    fn notify_favicon_changed(&self, webview: WebView) {
        if let Some(window) = self.maybe_window_for_webview(&webview) {
            window.notify_favicon_changed(webview);
        }
    }

    fn notify_crashed(&self, webview: WebView, reason: String, backtrace: Option<String>) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.notify_crashed(webview, reason, backtrace);
        }
    }

    fn show_console_message(&self, webview: WebView, level: ConsoleLogLevel, message: String) {
        if self.servoshell_preferences.mcp_mode {
            log::log!(level.into(), "{message}");
            return;
        }
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.show_console_message(level, &message);
        }
    }

    fn notify_accessibility_tree_update(
        &self,
        webview: WebView,
        tree_update: accesskit::TreeUpdate,
    ) {
        if let Some(platform_window) = self.maybe_platform_window_for_webview(&webview) {
            platform_window.notify_accessibility_tree_update(webview, tree_update);
        }
    }
}

struct ServoShellServoDelegate {
    mcp_mode: bool,
}
impl ServoDelegate for ServoShellServoDelegate {
    fn notify_devtools_server_started(&self, port: u16, _token: String) {
        info!("Devtools Server running on port {port}");
    }

    fn request_devtools_connection(&self, request: AllowOrDenyRequest) {
        request.allow();
    }

    fn notify_error(&self, error: ServoError) {
        error!("Saw Servo error: {error:?}!");
    }

    fn show_console_message(&self, level: ConsoleLogLevel, message: String) {
        // Never print page/console output to stdout while running as an MCP stdio server.
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        if !self.mcp_mode {
            println!("{message}");
        }
        log::log!(level.into(), "{message}");
    }
}

fn save_data_url_download(url: Url, suggested_filename: Option<String>, downloads_dir: PathBuf) {
    let spawn_bg = url.as_str().len() > INLINE_DATA_URL_WRITE_THRESHOLD;
    let run = move || {
        let Some((mime_essence, bytes)) = decode_data_url(&url) else {
            warn!("Could not decode data: URL download payload");
            return;
        };
        let raw_name = suggested_filename
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let ext = mime_guess::get_mime_extensions_str(&mime_essence)
                    .and_then(|exts| exts.first().copied())
                    .unwrap_or("bin");
                format!("download.{ext}")
            });
        let reserved = match reserve_unique_destination(&downloads_dir, &raw_name) {
            Ok(reserved) => reserved,
            Err(error) => {
                warn!("Could not create file for data: URL download: {error}");
                return;
            },
        };
        let write_result = (|| -> std::io::Result<()> {
            let mut writer = BufWriter::new(reserved.part_file);
            writer.write_all(&bytes)?;
            writer.flush()?;
            let file = writer
                .into_inner()
                .map_err(|into_inner_err| into_inner_err.into_error())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&reserved.part_path, &reserved.final_path)?;
            Ok(())
        })();
        match write_result {
            Ok(()) => info!(
                "Saved data: URL download to {}",
                reserved.final_path.display()
            ),
            Err(error) => {
                let _ = fs::remove_file(&reserved.part_path);
                warn!("Could not write data: URL download: {error}");
            },
        }
        drop(bytes);
        if spawn_bg {
            let _ = servo_allocator::purge_freed_pages();
        }
    };

    if spawn_bg {
        if let Err(error) = std::thread::Builder::new()
            .name("timpim-data-download".to_owned())
            .spawn(run)
        {
            warn!("Could not spawn data: URL download worker thread: {error}");
        }
    } else {
        run();
    }
}

fn decode_data_url(url: &Url) -> Option<(String, Vec<u8>)> {
    if url.scheme() != "data" {
        return None;
    }
    let after_scheme = url.as_str().strip_prefix("data:")?;
    let without_fragment = after_scheme.split('#').next().unwrap_or(after_scheme);
    let (meta, payload) = without_fragment.split_once(',')?;

    let meta_trimmed = meta.trim();
    let (mime_raw, is_base64) = match meta_trimmed.rsplit_once(';') {
        Some((prefix, suffix)) if suffix.trim().eq_ignore_ascii_case("base64") => {
            (prefix.trim(), true)
        },
        _ if meta_trimmed.eq_ignore_ascii_case("base64") => ("", true),
        _ => (meta_trimmed, false),
    };
    let mime_essence = mime_raw
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("text/plain")
        .to_ascii_lowercase();

    let bytes = if is_base64 {
        let max_encoded = MAX_DATA_URL_DOWNLOAD_BYTES.saturating_mul(4) / 3 + 16;
        let unescaped = percent_decode_cow(payload.as_bytes(), max_encoded)?;
        decode_base64_forgiving(&unescaped, MAX_DATA_URL_DOWNLOAD_BYTES)?
    } else {
        percent_decode_cow(payload.as_bytes(), MAX_DATA_URL_DOWNLOAD_BYTES)?.into_owned()
    };
    Some((mime_essence, bytes))
}

#[inline]
fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_cow(input: &[u8], max_bytes: usize) -> Option<Cow<'_, [u8]>> {
    let Some(first_pct) = input.iter().position(|&b| b == b'%') else {
        return (input.len() <= max_bytes).then_some(Cow::Borrowed(input));
    };
    if first_pct > max_bytes {
        return None;
    }
    let mut out = Vec::new();
    out.try_reserve(input.len().min(max_bytes)).ok()?;
    out.extend_from_slice(&input[..first_pct]);
    let mut i = first_pct;
    while i < input.len() {
        let byte = if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(hi), Some(lo)) = (
                decode_hex_nibble(input[i + 1]),
                decode_hex_nibble(input[i + 2]),
            ) {
                i += 3;
                (hi << 4) | lo
            } else {
                let b = input[i];
                i += 1;
                b
            }
        } else {
            let b = input[i];
            i += 1;
            b
        };
        if out.len() >= max_bytes {
            return None;
        }
        out.push(byte);
    }
    Some(Cow::Owned(out))
}

fn decode_base64_forgiving(input: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    const INVALID: u8 = 0xFF;
    const WS: u8 = 0xFE;
    const PAD: u8 = 0xFD;
    const LUT: [u8; 256] = {
        let mut table = [INVALID; 256];
        let mut c = b'A';
        while c <= b'Z' {
            table[c as usize] = c - b'A';
            c += 1;
        }
        c = b'a';
        while c <= b'z' {
            table[c as usize] = c - b'a' + 26;
            c += 1;
        }
        c = b'0';
        while c <= b'9' {
            table[c as usize] = c - b'0' + 52;
            c += 1;
        }
        table[b'+' as usize] = 62;
        table[b'/' as usize] = 63;
        table[b'=' as usize] = PAD;
        table[b' ' as usize] = WS;
        table[b'\t' as usize] = WS;
        table[b'\n' as usize] = WS;
        table[b'\r' as usize] = WS;
        table[0x0C] = WS;
        table
    };

    let approx_out = (input.len() / 4).saturating_mul(3).min(max_bytes);
    let mut out = Vec::new();
    out.try_reserve(approx_out).ok()?;

    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad_count = 0usize;

    for &b in input {
        let code = LUT[b as usize];
        if code == WS {
            continue;
        }
        if code == INVALID {
            return None;
        }
        if code == PAD {
            pad_count += 1;
            if qlen + pad_count == 4 {
                if qlen < 2 {
                    return None;
                }
                if pad_count == 2 {
                    if out.len() >= max_bytes {
                        return None;
                    }
                    let v = (u32::from(quad[0]) << 18) | (u32::from(quad[1]) << 12);
                    out.push(((v >> 16) & 0xFF) as u8);
                } else if pad_count == 1 {
                    if out.len().saturating_add(2) > max_bytes {
                        return None;
                    }
                    let v = (u32::from(quad[0]) << 18) |
                        (u32::from(quad[1]) << 12) |
                        (u32::from(quad[2]) << 6);
                    out.push(((v >> 16) & 0xFF) as u8);
                    out.push(((v >> 8) & 0xFF) as u8);
                } else {
                    return None;
                }
                qlen = 0;
            }
            continue;
        }
        if pad_count > 0 {
            return None;
        }
        quad[qlen] = code;
        qlen += 1;
        if qlen == 4 {
            if out.len().saturating_add(3) > max_bytes {
                return None;
            }
            let v = (u32::from(quad[0]) << 18) |
                (u32::from(quad[1]) << 12) |
                (u32::from(quad[2]) << 6) |
                u32::from(quad[3]);
            out.push(((v >> 16) & 0xFF) as u8);
            out.push(((v >> 8) & 0xFF) as u8);
            out.push((v & 0xFF) as u8);
            qlen = 0;
        }
    }

    if pad_count > 0 && qlen != 0 {
        return None;
    }
    match qlen {
        0 => {},
        2 => {
            if out.len() >= max_bytes {
                return None;
            }
            let v = (u32::from(quad[0]) << 18) | (u32::from(quad[1]) << 12);
            out.push(((v >> 16) & 0xFF) as u8);
        },
        3 => {
            if out.len().saturating_add(2) > max_bytes {
                return None;
            }
            let v =
                (u32::from(quad[0]) << 18) | (u32::from(quad[1]) << 12) | (u32::from(quad[2]) << 6);
            out.push(((v >> 16) & 0xFF) as u8);
            out.push(((v >> 8) & 0xFF) as u8);
        },
        _ => return None,
    }
    Some(out)
}

#[cfg(test)]
mod data_url_tests {
    use url::Url;

    use super::decode_data_url;

    #[test]
    fn decode_data_url_handles_base64_and_percent_encoded_payloads() {
        let url = Url::parse("data:text/plain;charset=utf-8;base64,SGVsbG8gV29ybGQh").unwrap();
        let (mime, bytes) = decode_data_url(&url).expect("valid base64 data url");
        assert_eq!(mime, "text/plain");
        assert_eq!(bytes, b"Hello World!");

        let url = Url::parse("data:application/json,%7B%22ok%22%3Atrue%7D#ignored").unwrap();
        let (mime, bytes) = decode_data_url(&url).expect("valid percent-encoded data url");
        assert_eq!(mime, "application/json");
        assert_eq!(bytes, br#"{"ok":true}"#);

        let url = Url::parse("data:;base64,YQ").unwrap();
        let (mime, bytes) = decode_data_url(&url).expect("valid unpadded base64");
        assert_eq!(mime, "text/plain");
        assert_eq!(bytes, b"a");
    }

    #[test]
    fn decode_data_url_rejects_invalid_base64_and_non_data_schemes() {
        let url = Url::parse("https://example.com/file.txt").unwrap();
        assert!(decode_data_url(&url).is_none());

        let url = Url::parse("data:text/plain;base64,!!!").unwrap();
        assert!(decode_data_url(&url).is_none());
    }
}
