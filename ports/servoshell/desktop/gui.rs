/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos"
))]
use std::fs;
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos"
))]
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dpi::PhysicalSize;
use egui::containers::menu::{MenuButton, MenuConfig};
use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Align2, Button, Color32, CornerRadius, EventFilter, FontDefinitions, Id, Key, Label, LayerId,
    Margin, Modifiers, Order, PaintCallback, Panel, PopupCloseBehavior, Pos2, RichText, Role, Vec2,
    WidgetInfo,
};
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos"
))]
use egui::{FontData, FontFamily};
use egui_glow::{CallbackFn, EguiGlow};
use egui_winit::EventResponse;
use euclid::{Length, Point2D, Rect, Scale, Size2D};
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos"
))]
use log::info;
use rustc_hash::{FxHashMap, FxHashSet};
use servo::{
    DeviceIndependentPixel, DevicePixel, EmbedderControlId, Image, LoadStatus,
    OffscreenRenderingContext, PixelFormat, RenderingContext, TooltipControl, WebView, WebViewId,
};
use url::Url;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::Window;

use crate::browser::bookmarks::BookmarkEntry;
use crate::browser::downloads::{DownloadItem, DownloadState};
use crate::browser::extensions::{ExtensionKind, InstalledExtension};
use crate::browser::history::HistoryEntry;
use crate::browser::settings::{BrowserSettings, SearchEngine, StartupBehavior};
use crate::browser::timpim_ai_bridge::AiUiEvent;
use crate::browser::timpim_tools::sanitize_origin as sanitize_ai_origin;
use crate::browser::timpim_ws::{ChatHistoryMessage, ConnectionState};
use crate::browser::updater::UpdateStatus;
use crate::desktop::event_loop::AppEvent;
use crate::desktop::headed_window::{self, TOOLTIP_DELAY};
use crate::desktop::panels::{
    self, AiActiveTabBadge, AiChatRole, AiConnectionStatus, AiEnvironmentChoice, AiPanelAction,
    AiPendingRemoteApproval, AiSidebarPanel, BookmarkAction, BookmarkItem, BookmarksBar,
    BookmarksManagerWindow, DownloadAction, DownloadEntry, DownloadStatus, DownloadsPanel,
    ExtensionAction, ExtensionItem, ExtensionKindView, ExtensionsPanel, FindAction, FindBar,
    HistoryAction, HistoryItem, HistoryPanel, OmniboxAction, OmniboxDropdown,
    OmniboxSuggestionItem, PanelAction, SearchEngineChoice, SettingsAction, SettingsPanel,
    SettingsTab, SettingsViewModel, StartupBehaviorChoice, SuggestionKind, UpdateStateView,
    truncate_with_ellipsis,
};
use crate::desktop::webview_widget::WebViewWidget;
use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::window::{ServoShellWindow, TopLevelWebViewCreationRequest};

const MAX_PENDING_ACCESSKIT_UPDATES: usize = 64;

pub struct ActiveTooltip {
    id: EmbedderControlId,
    webview_id: WebViewId,
    text: String,
    shown_at: Instant,
}

/// The user interface of a headed servoshell. Currently this is implemented via
/// egui.
pub struct Gui {
    rendering_context: Rc<OffscreenRenderingContext>,
    context: EguiGlow,
    toolbar_height: Length<f32, DeviceIndependentPixel>,

    location: String,

    /// Whether the location has been edited by the user without clicking Go.
    location_dirty: bool,

    /// The [`LoadStatus`] of the active `WebView`.
    load_status: LoadStatus,

    /// The text to display in the status bar on the bottom of the window.
    status_text: Option<String>,

    pub tooltip: Option<ActiveTooltip>,

    /// Whether or not the current `WebView` can navigate backward.
    can_go_back: bool,

    /// Whether or not the current `WebView` can navigate forward.
    can_go_forward: bool,

    /// Handle to the GPU texture of the favicon.
    ///
    /// These need to be cached across egui draw calls.
    favicon_textures: FxHashMap<WebViewId, (egui::TextureHandle, egui::load::SizedTexture)>,

    /// A record of accessibility tree ids that correspond to extant WebViews and have already been
    /// sent to AccessKit. This is used to avoid focusing a grafted tree before it has been sent.
    /// Pruned at the end of each GUI update.
    sent_webview_accesskit_trees: FxHashSet<accesskit::TreeId>,

    /// AccessKit tree updates pending to be sent during the next call to [`Self::update`].
    /// This allows us to ensure that graft nodes are sent before the subtrees they graft.
    pending_accesskit_updates: Vec<accesskit::TreeUpdate>,

    /// Whether the [`WebViewWidget`] corresponding to the currently active [`WebView`] has keyboard
    /// focus within the egui interface. This remains `true` even if the application loses system
    /// focus, so that application focus can be re-set to the [`WebViewWidget`] once the application
    /// regains system focus.
    webview_widget_focused: bool,

    bookmarks_bar: BookmarksBar,
    bookmarks_manager: BookmarksManagerWindow,
    history_panel: HistoryPanel,
    downloads_panel: DownloadsPanel,
    find_bar: FindBar,
    settings_panel: SettingsPanel,
    extensions_panel: ExtensionsPanel,
    omnibox: OmniboxDropdown,
    ai_panel: AiSidebarPanel,
    ai_sidebar_open: bool,
    ai_sidebar_width: Length<f32, DeviceIndependentPixel>,
    ai_sidebar_left_x: Option<f32>,
    last_seen_ai_event_seq: u64,
    current_ai_turn_msg_id: Option<String>,
    last_synced_ai_settings: Option<(String, String, bool)>,

    /// Generation-keyed UI view-model caches so 60–120 FPS redraws never open `redb` read
    /// transactions or clone extension descriptors unless underlying state actually mutated.
    cached_bookmarks: (u64, Vec<BookmarkItem>),
    cached_is_bookmarked: (u64, String, bool),
    cached_omnibox: (u64, u64, String, SearchEngine, Vec<OmniboxSuggestionItem>),
    cached_history: (u64, Vec<HistoryItem>),
    cached_extensions: (u64, Vec<ExtensionItem>),

    /// Set by keyboard shortcuts (e.g. `Cmd+L`) while the webview had focus so the address bar
    /// grabs focus and selects its contents on the next UI pass.
    location_focus_requested: bool,
}

#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos"
))]
fn load_cjk_fonts(font_candidates: &[(&str, &str)]) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let mut loaded_font_names = Vec::new();

    for (path_str, font_name) in font_candidates.iter() {
        let font_path = Path::new(path_str);
        if font_path.exists() {
            match fs::read(font_path) {
                Ok(bytes) => {
                    if !fonts.font_data.contains_key(*font_name) {
                        fonts
                            .font_data
                            .insert(font_name.to_string(), Arc::new(FontData::from_owned(bytes)));
                        loaded_font_names.push(font_name.to_string());
                        info!("Loaded font: {}", font_name);
                    }
                },
                Err(error) => {
                    info!("Failed to read font {}: {}", font_name, error);
                },
            }
        }
    }

    if !loaded_font_names.is_empty() &&
        let Some(proportional) = fonts.families.get_mut(&FontFamily::Proportional)
    {
        proportional.append(&mut loaded_font_names);
    }

    fonts
}

#[cfg(target_os = "windows")]
fn configure_fonts() -> FontDefinitions {
    load_cjk_fonts(&[
        (r"C:\Windows\Fonts\malgun.ttf", "Malgun Gothic"), // Korean
        (r"C:\Windows\Fonts\msyh.ttc", "Microsoft YaHei"), // Chinese + Japanese
    ])
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn configure_fonts() -> FontDefinitions {
    load_cjk_fonts(&[
        (
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "Noto Sans CJK",
        ), // Ubuntu/Debian
        (
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "Noto Sans CJK",
        ), // Fedora/Arch
        // FreeBSD splits the Noto CJK fonts into regional subsets
        (
            "/usr/local/share/fonts/noto/NotoSansCJKhk-Regular.otf",
            "Noto Sans CJK HK",
        ),
        (
            "/usr/local/share/fonts/noto/NotoSansCJKjp-Regular.otf",
            "Noto Sans CJK JP",
        ),
        (
            "/usr/local/share/fonts/noto/NotoSansCJKkr-Regular.otf",
            "Noto Sans CJK KR",
        ),
        (
            "/usr/local/share/fonts/noto/NotoSansCJKsc-Regular.otf",
            "Noto Sans CJK SC",
        ),
        (
            "/usr/local/share/fonts/noto/NotoSansCJKtc-Regular.otf",
            "Noto Sans CJK TC",
        ),
        (
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "WenQuanYi Micro Hei",
        ), // common fallback
        (
            "/usr/local/share/fonts/wqy/wqy-microhei.ttc",
            "WenQuanYi Micro Hei",
        ), // FreeBSD
    ])
}

#[cfg(target_os = "macos")]
fn configure_fonts() -> FontDefinitions {
    load_cjk_fonts(&[
        (
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "Apple SD Gothic Neo",
        ), // Korean
        ("/System/Library/Fonts/STHeiti Medium.ttc", "STHeiti Medium"), // Chinese + Japanese
    ])
}

/// Fork (timpim): the CJK fallback fonts are whole system font collections
/// (about 53 MiB each on macOS). Loading them once per process instead of
/// once per window keeps extra windows from each holding their own copy;
/// cloning `FontDefinitions` only clones the `Arc`s to the font bytes.
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos"
))]
fn configure_fonts_once() -> FontDefinitions {
    static FONT_DEFINITIONS: OnceLock<FontDefinitions> = OnceLock::new();
    FONT_DEFINITIONS.get_or_init(configure_fonts).clone()
}

impl Drop for Gui {
    fn drop(&mut self) {
        self.rendering_context
            .make_current()
            .expect("Could not make window RenderingContext current");
        self.context.destroy();
    }
}

impl Gui {
    pub(crate) fn new(
        winit_window: &Window,
        event_loop: &ActiveEventLoop,
        event_loop_proxy: EventLoopProxy<AppEvent>,
        rendering_context: Rc<OffscreenRenderingContext>,
        initial_url: Url,
        device_pixel_override: Option<f32>,
    ) -> Self {
        rendering_context
            .make_current()
            .expect("Could not make window RenderingContext current");
        let mut context = EguiGlow::new(
            event_loop,
            rendering_context.glow_gl_api(),
            None,
            None,
            false,
        );

        let font_definitions = configure_fonts_once();
        context.egui_ctx.set_fonts(font_definitions);

        context
            .egui_winit
            .init_accesskit(event_loop, winit_window, event_loop_proxy);
        winit_window.set_visible(true);

        context.egui_ctx.options_mut(|options| {
            // Disable the builtin egui handlers for the Ctrl+Plus, Ctrl+Minus and Ctrl+0
            // shortcuts as they don't work well with servoshell's `device-pixel-ratio` CLI argument.
            options.zoom_with_keyboard = false;

            // On platforms where winit fails to obtain a system theme, fall back to a light theme
            // since it is the more common default.
            options.fallback_theme = egui::Theme::Light;

            options.zoom_factor = device_pixel_override.map_or(1.0, |device_pixel_override| {
                device_pixel_override / winit_window.scale_factor() as f32
            });
        });

        Self {
            rendering_context,
            context,
            toolbar_height: Default::default(),
            location: initial_url.to_string(),
            location_dirty: false,
            load_status: LoadStatus::Complete,
            status_text: None,
            tooltip: None,
            can_go_back: false,
            can_go_forward: false,
            favicon_textures: Default::default(),
            sent_webview_accesskit_trees: Default::default(),
            pending_accesskit_updates: vec![],
            webview_widget_focused: false,
            bookmarks_bar: BookmarksBar::new(),
            bookmarks_manager: BookmarksManagerWindow::new(),
            history_panel: HistoryPanel::new(),
            downloads_panel: DownloadsPanel::new(),
            find_bar: FindBar::new(),
            settings_panel: SettingsPanel::new(),
            extensions_panel: ExtensionsPanel::new(),
            omnibox: OmniboxDropdown::new(),
            ai_panel: AiSidebarPanel::new(),
            ai_sidebar_open: false,
            ai_sidebar_width: Length::default(),
            ai_sidebar_left_x: None,
            last_seen_ai_event_seq: 0,
            current_ai_turn_msg_id: None,
            last_synced_ai_settings: None,
            cached_bookmarks: (0, Vec::new()),
            cached_is_bookmarked: (0, String::new(), false),
            cached_omnibox: (0, 0, String::new(), SearchEngine::default(), Vec::new()),
            cached_history: (0, Vec::new()),
            cached_extensions: (0, Vec::new()),
            location_focus_requested: false,
        }
    }

    /// Request keyboard focus on the address bar on the next UI pass.
    pub(crate) fn request_location_focus(&mut self) {
        self.location_focus_requested = true;
        self.webview_widget_focused = false;
    }

    /// Open and focus the Find-in-Page bar on the next UI pass.
    pub(crate) fn focus_find_bar(&mut self) {
        self.find_bar.open();
        self.webview_widget_focused = false;
    }

    /// Return the current Find-in-Page `(query, case_sensitive)` state for keyboard shortcuts.
    pub(crate) fn find_bar_state(&self) -> (String, bool) {
        (self.find_bar.query.clone(), self.find_bar.case_sensitive)
    }

    /// See [`webview_widget_focused`](#structfield.webview_widget_focused)
    pub(crate) fn webview_widget_focused(&self) -> bool {
        self.webview_widget_focused
    }

    /// See [`webview_widget_focused`](#structfield.webview_widget_focused)
    pub(crate) fn set_webview_widget_focused(&mut self, focused: bool) {
        self.webview_widget_focused = focused;
    }

    pub(crate) fn on_window_event(
        &mut self,
        winit_window: &Window,
        event: &WindowEvent,
    ) -> EventResponse {
        self.context.on_window_event(winit_window, event)
    }

    /// The height of the top toolbar of this user inteface ie the distance from the top of the
    /// window to the position of the `WebView`.
    pub(crate) fn toolbar_height(&self) -> Length<f32, DeviceIndependentPixel> {
        self.toolbar_height
    }

    /// Return true iff the given position is over a floating egui overlay (`Window`, `Area`,
    /// `Popup`, dropdown, or modal) or egui is currently holding an active pointer drag.
    pub(crate) fn is_over_egui_overlay(
        &self,
        position: Point2D<f32, DeviceIndependentPixel>,
    ) -> bool {
        let egui_ctx = &self.context.egui_ctx;
        if egui_ctx.egui_is_using_pointer() {
            return true;
        }
        let pos = Pos2::new(position.x, position.y);
        egui_ctx.layer_id_at(pos).is_some_and(|layer| {
            matches!(
                layer.order,
                Order::Middle | Order::Foreground | Order::Debug
            )
        })
    }

    /// Return true iff any `egui` widget currently wants keyboard input (e.g. AI composer,
    /// address bar, token drawer, or find bar).
    pub(crate) fn egui_wants_keyboard_input(&self) -> bool {
        self.context.egui_ctx.egui_wants_keyboard_input()
    }

    /// Return true iff `position` lies inside the open Timpim AI right sidebar
    /// (including a small left-edge margin for the `Panel::right` resize handle).
    pub(crate) fn is_over_right_sidebar(
        &self,
        position: Point2D<f32, DeviceIndependentPixel>,
    ) -> bool {
        const SIDEBAR_RESIZE_HANDLE_MARGIN: f32 = 6.0;
        self.ai_sidebar_open
            && self.ai_sidebar_width.get() > 0.0
            && self.ai_sidebar_left_x.is_some_and(|left_x| {
                position.x >= (left_x - SIDEBAR_RESIZE_HANDLE_MARGIN).max(0.0)
            })
    }

    /// Return true iff the given position is over the egui toolbar (including the bookmarks
    /// bar and tab strip), the right Timpim AI sidebar, or any active floating panel,
    /// dropdown, popup, or modal window.
    pub(crate) fn is_in_egui_toolbar_rect(
        &self,
        position: Point2D<f32, DeviceIndependentPixel>,
    ) -> bool {
        position.y < self.toolbar_height.get()
            || self.is_over_right_sidebar(position)
            || self.is_over_egui_overlay(position)
    }

    /// Create a frameless button with square sizing, as used in the toolbar.
    fn toolbar_button(text: &str) -> egui::Button<'_> {
        egui::Button::new(text)
            .frame(false)
            .min_size(Vec2 { x: 20.0, y: 20.0 })
    }

    /// Draws a browser tab, checking for clicks and queues appropriate [`UserInterfaceCommand`]s.
    /// Using a custom widget here would've been nice, but it doesn't seem as though egui
    /// supports that, so we arrange multiple Widgets in a way that they look connected.
    fn browser_tab(
        ui: &mut egui::Ui,
        window: &ServoShellWindow,
        webview: &WebView,
        active_id: Option<WebViewId>,
        favicon_texture: Option<egui::load::SizedTexture>,
    ) {
        let webview_id = webview.id();
        let title_opt = webview.page_title().filter(|title| !title.is_empty());
        let url_opt = if title_opt.is_none() {
            webview.url()
        } else {
            None
        };
        let label: Cow<'_, str> = if let Some(ref title) = title_opt {
            Cow::Borrowed(title.as_str())
        } else if let Some(ref url) = url_opt {
            Cow::Borrowed(url.as_str())
        } else {
            Cow::Borrowed("New Tab")
        };

        let inactive_bg_color = ui.visuals().window_fill;
        let active_bg_color = ui.visuals().widgets.active.weak_bg_fill;
        let active = active_id == Some(webview_id);

        // Setup a tab frame that will contain the favicon, title and close button
        let mut tab_frame = egui::Frame::NONE.corner_radius(4).begin(ui);
        {
            tab_frame.content_ui.add_space(5.0);

            let visuals = tab_frame.content_ui.visuals_mut();
            // Remove the stroke so we don't see the border between the close button and the label
            visuals.widgets.active.bg_stroke.width = 0.0;
            visuals.widgets.hovered.bg_stroke.width = 0.0;
            // Now we make sure the fill color is always the same, irrespective of state, that way
            // we can make sure that both the label and close button have the same background color
            visuals.widgets.noninteractive.weak_bg_fill = inactive_bg_color;
            visuals.widgets.inactive.weak_bg_fill = inactive_bg_color;
            visuals.widgets.hovered.weak_bg_fill = active_bg_color;
            visuals.widgets.active.weak_bg_fill = active_bg_color;
            visuals.selection.bg_fill = active_bg_color;
            visuals.selection.stroke.color = visuals.widgets.active.fg_stroke.color;
            visuals.widgets.hovered.fg_stroke.color = visuals.widgets.active.fg_stroke.color;

            // Expansion would also show that they are 2 separate widgets
            visuals.widgets.active.expansion = 0.0;
            visuals.widgets.hovered.expansion = 0.0;

            if let Some(favicon) = favicon_texture {
                tab_frame.content_ui.add(
                    egui::Image::from_texture(favicon)
                        .fit_to_exact_size(egui::vec2(16.0, 16.0))
                        .bg_fill(egui::Color32::TRANSPARENT),
                );
            }

            let tab = tab_frame
                .content_ui
                // No frame: its interact rect is taller than the tab, so only the tab frame is filled.
                .add(
                    Button::selectable(active, truncate_with_ellipsis(label.as_ref(), 20))
                        .frame(false),
                )
                .on_hover_ui(|ui| {
                    ui.label(label.as_ref());
                });

            let close_button = tab_frame
                .content_ui
                .add(egui::Button::new("X").fill(egui::Color32::TRANSPARENT));
            close_button.widget_info(|| {
                let mut info = WidgetInfo::new(Role::Button);
                info.label = Some("Close".into());
                info
            });
            if close_button.clicked() || close_button.middle_clicked() || tab.middle_clicked() {
                window.queue_user_interface_command(UserInterfaceCommand::CloseWebView(webview_id));
            } else if !active && tab.clicked() {
                window.activate_webview(webview_id);
            }
        }

        let response = tab_frame.allocate_space(ui);
        let fill_color = if active || response.hovered() {
            active_bg_color
        } else {
            inactive_bg_color
        };
        tab_frame.frame.fill = fill_color;
        tab_frame.end(ui);
    }

    fn sync_timpim_ai_from_state(&mut self, state: &RunningAppState, window: &ServoShellWindow) {
        let window_ai_open = window.is_ai_sidebar_open();
        if window_ai_open != self.ai_sidebar_open {
            self.ai_sidebar_open = window_ai_open;
            if window_ai_open {
                self.ai_panel.request_composer_focus();
                self.webview_widget_focused = false;
            }
        }

        let settings_ref = state.browser_settings_ref();
        let settings_key = (
            settings_ref.timpim_ai_environment.clone(),
            settings_ref.timpim_ai_custom_ws_url.clone(),
            settings_ref.timpim_ai_allow_remote_tools,
        );
        drop(settings_ref);

        if self.last_synced_ai_settings.as_ref() != Some(&settings_key) {
            self.ai_panel.state.environment = settings_env_to_choice(&settings_key.0);
            self.ai_panel.state.custom_ws_url = settings_key.1.clone();
            self.ai_panel.state.allow_remote_tools = settings_key.2;
            self.last_synced_ai_settings = Some(settings_key);
        }

        let (ws_state, remote_count, has_session_token, has_persisted_token) =
            state.timpim_ai_ui_snapshot();
        self.ai_panel.state.has_session_token = has_session_token;
        self.ai_panel.state.has_saved_token = has_persisted_token;
        self.ai_panel.state.connection_status = map_ws_connection_status(&ws_state, remote_count);

        for event in state.drain_timpim_ai_ui_events(&mut self.last_seen_ai_event_seq) {
            match event {
                AiUiEvent::UserMessage { id, content } => {
                    self.ai_panel.push_user_message(id, content);
                },
                AiUiEvent::ChatStatus {
                    message_id,
                    content,
                } => {
                    let resolved_id = message_id
                        .as_deref()
                        .or(self.current_ai_turn_msg_id.as_deref())
                        .unwrap_or("assistant-turn");
                    let status = (!content.trim().is_empty()).then_some(content);
                    self.ai_panel.set_status(resolved_id, status);
                },
                AiUiEvent::ChatDelta {
                    message_id,
                    delta,
                    model,
                    is_cumulative,
                } => {
                    let resolved_id = message_id
                        .as_deref()
                        .or(self.current_ai_turn_msg_id.as_deref())
                        .unwrap_or("assistant-turn");
                    if !is_cumulative {
                        self.ai_panel
                            .append_delta(resolved_id, &delta, model.as_deref());
                    } else if let Some(existing) = self
                        .ai_panel
                        .state
                        .messages
                        .iter_mut()
                        .rev()
                        .find(|m| m.id == resolved_id)
                    {
                        if let Some(suffix) = delta.strip_prefix(&existing.content) {
                            let suffix_owned = suffix.to_owned();
                            self.ai_panel.append_delta(
                                resolved_id,
                                &suffix_owned,
                                model.as_deref(),
                            );
                        } else {
                            existing.content = delta;
                            existing.streaming = true;
                            if let Some(model_name) = model.filter(|m| !m.is_empty()) {
                                existing.model = Some(model_name);
                            }
                        }
                    } else {
                        self.ai_panel
                            .append_delta(resolved_id, &delta, model.as_deref());
                    }
                },
                AiUiEvent::ChatEnd { message_id } => {
                    if let Some(id) = message_id.as_deref() {
                        self.ai_panel.finish_message(id);
                        if self.current_ai_turn_msg_id.as_deref() == Some(id) {
                            self.current_ai_turn_msg_id = None;
                        }
                    } else {
                        if let Some(id) = self.current_ai_turn_msg_id.take() {
                            self.ai_panel.finish_message(&id);
                        }
                        self.ai_panel.stop_streaming();
                    }
                },
                AiUiEvent::SearchProgress { message_id, phase } => {
                    let resolved_id = message_id
                        .as_deref()
                        .or(self.current_ai_turn_msg_id.as_deref())
                        .unwrap_or("assistant-turn");
                    let status = (!phase.trim().is_empty()).then(|| format!("Pesquisa: {phase}"));
                    self.ai_panel.set_status(resolved_id, status);
                },
                AiUiEvent::ToolActivity {
                    id,
                    tool_name,
                    summary,
                } => {
                    self.ai_panel.push_tool_activity(id, tool_name, summary);
                },
                AiUiEvent::ServerError { message, .. } => {
                    self.current_ai_turn_msg_id = None;
                    if !message.trim().is_empty() {
                        self.ai_panel.push_error(message);
                    } else {
                        self.ai_panel.stop_streaming();
                    }
                },
                AiUiEvent::RemoteApprovalRequested(req) => {
                    self.ai_panel
                        .enqueue_remote_approval(AiPendingRemoteApproval {
                            call_id: req.call_id,
                            tool_name: req.tool_name,
                            summary: req.summary,
                            origin: req.origin,
                        });
                },
                AiUiEvent::RemoteApprovalResolved { call_id } => {
                    self.ai_panel.resolve_remote_approval(&call_id);
                },
                AiUiEvent::ClearChat => {
                    self.current_ai_turn_msg_id = None;
                    self.ai_panel.state.messages.clear();
                },
            }
        }
    }

    /// Update the user interface, but do not paint the updated state.
    pub(crate) fn update(
        &mut self,
        state: &RunningAppState,
        window: &ServoShellWindow,
        headed_window: &headed_window::HeadedWindow,
    ) {
        self.rendering_context
            .make_current()
            .expect("Could not make RenderingContext current");
        self.sync_timpim_ai_from_state(state, window);
        let Self {
            rendering_context,
            context,
            toolbar_height,
            location,
            location_dirty,
            favicon_textures,
            bookmarks_bar,
            bookmarks_manager,
            history_panel,
            downloads_panel,
            find_bar,
            settings_panel,
            extensions_panel,
            omnibox,
            ai_panel,
            ai_sidebar_open,
            ai_sidebar_width,
            ai_sidebar_left_x,
            current_ai_turn_msg_id,
            last_synced_ai_settings,
            cached_bookmarks,
            cached_is_bookmarked,
            cached_omnibox,
            cached_history,
            cached_extensions,
            location_focus_requested,
            ..
        } = self;

        let winit_window = headed_window.winit_window();
        context.run(winit_window, |ctx| {
            load_pending_favicons(ctx, window, favicon_textures);

            let current_settings_ref = state.browser_settings_ref();
            let current_settings: &BrowserSettings = &current_settings_ref;
            let bookmarks_gen = state.bookmarks_generation();
            let history_gen = state.history_generation();
            let is_private = window.is_private();
            let active_webview_for_chrome = window.active_webview();
            let active_url = active_webview_for_chrome
                .as_ref()
                .and_then(|webview| webview.url());
            let active_url_str = active_url.as_ref().map(Url::as_str);
            let active_host = active_url.as_ref().and_then(Url::host_str);

            // Keep FindBar open state synchronized with this window before shortcut checks.
            let find_bar_should_be_open = window.is_find_bar_open();
            if find_bar_should_be_open && !find_bar.open {
                find_bar.open();
                if !find_bar.query.is_empty() {
                    window.queue_user_interface_command(UserInterfaceCommand::FindInPage {
                        query: find_bar.query.clone(),
                        case_sensitive: find_bar.case_sensitive,
                        backwards: false,
                        reset: true,
                    });
                }
            } else if !find_bar_should_be_open && find_bar.open {
                find_bar.close();
            }

            // When an egui widget (e.g. FindBar, location bar, panel search) has keyboard focus,
            // egui_winit consumes KeyboardInput events before HeadedWindow sees them. Handle
            // non-editing chrome shortcuts here so Cmd+G / Cmd+Shift+G / Cmd+F / etc. still work.
            if ctx.egui_wants_keyboard_input() {
                handle_egui_chrome_shortcuts(ctx, window, find_bar);
            }

            // Password manager: offer to save a credential from a submitted login form
            // only in the window where the form was submitted.
            if let Some((origin, username)) = state.pending_password_save_for_window(window.id()) {
                egui::Window::new("Save password?")
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        if username.is_empty() {
                            ui.label(format!("Save the password for {origin}?"));
                        } else {
                            ui.label(format!("Save the password for {username} on {origin}?"));
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Save").clicked() {
                                window.queue_user_interface_command(
                                    UserInterfaceCommand::SavePendingPassword,
                                );
                            }
                            if ui.button("Not now").clicked() {
                                window.queue_user_interface_command(
                                    UserInterfaceCommand::DismissPendingPassword,
                                );
                            }
                        });
                    });
            }

            // Password manager: modal account chooser for mediated multi-account credentials,
            // scoped to the window that initiated the request.
            if let Some((origin, usernames)) = state.pending_credential_chooser(window.id()) {
                let mut open = true;
                let mut chosen: Option<Option<String>> = None;
                egui::Window::new("Escolher conta salva")
                    .id(Id::unique("password_credential_chooser"))
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .default_width(340.0)
                    .show(ctx, |ui| {
                        ui.label(format!("Escolha qual conta usar em {origin}:"));
                        ui.add_space(8.0);
                        for username in &usernames {
                            let label = if username.trim().is_empty() {
                                "(sem nome de usuário)"
                            } else {
                                username.as_str()
                            };
                            let btn = Button::new(RichText::new(label).strong())
                                .min_size(Vec2::new(ui.available_width(), 28.0));
                            if ui.add(btn).clicked() {
                                chosen = Some(Some(username.clone()));
                            }
                            ui.add_space(4.0);
                        }
                        ui.separator();
                        ui.add_space(4.0);
                        if ui.button("Cancelar").clicked() ||
                            ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                        {
                            chosen = Some(None);
                        }
                    });
                if let Some(selection) = chosen {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::SelectPasswordCredential(selection),
                    );
                } else if !open {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::SelectPasswordCredential(None),
                    );
                }
            }

            // Password manager: the about:passwords window (list, reveal, delete).
            if state.password_manager_open.get() {
                let entries = state.password_manager_entries.borrow().clone();
                let revealed = state.revealed_password.borrow().clone();
                let mut open = true;
                egui::Window::new("Saved passwords")
                    .open(&mut open)
                    .show(ctx, |ui| {
                        if entries.is_empty() {
                            ui.label("No saved passwords yet.");
                        }
                        for (origin, username) in &entries {
                            let row_revealed = revealed.as_ref().and_then(|(o, u, password)| {
                                (o == origin && u == username).then_some(password)
                            });
                            ui.horizontal(|ui| {
                                ui.label(format!("{username} — {origin}"));
                                if row_revealed.is_some() {
                                    if ui.button("Hide").clicked() {
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::HideRevealedPassword,
                                        );
                                    }
                                } else if ui.button("Reveal").clicked() {
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::RevealStoredPassword(
                                            origin.clone(),
                                            username.clone(),
                                        ),
                                    );
                                }
                                if ui.button("Delete").clicked() {
                                    window.queue_user_interface_command(
                                        UserInterfaceCommand::DeleteStoredPassword(
                                            origin.clone(),
                                            username.clone(),
                                        ),
                                    );
                                }
                            });
                            if let Some(password) = row_revealed {
                                ui.monospace(password);
                            }
                        }
                    });
                if !open {
                    window.queue_user_interface_command(UserInterfaceCommand::ClosePasswordManager);
                }
            }

            let mut pending_panel_actions: Vec<PanelAction> = Vec::new();
            let mut location_rect: Option<egui::Rect> = None;
            let mut location_has_focus = false;
            let mut clear_webview_focus = false;

            // TODO: While in fullscreen add some way to mitigate the increased phishing risk
            // when not displaying the URL bar: https://github.com/servo/servo/issues/32443
            // Show toolbar unless fullscreen is from document (web API)
            if !headed_window.is_fullscreen_from_document() {
                let toolbar_fill = if is_private {
                    if ctx.style().visuals.dark_mode {
                        Color32::from_rgb(36, 22, 62)
                    } else {
                        Color32::from_rgb(237, 233, 254)
                    }
                } else {
                    ctx.style().visuals.window_fill
                };

                let frame = egui::Frame::default().fill(toolbar_fill).inner_margin(4.0);
                Panel::top("toolbar").frame(frame).show(ctx, |ui| {
                    ui.allocate_ui_with_layout(
                        ui.available_size(),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if is_private {
                                let badge_bg = if ui.visuals().dark_mode {
                                    Color32::from_rgb(109, 40, 217)
                                } else {
                                    Color32::from_rgb(76, 29, 149)
                                };
                                egui::Frame::new()
                                    .fill(badge_bg)
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(8, 2))
                                    .show(ui, |ui| {
                                        ui.add(
                                            Label::new(
                                                RichText::new("Privada")
                                                    .small()
                                                    .strong()
                                                    .color(Color32::WHITE),
                                            )
                                            .selectable(false),
                                        )
                                        .on_hover_text(
                                            "Janela privada — histórico, cookies e sessão não são salvos",
                                        );
                                    });
                                ui.add_space(4.0);
                            }

                            let back_button =
                                ui.add_enabled(self.can_go_back, Gui::toolbar_button("⏴"));
                            back_button.widget_info(|| {
                                let mut info = WidgetInfo::new(Role::Button);
                                info.label = Some("Back".into());
                                info
                            });
                            if back_button.clicked() {
                                *location_dirty = false;
                                window.queue_user_interface_command(UserInterfaceCommand::Back);
                            }

                            let forward_button =
                                ui.add_enabled(self.can_go_forward, Gui::toolbar_button("⏵"));
                            forward_button.widget_info(|| {
                                let mut info = WidgetInfo::new(Role::Button);
                                info.label = Some("Forward".into());
                                info
                            });
                            if forward_button.clicked() {
                                *location_dirty = false;
                                window.queue_user_interface_command(UserInterfaceCommand::Forward);
                            }

                            match self.load_status {
                                LoadStatus::Started | LoadStatus::HeadParsed => {
                                    let stop_button = ui.add(Gui::toolbar_button("X"));
                                    stop_button.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some("Stop".into());
                                        info
                                    });
                                    if stop_button.clicked() {
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::Stop,
                                        );
                                    }
                                },
                                LoadStatus::Complete | LoadStatus::Stopped => {
                                    let reload_button = ui.add(Gui::toolbar_button("↻"));
                                    reload_button.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some("Reload".into());
                                        info
                                    });
                                    if reload_button.clicked() {
                                        *location_dirty = false;
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::Reload,
                                        );
                                    }
                                },
                            }
                            ui.add_space(2.0);

                            ui.allocate_ui_with_layout(
                                ui.available_size(),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    // Compact main menu (☰)
                                    let (menu_response, _) =
                                        MenuButton::from_button(Gui::toolbar_button("☰"))
                                            .config(MenuConfig::new().close_behavior(
                                                PopupCloseBehavior::CloseOnClickOutside,
                                            ))
                                            .ui(ui, |ui| {
                                                render_toolbar_menu(
                                                    ui,
                                                    window,
                                                    current_settings,
                                                    active_webview_for_chrome
                                                        .as_ref()
                                                        .map(|wv| wv.page_zoom())
                                                        .unwrap_or(1.0),
                                                );
                                            });
                                    menu_response.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some("Menu principal".into());
                                        info
                                    });
                                    menu_response.on_hover_text("Menu principal");

                                    // Timpim AI sidebar toggle button with live status dot
                                    let ai_dot_color = ai_status_dot_color(
                                        ui.visuals(),
                                        &ai_panel.state.connection_status,
                                    );
                                    let ai_selected = *ai_sidebar_open;
                                    let ai_btn_label = if ai_selected {
                                        RichText::new("   Timpim AI").small().strong()
                                    } else {
                                        RichText::new("   Timpim AI").small()
                                    };
                                    let ai_btn = ui
                                        .add(
                                            Button::selectable(ai_selected, ai_btn_label)
                                                .corner_radius(CornerRadius::same(10))
                                                .min_size(Vec2::new(88.0, 22.0)),
                                        )
                                        .on_hover_ui(|ui| {
                                            let shortcut = if cfg!(target_os = "macos") {
                                                "⌘⇧I"
                                            } else {
                                                "Ctrl+Shift+I"
                                            };
                                            ui.label(format!(
                                                "Timpim AI ({}) — {shortcut}",
                                                ai_panel.state.connection_status.label()
                                            ));
                                        });
                                    let dot_center =
                                        Pos2::new(ai_btn.rect.left() + 10.0, ai_btn.rect.center().y);
                                    ui.painter().circle_filled(dot_center, 3.5, ai_dot_color);
                                    ai_btn.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some(format!(
                                            "Timpim AI ({})",
                                            ai_panel.state.connection_status.label()
                                        ));
                                        info.selected = Some(ai_selected);
                                        info
                                    });
                                    if ai_btn.clicked() {
                                        let next = !*ai_sidebar_open;
                                        *ai_sidebar_open = next;
                                        window.set_ai_sidebar_open(next);
                                        if next {
                                            ai_panel.request_composer_focus();
                                            clear_webview_focus = true;
                                        }
                                    }

                                    let mut experimental_preferences_enabled =
                                        state.experimental_preferences_enabled();
                                    let prefs_toggle = ui
                                        .toggle_value(&mut experimental_preferences_enabled, "☢")
                                        .on_hover_text("Enable experimental prefs");
                                    prefs_toggle.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some("Enable experimental preferences".into());
                                        info.selected = Some(experimental_preferences_enabled);
                                        info
                                    });
                                    if prefs_toggle.clicked() {
                                        state.set_experimental_preferences_enabled(
                                            experimental_preferences_enabled,
                                        );
                                        *location_dirty = false;
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::ReloadAll,
                                        );
                                    }

                                    // Downloads toolbar badge (isolated per privacy mode)
                                    let downloads_btn = panels::download_toolbar_badge(
                                        ui,
                                        state.active_downloads_count(is_private),
                                    );
                                    if downloads_btn.clicked() {
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::SetDownloadsPanelOpen(
                                                !window.is_downloads_panel_open(),
                                            ),
                                        );
                                    }

                                    // Adblock shield button (🛡 N)
                                    let total_blocked = state.adblock_total_blocked();
                                    let host_blocked = active_host
                                        .map(|host| state.adblock_blocked_for_host(host))
                                        .unwrap_or(0);
                                    let displayed_blocked = if host_blocked > 0 {
                                        host_blocked
                                    } else {
                                        total_blocked
                                    };
                                    let shield_color = if current_settings.adblock_enabled {
                                        if ui.visuals().dark_mode {
                                            Color32::from_rgb(74, 222, 128)
                                        } else {
                                            Color32::from_rgb(21, 128, 61)
                                        }
                                    } else {
                                        ui.visuals().weak_text_color()
                                    };
                                    let shield_btn = ui
                                        .add(
                                            Button::new(
                                                RichText::new(format!("🛡 {displayed_blocked}"))
                                                    .small()
                                                    .color(shield_color),
                                            )
                                            .frame(false)
                                            .min_size(Vec2::new(28.0, 20.0)),
                                        )
                                        .on_hover_ui(|ui| {
                                            let status = if current_settings.adblock_enabled {
                                                "Bloqueador ativo"
                                            } else {
                                                "Bloqueador pausado"
                                            };
                                            ui.label(RichText::new(status).strong());
                                            if let Some(host) = active_host {
                                                ui.label(format!(
                                                    "{host}: {host_blocked} bloqueado(s)"
                                                ));
                                            }
                                            ui.label(format!(
                                                "Sessão: {total_blocked} bloqueado(s)"
                                            ));
                                            ui.label(
                                                RichText::new(
                                                    "Clique: alternar · Shift+clique: configurações · Botão direito: opções do site",
                                                )
                                                .small()
                                                .weak(),
                                            );
                                        });
                                    shield_btn.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some(format!(
                                            "Bloqueador de anúncios ({displayed_blocked})"
                                        ));
                                        info.selected = Some(current_settings.adblock_enabled);
                                        info
                                    });
                                    if shield_btn.clicked() {
                                        if ui.input(|i| i.modifiers.shift) {
                                            settings_panel.active_tab = SettingsTab::Privacy;
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::SetSettingsPanelOpen(true),
                                            );
                                        } else {
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::ToggleAdblock,
                                            );
                                        }
                                    }
                                    shield_btn.context_menu(|ui| {
                                        let toggle_label = if current_settings.adblock_enabled {
                                            "Pausar bloqueador de anúncios"
                                        } else {
                                            "Ativar bloqueador de anúncios"
                                        };
                                        if ui.button(toggle_label).clicked() {
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::ToggleAdblock,
                                            );
                                            ui.close();
                                        }
                                        if let Some(host) = active_host &&
                                            ui.button(format!("Alternar bloqueio em {host}"))
                                                .clicked()
                                        {
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::ToggleAdblockForHost(
                                                    host.to_owned(),
                                                ),
                                            );
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui.button("Configurações de privacidade...").clicked() {
                                            settings_panel.active_tab = SettingsTab::Privacy;
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::SetSettingsPanelOpen(true),
                                            );
                                            ui.close();
                                        }
                                    });

                                    // Resettable zoom pill ("110%") when active zoom != 100%
                                    let active_zoom = active_webview_for_chrome
                                        .as_ref()
                                        .map(|webview| webview.page_zoom())
                                        .unwrap_or(1.0);
                                    let zoom_percent = (active_zoom * 100.0).round() as i32;
                                    if zoom_percent != 100 {
                                        let reset_shortcut = if cfg!(target_os = "macos") {
                                            "⌘0"
                                        } else {
                                            "Ctrl+0"
                                        };
                                        let zoom_pill = ui
                                            .add(
                                                Button::new(
                                                    RichText::new(format!("{zoom_percent}%"))
                                                        .small(),
                                                )
                                                .corner_radius(CornerRadius::same(10))
                                                .min_size(Vec2::new(40.0, 20.0)),
                                            )
                                            .on_hover_ui(|ui| {
                                                ui.label(format!(
                                                    "Zoom da página ({zoom_percent}%) — clique para redefinir para 100% ({reset_shortcut})"
                                                ));
                                            });
                                        zoom_pill.widget_info(|| {
                                            let mut info = WidgetInfo::new(Role::Button);
                                            info.label =
                                                Some(format!("Redefinir zoom ({zoom_percent}%)"));
                                            info
                                        });
                                        if zoom_pill.clicked() {
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::ZoomReset,
                                            );
                                        }
                                    }

                                    // Star bookmark button (★ / ☆)
                                    let is_bookmarked = match active_url_str {
                                        Some(url) => {
                                            if cached_is_bookmarked.0 != bookmarks_gen
                                                || cached_is_bookmarked.1 != url
                                            {
                                                cached_is_bookmarked.0 = bookmarks_gen;
                                                cached_is_bookmarked.1.clear();
                                                cached_is_bookmarked.1.push_str(url);
                                                cached_is_bookmarked.2 =
                                                    state.is_url_bookmarked(url);
                                            }
                                            cached_is_bookmarked.2
                                        },
                                        None => false,
                                    };
                                    let star_tooltip = if is_bookmarked {
                                        if cfg!(target_os = "macos") {
                                            "Remover favorito (⌘D)"
                                        } else {
                                            "Remover favorito (Ctrl+D)"
                                        }
                                    } else if cfg!(target_os = "macos") {
                                        "Adicionar página aos favoritos (⌘D)"
                                    } else {
                                        "Adicionar página aos favoritos (Ctrl+D)"
                                    };
                                    let star_text = if is_bookmarked {
                                        let gold = if ui.visuals().dark_mode {
                                            Color32::from_rgb(251, 191, 36)
                                        } else {
                                            Color32::from_rgb(217, 119, 6)
                                        };
                                        RichText::new("★").color(gold)
                                    } else {
                                        RichText::new("☆")
                                    };
                                    let star_button = ui
                                        .add_enabled(
                                            active_url_str.is_some(),
                                            Button::new(star_text)
                                                .frame(false)
                                                .min_size(Vec2::new(20.0, 20.0)),
                                        )
                                        .on_hover_text(star_tooltip);
                                    star_button.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some(if is_bookmarked {
                                            "Remover favorito".into()
                                        } else {
                                            "Adicionar favorito".into()
                                        });
                                        info.selected = Some(is_bookmarked);
                                        info
                                    });
                                    if star_button.clicked() {
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::ToggleBookmarkCurrent,
                                        );
                                    }

                                    // Address bar + pre-TextEdit omnibox keyboard handling
                                    let location_id = egui::Id::unique("location_input");
                                    let location_had_focus =
                                        ui.ctx().memory(|memory| memory.has_focus(location_id));

                                    // Dismiss the omnibox dropdown on Escape even if egui's
                                    // begin_pass already surrendered TextEdit focus.
                                    if omnibox.open &&
                                        ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                                    {
                                        omnibox.dismiss();
                                    }

                                    let mut handled_omnibox_submit = false;
                                    if omnibox.open && location_had_focus {
                                        let suggestions = refresh_cached_omnibox_items(
                                            cached_omnibox,
                                            state,
                                            bookmarks_gen,
                                            history_gen,
                                            location,
                                            &current_settings.search_engine,
                                        );
                                        if let Some(action) = omnibox.handle_keyboard(
                                            ui.ctx(),
                                            location_had_focus,
                                            suggestions,
                                        ) {
                                            if matches!(action, OmniboxAction::Select { .. }) {
                                                handled_omnibox_submit = true;
                                            }
                                            pending_panel_actions.push(action.into());
                                        }
                                    }

                                    let location_field = ui.add_sized(
                                        ui.available_size(),
                                        egui::TextEdit::singleline(location)
                                            .id(location_id)
                                            .hint_text("Search or enter address"),
                                    );

                                    if omnibox.open && location_field.has_focus() {
                                        ui.ctx().memory_mut(|memory| {
                                            memory.set_focus_lock_filter(
                                                location_id,
                                                EventFilter {
                                                    horizontal_arrows: true,
                                                    vertical_arrows: true,
                                                    escape: true,
                                                    tab: false,
                                                },
                                            );
                                        });
                                    }

                                    if location_field.changed() {
                                        *location_dirty = true;
                                        omnibox.open();
                                        let _ = refresh_cached_omnibox_items(
                                            cached_omnibox,
                                            state,
                                            bookmarks_gen,
                                            history_gen,
                                            location,
                                            &current_settings.search_engine,
                                        );
                                    }

                                    // Handle address bar focus shortcut (Cmd+L / Alt+D).
                                    let focus_shortcut = ui.input_mut(|i| {
                                        if cfg!(target_os = "macos") {
                                            i.consume_key(Modifiers::COMMAND, Key::L)
                                        } else {
                                            i.consume_key(Modifiers::COMMAND, Key::L) ||
                                                i.consume_key(Modifiers::ALT, Key::D)
                                        }
                                    });
                                    if std::mem::take(location_focus_requested) || focus_shortcut {
                                        // The focus request immediately makes gained_focus return true.
                                        location_field.request_focus();
                                        if let Some(mut edit_state) =
                                            TextEditState::load(ui.ctx(), location_id)
                                        {
                                            let char_count = location.chars().count();
                                            edit_state.cursor.set_char_range(Some(
                                                CCursorRange::two(
                                                    CCursor::new(0),
                                                    CCursor::new(char_count),
                                                ),
                                            ));
                                            edit_state.store(ui.ctx(), location_id);
                                        }
                                        omnibox.open();
                                    }

                                    // Select address bar text when it's focused (click or shortcut).
                                    if location_field.gained_focus() {
                                        if let Some(mut edit_state) =
                                            TextEditState::load(ui.ctx(), location_id)
                                        {
                                            let char_count = location.chars().count();
                                            edit_state.cursor.set_char_range(Some(
                                                CCursorRange::two(
                                                    CCursor::new(0),
                                                    CCursor::new(char_count),
                                                ),
                                            ));
                                            edit_state.store(ui.ctx(), location_id);
                                        }
                                        omnibox.open();
                                    }

                                    // Cmd+Enter opens the resolved omnibox URL in a new tab.
                                    if !handled_omnibox_submit &&
                                        location_field.has_focus() &&
                                        ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter))
                                    {
                                        let target_url = state.resolve_omnibox_url(location);
                                        omnibox.dismiss();
                                        *location_dirty = false;
                                        handled_omnibox_submit = true;
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::OpenUrlInNewTab(target_url),
                                        );
                                    }

                                    // Navigate to address when Enter is pressed in the address bar.
                                    if !handled_omnibox_submit &&
                                        location_field.lost_focus() &&
                                        ui.input(|i| i.key_pressed(Key::Enter))
                                    {
                                        let cmd_down = ui.input(|i| i.modifiers.command);
                                        omnibox.dismiss();
                                        *location_dirty = false;
                                        if cmd_down {
                                            let target_url = state.resolve_omnibox_url(location);
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::OpenUrlInNewTab(target_url),
                                            );
                                        } else {
                                            window.queue_user_interface_command(
                                                UserInterfaceCommand::Go(location.clone()),
                                            );
                                        }
                                    }

                                    if omnibox.open && ui.input(|i| i.key_pressed(Key::Tab)) {
                                        omnibox.dismiss();
                                    }

                                    location_rect = Some(location_field.rect);
                                    location_has_focus = location_field.has_focus();
                                },
                            );
                        },
                    );
                });

                // Collapsible Bookmarks Bar directly under the main toolbar.
                let mut top_chrome_max_y = 0.0_f32;
                if current_settings.show_bookmarks_bar {
                    let items = refresh_cached_bookmarks(cached_bookmarks, state, bookmarks_gen);
                    let bar_output = bookmarks_bar.show(ctx, items);
                    top_chrome_max_y = top_chrome_max_y.max(bar_output.response.rect.max.y);
                    pending_panel_actions
                        .extend(bar_output.actions.into_iter().map(PanelAction::from));
                }

                // A simple Tab header strip
                let tabs_frame = egui::Frame::default()
                    .fill(toolbar_fill)
                    .inner_margin(Margin::symmetric(4, 2));
                let outer = Panel::top("tabs").frame(tabs_frame).show(ctx, |ui| {
                    // Add scroll for overflowing tabs
                    egui::ScrollArea::horizontal()
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                ui.available_size(),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let active_id = window.webview_collection().active_id();
                                    for (id, webview) in window.webviews() {
                                        let favicon = favicon_textures
                                            .get(&id)
                                            .map(|(_, favicon)| favicon)
                                            .copied();
                                        Self::browser_tab(
                                            ui,
                                            window,
                                            &webview,
                                            active_id,
                                            favicon,
                                        );
                                    }

                                    let new_tab_button = ui.add(Gui::toolbar_button("+"));
                                    new_tab_button.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some("New tab".into());
                                        info
                                    });
                                    if new_tab_button.clicked() {
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::NewWebView,
                                        );
                                    }

                                    let new_window_button = ui.add(Gui::toolbar_button("⊞"));
                                    new_window_button.widget_info(|| {
                                        let mut info = WidgetInfo::new(Role::Button);
                                        info.label = Some("New window".into());
                                        info
                                    });
                                    if new_window_button.clicked() {
                                        let url = Url::parse("servo:newtab")
                                            .expect("'servo:newtab' should be valid");
                                        window.queue_user_interface_command(
                                            UserInterfaceCommand::NewWindow {
                                                creation_request:
                                                    TopLevelWebViewCreationRequest::WithUrl(url),
                                                is_private: false,
                                            },
                                        );
                                    }
                                },
                            );
                        })
                });

                *toolbar_height = Length::new(outer.response.rect.max.y.max(top_chrome_max_y));
            } else {
                *toolbar_height = Length::default();
                omnibox.dismiss();
            }

            // Render official Timpim AI right sidebar when open, shrinking the WebView
            // content rect width by `ai_sidebar_width` on the right.
            let webview_rect = if *ai_sidebar_open {
                let active_tab_badge: Option<AiActiveTabBadge> =
                    active_webview_for_chrome.as_ref().map(|webview| {
                        let sanitized = webview.url().as_ref().and_then(sanitize_ai_origin);
                        AiActiveTabBadge {
                            title: webview.page_title().unwrap_or_default(),
                            origin: sanitized.unwrap_or_default(),
                            is_private: is_private || webview.is_private(),
                        }
                    });
                let before_sidebar = ctx.available_rect_before_wrap();
                let mut open_flag = *ai_sidebar_open;
                let ai_actions = ai_panel.show(ctx, &mut open_flag, active_tab_badge.as_ref());
                let after_sidebar = ctx.available_rect_before_wrap();
                pending_panel_actions.extend(ai_actions.into_iter().map(PanelAction::from));
                if open_flag {
                    let width = (before_sidebar.max.x - after_sidebar.max.x).max(0.0);
                    *ai_sidebar_width = Length::new(width);
                    *ai_sidebar_left_x = (width > 0.0).then_some(after_sidebar.max.x);
                    after_sidebar
                } else {
                    *ai_sidebar_open = false;
                    *ai_sidebar_width = Length::default();
                    *ai_sidebar_left_x = None;
                    window.set_ai_sidebar_open(false);
                    window.set_needs_update();
                    ctx.request_repaint();
                    before_sidebar
                }
            } else {
                *ai_sidebar_width = Length::default();
                *ai_sidebar_left_x = None;
                ctx.available_rect_before_wrap()
            };

            // Render Omnibox dropdown floating beneath the location TextEdit.
            if omnibox.open && let Some(anchor_rect) = location_rect {
                let suggestions = refresh_cached_omnibox_items(
                    cached_omnibox,
                    state,
                    bookmarks_gen,
                    history_gen,
                    location,
                    &current_settings.search_engine,
                );
                let actions = omnibox.show(ctx, anchor_rect, location_has_focus, suggestions);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            }

            // Render floating Find-in-Page bar over the top-right corner of the WebView.
            if find_bar.open {
                let (active_match, total_matches) = window.find_match_counts();
                find_bar.set_matches(active_match, total_matches);
                let actions = find_bar.show(ctx, webview_rect);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            }

            // Render open browser chrome windows (about:bookmarks, about:history, about:downloads,
            // about:settings, about:extensions).
            let mut bookmarks_manager_open = state.is_bookmarks_manager_open();
            if bookmarks_manager_open {
                let items = refresh_cached_bookmarks(cached_bookmarks, state, bookmarks_gen);
                let current_page_title = active_webview_for_chrome
                    .as_ref()
                    .and_then(|webview| webview.page_title());
                let current_page = active_url_str
                    .map(|url| (url, current_page_title.as_deref().unwrap_or_default()));
                let actions =
                    bookmarks_manager.show(ctx, &mut bookmarks_manager_open, items, current_page);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            } else if !current_settings.show_bookmarks_bar && !cached_bookmarks.1.is_empty() {
                cached_bookmarks.0 = 0;
                cached_bookmarks.1.clear();
                cached_bookmarks.1.shrink_to_fit();
            }

            let mut history_open = state.is_history_panel_open();
            if history_open {
                if cached_history.0 != history_gen {
                    cached_history.0 = history_gen;
                    cached_history.1 = state
                        .history_recent(500)
                        .into_iter()
                        .map(history_entry_to_item)
                        .collect();
                }
                let actions = history_panel.show(ctx, &mut history_open, &cached_history.1);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            } else if !cached_history.1.is_empty() {
                cached_history.0 = 0;
                cached_history.1.clear();
                cached_history.1.shrink_to_fit();
            }

            let mut downloads_open = window.is_downloads_panel_open();
            if downloads_open {
                let entries: Vec<DownloadEntry> = state
                    .downloads_snapshot(is_private)
                    .into_iter()
                    .map(download_item_to_entry)
                    .collect();
                let actions = downloads_panel.show(ctx, &mut downloads_open, &entries);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            }

            let mut settings_open = state.is_settings_panel_open();
            if settings_open {
                let view_model = build_settings_view_model(state, current_settings);
                let actions = settings_panel.show(ctx, &mut settings_open, &view_model);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            }

            let mut extensions_open = state.is_extensions_panel_open();
            if extensions_open {
                let extensions_gen = state.extensions_generation();
                if cached_extensions.0 != extensions_gen {
                    cached_extensions.0 = extensions_gen;
                    cached_extensions.1 = state.with_extensions(|list| {
                        list.iter().map(installed_extension_ref_to_item).collect()
                    });
                }
                let actions = extensions_panel.show(ctx, &mut extensions_open, &cached_extensions.1);
                pending_panel_actions.extend(actions.into_iter().map(PanelAction::from));
            } else if !cached_extensions.1.is_empty() {
                cached_extensions.0 = 0;
                cached_extensions.1.clear();
                cached_extensions.1.shrink_to_fit();
            }

            drop(current_settings_ref);
            dispatch_panel_actions(
                ctx,
                pending_panel_actions,
                state,
                window,
                location,
                location_dirty,
                find_bar,
                ai_panel,
                ai_sidebar_open,
                ai_sidebar_width,
                ai_sidebar_left_x,
                current_ai_turn_msg_id,
                last_synced_ai_settings,
            );

            let mut dialog_commands = Vec::new();
            headed_window.for_each_active_dialog(window, |dialog| {
                dialog.update(ctx, webview_rect, &mut dialog_commands)
            });
            for command in dialog_commands {
                window.queue_user_interface_command(command);
            }

            // Some other widget may have claimed focus on this tick, so detect if the currently
            // focused egui widget is still a WebView.
            if clear_webview_focus {
                self.webview_widget_focused = false;
            }
            let focused_widget = ctx.memory(|memory| memory.focused());
            if focused_widget.is_some_and(|focused_widget| {
                !window
                    .webview_collection()
                    .values()
                    .any(|webview| egui::Id::unique(webview.id()) == focused_widget)
            }) {
                self.webview_widget_focused = false;
            }

            // Create a WebViewWidget for each webview, not just the active one, so that every
            // webview gets an AccessKit graft node. This prevents any TreeUpdates from inactive
            // webviews from causing a panic in AccessKit.
            let scale_factor =
                Scale::<_, DeviceIndependentPixel, DevicePixel>::new(ctx.pixels_per_point());
            let active_webview = window.active_webview();
            for (_, webview) in window.webviews() {
                let webview_active = active_webview.as_ref() == Some(&webview);
                let webview_contains_focus = webview_active && self.webview_widget_focused;

                // AccessKit will panic if we try to focus a graft node whose grafted tree hasn't
                // been sent yet, so we need to keep track of whether a TreeUpdate containing the
                // grafted tree has been sent before focusing the WebViewWidget if accessibility is
                // active.
                let tree_id_sent = webview
                    .accesskit_tree_id()
                    .is_none_or(|tree_id| self.sent_webview_accesskit_trees.contains(&tree_id));
                let can_take_focus = webview_active && webview.focused() && tree_id_sent;
                let panel = WebViewWidget::new(
                    webview.clone(),
                    scale_factor,
                    webview_rect,
                    webview_contains_focus,
                    can_take_focus,
                );

                // If focus moves into the WebView via keyboard or assistive technology, then we need
                // to update the GUI state to reflect that.
                if ctx.add(panel).gained_focus() {
                    self.webview_widget_focused = true;
                }
            }

            let size = Size2D::new(webview_rect.width(), webview_rect.height()) * scale_factor;
            if let Some(webview) = window.active_webview() &&
                size != webview.size()
            {
                // `rect` is sized to just the WebView viewport, which is required by
                // `OffscreenRenderingContext` See:
                // <https://github.com/servo/servo/issues/38369#issuecomment-3138378527>
                webview.resize(PhysicalSize::new(size.width as u32, size.height as u32))
            }

            if let Some(status_text) = &self.status_text {
                egui::Tooltip::always_open(
                    ctx.clone(),
                    LayerId::new(Order::Tooltip, Id::unique("tooltip")),
                    Id::unique("tooltip layer"),
                    webview_rect.right_bottom(),
                )
                .show(|ui| ui.add(Label::new(status_text.clone()).extend()));
            }

            if let Some(tooltip) = &self.tooltip &&
                tooltip.shown_at.elapsed() >= TOOLTIP_DELAY
            {
                egui::Tooltip::always_open(
                    ctx.clone(),
                    LayerId::new(Order::Tooltip, Id::unique("embedder_tooltip")),
                    Id::unique("embedder tooltip layer"),
                    webview_rect.right_bottom(),
                )
                .at_pointer()
                .show(|ui| ui.add(Label::new(tooltip.text.clone()).extend()));
            }

            window.repaint_webviews();

            if let Some(render_to_parent) = rendering_context.render_to_parent_callback() {
                ctx.layer_painter(LayerId::background()).add(PaintCallback {
                    rect: webview_rect,
                    callback: Arc::new(CallbackFn::new(move |info, painter| {
                        let clip = info.viewport_in_pixels();
                        let rect_in_parent = Rect::new(
                            Point2D::new(clip.left_px, clip.from_bottom_px),
                            Size2D::new(clip.width_px, clip.height_px),
                        );
                        render_to_parent(painter.gl(), rect_in_parent)
                    })),
                });
            }
        });

        // If any egui widget requested a repaint, also request a repaint for our
        // containing window. This allows egui widget to animate on their own.
        if self.context.egui_ctx.has_requested_repaint() {
            window.set_needs_repaint();
        }

        let adapter = self
            .context
            .egui_winit
            .accesskit
            .as_mut()
            .expect("guaranteed by Gui::new()");
        for tree_update in self.pending_accesskit_updates.drain(..) {
            let tree_id = tree_update.tree_id;
            adapter.update_if_active(|| tree_update);
            self.sent_webview_accesskit_trees.insert(tree_id);
        }
        if self.pending_accesskit_updates.capacity() > MAX_PENDING_ACCESSKIT_UPDATES {
            self.pending_accesskit_updates.shrink_to_fit();
        }

        // Prune any AccessKit tree ids which don't correspond to extant WebViews.
        if !self.sent_webview_accesskit_trees.is_empty() {
            let collection = window.webview_collection();
            self.sent_webview_accesskit_trees.retain(|tree_id| {
                collection
                    .values()
                    .any(|webview| webview.accesskit_tree_id() == Some(*tree_id))
            });
            if self.sent_webview_accesskit_trees.is_empty() {
                self.sent_webview_accesskit_trees.shrink_to_fit();
            }
        }
    }

    /// Paint the GUI, as of the last update.
    pub(crate) fn paint(&mut self, window: &Window) {
        self.rendering_context
            .make_current()
            .expect("Could not make RenderingContext current");
        self.rendering_context
            .parent_context()
            .prepare_for_rendering();
        self.context.paint(window);
        self.rendering_context.parent_context().present();
    }

    /// Updates the location field from the given [`RunningAppState`], unless the user has started
    /// editing it without clicking Go, returning true iff it has changed (needing an egui update).
    fn update_location_in_toolbar(&mut self, window: &ServoShellWindow) -> bool {
        // User edited without clicking Go?
        if self.location_dirty {
            return false;
        }

        let Some(current_url) = window.active_webview().and_then(|webview| webview.url()) else {
            return false;
        };
        if current_url.as_str() == self.location {
            return false;
        }
        self.location.clear();
        self.location.push_str(current_url.as_str());
        true
    }

    fn update_load_status(&mut self, window: &ServoShellWindow) -> bool {
        let state_status = window
            .active_webview()
            .map(|webview| webview.load_status())
            .unwrap_or(LoadStatus::Complete);
        let old_status = std::mem::replace(&mut self.load_status, state_status);
        let status_changed = old_status != self.load_status;

        // When the load status changes, we want the new changes to the URL to start
        // being reflected in the location bar.
        if status_changed {
            self.location_dirty = false;
        }

        status_changed
    }

    fn update_status_text(&mut self, window: &ServoShellWindow) -> bool {
        let state_status = window
            .active_webview()
            .and_then(|webview| webview.status_text());
        let old_status = std::mem::replace(&mut self.status_text, state_status);
        old_status != self.status_text
    }

    pub(crate) fn show_tooltip(&mut self, webview_id: WebViewId, control: &TooltipControl) {
        self.tooltip = Some(ActiveTooltip {
            id: control.id,
            webview_id,
            text: control.text.clone(),
            shown_at: Instant::now(),
        });
    }

    /// Clears the tooltip only if it is still the one identified by `id`, so a late hide
    /// for an old tooltip doesn't remove a newer one.
    pub(crate) fn hide_tooltip(&mut self, id: EmbedderControlId) -> bool {
        if self
            .tooltip
            .as_ref()
            .is_some_and(|tooltip| tooltip.id == id)
        {
            self.tooltip = None;
            return true;
        }
        false
    }

    /// restart the delay if a tooltip is waiting to be shown. Return true if this did.
    pub(crate) fn restart_pending_tooltip_delay(&mut self) -> bool {
        match self.tooltip {
            Some(ref mut tooltip) if tooltip.shown_at.elapsed() != Duration::from_millis(0) => {
                tooltip.shown_at = Instant::now();
                true
            },
            _ => false,
        }
    }

    pub(crate) fn dismiss_tooltips_for_webview(&mut self, webview_id: WebViewId) -> bool {
        if self
            .tooltip
            .as_ref()
            .is_some_and(|tooltip| tooltip.webview_id == webview_id)
        {
            self.tooltip = None;
            return true;
        }
        false
    }

    /// Release GPU favicon textures and active tooltips associated with a closed/crashed WebView.
    pub(crate) fn dismiss_for_webview(&mut self, webview_id: WebViewId) -> bool {
        if self.favicon_textures.remove(&webview_id).is_some() && self.favicon_textures.is_empty() {
            self.favicon_textures.shrink_to_fit();
        }
        self.dismiss_tooltips_for_webview(webview_id)
    }

    fn update_can_go_back_and_forward(&mut self, window: &ServoShellWindow) -> bool {
        let (can_go_back, can_go_forward) = window
            .active_webview()
            .map(|webview| (webview.can_go_back(), webview.can_go_forward()))
            .unwrap_or((false, false));
        let old_can_go_back = std::mem::replace(&mut self.can_go_back, can_go_back);
        let old_can_go_forward = std::mem::replace(&mut self.can_go_forward, can_go_forward);
        old_can_go_back != self.can_go_back || old_can_go_forward != self.can_go_forward
    }

    /// Updates all fields taken from the given [`ServoShellWindow`], such as the location field.
    /// Returns true iff the egui needs an update.
    pub(crate) fn update_webview_data(&mut self, window: &ServoShellWindow) -> bool {
        // Note: We must use the "bitwise OR" (|) operator here instead of "logical OR" (||)
        //       because logical OR would short-circuit if any of the functions return true.
        //       We want to ensure that all functions are called. The "bitwise OR" operator
        //       does not short-circuit.
        self.update_load_status(window) |
            self.update_location_in_toolbar(window) |
            self.update_status_text(window) |
            self.update_can_go_back_and_forward(window)
    }

    /// Returns true if a redraw is required after handling the provided event.
    pub(crate) fn handle_accesskit_event(
        &mut self,
        event: &egui_winit::accesskit_winit::WindowEvent,
    ) -> bool {
        match event {
            egui_winit::accesskit_winit::WindowEvent::InitialTreeRequested => {
                self.context.egui_ctx.enable_accesskit();
                true
            },
            egui_winit::accesskit_winit::WindowEvent::ActionRequested(req) => {
                self.context
                    .egui_winit
                    .on_accesskit_action_request(req.clone());
                true
            },
            egui_winit::accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                self.context.egui_ctx.disable_accesskit();
                self.pending_accesskit_updates.clear();
                self.pending_accesskit_updates.shrink_to_fit();
                self.sent_webview_accesskit_trees.clear();
                self.sent_webview_accesskit_trees.shrink_to_fit();
                false
            },
        }
    }

    pub(crate) fn set_zoom_factor(&self, factor: f32) {
        self.context.egui_ctx.set_zoom_factor(factor);
    }

    pub(crate) fn notify_accessibility_tree_update(
        &mut self,
        tree_update: accesskit::TreeUpdate,
        occluded_or_minimized: bool,
    ) {
        let tree_id = tree_update.tree_id;
        // A full tree update (`tree.is_some()`) replaces any earlier queued updates for `tree_id`.
        if tree_update.tree.is_some() {
            self.pending_accesskit_updates
                .retain(|queued| queued.tree_id != tree_id);
        }

        // Once a WebView's graft node has been sent, updates while the window is occluded or
        // minimized (when the OS pauses `RedrawRequested`) can be delivered immediately instead
        // of accumulating unboundedly in RAM.
        if (occluded_or_minimized ||
            self.pending_accesskit_updates.len() >= MAX_PENDING_ACCESSKIT_UPDATES) &&
            self.sent_webview_accesskit_trees.contains(&tree_id) &&
            let Some(adapter) = self.context.egui_winit.accesskit.as_mut()
        {
            let mut idx = 0;
            while idx < self.pending_accesskit_updates.len() {
                if self.pending_accesskit_updates[idx].tree_id == tree_id {
                    let earlier = self.pending_accesskit_updates.remove(idx);
                    adapter.update_if_active(|| earlier);
                } else {
                    idx += 1;
                }
            }
            if self.pending_accesskit_updates.is_empty() &&
                self.pending_accesskit_updates.capacity() > MAX_PENDING_ACCESSKIT_UPDATES
            {
                self.pending_accesskit_updates.shrink_to_fit();
            }
            adapter.update_if_active(|| tree_update);
            return;
        }

        if self.pending_accesskit_updates.len() >= MAX_PENDING_ACCESSKIT_UPDATES {
            self.pending_accesskit_updates.remove(0);
        }
        self.pending_accesskit_updates.push(tree_update);
    }
}

fn embedder_image_to_egui_image(image: &Image) -> egui::ColorImage {
    let width = image.width as usize;
    let height = image.height as usize;
    let pixel_count = width.saturating_mul(height);

    match image.format {
        PixelFormat::K8 => egui::ColorImage::from_gray([width, height], image.data()),
        PixelFormat::KA8 => {
            let mut pixels = Vec::with_capacity(pixel_count);
            for chunk in image.data().chunks_exact(2).take(pixel_count) {
                pixels.push(Color32::from_rgba_unmultiplied(
                    chunk[0], chunk[0], chunk[0], chunk[1],
                ));
            }
            pixels.resize(pixel_count, Color32::TRANSPARENT);
            egui::ColorImage::new([width, height], pixels)
        },
        PixelFormat::RGB8 => egui::ColorImage::from_rgb([width, height], image.data()),
        PixelFormat::RGBA8 => {
            egui::ColorImage::from_rgba_unmultiplied([width, height], image.data())
        },
        PixelFormat::BGRA8 => {
            let mut pixels = Vec::with_capacity(pixel_count);
            for chunk in image.data().chunks_exact(4).take(pixel_count) {
                pixels.push(Color32::from_rgba_unmultiplied(
                    chunk[2], chunk[1], chunk[0], chunk[3],
                ));
            }
            pixels.resize(pixel_count, Color32::TRANSPARENT);
            egui::ColorImage::new([width, height], pixels)
        },
    }
}

/// Uploads all favicons that have not yet been processed to the GPU.
fn load_pending_favicons(
    ctx: &egui::Context,
    window: &ServoShellWindow,
    texture_cache: &mut FxHashMap<WebViewId, (egui::TextureHandle, egui::load::SizedTexture)>,
) {
    for id in window.take_pending_favicon_loads() {
        let Some(webview) = window.webview_by_id(id) else {
            if texture_cache.remove(&id).is_some() && texture_cache.is_empty() {
                texture_cache.shrink_to_fit();
            }
            continue;
        };
        let Some(favicon) = webview.favicon() else {
            if texture_cache.remove(&id).is_some() && texture_cache.is_empty() {
                texture_cache.shrink_to_fit();
            }
            continue;
        };

        let egui_image = embedder_image_to_egui_image(&favicon);
        let handle = ctx.load_texture(format!("favicon-{id:?}"), egui_image, Default::default());
        let texture = egui::load::SizedTexture::new(
            handle.id(),
            egui::vec2(favicon.width as f32, favicon.height as f32),
        );

        // We don't need the handle anymore but we can't drop it either since that would cause
        // the texture to be freed.
        texture_cache.insert(id, (handle, texture));
    }
}

fn handle_egui_chrome_shortcuts(
    ctx: &egui::Context,
    window: &ServoShellWindow,
    find_bar: &mut FindBar,
) {
    let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;

    if find_bar.open &&
        !find_bar.query.is_empty() &&
        ctx.input_mut(|i| i.consume_key(cmd_shift, Key::G))
    {
        window.queue_user_interface_command(UserInterfaceCommand::FindInPage {
            query: find_bar.query.clone(),
            case_sensitive: find_bar.case_sensitive,
            backwards: true,
            reset: false,
        });
    } else if find_bar.open &&
        !find_bar.query.is_empty() &&
        ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::G))
    {
        window.queue_user_interface_command(UserInterfaceCommand::FindInPage {
            query: find_bar.query.clone(),
            case_sensitive: find_bar.case_sensitive,
            backwards: false,
            reset: false,
        });
    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
        find_bar.open();
        window.queue_user_interface_command(UserInterfaceCommand::SetFindBarOpen(true));
    } else if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::B)) {
        window.queue_user_interface_command(UserInterfaceCommand::ToggleBookmarksBar);
    } else if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::J)) {
        window.queue_user_interface_command(UserInterfaceCommand::SetDownloadsPanelOpen(true));
    } else if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::N)) {
        window.queue_user_interface_command(UserInterfaceCommand::NewPrivateWindow);
    } else if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::T)) {
        window.queue_user_interface_command(UserInterfaceCommand::ReopenClosedTab);
    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::D)) {
        window.queue_user_interface_command(UserInterfaceCommand::ToggleBookmarkCurrent);
    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Y)) {
        window.queue_user_interface_command(UserInterfaceCommand::SetHistoryPanelOpen(true));
    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::P)) {
        window.queue_user_interface_command(UserInterfaceCommand::PrintPage);
    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Comma)) {
        window.queue_user_interface_command(UserInterfaceCommand::SetSettingsPanelOpen(true));
    } else if ctx.input_mut(|i| i.consume_key(cmd_shift, Key::I)) {
        window.queue_user_interface_command(UserInterfaceCommand::ToggleAiSidebar);
    }
}

fn render_toolbar_menu(
    ui: &mut egui::Ui,
    window: &ServoShellWindow,
    settings: &BrowserSettings,
    active_zoom: f32,
) {
    ui.set_min_width(248.0);
    let mac = cfg!(target_os = "macos");
    let sc = |mac_str: &'static str, other_str: &'static str| {
        if mac { mac_str } else { other_str }
    };

    if ui
        .add(Button::new("Nova janela privada").shortcut_text(sc("⌘⇧N", "Ctrl+Shift+N")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::NewPrivateWindow);
        ui.close();
    }
    if ui
        .add(Button::new("Reabrir aba fechada").shortcut_text(sc("⌘⇧T", "Ctrl+Shift+T")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::ReopenClosedTab);
        ui.close();
    }

    ui.separator();

    if ui
        .add(Button::new("Favoritos").shortcut_text("about:bookmarks"))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::SetBookmarksManagerOpen(true));
        ui.close();
    }
    let bar_label = if settings.show_bookmarks_bar {
        "✓ Barra de favoritos"
    } else {
        "Barra de favoritos"
    };
    if ui
        .add(Button::new(bar_label).shortcut_text(sc("⌘⇧B", "Ctrl+Shift+B")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::ToggleBookmarksBar);
        ui.close();
    }
    if ui
        .add(Button::new("Histórico").shortcut_text(sc("⌘Y", "Ctrl+Y")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::SetHistoryPanelOpen(true));
        ui.close();
    }
    if ui
        .add(Button::new("Downloads").shortcut_text(sc("⌘⇧J", "Ctrl+Shift+J")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::SetDownloadsPanelOpen(true));
        ui.close();
    }
    if ui
        .add(Button::new("Extensões").shortcut_text("about:extensions"))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::SetExtensionsPanelOpen(true));
        ui.close();
    }
    if ui
        .add(Button::new("Senhas").shortcut_text("about:passwords"))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::Go("about:passwords".into()));
        ui.close();
    }

    ui.separator();

    ui.horizontal(|ui| {
        ui.label("Zoom");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("+")
                .on_hover_text("Aumentar zoom")
                .clicked()
            {
                window.queue_user_interface_command(UserInterfaceCommand::ZoomIn);
            }
            let pct = (active_zoom * 100.0).round() as i32;
            if ui
                .small_button(format!("{pct}%"))
                .on_hover_text("Redefinir zoom para 100%")
                .clicked()
            {
                window.queue_user_interface_command(UserInterfaceCommand::ZoomReset);
            }
            if ui
                .small_button("−")
                .on_hover_text("Diminuir zoom")
                .clicked()
            {
                window.queue_user_interface_command(UserInterfaceCommand::ZoomOut);
            }
        });
    });

    ui.separator();

    if ui
        .add(Button::new("Localizar na página").shortcut_text(sc("⌘F", "Ctrl+F")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::SetFindBarOpen(true));
        ui.close();
    }
    if ui
        .add(Button::new("Imprimir / Salvar PDF").shortcut_text(sc("⌘P", "Ctrl+P")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::PrintPage);
        ui.close();
    }
    if ui.add(Button::new("Ver código-fonte")).clicked() {
        window.queue_user_interface_command(UserInterfaceCommand::ViewPageSource);
        ui.close();
    }

    ui.separator();

    let ai_menu_label = if window.is_ai_sidebar_open() {
        "✓ Timpim AI"
    } else {
        "Timpim AI"
    };
    if ui
        .add(Button::new(ai_menu_label).shortcut_text(sc("⌘⇧I", "Ctrl+Shift+I")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::ToggleAiSidebar);
        ui.close();
    }

    if ui
        .add(Button::new("Configurações").shortcut_text(sc("⌘,", "Ctrl+,")))
        .clicked()
    {
        window.queue_user_interface_command(UserInterfaceCommand::SetSettingsPanelOpen(true));
        ui.close();
    }
}

fn refresh_cached_bookmarks<'a>(
    cache: &'a mut (u64, Vec<BookmarkItem>),
    state: &RunningAppState,
    bookmarks_gen: u64,
) -> &'a [BookmarkItem] {
    if cache.0 != bookmarks_gen {
        cache.0 = bookmarks_gen;
        cache.1 = state
            .bookmarks_snapshot()
            .into_iter()
            .map(bookmark_entry_to_item)
            .collect();
    }
    &cache.1
}

fn refresh_cached_omnibox_items<'a>(
    cache: &'a mut (u64, u64, String, SearchEngine, Vec<OmniboxSuggestionItem>),
    state: &RunningAppState,
    bookmarks_gen: u64,
    history_gen: u64,
    query: &str,
    search_engine: &SearchEngine,
) -> &'a [OmniboxSuggestionItem] {
    if cache.0 != bookmarks_gen ||
        cache.1 != history_gen ||
        cache.2 != query ||
        &cache.3 != search_engine
    {
        cache.0 = bookmarks_gen;
        cache.1 = history_gen;
        cache.2.clear();
        cache.2.push_str(query);
        cache.3 = search_engine.clone();
        cache.4 = build_omnibox_items(state, query, search_engine);
    }
    &cache.4
}

fn build_omnibox_items(
    state: &RunningAppState,
    query: &str,
    search_engine: &SearchEngine,
) -> Vec<OmniboxSuggestionItem> {
    let mut items: Vec<OmniboxSuggestionItem> = state
        .omnibox_suggestions(query, panels::omnibox::MAX_OMNIBOX_SUGGESTIONS)
        .into_iter()
        .map(|suggestion| OmniboxSuggestionItem {
            kind: if suggestion.is_bookmark {
                SuggestionKind::Bookmark
            } else {
                SuggestionKind::History
            },
            title: suggestion.title,
            url: suggestion.url,
            subtitle: None,
        })
        .collect();

    let trimmed = query.trim();
    if !trimmed.is_empty() &&
        !trimmed.contains("://") &&
        !trimmed.starts_with("about:") &&
        !trimmed.starts_with("servo:")
    {
        if items.len() >= panels::omnibox::MAX_OMNIBOX_SUGGESTIONS {
            items.truncate(panels::omnibox::MAX_OMNIBOX_SUGGESTIONS - 1);
        }
        items.push(OmniboxSuggestionItem {
            kind: SuggestionKind::Search,
            title: trimmed.to_owned(),
            url: search_engine.search_url(trimmed),
            subtitle: Some(format!("Pesquisar no {}", search_engine.label())),
        });
    }

    items
}

fn bookmark_entry_to_item(entry: BookmarkEntry) -> BookmarkItem {
    BookmarkItem {
        id: entry.id,
        url: entry.url,
        title: entry.title,
        folder: entry.folder,
    }
}

fn history_entry_to_item(entry: HistoryEntry) -> HistoryItem {
    HistoryItem {
        url: entry.url,
        title: entry.title,
        visit_count: entry.visit_count,
        last_visited_ms: entry.last_visited_ms,
    }
}

fn download_item_to_entry(item: DownloadItem) -> DownloadEntry {
    let status = match item.state {
        DownloadState::InProgress => DownloadStatus::InProgress,
        DownloadState::Completed => DownloadStatus::Completed,
        DownloadState::Failed(reason) => DownloadStatus::Failed(reason),
        DownloadState::Cancelled => DownloadStatus::Cancelled,
    };
    DownloadEntry {
        id: item.id.0,
        filename: item.filename,
        url: item.url,
        save_path: item.save_path,
        received_bytes: item.received_bytes,
        total_bytes: item.total_bytes,
        status,
        started_at_ms: item.started_at_ms,
    }
}

fn installed_extension_ref_to_item(ext: &InstalledExtension) -> ExtensionItem {
    let kind = match ext.kind {
        ExtensionKind::WebExtensionMv3 => ExtensionKindView::WebExtensionMv3,
        ExtensionKind::UserScript => ExtensionKindView::UserScript,
    };
    let script_count = ext
        .content_scripts
        .iter()
        .map(|rule| rule.js.len() + rule.css.len())
        .sum::<usize>()
        .max(ext.content_scripts.len());
    ExtensionItem {
        id: ext.id.clone(),
        name: ext.name.clone(),
        version: ext.version.clone(),
        description: ext.description.clone(),
        kind,
        enabled: ext.enabled,
        script_count,
        permissions: ext.permissions.clone(),
    }
}

fn build_settings_view_model(
    state: &RunningAppState,
    settings: &BrowserSettings,
) -> SettingsViewModel {
    let search_engine = match &settings.search_engine {
        SearchEngine::Google => SearchEngineChoice::Google,
        SearchEngine::DuckDuckGo => SearchEngineChoice::DuckDuckGo,
        SearchEngine::Kagi => SearchEngineChoice::Kagi,
        SearchEngine::Brave => SearchEngineChoice::Brave,
        SearchEngine::Perplexity => SearchEngineChoice::Perplexity,
        SearchEngine::Custom(template) => SearchEngineChoice::Custom(template.clone()),
    };
    let startup_behavior = match settings.startup_behavior {
        StartupBehavior::RestoreSession => StartupBehaviorChoice::RestoreSession,
        StartupBehavior::HomePage => StartupBehaviorChoice::HomePage,
        StartupBehavior::BlankPage => StartupBehaviorChoice::NewTab,
    };
    let update_status = match state.update_status() {
        UpdateStatus::Idle => UpdateStateView::Idle,
        UpdateStatus::Checking => UpdateStateView::Checking,
        UpdateStatus::UpToDate { current } => UpdateStateView::UpToDate { current },
        UpdateStatus::Available {
            version,
            download_url,
            release_notes,
            sha256: _,
        } => UpdateStateView::Available {
            version,
            download_url,
            release_notes,
        },
        UpdateStatus::Error(message) => UpdateStateView::Error(message),
    };

    SettingsViewModel {
        is_default_browser: state.is_default_browser_cached(),
        search_engine,
        startup_behavior,
        home_page: settings.home_page.clone(),
        show_bookmarks_bar: settings.show_bookmarks_bar,
        default_zoom_percent: settings.default_zoom_percent,
        adblock_enabled: settings.adblock_enabled,
        adblock_blocked_session: state.adblock_total_blocked(),
        hardware_video_decode: settings.hardware_video_decode,
        rust_media_player: settings.rust_media_player,
        accessibility_enabled: settings.accessibility_enabled,
        auto_check_updates: settings.auto_check_updates,
        current_version: crate::VERSION.to_owned(),
        update_status,
        mcp_server_enabled: settings.mcp_server_enabled,
        mcp_server_running: state.is_mcp_server_running(),
        mcp_socket_path: state.mcp_socket_display_path(),
        password_import_status: state.password_import_status(),
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_panel_actions(
    ctx: &egui::Context,
    actions: Vec<PanelAction>,
    state: &RunningAppState,
    window: &ServoShellWindow,
    location: &mut String,
    location_dirty: &mut bool,
    find_bar: &FindBar,
    ai_panel: &mut AiSidebarPanel,
    ai_sidebar_open: &mut bool,
    ai_sidebar_width: &mut Length<f32, DeviceIndependentPixel>,
    ai_sidebar_left_x: &mut Option<f32>,
    current_ai_turn_msg_id: &mut Option<String>,
    last_synced_ai_settings: &mut Option<(String, String, bool)>,
) {
    if actions.is_empty() {
        return;
    }

    let has_reconnect_action = actions
        .iter()
        .any(|action| matches!(action, PanelAction::Ai(AiPanelAction::ReconnectNow)));
    let mut updated_settings: Option<BrowserSettings> = None;

    for action in actions {
        match action {
            PanelAction::Ai(ai_action) => match ai_action {
                AiPanelAction::SendMessage {
                    question,
                    include_active_tab,
                    enable_web_search,
                } => {
                    let last_messages = build_recent_chat_history(ai_panel);
                    *current_ai_turn_msg_id = state.send_timpim_ai_chat(
                        question,
                        include_active_tab,
                        enable_web_search,
                        last_messages,
                    );
                },
                AiPanelAction::StopGeneration => {
                    *current_ai_turn_msg_id = None;
                    state.stop_timpim_ai_generation();
                },
                AiPanelAction::ClearChat => {
                    *current_ai_turn_msg_id = None;
                    state.clear_timpim_ai_chat();
                },
                AiPanelAction::ConnectWithToken {
                    token,
                    env,
                    custom_url,
                } => {
                    let env_key = choice_to_settings_env(env);
                    if state.connect_timpim_ai_with_token(token, env_key, custom_url.clone()) {
                        ai_panel.state.show_connection_settings = false;
                        *last_synced_ai_settings = Some((
                            env_key.to_owned(),
                            custom_url,
                            ai_panel.state.allow_remote_tools,
                        ));
                    }
                },
                AiPanelAction::ReconnectNow => {
                    state.reconnect_timpim_ai();
                },
                AiPanelAction::Disconnect => {
                    *current_ai_turn_msg_id = None;
                    state.disconnect_timpim_ai();
                },
                AiPanelAction::ClearSavedToken => {
                    *current_ai_turn_msg_id = None;
                    state.clear_timpim_ai_token();
                    ai_panel.state.has_saved_token = false;
                    ai_panel.state.has_session_token = false;
                },
                AiPanelAction::SetEnvironment { env, custom_url } => {
                    let env_key = choice_to_settings_env(env);
                    if has_reconnect_action {
                        state.update_timpim_ai_environment_settings(env_key, custom_url.clone());
                    } else {
                        state.set_timpim_ai_environment(env_key, custom_url.clone());
                    }
                    *last_synced_ai_settings = Some((
                        env_key.to_owned(),
                        custom_url,
                        ai_panel.state.allow_remote_tools,
                    ));
                },
                AiPanelAction::SetAllowRemoteTools(allow) => {
                    state.set_timpim_ai_allow_remote_tools(allow);
                    let env_key = choice_to_settings_env(ai_panel.state.environment).to_owned();
                    *last_synced_ai_settings =
                        Some((env_key, ai_panel.state.custom_ws_url.clone(), allow));
                },
                AiPanelAction::ApproveRemoteTool(call_id) => {
                    window.queue_user_interface_command(UserInterfaceCommand::AiApproveRemoteTool(
                        call_id,
                    ));
                },
                AiPanelAction::DenyRemoteTool(call_id) => {
                    window.queue_user_interface_command(UserInterfaceCommand::AiDenyRemoteTool(
                        call_id,
                    ));
                },
                AiPanelAction::Close => {
                    *ai_sidebar_open = false;
                    *ai_sidebar_width = Length::default();
                    *ai_sidebar_left_x = None;
                    window.set_ai_sidebar_open(false);
                    window.set_needs_update();
                },
            },
            PanelAction::Bookmark(bookmark_action) => match bookmark_action {
                BookmarkAction::Open { url, in_new_tab } => {
                    if in_new_tab {
                        let parsed =
                            Url::parse(&url).unwrap_or_else(|_| state.resolve_omnibox_url(&url));
                        window.queue_user_interface_command(UserInterfaceCommand::OpenUrlInNewTab(
                            parsed,
                        ));
                    } else {
                        *location = url.clone();
                        *location_dirty = false;
                        window.queue_user_interface_command(UserInterfaceCommand::Go(url));
                    }
                },
                BookmarkAction::AddCurrentPage { folder } => {
                    if let Some(webview) = window.active_webview() &&
                        let Some(url) = webview.url()
                    {
                        let url_str = url.to_string();
                        let title = webview
                            .page_title()
                            .filter(|title| !title.trim().is_empty())
                            .unwrap_or_else(|| url_str.clone());
                        window.queue_user_interface_command(UserInterfaceCommand::BookmarkAdd {
                            url: url_str.clone(),
                            title,
                        });
                        if let Some(folder) = folder &&
                            !folder.trim().is_empty()
                        {
                            window.queue_user_interface_command(
                                UserInterfaceCommand::BookmarkMoveToFolder {
                                    url: url_str,
                                    folder,
                                },
                            );
                        }
                    }
                },
                BookmarkAction::Rename { url, new_title } => {
                    window.queue_user_interface_command(UserInterfaceCommand::BookmarkRename {
                        url,
                        new_title,
                    });
                },
                BookmarkAction::Remove { url } => {
                    window.queue_user_interface_command(UserInterfaceCommand::BookmarkRemove(url));
                },
                BookmarkAction::MoveToFolder { url, folder } => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::BookmarkMoveToFolder { url, folder },
                    );
                },
                BookmarkAction::ExportHtml => {
                    window.queue_user_interface_command(UserInterfaceCommand::BookmarkExportHtml);
                },
                BookmarkAction::CloseManager => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::SetBookmarksManagerOpen(false),
                    );
                },
            },
            PanelAction::History(history_action) => match history_action {
                HistoryAction::Open { url, in_new_tab } => {
                    if in_new_tab {
                        let parsed =
                            Url::parse(&url).unwrap_or_else(|_| state.resolve_omnibox_url(&url));
                        window.queue_user_interface_command(UserInterfaceCommand::OpenUrlInNewTab(
                            parsed,
                        ));
                    } else {
                        *location = url.clone();
                        *location_dirty = false;
                        window.queue_user_interface_command(UserInterfaceCommand::Go(url));
                    }
                },
                HistoryAction::DeleteUrl { url } => {
                    window
                        .queue_user_interface_command(UserInterfaceCommand::HistoryDeleteUrl(url));
                },
                HistoryAction::ClearData { range } => {
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as u64)
                        .unwrap_or(0);
                    match range.cutoff_ms(now_ms) {
                        Some(cutoff_ms) => {
                            window.queue_user_interface_command(
                                UserInterfaceCommand::HistoryClearSince(cutoff_ms),
                            );
                        },
                        None => {
                            window.queue_user_interface_command(
                                UserInterfaceCommand::HistoryClearAll,
                            );
                        },
                    }
                },
                HistoryAction::Close => {
                    window.queue_user_interface_command(UserInterfaceCommand::SetHistoryPanelOpen(
                        false,
                    ));
                },
            },
            PanelAction::Download(download_action) => match download_action {
                DownloadAction::Cancel { id } => {
                    window.queue_user_interface_command(UserInterfaceCommand::DownloadCancel(id));
                },
                DownloadAction::OpenFile { id, .. } => {
                    window.queue_user_interface_command(UserInterfaceCommand::DownloadOpen(id));
                },
                DownloadAction::RevealInFinder { id, .. } => {
                    window.queue_user_interface_command(UserInterfaceCommand::DownloadReveal(id));
                },
                DownloadAction::Retry { id, .. } => {
                    window.queue_user_interface_command(UserInterfaceCommand::DownloadRetry(id));
                },
                DownloadAction::Remove { id } => {
                    window.queue_user_interface_command(UserInterfaceCommand::DownloadRemove(id));
                },
                DownloadAction::ClearFinished => {
                    window
                        .queue_user_interface_command(UserInterfaceCommand::DownloadClearFinished);
                },
                DownloadAction::Close => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::SetDownloadsPanelOpen(false),
                    );
                },
            },
            PanelAction::Find(find_action) => match find_action {
                FindAction::QueryChanged {
                    query,
                    case_sensitive,
                } => {
                    if query.is_empty() {
                        window.queue_user_interface_command(UserInterfaceCommand::ClearFindInPage);
                    } else {
                        window.queue_user_interface_command(UserInterfaceCommand::FindInPage {
                            query,
                            case_sensitive,
                            backwards: false,
                            reset: true,
                        });
                    }
                },
                FindAction::FindNext => {
                    if !find_bar.query.is_empty() {
                        window.queue_user_interface_command(UserInterfaceCommand::FindInPage {
                            query: find_bar.query.clone(),
                            case_sensitive: find_bar.case_sensitive,
                            backwards: false,
                            reset: false,
                        });
                    }
                },
                FindAction::FindPrevious => {
                    if !find_bar.query.is_empty() {
                        window.queue_user_interface_command(UserInterfaceCommand::FindInPage {
                            query: find_bar.query.clone(),
                            case_sensitive: find_bar.case_sensitive,
                            backwards: true,
                            reset: false,
                        });
                    }
                },
                FindAction::Close => {
                    window.queue_user_interface_command(UserInterfaceCommand::ClearFindInPage);
                    window
                        .queue_user_interface_command(UserInterfaceCommand::SetFindBarOpen(false));
                },
            },
            PanelAction::Settings(settings_action) => match settings_action {
                SettingsAction::SetAsDefaultBrowser => {
                    window.queue_user_interface_command(UserInterfaceCommand::SetAsDefaultBrowser);
                },
                SettingsAction::SetSearchEngine(choice) => {
                    let settings = updated_settings.get_or_insert_with(|| state.browser_settings());
                    settings.search_engine = match choice {
                        SearchEngineChoice::Google => SearchEngine::Google,
                        SearchEngineChoice::DuckDuckGo => SearchEngine::DuckDuckGo,
                        SearchEngineChoice::Kagi => SearchEngine::Kagi,
                        SearchEngineChoice::Brave => SearchEngine::Brave,
                        SearchEngineChoice::Perplexity => SearchEngine::Perplexity,
                        SearchEngineChoice::Custom(template) => SearchEngine::Custom(template),
                    };
                },
                SettingsAction::SetStartupBehavior(choice) => {
                    let settings = updated_settings.get_or_insert_with(|| state.browser_settings());
                    settings.startup_behavior = match choice {
                        StartupBehaviorChoice::RestoreSession => StartupBehavior::RestoreSession,
                        StartupBehaviorChoice::HomePage => StartupBehavior::HomePage,
                        StartupBehaviorChoice::NewTab => StartupBehavior::BlankPage,
                    };
                },
                SettingsAction::SetHomePage(home_page) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .home_page = home_page;
                },
                SettingsAction::SetShowBookmarksBar(show) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .show_bookmarks_bar = show;
                },
                SettingsAction::SetDefaultZoomPercent(percent) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .default_zoom_percent = percent;
                },
                SettingsAction::SetAdblockEnabled(enabled) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .adblock_enabled = enabled;
                },
                SettingsAction::OpenPrivateWindow => {
                    window.queue_user_interface_command(UserInterfaceCommand::NewPrivateWindow);
                },
                SettingsAction::OpenClearHistory => {
                    window.queue_user_interface_command(UserInterfaceCommand::SetHistoryPanelOpen(
                        true,
                    ));
                },
                SettingsAction::OpenPasswords => {
                    window.queue_user_interface_command(UserInterfaceCommand::Go(
                        "about:passwords".into(),
                    ));
                },
                SettingsAction::ImportPasswordsCsv => {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title("Importar senhas (CSV)")
                        .add_filter("CSV", &["csv"])
                        .pick_file()
                    {
                        state.import_passwords_csv_file(&path);
                    }
                },
                SettingsAction::SetMcpServerEnabled(enabled) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .mcp_server_enabled = enabled;
                },
                SettingsAction::CopyMcpConfig => {
                    let binary_path = std::env::current_exe()
                        .ok()
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "timpim".to_owned());
                    let snippet = crate::browser::mcp_server::mcp_config_snippet(&binary_path);
                    ctx.copy_text(snippet);
                },
                SettingsAction::SetHardwareVideoDecode(enabled) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .hardware_video_decode = enabled;
                },
                SettingsAction::SetRustMediaPlayer(enabled) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .rust_media_player = enabled;
                },
                SettingsAction::SetAccessibilityEnabled(enabled) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .accessibility_enabled = enabled;
                },
                SettingsAction::SetAutoCheckUpdates(enabled) => {
                    updated_settings
                        .get_or_insert_with(|| state.browser_settings())
                        .auto_check_updates = enabled;
                },
                SettingsAction::CheckForUpdates => {
                    window.queue_user_interface_command(UserInterfaceCommand::CheckForUpdates);
                },
                SettingsAction::OpenUpdateUrl(url) => {
                    if let Ok(parsed) = Url::parse(&url) {
                        window.queue_user_interface_command(UserInterfaceCommand::OpenUrlInNewTab(
                            parsed,
                        ));
                    } else {
                        window.queue_user_interface_command(UserInterfaceCommand::Go(url));
                    }
                },
                SettingsAction::Close => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::SetSettingsPanelOpen(false),
                    );
                },
            },
            PanelAction::Extension(extension_action) => match extension_action {
                ExtensionAction::SetEnabled { id, enabled } => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::ExtensionSetEnabled { id, enabled },
                    );
                },
                ExtensionAction::Uninstall { id } => {
                    window
                        .queue_user_interface_command(UserInterfaceCommand::ExtensionUninstall(id));
                },
                ExtensionAction::InstallFromPicker => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::ExtensionInstallFromPicker,
                    );
                },
                ExtensionAction::ReloadAll => {
                    window.queue_user_interface_command(UserInterfaceCommand::ExtensionReloadAll);
                },
                ExtensionAction::Close => {
                    window.queue_user_interface_command(
                        UserInterfaceCommand::SetExtensionsPanelOpen(false),
                    );
                },
            },
            PanelAction::Omnibox(omnibox_action) => match omnibox_action {
                OmniboxAction::Select {
                    url, in_new_tab, ..
                } => {
                    if in_new_tab {
                        let parsed =
                            Url::parse(&url).unwrap_or_else(|_| state.resolve_omnibox_url(&url));
                        window.queue_user_interface_command(UserInterfaceCommand::OpenUrlInNewTab(
                            parsed,
                        ));
                    } else {
                        *location = url.clone();
                        *location_dirty = false;
                        window.queue_user_interface_command(UserInterfaceCommand::Go(url));
                    }
                },
                OmniboxAction::Dismiss => {},
            },
        }
    }

    if let Some(updated_settings) = updated_settings {
        window.queue_user_interface_command(UserInterfaceCommand::ApplySettings(updated_settings));
    }
}

fn settings_env_to_choice(raw: &str) -> AiEnvironmentChoice {
    match raw.trim().to_ascii_lowercase().as_str() {
        "prod" => AiEnvironmentChoice::Production,
        "local" => AiEnvironmentChoice::LocalDev,
        "custom" => AiEnvironmentChoice::Custom,
        _ => AiEnvironmentChoice::Homologacao,
    }
}

fn choice_to_settings_env(choice: AiEnvironmentChoice) -> &'static str {
    match choice {
        AiEnvironmentChoice::Homologacao => "hlg",
        AiEnvironmentChoice::Production => "prod",
        AiEnvironmentChoice::LocalDev => "local",
        AiEnvironmentChoice::Custom => "custom",
    }
}

fn map_ws_connection_status(
    state: &ConnectionState,
    remote_browsers_count: usize,
) -> AiConnectionStatus {
    match state {
        ConnectionState::Disconnected | ConnectionState::Stopped => {
            AiConnectionStatus::Disconnected
        },
        ConnectionState::Connecting => AiConnectionStatus::Connecting,
        ConnectionState::Connected {
            device_id,
            registered_tools,
            ..
        } => AiConnectionStatus::Connected {
            device_id: device_id.clone(),
            registered_tools: *registered_tools,
            remote_browsers_count,
        },
        ConnectionState::Reconnecting {
            attempt,
            backoff_ms,
        } => AiConnectionStatus::Reconnecting {
            attempt: *attempt,
            next_retry_secs: backoff_ms.div_ceil(1000).max(1),
        },
        ConnectionState::AuthRequired { reason } => {
            AiConnectionStatus::AuthRequired(reason.clone())
        },
    }
}

fn ai_status_dot_color(visuals: &egui::Visuals, status: &AiConnectionStatus) -> Color32 {
    match status {
        AiConnectionStatus::Connected { .. } => {
            if visuals.dark_mode {
                Color32::from_rgb(74, 222, 128)
            } else {
                Color32::from_rgb(21, 128, 61)
            }
        },
        AiConnectionStatus::Connecting | AiConnectionStatus::Reconnecting { .. } => {
            if visuals.dark_mode {
                Color32::from_rgb(251, 191, 36)
            } else {
                Color32::from_rgb(180, 83, 9)
            }
        },
        AiConnectionStatus::AuthRequired(_) | AiConnectionStatus::Error(_) => {
            if visuals.dark_mode {
                Color32::from_rgb(248, 113, 113)
            } else {
                Color32::from_rgb(185, 28, 28)
            }
        },
        AiConnectionStatus::Disconnected => {
            if visuals.dark_mode {
                Color32::from_gray(148)
            } else {
                Color32::from_gray(110)
            }
        },
    }
}

fn build_recent_chat_history(ai_panel: &AiSidebarPanel) -> Vec<ChatHistoryMessage> {
    const MAX_HISTORY_MESSAGES: usize = 20;
    let eligible: Vec<ChatHistoryMessage> = ai_panel
        .state
        .messages
        .iter()
        .filter_map(|msg| {
            let role = match msg.role {
                AiChatRole::User => "user",
                AiChatRole::Assistant if msg.status_line.as_deref() != Some("Erro") => "assistant",
                AiChatRole::Assistant | AiChatRole::Tool => return None,
            };
            if msg.content.trim().is_empty() {
                return None;
            }
            Some(ChatHistoryMessage {
                role: role.to_owned(),
                content: msg.content.clone(),
                message_id: Some(msg.id.clone()),
                tool_call_id: None,
            })
        })
        .collect();
    if eligible.len() > MAX_HISTORY_MESSAGES {
        eligible[eligible.len() - MAX_HISTORY_MESSAGES..].to_vec()
    } else {
        eligible
    }
}
