/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::rc::Rc;
#[cfg(target_os = "android")]
use std::sync::atomic::AtomicU64;

use euclid::Scale;
use log::{info, warn};
use servo::{
    AuthenticationRequest, BluetoothDeviceSelectionRequest, ConsoleLogLevel,
    CreateNewWebViewRequest, Cursor, CursorId, DeviceIndependentIntRect, DeviceIndependentPixel,
    DeviceIntPoint, DeviceIntSize, DevicePixel, EmbedderControl, EmbedderControlId, InputEventId,
    InputEventResult, JSValue, PermissionRequest, RenderingContext, ScreenGeometry, WebView,
    WebViewBuilder, WebViewId,
};
use url::Url;

use crate::running_app_state::{RunningAppState, UserInterfaceCommand, WebViewCollection};

// This should vary by zoom level and maybe actual text size (focused or under cursor)
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) const LINE_HEIGHT: f32 = 76.0;
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) const LINE_WIDTH: f32 = 76.0;

/// <https://github.com/web-platform-tests/wpt/blob/9320b1f724632c52929a3fdb11bdaf65eafc7611/webdriver/tests/classic/set_window_rect/set.py#L287-L290>
/// "A window size of 10x10px shouldn't be supported by any browser."
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) const MIN_WINDOW_INNER_SIZE: DeviceIntSize = DeviceIntSize::new(100, 100);

#[cfg(target_os = "android")]
static SERVOSHELL_WINDOW_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub(crate) struct ServoShellWindowId(u64);

impl From<u64> for ServoShellWindowId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<u32> for ServoShellWindowId {
    fn from(value: u32) -> Self {
        Self(u64::from(value))
    }
}

impl ServoShellWindowId {
    #[cfg(target_os = "android")]
    pub(crate) fn next() -> ServoShellWindowId {
        ServoShellWindowId(SERVOSHELL_WINDOW_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
    }

    /// Expose the inner ID
    #[cfg_attr(not(target_env = "ohos"), expect(unused))]
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

pub(crate) struct ServoShellWindow {
    /// The [`WebView`]s that have been added to this window.
    webview_collection: RefCell<WebViewCollection>,
    /// A handle to the [`PlatformWindow`] that servoshell is rendering in.
    platform_window: Rc<dyn PlatformWindow>,
    /// Whether or not this window should be closed at the end of the spin of the next event loop.
    close_scheduled: Cell<bool>,
    /// Whether or not the application interface needs to be updated.
    needs_update: Cell<bool>,
    /// Whether or not Servo needs to repaint its display. Currently this is global
    /// because every `WebView` shares a `RenderingContext`.
    needs_repaint: Cell<bool>,
    /// List of webviews that have favicon textures which are not yet uploaded
    /// to the GPU by egui.
    pending_favicon_loads: RefCell<Vec<WebViewId>>,
    /// Pending [`UserInterfaceCommand`] that have yet to be processed by the main loop.
    pending_commands: RefCell<Vec<UserInterfaceCommand>>,
    /// Whether this window is a private browsing window (no history, session, or password saving).
    is_private: Cell<bool>,
    /// Whether this window's Downloads panel is open (isolated per window).
    downloads_panel_open: Cell<bool>,
    /// Whether this window's Timpim AI sidebar is open (isolated per window).
    ai_sidebar_open: Cell<bool>,
    /// Whether this window's Find-in-Page bar is open (isolated per window).
    find_bar_open: Cell<bool>,
    /// Live Find-in-Page `(active_1based, total)` counter for this window.
    find_match_counts: Rc<Cell<(usize, usize)>>,
    /// Last non-empty `(query, case_sensitive)` searched in this window (`Cmd+G` repeat).
    find_last_query: RefCell<(String, bool)>,
    /// The [`WebViewId`] that currently holds Find-in-Page `<mark>` highlights in this window.
    find_highlighted_webview: Cell<Option<WebViewId>>,
    /// Monotonic counter incremented on every search/clear/tab-switch so stale async JS
    /// callbacks cannot overwrite newer match counts.
    find_request_generation: Rc<Cell<u64>>,
}

pub(crate) enum TopLevelWebViewCreationRequest {
    WithUrl(Url),
    WithCreateRequest(CreateNewWebViewRequest),
}

impl ServoShellWindow {
    pub(crate) fn new(platform_window: Rc<dyn PlatformWindow>) -> Self {
        Self::with_privacy(platform_window, false)
    }

    pub(crate) fn new_private(platform_window: Rc<dyn PlatformWindow>) -> Self {
        Self::with_privacy(platform_window, true)
    }

    fn with_privacy(platform_window: Rc<dyn PlatformWindow>, is_private: bool) -> Self {
        Self {
            webview_collection: Default::default(),
            platform_window,
            close_scheduled: Default::default(),
            needs_update: Default::default(),
            needs_repaint: Default::default(),
            pending_favicon_loads: Default::default(),
            pending_commands: Default::default(),
            is_private: Cell::new(is_private),
            downloads_panel_open: Cell::new(false),
            ai_sidebar_open: Cell::new(false),
            find_bar_open: Cell::new(false),
            find_match_counts: Rc::new(Cell::new((0, 0))),
            find_last_query: RefCell::new((String::new(), false)),
            find_highlighted_webview: Cell::new(None),
            find_request_generation: Rc::new(Cell::new(0)),
        }
    }

    pub(crate) fn is_private(&self) -> bool {
        self.is_private.get()
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_downloads_panel_open(&self) -> bool {
        self.downloads_panel_open.get()
    }

    pub(crate) fn set_downloads_panel_open(&self, open: bool) {
        self.downloads_panel_open.set(open);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_ai_sidebar_open(&self) -> bool {
        self.ai_sidebar_open.get()
    }

    pub(crate) fn set_ai_sidebar_open(&self, open: bool) {
        if self.ai_sidebar_open.replace(open) != open {
            self.set_needs_update();
            self.set_needs_repaint();
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn is_find_bar_open(&self) -> bool {
        self.find_bar_open.get()
    }

    pub(crate) fn set_find_bar_open(&self, open: bool) {
        self.find_bar_open.set(open);
        if !open {
            self.reset_find_state();
        }
        self.set_needs_update();
        self.set_needs_repaint();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), allow(dead_code))]
    pub(crate) fn find_match_counts(&self) -> (usize, usize) {
        self.find_match_counts.get()
    }

    pub(crate) fn find_match_counts_cell(&self) -> Rc<Cell<(usize, usize)>> {
        self.find_match_counts.clone()
    }

    pub(crate) fn find_last_query(&self) -> (String, bool) {
        self.find_last_query.borrow().clone()
    }

    pub(crate) fn set_find_last_query(&self, query: String, case_sensitive: bool) {
        *self.find_last_query.borrow_mut() = (query, case_sensitive);
    }

    pub(crate) fn find_highlighted_webview(&self) -> Option<WebViewId> {
        self.find_highlighted_webview.get()
    }

    pub(crate) fn set_find_highlighted_webview(&self, webview_id: Option<WebViewId>) {
        self.find_highlighted_webview.set(webview_id);
    }

    pub(crate) fn next_find_generation(&self) -> u64 {
        let next = self.find_request_generation.get().wrapping_add(1);
        self.find_request_generation.set(next);
        next
    }

    pub(crate) fn find_request_generation_cell(&self) -> Rc<Cell<u64>> {
        self.find_request_generation.clone()
    }

    pub(crate) fn reset_find_state(&self) {
        self.next_find_generation();
        self.find_match_counts.set((0, 0));
        *self.find_last_query.borrow_mut() = (String::new(), false);
        self.find_highlighted_webview.set(None);
    }

    pub(crate) fn clear_find_highlights_if_different(&self, target_webview_id: Option<WebViewId>) {
        if let Some(highlighted_id) = self.find_highlighted_webview.get() &&
            Some(highlighted_id) != target_webview_id
        {
            if let Some(webview) = self.webview_by_id(highlighted_id) {
                webview
                    .evaluate_javascript(crate::running_app_state::CLEAR_FIND_IN_PAGE_JS, |_| {});
            }
            self.find_highlighted_webview.set(None);
            self.next_find_generation();
            self.find_match_counts.set((0, 0));
            self.set_needs_update();
            self.set_needs_repaint();
        }
    }

    pub(crate) fn on_webview_navigated(&self, webview_id: WebViewId) {
        let was_highlighted = self.find_highlighted_webview.get() == Some(webview_id);
        let is_active = self.webview_collection.borrow().active_id() == Some(webview_id);
        if was_highlighted {
            self.find_highlighted_webview.set(None);
        }
        if was_highlighted || is_active {
            self.next_find_generation();
            self.find_match_counts.set((0, 0));
            if self.find_bar_open.get() {
                self.set_needs_repaint();
            }
        }
    }

    pub(crate) fn id(&self) -> ServoShellWindowId {
        self.platform_window().id()
    }

    /// Must be called *after* `self` is in `state.windows`, otherwise it will panic.
    pub(crate) fn create_and_activate_toplevel_webview(
        self: &Rc<Self>,
        state: Rc<RunningAppState>,
        creation_type: TopLevelWebViewCreationRequest,
    ) -> WebView {
        let webview = self.create_toplevel_webview(state, creation_type);
        self.activate_webview(webview.id());
        webview
    }

    /// Must be called *after* `self` is in `state.windows`, otherwise it will panic.
    #[servo::servo_tracing::instrument(skip(self, state, creation_type))]
    pub(crate) fn create_toplevel_webview(
        &self,
        state: Rc<RunningAppState>,
        creation_type: TopLevelWebViewCreationRequest,
    ) -> WebView {
        let mut webview_builder = match creation_type {
            TopLevelWebViewCreationRequest::WithUrl(url) => {
                WebViewBuilder::new(state.servo(), self.platform_window.rendering_context())
                    .url(url)
            },
            TopLevelWebViewCreationRequest::WithCreateRequest(request) => {
                request.builder(self.platform_window.rendering_context())
            },
        };
        webview_builder = webview_builder
            .hidpi_scale_factor(self.platform_window.hidpi_scale_factor())
            .user_content_manager(state.user_content_manager.clone())
            .is_private(self.is_private())
            .delegate(state.webview_delegate());

        #[cfg(all(
            feature = "gamepad",
            not(any(target_os = "android", target_env = "ohos"))
        ))]
        if let Some(gamepad_delegate) = state.gamepad_delegate() {
            webview_builder = webview_builder.gamepad_delegate(gamepad_delegate);
        }

        // Give geolocation requests a real backend backed by macOS CoreLocation. One delegate
        // is shared by every WebView. Other platforms keep the built-in geolocation delegate.
        #[cfg(target_os = "macos")]
        let webview_builder = webview_builder
            .geolocation_delegate(crate::geolocation::CoreLocationDelegate::shared());

        let webview = webview_builder.build();
        let default_zoom =
            (state.browser_settings_ref().default_zoom_percent as f32 / 100.0).clamp(0.25, 3.0);
        if (default_zoom - 1.0).abs() > f32::EPSILON {
            webview.set_page_zoom(default_zoom);
        }
        self.add_webview(webview.clone());

        // If `self` is not in `state.windows`, our notify_accessibility_tree_update() will panic.
        if state.accessibility_active() {
            // Activate accessibility in the WebView.
            // There are two sites like this; this is the WebView creation site.
            webview.set_accessibility_active(true);
        }
        webview
    }

    /// Repaint the active [`WebView`].
    pub(crate) fn repaint_webviews(&self) {
        let Some(webview) = self.active_webview() else {
            return;
        };

        self.platform_window()
            .rendering_context()
            .make_current()
            .expect("Could not make PlatformWindow RenderingContext current");
        webview.paint();
        self.platform_window().rendering_context().present();
    }

    /// Whether or not this [`ServoShellWindow`] has any [`WebView`]s.
    pub(crate) fn should_close(&self) -> bool {
        self.webview_collection.borrow().is_empty() || self.close_scheduled.get()
    }

    pub(crate) fn webview_by_id(&self, id: WebViewId) -> Option<WebView> {
        self.webview_collection.borrow().get(id).cloned()
    }

    pub(crate) fn set_needs_update(&self) {
        self.needs_update.set(true);
    }

    pub(crate) fn set_needs_repaint(&self) {
        self.needs_repaint.set(true)
    }

    #[cfg_attr(target_os = "android", expect(dead_code))]
    pub(crate) fn schedule_close(&self) {
        self.close_scheduled.set(true)
    }

    pub(crate) fn platform_window(&self) -> Rc<dyn PlatformWindow> {
        self.platform_window.clone()
    }

    pub(crate) fn add_webview(&self, webview: WebView) {
        webview.notify_theme_change(self.platform_window.theme());
        self.webview_collection.borrow_mut().add(webview);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn webview_ids(&self) -> Vec<WebViewId> {
        self.webview_collection.borrow().creation_order.clone()
    }

    /// Returns all [`WebView`]s in creation order.
    pub(crate) fn webviews(&self) -> Vec<(WebViewId, WebView)> {
        self.webview_collection()
            .all_in_creation_order()
            .map(|(id, webview)| (id, webview.clone()))
            .collect()
    }

    #[inline]
    pub(crate) fn webview_count(&self) -> usize {
        self.webview_collection.borrow().len()
    }

    #[inline]
    pub(crate) fn has_pending_commands(&self) -> bool {
        !self.pending_commands.borrow().is_empty()
    }

    pub(crate) fn clear_all_webviews(&self) {
        let ids: Vec<WebViewId> = self.webview_collection.borrow().creation_order.clone();
        self.webview_collection.borrow_mut().clear();
        self.pending_favicon_loads.borrow_mut().clear();
        self.pending_commands.borrow_mut().clear();
        for id in ids {
            self.platform_window
                .dismiss_embedder_controls_for_webview(id);
        }
    }

    pub(crate) fn webview_collection(&self) -> Ref<'_, WebViewCollection> {
        self.webview_collection.borrow()
    }

    pub(crate) fn webview_collection_mut(&self) -> RefMut<'_, WebViewCollection> {
        self.webview_collection.borrow_mut()
    }

    pub(crate) fn activate_webview(&self, webview_id: WebViewId) {
        self.clear_find_highlights_if_different(Some(webview_id));
        self.webview_collection
            .borrow_mut()
            .activate_webview(webview_id);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn activate_webview_by_index(&self, index_to_activate: usize) {
        let Some(webview_id) = self
            .webview_collection
            .borrow()
            .creation_order
            .get(index_to_activate)
            .copied()
        else {
            return;
        };
        self.activate_webview(webview_id);
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn get_active_webview_index(&self) -> Option<usize> {
        let collection = self.webview_collection.borrow();
        let active_id = collection.active_id()?;
        collection
            .creation_order
            .iter()
            .position(|&webview_id| webview_id == active_id)
    }

    pub(crate) fn update_and_request_repaint_if_necessary(&self, state: &RunningAppState) {
        let updated_user_interface = self.needs_update.take() &&
            self.platform_window
                .update_user_interface_state(state, self);

        // Delegate handlers may have asked us to present or update painted WebView contents.
        // Currently, egui-file-dialog dialogs need to be constantly redrawn or animations aren't fluid.
        let needs_repaint = self.needs_repaint.take();
        if updated_user_interface || needs_repaint {
            self.platform_window.request_repaint(self);
        }
    }

    /// Close the given [`WebView`] via its [`WebViewId`].
    ///
    /// Note: This can happen because we can trigger a close with a UI action and then get
    /// the close notification via the [`WebViewDelegate`] later.
    pub(crate) fn close_webview(&self, webview_id: WebViewId) {
        if self.find_highlighted_webview.get() == Some(webview_id) {
            self.find_highlighted_webview.set(None);
            self.next_find_generation();
            self.find_match_counts.set((0, 0));
        }
        let mut webview_collection = self.webview_collection.borrow_mut();
        if webview_collection.remove(webview_id).is_none() {
            return;
        }
        drop(webview_collection);
        self.pending_favicon_loads
            .borrow_mut()
            .retain(|&id| id != webview_id);
        self.platform_window
            .dismiss_embedder_controls_for_webview(webview_id);

        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn notify_favicon_changed(&self, webview: WebView) {
        let id = webview.id();
        let mut pending = self.pending_favicon_loads.borrow_mut();
        if !pending.contains(&id) {
            pending.push(id);
            drop(pending);
            self.set_needs_repaint();
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn hidpi_scale_factor_changed(&self) {
        let new_scale_factor = self.platform_window.hidpi_scale_factor();
        for webview in self.webview_collection.borrow().values() {
            webview.set_hidpi_scale_factor(new_scale_factor);
        }
    }

    pub(crate) fn active_webview(&self) -> Option<WebView> {
        self.webview_collection.borrow().active().cloned()
    }

    #[cfg_attr(
        not(any(target_os = "android", target_env = "ohos")),
        expect(dead_code)
    )]
    pub(crate) fn active_or_newest_webview(&self) -> Option<WebView> {
        let webview_collection = self.webview_collection.borrow();
        webview_collection
            .active()
            .or(webview_collection.newest())
            .cloned()
    }

    /// Return a list of all webviews that have favicons that have not yet been loaded by egui.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn take_pending_favicon_loads(&self) -> Vec<WebViewId> {
        std::mem::take(&mut *self.pending_favicon_loads.borrow_mut())
    }

    pub(crate) fn show_embedder_control(
        &self,
        webview: WebView,
        embedder_control: EmbedderControl,
    ) {
        self.platform_window
            .show_embedder_control(webview.id(), embedder_control);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn hide_embedder_control(
        &self,
        webview: WebView,
        embedder_control: EmbedderControlId,
    ) {
        self.platform_window
            .hide_embedder_control(webview.id(), embedder_control);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn queue_user_interface_command(&self, command: UserInterfaceCommand) {
        self.pending_commands.borrow_mut().push(command)
    }

    /// Takes any events generated during UI updates and performs their actions.
    pub(crate) fn handle_interface_commands(
        self: &Rc<Self>,
        state: &Rc<RunningAppState>,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let commands = std::mem::take(&mut *self.pending_commands.borrow_mut());
        for event in commands {
            match event {
                UserInterfaceCommand::Go(location) => {
                    self.set_needs_update();
                    if try_handle_internal_about_url(&location, self, state) {
                        continue;
                    }
                    let url = state.resolve_omnibox_url(&location);
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.load(url);
                    }
                },
                UserInterfaceCommand::Back => {
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.go_back(1);
                    }
                },
                UserInterfaceCommand::Forward => {
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.go_forward(1);
                    }
                },
                UserInterfaceCommand::Reload => {
                    self.set_needs_update();
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.reload();
                    }
                },
                UserInterfaceCommand::ReloadAll => {
                    for window in state.windows().iter() {
                        window.set_needs_update();
                        for (_, webview) in window.webviews() {
                            webview.reload();
                        }
                    }
                },
                UserInterfaceCommand::Stop => {
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.stop();
                    }
                },
                UserInterfaceCommand::SavePendingPassword => {
                    state.save_pending_password(self.id());
                },
                UserInterfaceCommand::DismissPendingPassword => {
                    state.dismiss_pending_password(self.id());
                },
                UserInterfaceCommand::ClosePasswordManager => {
                    state.set_password_manager_open(false);
                },
                UserInterfaceCommand::DeleteStoredPassword(origin, username) => {
                    state.delete_stored_password(&origin, &username);
                },
                UserInterfaceCommand::RevealStoredPassword(origin, username) => {
                    state.reveal_stored_password(&origin, &username);
                },
                UserInterfaceCommand::HideRevealedPassword => {
                    state.hide_revealed_password();
                },
                UserInterfaceCommand::NewWebView => {
                    self.set_needs_update();
                    let url = Url::parse("servo:newtab").expect("Should always be able to parse");
                    self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                    if !self.is_private() {
                        state.persist_session_if_non_empty();
                    }
                },
                UserInterfaceCommand::CloseWebView(id) => {
                    self.set_needs_update();
                    if let Some(webview) = self.webview_by_id(id) {
                        state.record_closed_tab_from_webview(self.is_private(), &webview);
                    }
                    self.close_webview(id);
                    state.cleanup_closed_webview(id);
                    state.persist_session_if_non_empty();
                },
                UserInterfaceCommand::NewWindow {
                    creation_request,
                    is_private,
                } => {
                    let Some(create_platform_window) = create_platform_window else {
                        continue;
                    };
                    let url = match &creation_request {
                        TopLevelWebViewCreationRequest::WithUrl(url) => url.clone(),
                        TopLevelWebViewCreationRequest::WithCreateRequest(..) => {
                            Url::parse("servo:newtab").unwrap()
                        },
                    };
                    let platform_window = create_platform_window(url);
                    state.open_window_with_privacy(platform_window, creation_request, is_private);
                },
                UserInterfaceCommand::OpenUrlInNewTab(url) => {
                    self.set_needs_update();
                    if try_handle_internal_about_url(url.as_str(), self, state) {
                        continue;
                    }
                    self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                    if !self.is_private() {
                        state.persist_session_if_non_empty();
                    }
                },
                UserInterfaceCommand::OpenUrlInPrivateWindow(url) => {
                    let Some(create_platform_window) = create_platform_window else {
                        continue;
                    };
                    let platform_window = create_platform_window(url.clone());
                    state.open_window_with_privacy(
                        platform_window,
                        TopLevelWebViewCreationRequest::WithUrl(url),
                        true,
                    );
                },
                UserInterfaceCommand::NewPrivateWindow => {
                    let Some(create_platform_window) = create_platform_window else {
                        continue;
                    };
                    let url = Url::parse("servo:newtab").expect("Should always be able to parse");
                    let platform_window = create_platform_window(url.clone());
                    state.open_window_with_privacy(
                        platform_window,
                        TopLevelWebViewCreationRequest::WithUrl(url),
                        true,
                    );
                },
                UserInterfaceCommand::ReopenClosedTab => {
                    if self.is_private() {
                        continue;
                    }
                    let Some(closed) = state.pop_closed_tab() else {
                        continue;
                    };
                    let Ok(url) = Url::parse(&closed.url) else {
                        continue;
                    };
                    self.set_needs_update();
                    self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                    state.persist_session_if_non_empty();
                },
                UserInterfaceCommand::ToggleBookmarkCurrent => {
                    if let Some(webview) = self.active_webview() &&
                        let Some(url) = webview.url()
                    {
                        let title = webview.page_title().unwrap_or_default();
                        state.toggle_bookmark(url.as_str(), &title);
                    }
                },
                UserInterfaceCommand::BookmarkAdd { url, title } => {
                    state.bookmark_add(&url, &title);
                },
                UserInterfaceCommand::BookmarkRemove(url) => {
                    state.bookmark_remove(&url);
                },
                UserInterfaceCommand::BookmarkRename { url, new_title } => {
                    state.bookmark_rename(&url, &new_title);
                },
                UserInterfaceCommand::BookmarkMoveToFolder { url, folder } => {
                    state.bookmark_move_to_folder(&url, &folder);
                },
                UserInterfaceCommand::BookmarkExportHtml => {
                    state.export_bookmarks_html();
                },
                UserInterfaceCommand::ToggleBookmarksBar => {
                    state.toggle_bookmarks_bar();
                },
                UserInterfaceCommand::SetBookmarksManagerOpen(open) => {
                    state.set_bookmarks_manager_open(open);
                },
                UserInterfaceCommand::SetHistoryPanelOpen(open) => {
                    state.set_history_panel_open(open);
                },
                UserInterfaceCommand::HistoryDeleteUrl(url) => {
                    state.history_delete_url(&url);
                },
                UserInterfaceCommand::HistoryClearSince(since_ms) => {
                    state.history_clear_since(since_ms);
                },
                UserInterfaceCommand::HistoryClearAll => {
                    state.history_clear_all();
                },
                UserInterfaceCommand::SetDownloadsPanelOpen(open) => {
                    self.set_downloads_panel_open(open);
                },
                UserInterfaceCommand::StartDownload {
                    url,
                    suggested_filename,
                } => {
                    let tracked = state.start_download(url, suggested_filename, self.is_private());
                    if tracked && !state.servoshell_preferences.headless {
                        self.set_downloads_panel_open(true);
                    }
                },
                UserInterfaceCommand::DownloadCancel(id) => {
                    state.download_cancel(id, self.is_private());
                },
                UserInterfaceCommand::DownloadOpen(id) => {
                    state.download_open(id, self.is_private());
                },
                UserInterfaceCommand::DownloadReveal(id) => {
                    state.download_reveal(id, self.is_private());
                },
                UserInterfaceCommand::DownloadRetry(id) => {
                    state.download_retry(id, self.is_private());
                },
                UserInterfaceCommand::DownloadRemove(id) => {
                    state.download_remove(id, self.is_private());
                },
                UserInterfaceCommand::DownloadClearFinished => {
                    state.download_clear_finished(self.is_private());
                },
                UserInterfaceCommand::SetFindBarOpen(open) => {
                    if !open {
                        state.clear_find_in_page(self);
                    }
                    self.set_find_bar_open(open);
                },
                UserInterfaceCommand::FindInPage {
                    query,
                    case_sensitive,
                    backwards,
                    reset,
                } => {
                    if let Some(active_webview) = self.active_webview() {
                        state.find_in_page(
                            self,
                            &active_webview,
                            query,
                            case_sensitive,
                            backwards,
                            reset,
                        );
                    }
                },
                UserInterfaceCommand::ClearFindInPage => {
                    state.clear_find_in_page(self);
                },
                UserInterfaceCommand::SetSettingsPanelOpen(open) => {
                    state.set_settings_panel_open(open);
                },
                UserInterfaceCommand::ApplySettings(settings) => {
                    state.apply_settings(settings);
                },
                UserInterfaceCommand::SetAsDefaultBrowser => {
                    state.request_set_as_default_browser();
                },
                UserInterfaceCommand::CheckForUpdates => {
                    state.trigger_update_check();
                },
                UserInterfaceCommand::ToggleAdblock => {
                    state.toggle_adblock();
                },
                UserInterfaceCommand::ToggleAdblockForHost(host) => {
                    state.toggle_adblock_for_host(&host);
                },
                UserInterfaceCommand::ToggleAccessibility => {
                    state.toggle_accessibility();
                },
                UserInterfaceCommand::SetExtensionsPanelOpen(open) => {
                    state.set_extensions_panel_open(open);
                },
                UserInterfaceCommand::ExtensionSetEnabled { id, enabled } => {
                    state.extension_set_enabled(&id, enabled);
                },
                UserInterfaceCommand::ExtensionUninstall(id) => {
                    state.extension_uninstall(&id);
                },
                UserInterfaceCommand::ExtensionInstallFromPicker => {
                    state.extension_install_from_picker();
                },
                UserInterfaceCommand::ExtensionReloadAll => {
                    state.extension_reload_all();
                },
                UserInterfaceCommand::PrintPage => {
                    if state.servoshell_preferences.headless {
                        continue;
                    }
                    let Some(active_webview) = self.active_webview() else {
                        continue;
                    };
                    let suggested = crate::browser::print::suggested_pdf_filename(
                        active_webview.page_title().as_deref(),
                        active_webview.url().as_ref(),
                    );
                    let weak_state = Rc::downgrade(state);
                    active_webview.take_screenshot(None, move |result| {
                        let image = match result {
                            Ok(image) => image,
                            Err(error) => {
                                warn!("Could not capture page screenshot for PDF: {error:?}");
                                return;
                            },
                        };
                        let pdf_bytes = crate::browser::print::encode_rgba_as_pdf(
                            image.width(),
                            image.height(),
                            image.as_raw(),
                        );
                        // Release the 24–192 MiB RGBA screenshot buffer before blocking on the
                        // native Save dialog so peak RSS is not pinned while the modal is open.
                        drop(image);
                        match crate::browser::print::save_pdf_with_dialog(&suggested, &pdf_bytes) {
                            Ok(Some(path)) => info!("Saved page PDF to {}", path.display()),
                            Ok(None) => {},
                            Err(error) => warn!("Could not save page PDF: {error}"),
                        }
                        drop(pdf_bytes);
                        if let Some(state) = weak_state.upgrade() {
                            state.schedule_allocator_purge();
                        } else {
                            let _ = servo_allocator::purge_freed_pages();
                        }
                    });
                },
                UserInterfaceCommand::ViewPageSource => {
                    let Some(active_webview) = self.active_webview() else {
                        continue;
                    };
                    let page_url = active_webview
                        .url()
                        .map(|url| url.to_string())
                        .unwrap_or_default();
                    let window_clone = self.clone();
                    let state_clone = state.clone();
                    active_webview.evaluate_javascript(
                        "document.documentElement ? document.documentElement.outerHTML : ''",
                        move |result| {
                            let Ok(JSValue::String(raw_html)) = result else {
                                return;
                            };
                            let Some(source_url) = build_view_source_data_url(&page_url, &raw_html)
                            else {
                                return;
                            };
                            window_clone.create_and_activate_toplevel_webview(
                                state_clone,
                                TopLevelWebViewCreationRequest::WithUrl(source_url),
                            );
                        },
                    );
                },
                UserInterfaceCommand::ZoomIn => {
                    if let Some(active_webview) = self.active_webview() {
                        let next = (active_webview.page_zoom() + 0.1).clamp(0.25, 3.0);
                        active_webview.set_page_zoom(next);
                        self.set_needs_update();
                        self.set_needs_repaint();
                    }
                },
                UserInterfaceCommand::ZoomOut => {
                    if let Some(active_webview) = self.active_webview() {
                        let next = (active_webview.page_zoom() - 0.1).clamp(0.25, 3.0);
                        active_webview.set_page_zoom(next);
                        self.set_needs_update();
                        self.set_needs_repaint();
                    }
                },
                UserInterfaceCommand::ZoomReset => {
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.set_page_zoom(1.0);
                        self.set_needs_update();
                        self.set_needs_repaint();
                    }
                },
                UserInterfaceCommand::SelectPasswordCredential(selected_username) => {
                    state.select_password_credential(self.id(), selected_username);
                },
                UserInterfaceCommand::SetAiSidebarOpen(open) => {
                    self.set_ai_sidebar_open(open);
                },
                UserInterfaceCommand::ToggleAiSidebar => {
                    self.set_ai_sidebar_open(!self.is_ai_sidebar_open());
                },
                UserInterfaceCommand::AiApproveRemoteTool(call_id) => {
                    state.resolve_remote_tool_approval(&call_id, true, create_platform_window);
                },
                UserInterfaceCommand::AiDenyRemoteTool(call_id) => {
                    state.resolve_remote_tool_approval(&call_id, false, create_platform_window);
                },
            }
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn set_accessibility_active(self: &Rc<Self>, active: bool) {
        for (_, webview) in self.webviews() {
            // Activate accessibility in the WebView.
            // There are two sites like this; this is the a11y activation site.
            webview.set_accessibility_active(active);
        }
    }
}

/// Intercept built-in `about:*` chrome panel URLs and open the corresponding
/// native chrome panel instead of navigating the WebView.
fn try_handle_internal_about_url(
    raw: &str,
    window: &ServoShellWindow,
    state: &RunningAppState,
) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "about:passwords" => {
            state.set_password_manager_open(true);
            true
        },
        "about:bookmarks" => {
            state.set_bookmarks_manager_open(true);
            true
        },
        "about:history" => {
            state.set_history_panel_open(true);
            true
        },
        "about:downloads" => {
            window.set_downloads_panel_open(true);
            true
        },
        "about:settings" | "about:preferences" => {
            state.set_settings_panel_open(true);
            true
        },
        "about:extensions" | "about:addons" => {
            state.set_extensions_panel_open(true);
            true
        },
        "about:ai" | "about:timpim" => {
            window.set_ai_sidebar_open(true);
            true
        },
        _ => false,
    }
}

fn build_view_source_data_url(page_url: &str, raw_html: &str) -> Option<Url> {
    const MAX_SOURCE_BYTES: usize = 512 * 1024;
    let mut end = raw_html.len().min(MAX_SOURCE_BYTES);
    while end > 0 && !raw_html.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = &raw_html[..end];
    let escaped_title = escape_html(page_url);
    let escaped_body = escape_html(truncated);
    let doc = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Source: {escaped_title}</title>\
         <style>body{{margin:0;padding:14px;background:#111318;color:#e6edf3;\
         font:12px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace;}}\
         pre{{margin:0;white-space:pre-wrap;word-break:break-word;}}</style></head>\
         <body><pre>{escaped_body}</pre></body></html>"
    );
    let encoded = crate::browser::settings::percent_encode_query(&doc);
    Url::parse(&format!("data:text/html;charset=utf-8,{encoded}")).ok()
}

fn escape_html(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        let replacement = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => continue,
        };
        if idx > last {
            out.push_str(&input[last..idx]);
        }
        out.push_str(replacement);
        last = idx + 1;
    }
    if last < input.len() {
        out.push_str(&input[last..]);
    }
    out
}

/// A `PlatformWindow` abstracts away the differents kinds of platform windows that might
/// be used in a servoshell execution. This currently includes headed (winit) and headless
/// windows.
pub(crate) trait PlatformWindow {
    /// Whether or not the platform manages focus. This is used to decide whether
    /// servoshell should focus another window when one closes.
    fn platform_manages_focus(&self) -> bool {
        false
    }

    fn id(&self) -> ServoShellWindowId;
    fn screen_geometry(&self) -> ScreenGeometry;
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    fn device_hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel>;
    fn hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel>;
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    fn get_fullscreen(&self) -> bool;
    /// Inform the `Window` that the state of a `WebView` has changed and that it should
    /// do an incremental update of user interface state. Returns `true` if the user
    /// interface actually changed and a rebuild  and repaint is needed, `false` otherwise.
    fn update_user_interface_state(&self, _: &RunningAppState, _: &ServoShellWindow) -> bool {
        false
    }
    /// Request that the window redraw itself. It is up to the window to do this
    /// once the windowing system is ready. If this is a headless window, the redraw
    /// will happen immediately.
    fn request_repaint(&self, _: &ServoShellWindow);
    /// Request a new outer size for the window, including external decorations.
    /// This should be the same as `window.outerWidth` and `window.outerHeight``
    fn request_resize(&self, webview: &WebView, outer_size: DeviceIntSize)
    -> Option<DeviceIntSize>;
    fn set_position(&self, _point: DeviceIntPoint) {}
    fn set_fullscreen(&self, _state: bool) {}
    fn set_cursor(&self, _cursor: Cursor) {}
    fn clear_custom_cursors(&self, _cursors: &[CursorId]) {}
    #[cfg(all(
        feature = "webxr",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    fn new_glwindow(
        &self,
        event_loop: &winit::event_loop::ActiveEventLoop,
    ) -> Rc<dyn servo::webxr::GlWindow>;
    /// This returns [`RenderingContext`] matching the viewport.
    fn rendering_context(&self) -> Rc<dyn RenderingContext>;
    fn theme(&self) -> servo::Theme {
        servo::Theme::Light
    }
    fn window_rect(&self) -> DeviceIndependentIntRect;
    fn maximize(&self, _: &WebView) {}
    fn has_platform_focus(&self) -> bool {
        true
    }

    fn show_embedder_control(&self, _: WebViewId, _: EmbedderControl) {}
    fn hide_embedder_control(&self, _: WebViewId, _: EmbedderControlId) {}
    fn dismiss_embedder_controls_for_webview(&self, _: WebViewId) {}
    fn show_bluetooth_device_dialog(
        &self,
        _: WebViewId,
        _request: BluetoothDeviceSelectionRequest,
    ) {
    }
    fn show_permission_dialog(&self, _: WebViewId, _: PermissionRequest) {}
    fn show_http_authentication_dialog(&self, _: WebViewId, _: AuthenticationRequest) {}

    fn notify_input_event_handled(
        &self,
        _webview: &WebView,
        _id: InputEventId,
        _result: InputEventResult,
    ) {
    }

    fn notify_crashed(&self, _: WebView, _reason: String, _backtrace: Option<String>) {}
    fn show_console_message(&self, _level: ConsoleLogLevel, _message: &str) {}

    #[cfg(not(any(target_os = "android", target_env = "ohos")))]
    /// If this window is a headed window, access the concrete type.
    fn as_headed_window(&self) -> Option<&crate::desktop::headed_window::HeadedWindow> {
        None
    }

    #[cfg(any(target_os = "android", target_env = "ohos"))]
    /// If this window is a headed window, access the concrete type.
    fn as_headed_window(&self) -> Option<&crate::egl::app::EmbeddedPlatformWindow> {
        None
    }

    fn notify_accessibility_tree_update(&self, _: WebView, _: accesskit::TreeUpdate) {}
}
