/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Shared state and methods for desktop and EGL implementations.

use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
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
#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
use servo::GamepadIndex;
use servo::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, CSSPixel,
    ConsoleLogLevel, CreateNewWebViewRequest, CredentialMediationRequirement, Cursor, CursorId,
    DeviceIntPoint, DeviceIntSize, EmbedderControl, EmbedderControlId, EventLoopWaker,
    GenericSender, InputEvent, InputEventId, InputEventResult, JSValue, LoadStatus,
    LoginFormSubmission, PasswordCredentialRequest, PermissionRequest, PrefValue, Preferences,
    ScreenshotCaptureError, Servo, ServoDelegate, ServoError, UserContentManager,
    WebDriverCommandMsg, WebDriverJSResult, WebDriverLoadStatusMessage, WebDriverScriptCommand,
    WebDriverSenders, WebView, WebViewDelegate, WebViewId, pref,
};
use servo_passwords::PasswordVault;
use url::Url;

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

#[derive(Default)]
pub struct WebViewCollection {
    /// List of top-level browsing contexts.
    /// Modified by EmbedderMsg::WebViewOpened and EmbedderMsg::WebViewClosed,
    /// and we exit if it ever becomes empty.
    webviews: HashMap<WebViewId, WebView>,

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
    hidden_since: HashMap<WebViewId, Instant>,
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

        if self.active_webview_id == Some(id) {
            self.active_webview_id = None;
            if let Some(newest) = self.creation_order.last() {
                self.activate_webview(*newest);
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

    /// Returns true if the collection contains no webviews.
    pub fn is_empty(&self) -> bool {
        self.webviews.is_empty()
    }

    pub(crate) fn activate_webview(&mut self, id_to_activate: WebViewId) {
        assert!(self.creation_order.contains(&id_to_activate));

        self.active_webview_id = Some(id_to_activate);
        self.hidden_since.remove(&id_to_activate);
        // Clone the identifiers to avoid borrowing `self` while updating `hidden_since`
        // in the loop below.
        let webview_ids: Vec<WebViewId> = self.creation_order.clone();
        for webview_id in webview_ids {
            let Some(webview) = self.webviews.get(&webview_id).cloned() else {
                continue;
            };
            if id_to_activate == webview_id {
                if self.has_system_focus {
                    webview.set_focused(true);
                }
                webview.show();
            } else {
                if self.has_system_focus {
                    webview.set_focused(false);
                }
                webview.hide();
                // Track when this WebView was hidden, so that it can be discarded once it
                // has been hidden for [`WEBVIEW_DISCARD_DELAY`]. Already hidden WebViews
                // keep their original timestamp.
                self.hidden_since
                    .entry(webview_id)
                    .or_insert_with(Instant::now);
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

    /// The earliest instant at which one of the hidden [`WebView`]s will be discarded, if
    /// any. The embedder can wake up at this instant to run the discard check.
    pub(crate) fn next_discard_deadline(&self) -> Option<Instant> {
        self.hidden_since
            .values()
            .map(|hidden_since| *hidden_since + WEBVIEW_DISCARD_DELAY)
            .min()
    }

    pub(crate) fn activate_webview_by_index(&mut self, index: usize) {
        let Some(webview_id) = self.creation_order.get(index) else {
            // Just ignore requests to activate unknown WebViews. This can happen by pressing
            // keyboard shortcuts in the interface.
            return;
        };
        self.activate_webview(*webview_id);
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.has_system_focus = focused;
        if let Some(active) = self.active() {
            active.set_focused(focused);
        }
    }
}

/// A command received via the user interacting with the user interface.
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
    NewWindow(TopLevelWebViewCreationRequest),
    SavePendingPassword,
    DismissPendingPassword,
    ClosePasswordManager,
    DeleteStoredPassword(String, String),
    RevealStoredPassword(String, String),
    HideRevealedPassword,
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

    /// A [`HashMap`] of pending WebDriver events. It is the WebDriver embedder's responsibility
    /// to inform the WebDriver server when the event has been fully handled. This map is used
    /// to report back to WebDriver when that happens.
    pub(crate) pending_webdriver_events: RefCell<HashMap<InputEventId, (WebViewId, Sender<()>)>>,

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

    /// A submitted login form waiting for the user to accept or dismiss the save prompt.
    pub(crate) pending_password_save: RefCell<Option<LoginFormSubmission>>,

    /// Origins whose pages called `navigator.credentials.preventSilentAccess()`; silent
    /// credential requests from them are answered with no credential. Session-scoped.
    silent_credential_access_prevented: RefCell<HashSet<String>>,

    /// Whether the `about:passwords` manager window is open.
    pub(crate) password_manager_open: Cell<bool>,

    /// The `(origin, username)` pairs shown by the manager window, refreshed when it
    /// opens and after a deletion, so drawing never queries the vault per frame.
    pub(crate) password_manager_entries: RefCell<Vec<(String, String)>>,

    /// The one password the user asked to reveal in the manager window:
    /// `(origin, username, password)`. Cleared when the window closes.
    pub(crate) revealed_password: RefCell<Option<(String, String, String)>>,

    /// The running storage SQL conformance check, joined before exiting.
    #[cfg(feature = "storage-sql-conformance")]
    storage_sql_check: Cell<Option<std::thread::JoinHandle<()>>>,

    /// Whether the user has enabled experimental preferences.
    experimental_preferences_enabled: Cell<bool>,

    /// The set of [`ServoShellWindow`]s that currently exist for this instance of servoshell.
    ///
    /// These are stored in creation order to ensure consistent focus behavior.
    // This is the last field of the struct to ensure that windows are dropped *after* all
    // other references to the relevant rendering contexts have been destroyed.
    // See https://github.com/servo/servo/issues/36711.
    windows: RefCell<Vec<Rc<ServoShellWindow>>>,

    /// The currently focused [`ServoShellWindow`], if one is focused.
    focused_window: RefCell<Option<Rc<ServoShellWindow>>>,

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
        servo.set_delegate(Rc::new(ServoShellServoDelegate));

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
                event_loop_waker,
                default_preferences,
            );
            embedder_receiver
        });

        let experimental_preferences_enabled =
            Cell::new(servoshell_preferences.experimental_preferences_enabled);

        Self {
            windows: Default::default(),
            focused_window: Default::default(),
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
            password_vault: Default::default(),
            password_vault_tried: Default::default(),
            pending_password_save: Default::default(),
            silent_credential_access_prevented: Default::default(),
            password_manager_open: Default::default(),
            password_manager_entries: Default::default(),
            revealed_password: Default::default(),
            #[cfg(feature = "storage-sql-conformance")]
            storage_sql_check: Cell::new(storage_sql_check),
            user_content_manager,
            experimental_preferences_enabled,
            accessibility_active: Cell::new(false),
        }
    }

    pub(crate) fn open_window(
        self: &Rc<Self>,
        platform_window: Rc<dyn PlatformWindow>,
        creation_request: TopLevelWebViewCreationRequest,
    ) -> Rc<ServoShellWindow> {
        let window = Rc::new(ServoShellWindow::new(platform_window.clone()));
        self.windows.borrow_mut().push(window.clone());
        window.create_and_activate_toplevel_webview(self.clone(), creation_request);

        // If the window already has platform focus, mark it as focused in our application state.
        if platform_window.has_platform_focus() {
            self.set_window_has_focus(window.clone(), true);
        }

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
            *focused_window = Some(window);
        }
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
            *self.password_vault.borrow_mut() = Self::open_password_vault();
        }
        self.password_vault.borrow().as_ref().map(f)
    }

    fn password_vault_exists() -> bool {
        Self::password_vault_path().is_some_and(|path| {
            // A user upgrading from the SQLite vault only has the legacy
            // `password-vault.sqlite3` until the redb vault is migrated on
            // first open; count it as an existing vault so listing/autofill
            // open the vault and trigger the migration.
            path.exists() || path.with_extension("sqlite3").exists()
        })
    }

    fn password_vault_path() -> Option<std::path::PathBuf> {
        match std::env::var_os("TIMPIM_PASSWORD_VAULT_PATH") {
            Some(path) => Some(std::path::PathBuf::from(path)),
            None => crate::prefs::default_config_directory()
                .map(|dir| dir.join("password-vault.redb")),
        }
    }

    fn open_password_vault() -> Option<PasswordVault> {
        use servo_passwords::FileKeyProvider;

        let vault_path = Self::password_vault_path()?;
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
        match opened {
            Ok(vault) => Some(vault),
            Err(error) => {
                warn!("Could not open the password vault: {error}");
                None
            },
        }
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
            Some(Ok(())) => info!("Saved password for {}", submission.origin),
            Some(Err(error)) => warn!("Could not save the password: {error}"),
            None => {},
        }
    }

    /// Accept the pending save prompt: store the credential and clear the prompt.
    pub(crate) fn save_pending_password(&self) {
        if let Some(submission) = self.pending_password_save.borrow_mut().take() {
            self.store_credential(&submission);
        }
    }

    /// Dismiss the pending save prompt without storing anything.
    pub(crate) fn dismiss_pending_password(&self) {
        self.pending_password_save.borrow_mut().take();
    }

    /// Open or close the `about:passwords` manager window. Opening refreshes the
    /// entry list; closing forgets any revealed password.
    pub(crate) fn set_password_manager_open(&self, open: bool) {
        self.password_manager_open.set(open);
        if open {
            self.refresh_password_manager_entries();
        } else {
            self.revealed_password.borrow_mut().take();
        }
    }

    fn refresh_password_manager_entries(&self) {
        let entries = if Self::password_vault_exists() {
            self.with_password_vault(|vault| vault.list_stored().unwrap_or_default())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        *self.password_manager_entries.borrow_mut() = entries;
    }

    /// Delete one stored credential from the manager window and refresh the list.
    pub(crate) fn delete_stored_password(&self, origin: &str, username: &str) {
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
    }

    /// Decrypt one stored password for display in the manager window.
    pub(crate) fn reveal_stored_password(&self, origin: &str, username: &str) {
        let password = self
            .with_password_vault(|vault| vault.get(origin, username).unwrap_or_default())
            .flatten();
        *self.revealed_password.borrow_mut() =
            password.map(|password| (origin.to_owned(), username.to_owned(), password));
    }

    /// Stop showing the revealed password in the manager window.
    pub(crate) fn hide_revealed_password(&self) {
        self.revealed_password.borrow_mut().take();
    }

    /// If the vault holds a credential for this page's origin, fill the first login form.
    /// The values travel as JSON string literals, so quotes and control characters in a
    /// stored password cannot break out of the injected script.
    fn maybe_autofill_passwords(&self, webview: &WebView) {
        if !pref!(password_manager_enabled) {
            return;
        }
        let Some(url) = webview.url() else {
            return;
        };
        // Nothing can be filled before the first save created the vault, so don't
        // create (or unlock) one just because a page finished loading.
        if !Self::password_vault_exists() {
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
        let password =
            serde_json::to_string(&credential.password).expect("Serializing a string cannot fail");
        let script = format!(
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
        webview.evaluate_javascript(script, |_| {});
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
        self.windows.borrow_mut().retain(|window| {
            if !self.exit_scheduled.get() && !window.should_close() {
                return true;
            }

            if let Some(focused_window) = self.focused_window() &&
                Rc::ptr_eq(window, &focused_window)
            {
                *self.focused_window.borrow_mut() = None;
                move_focus = !focused_window.platform_window().platform_manages_focus();
            }
            false
        });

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
        next_deadline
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

        for window in self.windows.borrow().iter() {
            window.update_and_request_repaint_if_necessary(self);
        }

        // We clone here to avoid a double borrow. User interface commands can update the list of windows.
        let windows: Vec<_> = self.windows.borrow().iter().cloned().collect();
        for window in windows {
            window.handle_interface_commands(self, create_platform_window);
        }

        if self.servoshell_preferences.exit_after_stable_image && self.achieved_stable_image.get() {
            self.schedule_exit();
        }

        self.close_empty_windows();

        // When no more windows are open, exit the application. Do not do this when
        // running WebDriver, which expects to keep running with no WebView open.
        if self.servoshell_preferences.webdriver_port.get().is_none() &&
            self.windows.borrow().is_empty()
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
        self.webdriver_senders
            .borrow_mut()
            .load_status_senders
            .remove(&webview_id);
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

        self.platform_window_for_webview(&webview)
            .dismiss_embedder_controls_for_webview(webview_id);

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
}

impl WebViewDelegate for RunningAppState {
    fn screen_geometry(&self, webview: WebView) -> Option<servo::ScreenGeometry> {
        Some(self.platform_window_for_webview(&webview).screen_geometry())
    }

    fn notify_status_text_changed(&self, webview: WebView, _status: Option<String>) {
        self.window_for_webview(&webview).set_needs_update();
    }

    fn notify_history_changed(&self, webview: WebView, _entries: Vec<Url>, _current: usize) {
        self.window_for_webview(&webview).set_needs_update();
    }

    fn notify_page_title_changed(&self, webview: WebView, _: Option<String>) {
        self.window_for_webview(&webview).set_needs_update();
    }

    fn request_move_to(&self, webview: WebView, new_position: DeviceIntPoint) {
        self.platform_window_for_webview(&webview)
            .set_position(new_position);
    }

    fn request_resize_to(&self, webview: WebView, requested_outer_size: DeviceIntSize) {
        self.platform_window_for_webview(&webview)
            .request_resize(&webview, requested_outer_size);
    }

    fn request_authentication(
        &self,
        webview: WebView,
        authentication_request: AuthenticationRequest,
    ) {
        self.platform_window_for_webview(&webview)
            .show_http_authentication_dialog(webview.id(), authentication_request);
    }

    fn request_create_new(&self, parent_webview: WebView, request: CreateNewWebViewRequest) {
        let window = self.window_for_webview(&parent_webview);

        // When WebDriver wants to open a new WebView, do this in a new window. Normally, servoshell
        // throttles WebViews that are hidden, but WebDriver expects all opened WebViews to stay
        // active. Using a separate window ensures this.
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            window.queue_user_interface_command(UserInterfaceCommand::NewWindow(
                TopLevelWebViewCreationRequest::WithCreateRequest(request),
            ));
            return;
        }

        let platform_window = window.platform_window();
        let webview = request
            .builder(platform_window.rendering_context())
            .hidpi_scale_factor(platform_window.hidpi_scale_factor())
            .delegate(parent_webview.delegate())
            .build();

        window.add_webview(webview.clone());
        window.activate_webview(webview.id());
    }

    fn notify_closed(&self, webview: WebView) {
        let webview_id = webview.id();
        self.pending_webdriver_events
            .borrow_mut()
            .retain(|_, (pending_webview_id, _)| *pending_webview_id != webview_id);
        self.window_for_webview(&webview).close_webview(webview_id)
    }

    fn notify_input_event_handled(
        &self,
        webview: WebView,
        id: InputEventId,
        result: InputEventResult,
    ) {
        self.platform_window_for_webview(&webview)
            .notify_input_event_handled(&webview, id, result);

        self.pending_webdriver_events.borrow_mut().remove(&id);
    }

    fn notify_cursor_changed(&self, webview: WebView, cursor: Cursor) {
        self.platform_window_for_webview(&webview)
            .set_cursor(cursor);
    }

    fn notify_custom_cursors_removed(&self, webview: WebView, cursors: &[CursorId]) {
        self.platform_window_for_webview(&webview)
            .clear_custom_cursors(cursors);
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        self.window_for_webview(&webview).set_needs_update();

        if matches!(status, LoadStatus::Complete) {
            self.maybe_autofill_passwords(&webview);
        }
        if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
            // Fork (timpim): a load leaves freed heap behind; ask the allocator to give
            // those pages back once the page settles, as discarding a tab already does.
            let purge_due = Instant::now() + PURGE_AFTER_DISCARD_DELAY;
            self.purge_after_discard.set(Some(purge_due));
            self.purge_attempts_left.set(3);
            self.maybe_request_screenshot(webview);
        }
    }

    fn notify_login_form_submitted(&self, webview: WebView, submission: LoginFormSubmission) {
        // Headless test hook: save without showing the prompt.
        if std::env::var_os("TIMPIM_PASSWORD_AUTO_SAVE").is_some() {
            self.store_credential(&submission);
            return;
        }
        *self.pending_password_save.borrow_mut() = Some(submission);
        self.window_for_webview(&webview).set_needs_update();
    }

    fn request_password_credential(&self, _webview: WebView, request: PasswordCredentialRequest) {
        let credential = if matches!(
            request.mediation(),
            CredentialMediationRequirement::Required | CredentialMediationRequirement::Conditional
        ) {
            // There is no credential chooser yet, so mediated requests get nothing.
            None
        } else if self
            .silent_credential_access_prevented
            .borrow()
            .contains(request.origin()) ||
            !Self::password_vault_exists()
        {
            None
        } else {
            self.with_password_vault(|vault| {
                vault.get_for_origin(request.origin()).unwrap_or_default()
            })
            .unwrap_or_default()
            .into_iter()
            .next()
            .map(|credential| LoginFormSubmission {
                origin: credential.origin,
                username: credential.username,
                password: credential.password,
            })
        };
        request.answer(credential);
    }

    fn prevent_silent_credential_access(&self, _webview: WebView, origin: String) {
        self.silent_credential_access_prevented
            .borrow_mut()
            .insert(origin);
    }

    fn notify_fullscreen_state_changed(&self, webview: WebView, fullscreen_state: bool) {
        self.platform_window_for_webview(&webview)
            .set_fullscreen(fullscreen_state);
    }

    fn show_bluetooth_device_dialog(
        &self,
        webview: WebView,
        request: BluetoothDeviceSelectionRequest,
    ) {
        self.platform_window_for_webview(&webview)
            .show_bluetooth_device_dialog(webview.id(), request);
    }

    fn request_permission(&self, webview: WebView, permission_request: PermissionRequest) {
        self.platform_window_for_webview(&webview)
            .show_permission_dialog(webview.id(), permission_request);
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        self.window_for_webview(&webview).set_needs_repaint();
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

        self.window_for_webview(&webview)
            .show_embedder_control(webview, embedder_control);
    }

    fn hide_embedder_control(&self, webview: WebView, embedder_control_id: EmbedderControlId) {
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            self.webdriver_embedder_controls
                .hide_embedder_control(webview.id(), embedder_control_id);
            return;
        }

        self.window_for_webview(&webview)
            .hide_embedder_control(webview, embedder_control_id);
    }

    fn notify_favicon_changed(&self, webview: WebView) {
        self.window_for_webview(&webview)
            .notify_favicon_changed(webview);
    }

    fn notify_crashed(&self, webview: WebView, reason: String, backtrace: Option<String>) {
        self.platform_window_for_webview(&webview)
            .notify_crashed(webview, reason, backtrace);
    }

    fn show_console_message(&self, webview: WebView, level: ConsoleLogLevel, message: String) {
        self.platform_window_for_webview(&webview)
            .show_console_message(level, &message);
    }

    fn notify_accessibility_tree_update(
        &self,
        webview: WebView,
        tree_update: accesskit::TreeUpdate,
    ) {
        self.platform_window_for_webview(&webview)
            .notify_accessibility_tree_update(webview, tree_update);
    }
}

struct ServoShellServoDelegate;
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
        // For messages without a WebView context, apply platform-specific behavior
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        println!("{message}");
        log::log!(level.into(), "{message}");
    }
}
