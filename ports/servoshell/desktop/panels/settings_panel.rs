/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Settings window (`about:settings` / `Cmd+,`).

use std::time::Instant;

use egui::{
    Button, Color32, ComboBox, Context, Id, Key, RichText, ScrollArea, Sense, Sides, Slider,
    TextEdit, Ui, Vec2, Window,
};

use super::{BadgeTone, danger_color, section_frame, status_badge, success_color, toggle_switch};

/// Minimum allowed default page zoom percentage in Settings.
pub const MIN_DEFAULT_ZOOM_PERCENT: u16 = 25;
/// Maximum allowed default page zoom percentage in Settings.
pub const MAX_DEFAULT_ZOOM_PERCENT: u16 = 300;
/// Increment used by the `-` / `+` zoom stepper buttons.
pub const ZOOM_STEP_PERCENT: u16 = 10;

/// Active section tab inside [`SettingsPanel`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    Privacy,
    Engine,
    Updates,
}

impl SettingsTab {
    pub const ALL: [Self; 4] = [Self::General, Self::Privacy, Self::Engine, Self::Updates];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "Geral",
            Self::Privacy => "Privacidade & Bloqueio",
            Self::Engine => "Motor & Mídia (Rust)",
            Self::Updates => "Atualizações",
        }
    }
}

/// Search engine option mirrored from `BrowserSettings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchEngineChoice {
    Google,
    DuckDuckGo,
    Kagi,
    Brave,
    Perplexity,
    Custom(String),
}

impl SearchEngineChoice {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Google => "Google",
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Kagi => "Kagi",
            Self::Brave => "Brave",
            Self::Perplexity => "Perplexity",
            Self::Custom(_) => "URL personalizada",
        }
    }

    fn kind_index(&self) -> usize {
        match self {
            Self::Google => 0,
            Self::DuckDuckGo => 1,
            Self::Kagi => 2,
            Self::Brave => 3,
            Self::Perplexity => 4,
            Self::Custom(_) => 5,
        }
    }

    fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }
}

/// Browser startup behavior option mirrored from `BrowserSettings`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartupBehaviorChoice {
    #[default]
    RestoreSession,
    HomePage,
    NewTab,
}

impl StartupBehaviorChoice {
    pub const ALL: [Self; 3] = [Self::RestoreSession, Self::HomePage, Self::NewTab];

    pub fn label(self) -> &'static str {
        match self {
            Self::RestoreSession => "Restaurar abas anteriores",
            Self::HomePage => "Página inicial",
            Self::NewTab => "Nova aba",
        }
    }
}

/// Update checker status view model mirrored from `updater::UpdateStatus`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStateView {
    #[default]
    Idle,
    Checking,
    UpToDate {
        current: String,
    },
    Available {
        version: String,
        download_url: String,
        release_notes: String,
    },
    Error(String),
}

/// Immutable snapshot of all settings and live browser status rendered by [`SettingsPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsViewModel {
    pub is_default_browser: bool,
    pub search_engine: SearchEngineChoice,
    pub startup_behavior: StartupBehaviorChoice,
    pub home_page: String,
    pub show_bookmarks_bar: bool,
    pub default_zoom_percent: u16,
    pub adblock_enabled: bool,
    pub adblock_blocked_session: u64,
    pub hardware_video_decode: bool,
    pub rust_media_player: bool,
    pub accessibility_enabled: bool,
    pub auto_check_updates: bool,
    pub current_version: String,
    pub update_status: UpdateStateView,
    pub mcp_server_enabled: bool,
    pub mcp_server_running: bool,
    pub mcp_socket_path: String,
    pub password_import_status: Option<String>,
}

impl Default for SettingsViewModel {
    fn default() -> Self {
        Self {
            is_default_browser: false,
            search_engine: SearchEngineChoice::DuckDuckGo,
            startup_behavior: StartupBehaviorChoice::RestoreSession,
            home_page: "about:blank".to_owned(),
            show_bookmarks_bar: true,
            default_zoom_percent: 100,
            adblock_enabled: true,
            adblock_blocked_session: 0,
            hardware_video_decode: true,
            rust_media_player: false,
            accessibility_enabled: true,
            auto_check_updates: true,
            current_version: "0.1.0".to_owned(),
            update_status: UpdateStateView::Idle,
            mcp_server_enabled: true,
            mcp_server_running: false,
            mcp_socket_path: String::new(),
            password_import_status: None,
        }
    }
}

/// Typed actions emitted by [`SettingsPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsAction {
    SetAsDefaultBrowser,
    SetSearchEngine(SearchEngineChoice),
    SetStartupBehavior(StartupBehaviorChoice),
    SetHomePage(String),
    SetShowBookmarksBar(bool),
    SetDefaultZoomPercent(u16),
    SetAdblockEnabled(bool),
    OpenPrivateWindow,
    OpenClearHistory,
    OpenPasswords,
    ImportPasswordsCsv,
    SetMcpServerEnabled(bool),
    CopyMcpConfig,
    SetHardwareVideoDecode(bool),
    SetRustMediaPlayer(bool),
    SetAccessibilityEnabled(bool),
    SetAutoCheckUpdates(bool),
    CheckForUpdates,
    OpenUpdateUrl(String),
    Close,
}

/// Stateful `about:settings` window with 4 clean tabs:
/// Geral, Privacidade & Bloqueio, Motor & Mídia (Rust), and Atualizações.
#[derive(Clone, Debug, Default)]
pub struct SettingsPanel {
    pub active_tab: SettingsTab,
    home_page_draft: String,
    last_synced_home_page: String,
    custom_search_draft: String,
    last_synced_custom_search: String,
    mcp_copied_at: Option<Instant>,
    initialized: bool,
}

impl SettingsPanel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Show the `about:settings` window.
    pub fn show(
        &mut self,
        ctx: &Context,
        open: &mut bool,
        view: &SettingsViewModel,
    ) -> Vec<SettingsAction> {
        let mut actions = Vec::new();
        if !*open {
            return actions;
        }

        self.sync_drafts(view);

        let mut window_open = *open;
        Window::new("Configurações — timpim")
            .id(Id::unique("settings_panel_window"))
            .open(&mut window_open)
            .collapsible(false)
            .default_size(Vec2::new(660.0, 500.0))
            .min_size(Vec2::new(480.0, 360.0))
            .show(ctx, |ui| {
                // Tab bar
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for tab in SettingsTab::ALL {
                        let selected = self.active_tab == tab;
                        if ui.selectable_label(selected, tab.label()).clicked() {
                            self.active_tab = tab;
                        }
                    }
                });

                ui.add_space(4.0);
                ui.separator();
                ui.add_space(6.0);

                ScrollArea::vertical()
                    .id_salt(("settings_tab_scroll", self.active_tab as u8))
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.active_tab {
                        SettingsTab::General => self.show_general_tab(ui, view, &mut actions),
                        SettingsTab::Privacy => self.show_privacy_tab(ui, view, &mut actions),
                        SettingsTab::Engine => self.show_engine_tab(ui, view, &mut actions),
                        SettingsTab::Updates => self.show_updates_tab(ui, view, &mut actions),
                    });
            });

        if !window_open {
            *open = false;
            actions.push(SettingsAction::Close);
        }

        actions
    }

    fn sync_drafts(&mut self, view: &SettingsViewModel) {
        if !self.initialized || view.home_page != self.last_synced_home_page {
            self.home_page_draft = view.home_page.clone();
            self.last_synced_home_page = view.home_page.clone();
        }
        if let SearchEngineChoice::Custom(url) = &view.search_engine &&
            (!self.initialized || url != &self.last_synced_custom_search)
        {
            self.custom_search_draft = url.clone();
            self.last_synced_custom_search = url.clone();
        }
        self.initialized = true;
    }

    fn show_general_tab(
        &mut self,
        ui: &mut Ui,
        view: &SettingsViewModel,
        actions: &mut Vec<SettingsAction>,
    ) {
        // Default Browser card
        section_frame(ui).show(ui, |ui| {
            Sides::new().shrink_left().wrap().show(
                ui,
                |ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Navegador padrão").strong());
                        ui.label(
                            RichText::new(if view.is_default_browser {
                                "O timpim já está definido como o navegador padrão do sistema."
                            } else {
                                "Abra links do sistema automaticamente no timpim."
                            })
                            .small()
                            .weak(),
                        );
                    });
                },
                |ui| {
                    if view.is_default_browser {
                        status_badge(ui, "Padrão ativo", BadgeTone::Success);
                    } else if ui.button("Definir timpim como navegador padrão").clicked() {
                        actions.push(SettingsAction::SetAsDefaultBrowser);
                    }
                },
            );
        });

        ui.add_space(8.0);

        // Search Engine card
        section_frame(ui).show(ui, |ui| {
            ui.label(RichText::new("Mecanismo de busca").strong());
            ui.add_space(4.0);

            let mut selected_kind = view.search_engine.kind_index();
            let options = [
                (0, "Google"),
                (1, "DuckDuckGo"),
                (2, "Kagi"),
                (3, "Brave"),
                (4, "Perplexity"),
                (5, "URL personalizada"),
            ];

            ComboBox::from_id_salt("settings_search_engine")
                .selected_text(view.search_engine.label())
                .width(220.0)
                .show_ui(ui, |ui| {
                    for (idx, label) in options {
                        if ui
                            .selectable_value(&mut selected_kind, idx, label)
                            .changed()
                        {
                            let choice = match idx {
                                0 => SearchEngineChoice::Google,
                                1 => SearchEngineChoice::DuckDuckGo,
                                2 => SearchEngineChoice::Kagi,
                                3 => SearchEngineChoice::Brave,
                                4 => SearchEngineChoice::Perplexity,
                                _ => SearchEngineChoice::Custom(self.custom_search_draft.clone()),
                            };
                            actions.push(SettingsAction::SetSearchEngine(choice));
                        }
                    }
                });

            if view.search_engine.is_custom() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        TextEdit::singleline(&mut self.custom_search_draft)
                            .desired_width((ui.available_width() - 90.0).max(200.0))
                            .hint_text("https://exemplo.com/search?q=%s"),
                    );
                    let dirty =
                        self.custom_search_draft.trim() != self.last_synced_custom_search.trim();
                    let apply_clicked = ui
                        .add_enabled(
                            dirty && !self.custom_search_draft.trim().is_empty(),
                            Button::new("Aplicar"),
                        )
                        .clicked();
                    let enter_pressed =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (apply_clicked || enter_pressed) &&
                        !self.custom_search_draft.trim().is_empty()
                    {
                        let trimmed = self.custom_search_draft.trim().to_owned();
                        self.last_synced_custom_search = trimmed.clone();
                        actions.push(SettingsAction::SetSearchEngine(SearchEngineChoice::Custom(
                            trimmed,
                        )));
                    }
                });
                ui.label(
                    RichText::new("Use %s no local onde o termo de busca deve ser inserido.")
                        .small()
                        .weak(),
                );
            }
        });

        ui.add_space(8.0);

        // Startup & Home Page card
        section_frame(ui).show(ui, |ui| {
            ui.label(RichText::new("Ao iniciar").strong());
            ui.add_space(4.0);

            let mut startup = view.startup_behavior;
            for choice in StartupBehaviorChoice::ALL {
                if ui
                    .radio_value(&mut startup, choice, choice.label())
                    .changed()
                {
                    actions.push(SettingsAction::SetStartupBehavior(startup));
                }
            }

            ui.add_space(8.0);
            ui.label(RichText::new("Página inicial").strong());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let resp = ui.add(
                    TextEdit::singleline(&mut self.home_page_draft)
                        .desired_width((ui.available_width() - 90.0).max(200.0))
                        .hint_text("https://... ou about:blank"),
                );
                let dirty = self.home_page_draft.trim() != self.last_synced_home_page.trim();
                let save_clicked = ui
                    .add_enabled(
                        dirty && !self.home_page_draft.trim().is_empty(),
                        Button::new("Salvar"),
                    )
                    .clicked();
                let enter_pressed = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if (save_clicked || enter_pressed) && !self.home_page_draft.trim().is_empty() {
                    let trimmed = self.home_page_draft.trim().to_owned();
                    self.last_synced_home_page = trimmed.clone();
                    actions.push(SettingsAction::SetHomePage(trimmed));
                }
            });
        });

        ui.add_space(8.0);

        // Appearance & Default Zoom card
        section_frame(ui).show(ui, |ui| {
            let mut show_bar = view.show_bookmarks_bar;
            if setting_toggle_row(
                ui,
                "Mostrar barra de favoritos",
                "Exibe a barra compacta de favoritos abaixo da barra de endereços.",
                &mut show_bar,
            ) {
                actions.push(SettingsAction::SetShowBookmarksBar(show_bar));
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            ui.label(RichText::new("Zoom padrão da página").strong());
            ui.add_space(4.0);
            let mut zoom = clamp_zoom_percent(view.default_zoom_percent);
            let mut zoom_changed = false;

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(zoom > MIN_DEFAULT_ZOOM_PERCENT, Button::new("−"))
                    .on_hover_text("Diminuir zoom padrão em 10%")
                    .clicked()
                {
                    zoom = step_zoom_percent(zoom, -(ZOOM_STEP_PERCENT as i16));
                    zoom_changed = true;
                }

                let slider = ui.add(
                    Slider::new(
                        &mut zoom,
                        MIN_DEFAULT_ZOOM_PERCENT..=MAX_DEFAULT_ZOOM_PERCENT,
                    )
                    .suffix("%"),
                );
                if slider.changed() {
                    zoom = clamp_zoom_percent(zoom);
                    zoom_changed = true;
                }

                if ui
                    .add_enabled(zoom < MAX_DEFAULT_ZOOM_PERCENT, Button::new("+"))
                    .on_hover_text("Aumentar zoom padrão em 10%")
                    .clicked()
                {
                    zoom = step_zoom_percent(zoom, ZOOM_STEP_PERCENT as i16);
                    zoom_changed = true;
                }

                if zoom != 100 && ui.small_button("100%").clicked() {
                    zoom = 100;
                    zoom_changed = true;
                }
            });

            if zoom_changed {
                actions.push(SettingsAction::SetDefaultZoomPercent(zoom));
            }
        });
    }

    fn show_privacy_tab(
        &mut self,
        ui: &mut Ui,
        view: &SettingsViewModel,
        actions: &mut Vec<SettingsAction>,
    ) {
        // Ad & Tracker Blocker card
        section_frame(ui).show(ui, |ui| {
            let mut adblock = view.adblock_enabled;
            if setting_toggle_row(
                ui,
                "Bloqueador de anúncios e rastreadores",
                "Bloqueia redes de anúncios, pixels de telemetria e rastreadores de terceiros em Rust.",
                &mut adblock,
            ) {
                actions.push(SettingsAction::SetAdblockEnabled(adblock));
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                status_badge(
                    ui,
                    &format!("{} bloqueios na sessão", view.adblock_blocked_session),
                    if view.adblock_enabled {
                        BadgeTone::Success
                    } else {
                        BadgeTone::Neutral
                    },
                );
                if !view.adblock_enabled {
                    ui.label(RichText::new("Bloqueio pausado").small().weak());
                }
            });
        });

        ui.add_space(8.0);

        // Private Window & Data Actions card
        section_frame(ui).show(ui, |ui| {
            ui.label(RichText::new("Sessão privada e dados").strong());
            ui.add_space(6.0);

            ui.horizontal_wrapped(|ui| {
                let private_label = if cfg!(target_os = "macos") {
                    "Abrir janela privada (⌘⇧N)"
                } else {
                    "Abrir janela privada (Ctrl+Shift+N)"
                };
                if ui.button(private_label).clicked() {
                    actions.push(SettingsAction::OpenPrivateWindow);
                }

                if ui.button("Limpar histórico e dados").clicked() {
                    actions.push(SettingsAction::OpenClearHistory);
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            Sides::new().shrink_left().wrap().show(
                ui,
                |ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Cofre de senhas").strong());
                        ui.label(
                            RichText::new(
                                "Gerencie credenciais salvas no cofre criptografado (about:passwords).",
                            )
                            .small()
                            .weak(),
                        );
                    });
                },
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Abrir about:passwords").clicked() {
                            actions.push(SettingsAction::OpenPasswords);
                        }
                        if ui.button("Importar do Apple Passwords (CSV)...").clicked() {
                            actions.push(SettingsAction::ImportPasswordsCsv);
                        }
                    });
                },
            );

            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "No app Senhas do Mac: Arquivo → Exportar Todas as Senhas... (suporta também Chrome, Bitwarden e 1Password, incluindo códigos 2FA)",
                )
                .small()
                .weak(),
            );

            if let Some(import_status) = &view.password_import_status {
                ui.add_space(6.0);
                let is_err = import_status.starts_with("Erro") || import_status.starts_with("Falha");
                status_badge(
                    ui,
                    import_status,
                    if is_err {
                        BadgeTone::Danger
                    } else {
                        BadgeTone::Success
                    },
                );
            }
        });

        ui.add_space(8.0);

        // Native MCP Server card
        section_frame(ui).show(ui, |ui| {
            ui.label(RichText::new("Agentes IA & Servidor MCP Nativo").strong());
            ui.add_space(4.0);

            let mut mcp_enabled = view.mcp_server_enabled;
            if setting_toggle_row(
                ui,
                "Ativar servidor MCP nativo (sem pop-ups de depuração)",
                "Permite que Antigravity, Claude, Codex, ZCode e Cursor controlem abas e façam login direto pelo cofre criptografado.",
                &mut mcp_enabled,
            ) {
                actions.push(SettingsAction::SetMcpServerEnabled(mcp_enabled));
            }

            ui.add_space(6.0);
            Sides::new().shrink_left().wrap().show(
                ui,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        let dot_color = if view.mcp_server_running {
                            success_color(ui.visuals())
                        } else if ui.visuals().dark_mode {
                            Color32::from_gray(148)
                        } else {
                            Color32::from_gray(110)
                        };
                        ui.painter()
                            .circle_filled(dot_rect.center(), 4.5, dot_color);
                        ui.label(
                            RichText::new(if view.mcp_server_running {
                                "Ativo"
                            } else {
                                "Inativo"
                            })
                            .small()
                            .strong(),
                        );
                        if !view.mcp_socket_path.is_empty() {
                            ui.label(
                                RichText::new(&view.mcp_socket_path)
                                    .small()
                                    .monospace()
                                    .weak(),
                            );
                        }
                    });
                },
                |ui| {
                    let show_copied = self
                        .mcp_copied_at
                        .is_some_and(|at| at.elapsed().as_secs_f32() < 2.5);
                    if show_copied {
                        ui.ctx().request_repaint();
                    }
                    let btn_label = if show_copied {
                        "Copiado!"
                    } else {
                        "Copiar config MCP (JSON)"
                    };
                    if ui.button(btn_label).clicked() {
                        self.mcp_copied_at = Some(Instant::now());
                        actions.push(SettingsAction::CopyMcpConfig);
                    }
                },
            );
        });
    }

    fn show_engine_tab(
        &mut self,
        ui: &mut Ui,
        view: &SettingsViewModel,
        actions: &mut Vec<SettingsAction>,
    ) {
        section_frame(ui).show(ui, |ui| {
            let mut hw_video = view.hardware_video_decode;
            if setting_toggle_row(
                ui,
                "Decodificação de vídeo por GPU (VideoToolbox)",
                "Usa aceleração de hardware dedicada da GPU/Media Engine para reprodução suave com menor bateria.",
                &mut hw_video,
            ) {
                actions.push(SettingsAction::SetHardwareVideoDecode(hw_video));
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            let mut rust_media = view.rust_media_player;
            if setting_toggle_row(
                ui,
                "Player de mídia em Rust",
                "Usa o pipeline nativo em Rust (demux MP4 + VideoToolbox + cpal) quando compatível.",
                &mut rust_media,
            ) {
                actions.push(SettingsAction::SetRustMediaPlayer(rust_media));
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            let mut a11y = view.accessibility_enabled;
            if setting_toggle_row(
                ui,
                "Acessibilidade (VoiceOver / AccessKit)",
                "Publica a árvore de acessibilidade para leitores de tela e navegação assistiva do sistema.",
                &mut a11y,
            ) {
                actions.push(SettingsAction::SetAccessibilityEnabled(a11y));
            }
        });
    }

    fn show_updates_tab(
        &mut self,
        ui: &mut Ui,
        view: &SettingsViewModel,
        actions: &mut Vec<SettingsAction>,
    ) {
        section_frame(ui).show(ui, |ui| {
            Sides::new().shrink_left().wrap().show(
                ui,
                |ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("timpim").strong());
                        ui.label(
                            RichText::new(format!("Versão atual: {}", view.current_version))
                                .small()
                                .weak(),
                        );
                    });
                },
                |ui| {
                    let checking = matches!(view.update_status, UpdateStateView::Checking);
                    if ui
                        .add_enabled(!checking, Button::new("Verificar atualizações"))
                        .clicked()
                    {
                        actions.push(SettingsAction::CheckForUpdates);
                    }
                },
            );

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            let mut auto_check = view.auto_check_updates;
            if setting_toggle_row(
                ui,
                "Verificar atualizações automaticamente",
                "Consulta novas versões assinadas do timpim em segundo plano ao abrir o navegador.",
                &mut auto_check,
            ) {
                actions.push(SettingsAction::SetAutoCheckUpdates(auto_check));
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            match &view.update_status {
                UpdateStateView::Idle => {
                    ui.label(
                        RichText::new("Clique em \"Verificar atualizações\" para consultar a versão mais recente.")
                            .small()
                            .weak(),
                    );
                },
                UpdateStateView::Checking => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Verificando atualizações...");
                    });
                },
                UpdateStateView::UpToDate { current } => {
                    ui.horizontal(|ui| {
                        status_badge(ui, "Atualizado", BadgeTone::Success);
                        ui.label(format!("Você já está na versão mais recente ({current})."));
                    });
                },
                UpdateStateView::Available {
                    version,
                    download_url,
                    release_notes,
                } => {
                    ui.horizontal(|ui| {
                        status_badge(ui, &format!("Nova versão {version}"), BadgeTone::Accent);
                        if ui.button("Baixar atualização").clicked() {
                            actions.push(SettingsAction::OpenUpdateUrl(download_url.clone()));
                        }
                    });
                    if !release_notes.trim().is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(release_notes.trim()).small());
                    }
                },
                UpdateStateView::Error(message) => {
                    ui.horizontal_wrapped(|ui| {
                        status_badge(ui, "Falha na verificação", BadgeTone::Danger);
                        ui.label(
                            RichText::new(message)
                                .small()
                                .color(danger_color(ui.visuals())),
                        );
                    });
                },
            }
        });
    }
}

fn setting_toggle_row(ui: &mut Ui, title: &str, subtitle: &str, value: &mut bool) -> bool {
    let mut changed = false;
    Sides::new().shrink_left().wrap().show(
        ui,
        |ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(title).strong());
                ui.label(RichText::new(subtitle).small().weak());
            });
        },
        |ui| {
            if toggle_switch(ui, value, title).changed() {
                changed = true;
            }
        },
    );
    changed
}

pub(crate) fn clamp_zoom_percent(percent: u16) -> u16 {
    percent.clamp(MIN_DEFAULT_ZOOM_PERCENT, MAX_DEFAULT_ZOOM_PERCENT)
}

pub(crate) fn step_zoom_percent(current: u16, delta: i16) -> u16 {
    let next = (current as i32 + delta as i32).clamp(
        MIN_DEFAULT_ZOOM_PERCENT as i32,
        MAX_DEFAULT_ZOOM_PERCENT as i32,
    );
    next as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_clamping_and_stepping() {
        assert_eq!(clamp_zoom_percent(10), 25);
        assert_eq!(clamp_zoom_percent(25), 25);
        assert_eq!(clamp_zoom_percent(100), 100);
        assert_eq!(clamp_zoom_percent(300), 300);
        assert_eq!(clamp_zoom_percent(400), 300);
        assert_eq!(step_zoom_percent(100, 10), 110);
        assert_eq!(step_zoom_percent(25, -10), 25);
        assert_eq!(step_zoom_percent(300, 10), 300);
    }

    #[test]
    fn settings_view_model_defaults_match_browser_settings() {
        let view = SettingsViewModel::default();
        assert_eq!(view.search_engine, SearchEngineChoice::DuckDuckGo);
        assert_eq!(view.default_zoom_percent, 100);
    }

    #[test]
    fn search_engine_choice_labels() {
        assert_eq!(SearchEngineChoice::Google.label(), "Google");
        assert_eq!(SearchEngineChoice::DuckDuckGo.label(), "DuckDuckGo");
        assert_eq!(SearchEngineChoice::Kagi.label(), "Kagi");
        assert_eq!(SearchEngineChoice::Brave.label(), "Brave");
        assert_eq!(SearchEngineChoice::Perplexity.label(), "Perplexity");
        assert_eq!(
            SearchEngineChoice::Custom("https://kagi.com/search?q=%s".to_owned()).label(),
            "URL personalizada"
        );
    }
}
