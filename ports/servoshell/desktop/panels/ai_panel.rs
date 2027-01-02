/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Timpim AI sidebar panel (`timpim-browser-ws/v1`).
//!
//! Decoupled from networking and Servo engine types: emits typed [`AiPanelAction`]s and exposes
//! O(N) streaming helpers so `timpim_ws` and `gui.rs` can drive live updates cleanly.

use std::collections::VecDeque;
use std::fmt;

use egui::{
    Align, Button, Color32, ComboBox, CornerRadius, Event, Frame, Id, Key, KeyboardShortcut, Label,
    Layout, Margin, Modifiers, Panel, Popup, RichText, Role, ScrollArea, Sides, Spinner, Stroke,
    TextEdit, Ui, Vec2, WidgetInfo,
};

use super::{
    BadgeTone, accent_color, danger_color, extract_domain, section_frame, status_badge,
    success_color, toggle_switch, truncate_with_ellipsis, warning_color,
};

const SIDEBAR_DEFAULT_WIDTH: f32 = 380.0;
const SIDEBAR_MIN_WIDTH: f32 = 320.0;
const SIDEBAR_MAX_WIDTH: f32 = 540.0;

const QUICK_PROMPTS: [&str; 3] = [
    "Resumir esta página",
    "Explicar pontos principais",
    "Listar links importantes",
];

/// Live connection state between Timpim Browser and `timpim-api` (`/ws/chat`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AiConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected {
        device_id: String,
        registered_tools: usize,
        remote_browsers_count: usize,
    },
    Reconnecting {
        attempt: u32,
        next_retry_secs: u64,
    },
    AuthRequired(String),
    Error(String),
}

impl AiConnectionStatus {
    /// Short status pill label for the sidebar header.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disconnected => "Offline",
            Self::Connecting => "Conectando...",
            Self::Connected { .. } => "Conectado",
            Self::Reconnecting { .. } => "Reconectando...",
            Self::AuthRequired(_) => "Entrar",
            Self::Error(_) => "Erro",
        }
    }

    #[inline]
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    #[inline]
    pub fn needs_auth(&self) -> bool {
        matches!(self, Self::AuthRequired(_))
    }

    fn dot_color(&self, visuals: &egui::Visuals) -> Color32 {
        match self {
            Self::Connected { .. } => success_color(visuals),
            Self::Connecting | Self::Reconnecting { .. } => warning_color(visuals),
            Self::AuthRequired(_) => accent_color(visuals),
            Self::Error(_) => danger_color(visuals),
            Self::Disconnected => {
                if visuals.dark_mode {
                    Color32::from_gray(148)
                } else {
                    Color32::from_gray(110)
                }
            },
        }
    }

    fn pill_bg(&self, visuals: &egui::Visuals) -> Color32 {
        match self {
            Self::Connected { .. } => {
                if visuals.dark_mode {
                    Color32::from_rgba_unmultiplied(34, 197, 94, 42)
                } else {
                    Color32::from_rgba_unmultiplied(22, 163, 74, 24)
                }
            },
            Self::Connecting | Self::Reconnecting { .. } => {
                if visuals.dark_mode {
                    Color32::from_rgba_unmultiplied(245, 158, 11, 44)
                } else {
                    Color32::from_rgba_unmultiplied(217, 119, 6, 26)
                }
            },
            Self::AuthRequired(_) => {
                if visuals.dark_mode {
                    Color32::from_rgba_unmultiplied(59, 130, 246, 46)
                } else {
                    Color32::from_rgba_unmultiplied(37, 99, 235, 26)
                }
            },
            Self::Error(_) => {
                if visuals.dark_mode {
                    Color32::from_rgba_unmultiplied(239, 68, 68, 46)
                } else {
                    Color32::from_rgba_unmultiplied(220, 38, 38, 26)
                }
            },
            Self::Disconnected => visuals.widgets.inactive.weak_bg_fill,
        }
    }

    fn pill_fg(&self, visuals: &egui::Visuals) -> Color32 {
        match self {
            Self::Connected { .. } => success_color(visuals),
            Self::Connecting | Self::Reconnecting { .. } => warning_color(visuals),
            Self::AuthRequired(_) => accent_color(visuals),
            Self::Error(_) => danger_color(visuals),
            Self::Disconnected => visuals.text_color(),
        }
    }

    fn tooltip(&self) -> Option<String> {
        match self {
            Self::Connected {
                device_id,
                registered_tools,
                remote_browsers_count,
            } => Some(format!(
                "Dispositivo: {device_id}\nFerramentas registradas: {registered_tools}\nNavegadores conectados: {remote_browsers_count}"
            )),
            Self::Reconnecting {
                attempt,
                next_retry_secs,
            } => Some(format!(
                "Tentativa {attempt} — próxima tentativa em {next_retry_secs} s"
            )),
            Self::AuthRequired(reason) | Self::Error(reason) if !reason.trim().is_empty() => {
                Some(reason.trim().to_owned())
            },
            _ => None,
        }
    }
}

/// Target `timpim-api` WebSocket environment matching `TIMPIM_BROWSER_WS_PROTOCOL.md` §1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiEnvironmentChoice {
    #[default]
    Homologacao,
    Production,
    LocalDev,
    Custom,
}

impl AiEnvironmentChoice {
    pub const ALL: [Self; 4] = [
        Self::Homologacao,
        Self::Production,
        Self::LocalDev,
        Self::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Homologacao => "Homologação (HLG)",
            Self::Production => "Produção",
            Self::LocalDev => "Local Dev",
            Self::Custom => "Personalizado",
        }
    }

    /// Canonical WebSocket endpoint URL for built-in environments, or `""` for [`Self::Custom`].
    pub fn default_ws_url(self) -> &'static str {
        match self {
            Self::Homologacao => "wss://aizzy-api.enriquesouza.workers.dev/ws/chat",
            Self::Production => "wss://api.aizzy.ai/ws/chat",
            Self::LocalDev => "ws://127.0.0.1:8080/ws/chat",
            Self::Custom => "",
        }
    }

    /// Canonical HTTP presence endpoint URL for built-in environments, or `""` for [`Self::Custom`].
    pub fn presence_http_url(self) -> &'static str {
        match self {
            Self::Homologacao => "https://aizzy-api.enriquesouza.workers.dev/ws/browser/status",
            Self::Production => "https://api.aizzy.ai/ws/browser/status",
            Self::LocalDev => "http://127.0.0.1:8080/ws/browser/status",
            Self::Custom => "",
        }
    }

    /// Zero-allocation effective WebSocket URL for the active selection.
    #[inline]
    pub fn effective_ws_url(self, custom_url: &str) -> &str {
        match self {
            Self::Custom => custom_url.trim(),
            preset => preset.default_ws_url(),
        }
    }
}

/// Author role for a message rendered in the AI sidebar transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiChatRole {
    User,
    Assistant,
    Tool,
}

/// Single message bubble or tool-activity entry in the AI sidebar transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiChatMessage {
    pub id: String,
    pub role: AiChatRole,
    pub content: String,
    pub status_line: Option<String>,
    pub model: Option<String>,
    pub streaming: bool,
}

/// Pending confirmation request for a remote mutating `browser__*` tool call (§6.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiPendingRemoteApproval {
    pub call_id: String,
    pub tool_name: String,
    pub summary: String,
    pub origin: Option<String>,
}

/// Safe metadata badge for the currently active browser tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiActiveTabBadge {
    pub title: String,
    pub origin: String,
    pub is_private: bool,
}

impl AiActiveTabBadge {
    /// Returns `true` only when sharing context is permitted by protocol §6.2:
    /// non-private tabs on `http://` or `https://` origins without userinfo.
    pub fn can_share_context(&self) -> bool {
        !self.is_private && is_shareable_http_origin(&self.origin)
    }

    /// Zero-allocation domain label extracted from `origin`.
    #[inline]
    pub fn display_origin(&self) -> &str {
        extract_domain(&self.origin)
    }
}

/// View state backing [`AiSidebarPanel`].
///
/// Implements a custom [`fmt::Debug`] that redacts `token_input` so credentials never leak to logs.
#[derive(Clone, PartialEq, Eq)]
pub struct AiSidebarState {
    pub connection_status: AiConnectionStatus,
    pub environment: AiEnvironmentChoice,
    pub custom_ws_url: String,
    pub token_input: String,
    pub has_saved_token: bool,
    pub has_session_token: bool,
    pub include_active_tab: bool,
    pub allow_remote_tools: bool,
    pub enable_web_search: bool,
    pub messages: Vec<AiChatMessage>,
    pub draft_input: String,
    pub pending_approval: Option<AiPendingRemoteApproval>,
    pub show_connection_settings: bool,
}

impl Default for AiSidebarState {
    fn default() -> Self {
        Self {
            connection_status: AiConnectionStatus::Disconnected,
            environment: AiEnvironmentChoice::Homologacao,
            custom_ws_url: String::new(),
            token_input: String::new(),
            has_saved_token: false,
            has_session_token: false,
            include_active_tab: true,
            allow_remote_tools: false,
            enable_web_search: false,
            messages: Vec::new(),
            draft_input: String::new(),
            pending_approval: None,
            show_connection_settings: false,
        }
    }
}

impl fmt::Debug for AiSidebarState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiSidebarState")
            .field("connection_status", &self.connection_status)
            .field("environment", &self.environment)
            .field("custom_ws_url", &self.custom_ws_url)
            .field(
                "token_input",
                &if self.token_input.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("has_saved_token", &self.has_saved_token)
            .field("has_session_token", &self.has_session_token)
            .field("include_active_tab", &self.include_active_tab)
            .field("allow_remote_tools", &self.allow_remote_tools)
            .field("enable_web_search", &self.enable_web_search)
            .field("messages", &self.messages)
            .field("draft_input", &self.draft_input)
            .field("pending_approval", &self.pending_approval)
            .field("show_connection_settings", &self.show_connection_settings)
            .finish()
    }
}

/// Typed actions emitted by [`AiSidebarPanel`].
///
/// Implements a custom [`fmt::Debug`] that redacts `ConnectWithToken::token`.
#[derive(Clone, PartialEq, Eq)]
pub enum AiPanelAction {
    SendMessage {
        question: String,
        include_active_tab: bool,
        enable_web_search: bool,
    },
    StopGeneration,
    ClearChat,
    ConnectWithToken {
        token: String,
        env: AiEnvironmentChoice,
        custom_url: String,
    },
    ReconnectNow,
    Disconnect,
    ClearSavedToken,
    SetEnvironment {
        env: AiEnvironmentChoice,
        custom_url: String,
    },
    SetAllowRemoteTools(bool),
    ApproveRemoteTool(String),
    DenyRemoteTool(String),
    Close,
}

impl fmt::Debug for AiPanelAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SendMessage {
                question,
                include_active_tab,
                enable_web_search,
            } => f
                .debug_struct("SendMessage")
                .field("question", question)
                .field("include_active_tab", include_active_tab)
                .field("enable_web_search", enable_web_search)
                .finish(),
            Self::StopGeneration => f.write_str("StopGeneration"),
            Self::ClearChat => f.write_str("ClearChat"),
            Self::ConnectWithToken {
                token,
                env,
                custom_url,
            } => f
                .debug_struct("ConnectWithToken")
                .field("token", &if token.is_empty() { "" } else { "[REDACTED]" })
                .field("env", env)
                .field("custom_url", custom_url)
                .finish(),
            Self::ReconnectNow => f.write_str("ReconnectNow"),
            Self::Disconnect => f.write_str("Disconnect"),
            Self::ClearSavedToken => f.write_str("ClearSavedToken"),
            Self::SetEnvironment { env, custom_url } => f
                .debug_struct("SetEnvironment")
                .field("env", env)
                .field("custom_url", custom_url)
                .finish(),
            Self::SetAllowRemoteTools(enabled) => {
                f.debug_tuple("SetAllowRemoteTools").field(enabled).finish()
            },
            Self::ApproveRemoteTool(call_id) => {
                f.debug_tuple("ApproveRemoteTool").field(call_id).finish()
            },
            Self::DenyRemoteTool(call_id) => {
                f.debug_tuple("DenyRemoteTool").field(call_id).finish()
            },
            Self::Close => f.write_str("Close"),
        }
    }
}

/// Stateful pure-Rust `egui` right sidebar hosting Timpim AI chat, connection settings,
/// active-tab context controls, and §6.4 remote-tool approval banners.
#[derive(Clone, Debug, Default)]
pub struct AiSidebarPanel {
    pub state: AiSidebarState,
    pending_approvals: VecDeque<AiPendingRemoteApproval>,
    next_local_msg_seq: u64,
    focus_composer_requested: bool,
}

impl AiSidebarPanel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Focus the chat composer on the next rendered frame.
    pub fn request_composer_focus(&mut self) {
        self.focus_composer_requested = true;
    }

    /// Append a user message to the transcript.
    pub fn push_user_message(&mut self, id: impl Into<String>, content: impl Into<String>) {
        self.state.messages.push(AiChatMessage {
            id: id.into(),
            role: AiChatRole::User,
            content: content.into(),
            status_line: None,
            model: None,
            streaming: false,
        });
    }

    /// Append a compact tool-activity entry to the transcript.
    pub fn push_tool_activity(
        &mut self,
        id: impl Into<String>,
        tool_name: impl Into<String>,
        summary: impl Into<String>,
    ) {
        self.state.messages.push(AiChatMessage {
            id: id.into(),
            role: AiChatRole::Tool,
            content: summary.into(),
            status_line: Some(tool_name.into()),
            model: None,
            streaming: false,
        });
    }

    /// Append a streaming delta chunk in O(len(delta)) amortized time (zero full-message copy).
    pub fn append_delta(&mut self, message_id: &str, delta: &str, model: Option<&str>) {
        if let Some(msg) = self
            .state
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.id == message_id)
        {
            msg.content.push_str(delta);
            msg.streaming = true;
            if let Some(model_name) = model.filter(|m| !m.is_empty()) {
                if msg.model.as_deref() != Some(model_name) {
                    msg.model = Some(model_name.to_owned());
                }
            }
            return;
        }

        self.state.messages.push(AiChatMessage {
            id: message_id.to_owned(),
            role: AiChatRole::Assistant,
            content: delta.to_owned(),
            status_line: None,
            model: model.filter(|m| !m.is_empty()).map(str::to_owned),
            streaming: true,
        });
    }

    /// Update the live status line (e.g. `"Pensando..."`) for an in-flight assistant message.
    pub fn set_status(&mut self, message_id: &str, status: Option<impl Into<String>>) {
        let status_owned = status.map(Into::into);
        if let Some(msg) = self
            .state
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.id == message_id)
        {
            msg.status_line = status_owned;
            return;
        }

        if let Some(text) = status_owned {
            self.state.messages.push(AiChatMessage {
                id: message_id.to_owned(),
                role: AiChatRole::Assistant,
                content: String::new(),
                status_line: Some(text),
                model: None,
                streaming: true,
            });
        }
    }

    /// Mark an in-flight message as completed and clear its transient status line.
    pub fn finish_message(&mut self, message_id: &str) {
        if let Some(msg) = self
            .state
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.id == message_id)
        {
            msg.streaming = false;
            msg.status_line = None;
        }
    }

    /// Stop all active streaming indicators immediately (used on `StopGeneration`).
    pub fn stop_streaming(&mut self) {
        for msg in &mut self.state.messages {
            if msg.streaming {
                msg.streaming = false;
                msg.status_line = None;
            }
        }
    }

    /// End any active streams and append an error entry to the transcript.
    pub fn push_error(&mut self, text: impl Into<String>) {
        self.stop_streaming();
        self.next_local_msg_seq = self.next_local_msg_seq.wrapping_add(1);
        self.state.messages.push(AiChatMessage {
            id: format!("err-{}", self.next_local_msg_seq),
            role: AiChatRole::Assistant,
            content: text.into(),
            status_line: Some("Erro".to_owned()),
            model: None,
            streaming: false,
        });
    }

    /// Returns `true` when any assistant message is still streaming deltas.
    #[inline]
    pub fn is_streaming(&self) -> bool {
        self.state.messages.iter().any(|m| m.streaming)
    }

    /// Enqueue a remote mutating tool approval request (§6.4), preserving FIFO order.
    pub fn enqueue_remote_approval(&mut self, approval: AiPendingRemoteApproval) {
        let already_active = self
            .state
            .pending_approval
            .as_ref()
            .is_some_and(|active| active.call_id == approval.call_id);
        let already_queued = self
            .pending_approvals
            .iter()
            .any(|item| item.call_id == approval.call_id);
        if already_active || already_queued {
            return;
        }

        if self.state.pending_approval.is_none() {
            self.state.pending_approval = Some(approval);
        } else {
            self.pending_approvals.push_back(approval);
        }
    }

    /// Dismiss a remote approval by `call_id`, promoting the next queued request if any.
    pub fn resolve_remote_approval(&mut self, call_id: &str) -> bool {
        if self
            .state
            .pending_approval
            .as_ref()
            .is_some_and(|active| active.call_id == call_id)
        {
            self.state.pending_approval = self.pending_approvals.pop_front();
            return true;
        }

        if let Some(pos) = self
            .pending_approvals
            .iter()
            .position(|item| item.call_id == call_id)
        {
            self.pending_approvals.remove(pos);
            return true;
        }

        false
    }

    /// Effective `include_active_tab` flag sent with chat turns, enforcing §6.2 isolation.
    #[inline]
    pub fn effective_include_active_tab(&self, active_tab: Option<&AiActiveTabBadge>) -> bool {
        self.state.include_active_tab && active_tab.is_some_and(AiActiveTabBadge::can_share_context)
    }

    /// Whether the connection & authentication drawer should be expanded right now.
    #[inline]
    pub fn should_show_connection_drawer(&self) -> bool {
        self.state.show_connection_settings
            || !(self.state.has_saved_token || self.state.has_session_token)
            || self.state.connection_status.needs_auth()
    }

    /// Render the Timpim AI right sidebar inside `ui` (`egui 0.38` unified [`Panel::right`]).
    pub fn show(
        &mut self,
        ui: &mut Ui,
        open: &mut bool,
        active_tab: Option<&AiActiveTabBadge>,
    ) -> Vec<AiPanelAction> {
        let mut actions = Vec::new();
        if !*open {
            return actions;
        }

        let panel_frame = Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(10, 8));
        let mut close_requested = false;

        Panel::right("timpim_ai_sidebar")
            .resizable(true)
            .default_size(SIDEBAR_DEFAULT_WIDTH)
            .size_range(SIDEBAR_MIN_WIDTH..=SIDEBAR_MAX_WIDTH)
            .frame(panel_frame)
            .show(ui, |ui| {
                if self.render_header(ui, &mut actions) {
                    close_requested = true;
                    return;
                }

                ui.add_space(6.0);
                ui.separator();

                if self.should_show_connection_drawer() {
                    ui.add_space(6.0);
                    self.render_connection_drawer(ui, &mut actions);
                }

                if self.state.pending_approval.is_some() {
                    ui.add_space(6.0);
                    self.render_remote_approval_banner(ui, &mut actions);
                }

                ui.add_space(6.0);
                self.render_active_tab_bar(ui, active_tab);
                ui.add_space(6.0);
                ui.separator();

                // Bottom composer pinned inside the side panel before the chat scroll area takes
                // the remaining vertical space.
                let composer_frame =
                    Frame::new()
                        .fill(ui.visuals().panel_fill)
                        .inner_margin(Margin {
                            left: 0,
                            right: 0,
                            top: 8,
                            bottom: 2,
                        });
                Panel::bottom("timpim_ai_composer")
                    .resizable(false)
                    .show_separator_line(true)
                    .frame(composer_frame)
                    .show(ui, |ui| {
                        self.render_composer(ui, active_tab, &mut actions);
                    });

                ui.add_space(4.0);
                self.render_chat_area(ui, active_tab, &mut actions);
            });

        if close_requested {
            *open = false;
            actions.push(AiPanelAction::Close);
        }

        actions
    }

    fn render_header(&mut self, ui: &mut Ui, actions: &mut Vec<AiPanelAction>) -> bool {
        let mut close_clicked = false;
        let connection_status = self.state.connection_status.clone();
        Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("timpim AI").strong());
                    render_connection_pill(ui, &connection_status);
                });
            },
            |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;

                    let settings_active = self.should_show_connection_drawer();
                    let gear_btn = ui
                        .add(
                            Button::selectable(settings_active, "⚙")
                                .min_size(Vec2::new(24.0, 22.0)),
                        )
                        .on_hover_text("Conexão e autenticação");
                    gear_btn.widget_info(|| {
                        let mut info = WidgetInfo::new(Role::Button);
                        info.label = Some("Conexão e autenticação".to_owned());
                        info.selected = Some(settings_active);
                        info
                    });
                    if gear_btn.clicked() {
                        self.state.show_connection_settings = !self.state.show_connection_settings;
                    }

                    let can_clear = !self.state.messages.is_empty();
                    let clear_btn = ui
                        .add_enabled(
                            can_clear,
                            Button::new("Limpar")
                                .frame(false)
                                .min_size(Vec2::new(24.0, 22.0)),
                        )
                        .on_hover_text("Limpar conversa");
                    clear_btn.widget_info(|| {
                        let mut info = WidgetInfo::new(Role::Button);
                        info.label = Some("Limpar conversa".to_owned());
                        info
                    });
                    if clear_btn.clicked() {
                        self.state.messages.clear();
                        actions.push(AiPanelAction::ClearChat);
                    }

                    let close_btn = ui
                        .add(
                            Button::new("×")
                                .frame(false)
                                .min_size(Vec2::new(24.0, 22.0)),
                        )
                        .on_hover_text("Fechar painel timpim AI");
                    close_btn.widget_info(|| {
                        let mut info = WidgetInfo::new(Role::Button);
                        info.label = Some("Fechar painel timpim AI".to_owned());
                        info
                    });
                    if close_btn.clicked() {
                        close_clicked = true;
                    }
                });
            },
        );
        close_clicked
    }

    fn render_connection_drawer(&mut self, ui: &mut Ui, actions: &mut Vec<AiPanelAction>) {
        section_frame(ui).show(ui, |ui| {
            if let AiConnectionStatus::AuthRequired(reason) = &self.state.connection_status {
                if !reason.trim().is_empty() {
                    ui.label(
                        RichText::new(truncate_with_ellipsis(reason.trim(), 120))
                            .small()
                            .color(accent_color(ui.visuals())),
                    );
                    ui.add_space(4.0);
                }
            } else if let AiConnectionStatus::Error(reason) = &self.state.connection_status {
                if !reason.trim().is_empty() {
                    ui.label(
                        RichText::new(truncate_with_ellipsis(reason.trim(), 120))
                            .small()
                            .color(danger_color(ui.visuals())),
                    );
                    ui.add_space(4.0);
                }
            }

            // Environment selector
            ui.horizontal(|ui| {
                ui.label(RichText::new("Ambiente:").small().strong());
                let prev_env = self.state.environment;
                ComboBox::from_id_salt("timpim_ai_env_selector")
                    .selected_text(self.state.environment.label())
                    .width(175.0)
                    .show_ui(ui, |ui| {
                        for env in AiEnvironmentChoice::ALL {
                            ui.selectable_value(&mut self.state.environment, env, env.label());
                        }
                    });
                if self.state.environment != prev_env {
                    actions.push(AiPanelAction::SetEnvironment {
                        env: self.state.environment,
                        custom_url: self.state.custom_ws_url.trim().to_owned(),
                    });
                }
            });

            if self.state.environment == AiEnvironmentChoice::Custom {
                ui.add_space(4.0);
                let resp = ui.add(
                    TextEdit::singleline(&mut self.state.custom_ws_url)
                        .desired_width(ui.available_width())
                        .hint_text("wss://exemplo.com/ws/chat"),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    actions.push(AiPanelAction::SetEnvironment {
                        env: self.state.environment,
                        custom_url: self.state.custom_ws_url.trim().to_owned(),
                    });
                }
            } else {
                let url = self
                    .state
                    .environment
                    .effective_ws_url(&self.state.custom_ws_url);
                ui.add(
                    Label::new(RichText::new(url).small().weak())
                        .truncate()
                        .selectable(false),
                );
            }

            ui.add_space(6.0);

            // Password-masked token/API-key field (never logs or renders saved secret)
            ui.horizontal(|ui| {
                ui.label(RichText::new("Token JWT ou chave az_…:").small().strong());
                if self.state.has_saved_token {
                    status_badge(ui, "Salvo", BadgeTone::Success);
                }
            });
            ui.add_space(2.0);
            ui.add(
                TextEdit::singleline(&mut self.state.token_input)
                    .id_salt("timpim_ai_token_input")
                    .password(true)
                    .desired_width(ui.available_width())
                    .hint_text(if self.state.has_saved_token {
                        "Substituir token salvo (opcional)"
                    } else if self.state.has_session_token {
                        "Substituir token da sessão (opcional)"
                    } else {
                        "Cole seu JWT ou chave az_..."
                    }),
            );

            ui.add_space(6.0);

            ui.horizontal_wrapped(|ui| {
                let token_ready = !self.state.token_input.trim().is_empty();
                let custom_ok = self.state.environment != AiEnvironmentChoice::Custom
                    || !self.state.custom_ws_url.trim().is_empty();

                if ui
                    .add_enabled(token_ready && custom_ok, Button::new("Conectar"))
                    .clicked()
                {
                    let token = self.state.token_input.trim().to_owned();
                    // Drop plaintext input immediately once handed off for keychain/WS storage.
                    self.state.token_input.clear();
                    actions.push(AiPanelAction::ConnectWithToken {
                        token,
                        env: self.state.environment,
                        custom_url: self.state.custom_ws_url.trim().to_owned(),
                    });
                }

                if (self.state.has_saved_token || self.state.has_session_token)
                    && !self.state.connection_status.is_connected()
                    && ui
                        .add_enabled(custom_ok, Button::new("Reconectar"))
                        .clicked()
                {
                    if self.state.environment == AiEnvironmentChoice::Custom {
                        actions.push(AiPanelAction::SetEnvironment {
                            env: self.state.environment,
                            custom_url: self.state.custom_ws_url.trim().to_owned(),
                        });
                    }
                    actions.push(AiPanelAction::ReconnectNow);
                }

                if matches!(
                    self.state.connection_status,
                    AiConnectionStatus::Connected { .. }
                        | AiConnectionStatus::Connecting
                        | AiConnectionStatus::Reconnecting { .. }
                ) && ui.button("Desconectar").clicked()
                {
                    actions.push(AiPanelAction::Disconnect);
                }

                if self.state.has_saved_token && ui.button("Remover chave").clicked() {
                    self.state.token_input.clear();
                    actions.push(AiPanelAction::ClearSavedToken);
                }
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            let mut allow_remote = self.state.allow_remote_tools;
            let toggle_resp = Sides::new().shrink_left().wrap().show(
                ui,
                |ui| {
                    ui.label(
                        RichText::new("Permitir controle remoto (site/celular)")
                            .small()
                            .strong(),
                    );
                },
                |ui| {
                    toggle_switch(
                        ui,
                        &mut allow_remote,
                        "Permitir controle remoto (site/celular)",
                    )
                    .changed()
                },
            );
            if toggle_resp.1 {
                self.state.allow_remote_tools = allow_remote;
                actions.push(AiPanelAction::SetAllowRemoteTools(allow_remote));
            }
        });
    }

    fn render_remote_approval_banner(&mut self, ui: &mut Ui, actions: &mut Vec<AiPanelAction>) {
        let Some(approval) = self.state.pending_approval.clone() else {
            return;
        };

        let visuals = ui.visuals();
        let warn_fg = warning_color(visuals);
        let warn_bg = if visuals.dark_mode {
            Color32::from_rgba_unmultiplied(245, 158, 11, 38)
        } else {
            Color32::from_rgba_unmultiplied(217, 119, 6, 26)
        };

        let banner_frame = Frame::new()
            .fill(warn_bg)
            .stroke(Stroke::new(1.0, warn_fg))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(10, 8));

        let mut decision: Option<bool> = None;
        banner_frame.show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Ação remota solicitada")
                        .small()
                        .strong()
                        .color(warn_fg),
                );
                if !self.pending_approvals.is_empty() {
                    ui.label(
                        RichText::new(format!("(+{} na fila)", self.pending_approvals.len()))
                            .small()
                            .weak(),
                    );
                }
            });
            ui.add_space(3.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(&approval.tool_name)
                        .small()
                        .monospace()
                        .strong(),
                );
                if let Some(origin) = approval.origin.as_deref().filter(|o| !o.trim().is_empty()) {
                    ui.label(
                        RichText::new(format!("em {}", extract_domain(origin)))
                            .small()
                            .weak(),
                    );
                }
            });

            if !approval.summary.trim().is_empty() {
                ui.add_space(2.0);
                ui.add(Label::new(RichText::new(approval.summary.trim()).small()).wrap());
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let allow_bg = accent_color(ui.visuals());
                let allow_fg = primary_button_fg(ui.visuals());
                let allow_btn = ui.add(
                    Button::new(RichText::new("Permitir").small().strong().color(allow_fg))
                        .fill(allow_bg)
                        .corner_radius(CornerRadius::same(5)),
                );
                if allow_btn.clicked() {
                    decision = Some(true);
                }

                let deny_fg = danger_color(ui.visuals());
                let deny_btn = ui.add(
                    Button::new(RichText::new("Recusar").small().strong().color(deny_fg))
                        .stroke(Stroke::new(1.0, deny_fg))
                        .corner_radius(CornerRadius::same(5)),
                );
                if deny_btn.clicked() {
                    decision = Some(false);
                }
            });
        });

        if let Some(approved) = decision {
            let call_id = approval.call_id;
            self.resolve_remote_approval(&call_id);
            actions.push(if approved {
                AiPanelAction::ApproveRemoteTool(call_id)
            } else {
                AiPanelAction::DenyRemoteTool(call_id)
            });
        }
    }

    fn render_active_tab_bar(&mut self, ui: &mut Ui, active_tab: Option<&AiActiveTabBadge>) {
        match active_tab {
            Some(tab) if tab.is_private => {
                ui.horizontal_wrapped(|ui| {
                    status_badge(ui, "Modo privado — leitura bloqueada", BadgeTone::Danger);
                });
            },
            Some(tab) if tab.can_share_context() => {
                let chip_label = if tab.title.trim().is_empty() {
                    truncate_with_ellipsis(tab.display_origin(), 32)
                } else {
                    truncate_with_ellipsis(tab.title.trim(), 32)
                };
                ui.horizontal(|ui| {
                    ui.add(
                        Label::new(
                            RichText::new(format!("{} · {}", tab.display_origin(), chip_label))
                                .small()
                                .weak(),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(&tab.origin);
                });
            },
            Some(_) => {
                ui.label(
                    RichText::new("Página interna — contexto não enviado")
                        .small()
                        .weak(),
                );
            },
            None => {
                ui.label(RichText::new("Nenhuma aba selecionada").small().weak());
            },
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let can_use_tab = active_tab.is_some_and(AiActiveTabBadge::can_share_context);
            ui.add_enabled_ui(can_use_tab, |ui| {
                ui.checkbox(&mut self.state.include_active_tab, "Usar página atual");
            });
            ui.checkbox(&mut self.state.enable_web_search, "Busca Web");
        });
    }

    fn render_chat_area(
        &mut self,
        ui: &mut Ui,
        active_tab: Option<&AiActiveTabBadge>,
        actions: &mut Vec<AiPanelAction>,
    ) {
        ScrollArea::vertical()
            .id_salt("timpim_ai_chat_scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if self.state.messages.is_empty() {
                    self.render_empty_state(ui, active_tab, actions);
                    return;
                }

                for msg in &self.state.messages {
                    ui.push_id(&msg.id, |ui| {
                        render_chat_message(ui, msg);
                    });
                    ui.add_space(6.0);
                }
            });
    }

    fn render_empty_state(
        &mut self,
        ui: &mut Ui,
        active_tab: Option<&AiActiveTabBadge>,
        actions: &mut Vec<AiPanelAction>,
    ) {
        ui.add_space(18.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("Pergunte ao timpim AI").strong());
            ui.add_space(2.0);
            ui.label(
                RichText::new("Resuma a aba atual, tire dúvidas ou pesquise na web.")
                    .small()
                    .weak(),
            );
        });
        ui.add_space(12.0);

        let include_active_tab = self.effective_include_active_tab(active_tab);
        let enable_web_search = self.state.enable_web_search;
        let streaming = self.is_streaming();

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for prompt in QUICK_PROMPTS {
                let btn = ui.add_enabled(
                    !streaming,
                    Button::new(RichText::new(prompt).small())
                        .corner_radius(CornerRadius::same(12))
                        .min_size(Vec2::new(ui.available_width(), 28.0)),
                );
                if btn.clicked() {
                    actions.push(AiPanelAction::SendMessage {
                        question: prompt.to_owned(),
                        include_active_tab,
                        enable_web_search,
                    });
                }
            }
        });
    }

    fn render_composer(
        &mut self,
        ui: &mut Ui,
        active_tab: Option<&AiActiveTabBadge>,
        actions: &mut Vec<AiPanelAction>,
    ) {
        let composer_id = Id::unique("timpim_ai_composer_input");
        let ctx = ui.ctx().clone();
        let had_focus = ctx.memory(|m| m.has_focus(composer_id));
        let no_modal_or_popup =
            ctx.memory(|m| m.top_modal_layer().is_none()) && !Popup::is_any_open(&ctx);

        let streaming = self.is_streaming();
        let mut send_now = false;
        let mut blur_now = false;

        if had_focus && no_modal_or_popup {
            if consume_exact_key(&ctx, Modifiers::NONE, Key::Escape) {
                blur_now = true;
            } else if consume_exact_key(&ctx, Modifiers::NONE, Key::Enter) {
                if !streaming {
                    send_now = true;
                }
                self.focus_composer_requested = true;
            }
        }

        let edit_resp = ui.add(
            TextEdit::multiline(&mut self.state.draft_input)
                .id(composer_id)
                .desired_rows(3)
                .desired_width(ui.available_width())
                .return_key(Some(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter)))
                .hint_text("Digite sua mensagem... (Enter envia, Shift+Enter quebra linha)"),
        );

        if blur_now {
            ctx.memory_mut(|m| m.surrender_focus(composer_id));
        } else if self.focus_composer_requested {
            edit_resp.request_focus();
            self.focus_composer_requested = false;
        }

        ui.add_space(6.0);

        Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.label(
                    RichText::new("Enter envia · Shift+Enter nova linha")
                        .small()
                        .weak(),
                );
            },
            |ui| {
                if streaming {
                    let stop_bg = danger_color(ui.visuals());
                    let stop_fg = primary_button_fg(ui.visuals());
                    let stop_btn = ui.add(
                        Button::new(RichText::new("Parar").small().strong().color(stop_fg))
                            .fill(stop_bg)
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(68.0, 26.0)),
                    );
                    stop_btn.widget_info(|| {
                        let mut info = WidgetInfo::new(Role::Button);
                        info.label = Some("Parar geração".to_owned());
                        info
                    });
                    if stop_btn.clicked() {
                        self.stop_streaming();
                        actions.push(AiPanelAction::StopGeneration);
                    }
                } else {
                    let can_send = !self.state.draft_input.trim().is_empty();
                    let send_bg = if can_send {
                        accent_color(ui.visuals())
                    } else {
                        ui.visuals().widgets.inactive.weak_bg_fill
                    };
                    let send_fg = if can_send {
                        primary_button_fg(ui.visuals())
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    let send_btn = ui.add_enabled(
                        can_send,
                        Button::new(RichText::new("Enviar").small().strong().color(send_fg))
                            .fill(send_bg)
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(68.0, 26.0)),
                    );
                    if send_btn.clicked() {
                        send_now = true;
                    }
                }
            },
        );

        if send_now && !streaming {
            let trimmed = self.state.draft_input.trim();
            if !trimmed.is_empty() {
                let question = trimmed.to_owned();
                self.state.draft_input.clear();
                actions.push(AiPanelAction::SendMessage {
                    question,
                    include_active_tab: self.effective_include_active_tab(active_tab),
                    enable_web_search: self.state.enable_web_search,
                });
            }
        }
    }
}

fn render_connection_pill(ui: &mut Ui, status: &AiConnectionStatus) {
    let visuals = ui.visuals();
    let dot_color = status.dot_color(visuals);
    let fg = status.pill_fg(visuals);
    let bg = status.pill_bg(visuals);
    let label = status.label();

    let resp = Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), 3.2, dot_color);
                ui.add(
                    Label::new(RichText::new(label).small().strong().color(fg))
                        .selectable(false)
                        .extend(),
                );
            });
        })
        .response;

    if let Some(tooltip) = status.tooltip() {
        resp.on_hover_text(tooltip);
    }
}

fn render_chat_message(ui: &mut Ui, msg: &AiChatMessage) {
    match msg.role {
        AiChatRole::User => {
            let visuals = ui.visuals();
            let bg = if visuals.dark_mode {
                Color32::from_rgba_unmultiplied(59, 130, 246, 52)
            } else {
                Color32::from_rgba_unmultiplied(37, 99, 235, 24)
            };
            let stroke = Stroke::new(
                1.0,
                if visuals.dark_mode {
                    Color32::from_rgba_unmultiplied(96, 165, 250, 90)
                } else {
                    Color32::from_rgba_unmultiplied(29, 78, 216, 65)
                },
            );

            ui.with_layout(Layout::top_down(Align::Max), |ui| {
                let max_w = (ui.available_width() * 0.88).max(180.0);
                ui.set_max_width(max_w);
                Frame::new()
                    .fill(bg)
                    .stroke(stroke)
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.add(Label::new(msg.content.as_str()).wrap().selectable(true));
                    });
            });
        },
        AiChatRole::Tool => {
            let tool_name = msg
                .status_line
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("browser");
            ui.horizontal_wrapped(|ui| {
                status_badge(ui, tool_name, BadgeTone::Accent);
                if !msg.content.trim().is_empty() {
                    ui.add(
                        Label::new(RichText::new(msg.content.trim()).small().weak())
                            .wrap()
                            .selectable(false),
                    );
                }
            });
        },
        AiChatRole::Assistant => {
            let is_error = msg.status_line.as_deref() == Some("Erro");
            let mut frame = section_frame(ui);
            if is_error {
                frame = frame.stroke(Stroke::new(1.0, danger_color(ui.visuals())));
            }
            frame.show(ui, |ui| {
                if msg.streaming || msg.status_line.is_some() || msg.model.is_some() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if msg.streaming {
                            ui.add(Spinner::new().size(12.0));
                        }
                        if let Some(status) = msg.status_line.as_deref().filter(|s| !s.is_empty()) {
                            let tone = if is_error {
                                BadgeTone::Danger
                            } else {
                                BadgeTone::Neutral
                            };
                            status_badge(ui, status, tone);
                        }
                        if let Some(model) = msg.model.as_deref().filter(|m| !m.is_empty()) {
                            ui.label(RichText::new(model).small().weak());
                        }
                    });
                    if !msg.content.is_empty() {
                        ui.add_space(4.0);
                    }
                }

                if !msg.content.is_empty() {
                    let text = if is_error {
                        RichText::new(msg.content.as_str()).color(danger_color(ui.visuals()))
                    } else {
                        RichText::new(msg.content.as_str())
                    };
                    ui.add(Label::new(text).wrap().selectable(true));
                }
            });
        },
    }
}

fn primary_button_fg(visuals: &egui::Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(15, 23, 42)
    } else {
        Color32::WHITE
    }
}

/// Consume a key press matching `modifiers` exactly so `Shift+Enter` stays available for newlines.
fn consume_exact_key(ctx: &egui::Context, modifiers: Modifiers, target_key: Key) -> bool {
    let mut matched = false;
    ctx.input_mut(|input| {
        input.events.retain(|event| {
            let is_match = matches!(
                event,
                Event::Key {
                    key,
                    modifiers: ev_mods,
                    pressed: true,
                    ..
                } if *key == target_key && ev_mods.matches_exact(modifiers)
            );
            if is_match {
                matched = true;
            }
            !is_match
        });
    });
    matched
}

/// Strict §4.1 / §6.2 origin check: `http://` or `https://`, non-empty host, no userinfo.
fn is_shareable_http_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    let rest = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        &trimmed[8..]
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

#[cfg(test)]
mod tests {
    use super::super::PanelAction;
    use super::*;

    #[test]
    fn streaming_deltas_accumulate_and_finish_cleanly() {
        let mut panel = AiSidebarPanel::new();
        panel.push_user_message("u-1", "Resume essa página");
        assert!(!panel.is_streaming());

        panel.set_status("a-1", Some("Pensando..."));
        assert!(panel.is_streaming());
        assert_eq!(panel.state.messages.len(), 2);
        assert_eq!(
            panel.state.messages[1].status_line.as_deref(),
            Some("Pensando...")
        );

        panel.append_delta("a-1", "Aqui ", Some("auto:best"));
        panel.append_delta("a-1", "está o ", Some("auto:best"));
        panel.append_delta("a-1", "resumo.", None);
        assert!(panel.is_streaming());
        assert_eq!(panel.state.messages.len(), 2);
        assert_eq!(panel.state.messages[1].content, "Aqui está o resumo.");
        assert_eq!(panel.state.messages[1].model.as_deref(), Some("auto:best"));

        panel.finish_message("a-1");
        assert!(!panel.is_streaming());
        assert_eq!(panel.state.messages[1].status_line, None);

        // Delta arriving without prior set_status creates an assistant message directly.
        panel.append_delta("a-2", "Olá!", Some("timpim-fast"));
        assert!(panel.is_streaming());
        assert_eq!(panel.state.messages.len(), 3);
        assert_eq!(panel.state.messages[2].role, AiChatRole::Assistant);
        assert_eq!(panel.state.messages[2].content, "Olá!");
    }

    #[test]
    fn stop_generation_and_push_error_clear_streaming_state() {
        let mut panel = AiSidebarPanel::new();
        panel.set_status("a-1", Some("Gerando..."));
        panel.append_delta("a-1", "Parcial", None);
        assert!(panel.is_streaming());

        panel.stop_streaming();
        assert!(!panel.is_streaming());
        assert_eq!(panel.state.messages[0].status_line, None);
        assert_eq!(panel.state.messages[0].content, "Parcial");

        panel.append_delta("a-2", "Em curso", None);
        assert!(panel.is_streaming());
        panel.push_error("Conexão perdida");
        assert!(!panel.is_streaming());
        assert_eq!(panel.state.messages.len(), 3);
        assert_eq!(panel.state.messages[2].status_line.as_deref(), Some("Erro"));
        assert_eq!(panel.state.messages[2].content, "Conexão perdida");
    }

    #[test]
    fn private_and_internal_tabs_suppress_context() {
        let mut panel = AiSidebarPanel::new();
        panel.state.include_active_tab = true;

        let public_tab = AiActiveTabBadge {
            title: "Rust Docs".to_owned(),
            origin: "https://doc.rust-lang.org".to_owned(),
            is_private: false,
        };
        let private_tab = AiActiveTabBadge {
            title: "Secret".to_owned(),
            origin: "https://example.com".to_owned(),
            is_private: true,
        };
        let about_tab = AiActiveTabBadge {
            title: "Settings".to_owned(),
            origin: "about:settings".to_owned(),
            is_private: false,
        };
        let userinfo_tab = AiActiveTabBadge {
            title: "Cred".to_owned(),
            origin: "https://user:pass@example.com".to_owned(),
            is_private: false,
        };

        assert!(panel.effective_include_active_tab(Some(&public_tab)));
        assert!(!panel.effective_include_active_tab(Some(&private_tab)));
        assert!(!panel.effective_include_active_tab(Some(&about_tab)));
        assert!(!panel.effective_include_active_tab(Some(&userinfo_tab)));
        assert!(!panel.effective_include_active_tab(None));

        panel.state.include_active_tab = false;
        assert!(!panel.effective_include_active_tab(Some(&public_tab)));
    }

    #[test]
    fn remote_approval_queue_preserves_fifo_and_deduplicates() {
        let mut panel = AiSidebarPanel::new();
        let req1 = AiPendingRemoteApproval {
            call_id: "c-1".to_owned(),
            tool_name: "browser__click".to_owned(),
            summary: "Clicar em Enviar".to_owned(),
            origin: Some("https://example.com".to_owned()),
        };
        let req2 = AiPendingRemoteApproval {
            call_id: "c-2".to_owned(),
            tool_name: "browser__close_tab".to_owned(),
            summary: "Fechar aba 2".to_owned(),
            origin: None,
        };

        panel.enqueue_remote_approval(req1.clone());
        panel.enqueue_remote_approval(req1); // duplicate ignored
        panel.enqueue_remote_approval(req2);

        assert_eq!(
            panel
                .state
                .pending_approval
                .as_ref()
                .map(|r| r.call_id.as_str()),
            Some("c-1")
        );
        assert_eq!(panel.pending_approvals.len(), 1);

        assert!(panel.resolve_remote_approval("c-1"));
        assert_eq!(
            panel
                .state
                .pending_approval
                .as_ref()
                .map(|r| r.call_id.as_str()),
            Some("c-2")
        );
        assert!(panel.pending_approvals.is_empty());

        assert!(!panel.resolve_remote_approval("missing"));
        assert!(panel.resolve_remote_approval("c-2"));
        assert!(panel.state.pending_approval.is_none());
    }

    #[test]
    fn environment_defaults_and_urls_match_protocol() {
        assert_eq!(
            AiEnvironmentChoice::default(),
            AiEnvironmentChoice::Homologacao
        );
        assert_eq!(
            AiEnvironmentChoice::Homologacao.label(),
            "Homologação (HLG)"
        );
        assert_eq!(
            AiEnvironmentChoice::Homologacao.effective_ws_url("wss://ignored.example/ws"),
            "wss://aizzy-api.enriquesouza.workers.dev/ws/chat"
        );
        assert_eq!(
            AiEnvironmentChoice::Production.default_ws_url(),
            "wss://api.aizzy.ai/ws/chat"
        );
        assert_eq!(
            AiEnvironmentChoice::LocalDev.default_ws_url(),
            "ws://127.0.0.1:8080/ws/chat"
        );
        assert_eq!(
            AiEnvironmentChoice::Custom.effective_ws_url("  wss://custom.example/ws/chat  "),
            "wss://custom.example/ws/chat"
        );
        assert_eq!(
            AiEnvironmentChoice::Production.presence_http_url(),
            "https://api.aizzy.ai/ws/browser/status"
        );
    }

    #[test]
    fn debug_formatting_redacts_tokens() {
        let state = AiSidebarState {
            token_input: "az_super_secret_key".to_owned(),
            ..Default::default()
        };
        let state_dbg = format!("{state:?}");
        assert!(!state_dbg.contains("az_super_secret_key"));
        assert!(state_dbg.contains("[REDACTED]"));

        let action = AiPanelAction::ConnectWithToken {
            token: "eyJhbGciOiJIUzI1NiJ9.secret".to_owned(),
            env: AiEnvironmentChoice::Homologacao,
            custom_url: String::new(),
        };
        let action_dbg = format!("{action:?}");
        assert!(!action_dbg.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(action_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn panel_action_from_ai_panel_action() {
        let action: PanelAction = AiPanelAction::StopGeneration.into();
        assert_eq!(action, PanelAction::Ai(AiPanelAction::StopGeneration));

        let approve: PanelAction = AiPanelAction::ApproveRemoteTool("call_42".to_owned()).into();
        assert_eq!(
            approve,
            PanelAction::Ai(AiPanelAction::ApproveRemoteTool("call_42".to_owned()))
        );
    }

    #[test]
    fn connection_drawer_respects_persisted_and_session_tokens() {
        let mut panel = AiSidebarPanel::new();
        assert!(panel.should_show_connection_drawer());

        panel.state.has_session_token = true;
        panel.state.connection_status = AiConnectionStatus::Connected {
            device_id: "mac-1".to_owned(),
            registered_tools: 14,
            remote_browsers_count: 0,
        };
        assert!(!panel.should_show_connection_drawer());

        panel.state.has_session_token = false;
        panel.state.has_saved_token = true;
        assert!(!panel.should_show_connection_drawer());
    }
}
