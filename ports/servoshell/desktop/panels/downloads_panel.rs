/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Downloads panel (`about:downloads`) and compact toolbar badge widget.

use std::path::PathBuf;

use egui::{
    Button, Color32, Context, CornerRadius, Id, Label, ProgressBar, Response, RichText, Role,
    ScrollArea, Sides, TextEdit, Ui, Vec2, WidgetInfo, Window,
};

use super::{
    BadgeTone, accent_color, contains_ignore_case, danger_color, extract_domain, format_bytes,
    section_frame, status_badge, truncate_with_ellipsis,
};

/// Status of a download item displayed in [`DownloadsPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadStatus {
    InProgress,
    Completed,
    Failed(String),
    Cancelled,
}

impl DownloadStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::InProgress)
    }

    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::InProgress => "Baixando",
            Self::Completed => "Concluído",
            Self::Failed(_) => "Falhou",
            Self::Cancelled => "Cancelado",
        }
    }

    pub(crate) fn badge_tone(&self) -> BadgeTone {
        match self {
            Self::InProgress => BadgeTone::Accent,
            Self::Completed => BadgeTone::Success,
            Self::Failed(_) => BadgeTone::Danger,
            Self::Cancelled => BadgeTone::Neutral,
        }
    }
}

/// Immutable view model for a download row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadEntry {
    pub id: u64,
    pub filename: String,
    pub url: String,
    pub save_path: PathBuf,
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
    pub status: DownloadStatus,
    pub started_at_ms: u64,
}

impl DownloadEntry {
    /// Progress fraction in `[0.0, 1.0]` when `total_bytes` is known and positive.
    pub fn progress_fraction(&self) -> Option<f32> {
        let total = self.total_bytes?;
        if total == 0 {
            return None;
        }
        Some((self.received_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    /// Clean formatted progress string (`"12.5 MB / 48.0 MB"` or `"4.2 MB"`).
    pub fn formatted_transfer(&self) -> String {
        match self.total_bytes {
            Some(total) if total > 0 => {
                format!(
                    "{} / {}",
                    format_bytes(self.received_bytes),
                    format_bytes(total)
                )
            },
            _ => format_bytes(self.received_bytes),
        }
    }
}

/// Typed actions emitted by [`DownloadsPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadAction {
    Cancel { id: u64 },
    OpenFile { id: u64, path: PathBuf },
    RevealInFinder { id: u64, path: PathBuf },
    Retry { id: u64, url: String },
    Remove { id: u64 },
    ClearFinished,
    Close,
}

/// Compact toolbar widget showing a download button and active count pill when `active_count > 0`.
pub fn download_toolbar_badge(ui: &mut Ui, active_count: usize) -> Response {
    let shortcut = if cfg!(target_os = "macos") {
        "⌘⇧J"
    } else {
        "Ctrl+Shift+J"
    };
    let idle_tooltip = if cfg!(target_os = "macos") {
        "Downloads (⌘⇧J)"
    } else {
        "Downloads (Ctrl+Shift+J)"
    };

    let response = if active_count == 0 {
        ui.add(
            Button::new("↓")
                .frame(false)
                .min_size(Vec2::new(20.0, 20.0)),
        )
        .on_hover_text(idle_tooltip)
    } else {
        let count_text = if active_count > 99 {
            "↓ 99+".to_owned()
        } else {
            format!("↓ {active_count}")
        };
        let fill = accent_color(ui.visuals());
        let fg = if ui.visuals().dark_mode {
            Color32::from_rgb(15, 23, 42)
        } else {
            Color32::WHITE
        };
        ui.add(
            Button::new(RichText::new(count_text).small().strong().color(fg))
                .fill(fill)
                .corner_radius(CornerRadius::same(10))
                .min_size(Vec2::new(34.0, 20.0)),
        )
        .on_hover_ui(|ui| {
            ui.label(format!(
                "{active_count} download(s) em andamento — abrir Downloads ({shortcut})"
            ));
        })
    };

    response.widget_info(|| {
        let mut info = WidgetInfo::new(Role::Button);
        info.label = Some(if active_count == 0 {
            "Downloads".to_owned()
        } else {
            format!("Downloads ({active_count} ativos)")
        });
        info
    });

    response
}

/// Stateful `about:downloads` window listing active and past downloads.
#[derive(Clone, Debug, Default)]
pub struct DownloadsPanel {
    pub search_query: String,
}

impl DownloadsPanel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn show(
        &mut self,
        ctx: &Context,
        open: &mut bool,
        downloads: &[DownloadEntry],
    ) -> Vec<DownloadAction> {
        let mut actions = Vec::new();
        if !*open {
            return actions;
        }

        let active_count = downloads.iter().filter(|d| d.status.is_active()).count();
        let finished_count = downloads.len().saturating_sub(active_count);

        let mut window_open = *open;
        Window::new("Downloads")
            .id(Id::unique("downloads_panel_window"))
            .open(&mut window_open)
            .collapsible(false)
            .default_size(Vec2::new(620.0, 440.0))
            .min_size(Vec2::new(420.0, 280.0))
            .show(ctx, |ui| {
                // Header bar: search + summary + Clear finished
                Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        let clear_reserve = if self.search_query.is_empty() {
                            0.0
                        } else {
                            24.0
                        };
                        ui.add(
                            TextEdit::singleline(&mut self.search_query)
                                .desired_width((ui.available_width() - clear_reserve).max(140.0))
                                .hint_text("Filtrar downloads..."),
                        );
                        if !self.search_query.is_empty() && ui.small_button("×").clicked() {
                            self.search_query.clear();
                        }
                    },
                    |ui| {
                        if ui
                            .add_enabled(finished_count > 0, Button::new("Limpar concluídos"))
                            .clicked()
                        {
                            actions.push(DownloadAction::ClearFinished);
                        }
                        if active_count > 0 {
                            status_badge(
                                ui,
                                &format!("{active_count} ativo(s)"),
                                BadgeTone::Accent,
                            );
                        }
                    },
                );

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                let needle = self.search_query.trim().to_lowercase();
                let mut filtered: Vec<&DownloadEntry> = downloads
                    .iter()
                    .filter(|entry| {
                        if needle.is_empty() {
                            return true;
                        }
                        contains_ignore_case(&entry.filename, &needle) ||
                            contains_ignore_case(&entry.url, &needle)
                    })
                    .collect();

                // Active downloads first, then newest started_at_ms first.
                filtered.sort_by(|a, b| {
                    b.status
                        .is_active()
                        .cmp(&a.status.is_active())
                        .then_with(|| b.started_at_ms.cmp(&a.started_at_ms))
                });

                if filtered.is_empty() {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        let empty_msg = if downloads.is_empty() {
                            "Nenhum download realizado nesta sessão."
                        } else {
                            "Nenhum download corresponde ao filtro."
                        };
                        ui.label(RichText::new(empty_msg).weak());
                    });
                    return;
                }

                ScrollArea::vertical()
                    .id_salt("downloads_panel_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for entry in filtered {
                            ui.push_id(entry.id, |ui| {
                                render_download_card(ui, entry, &mut actions);
                            });
                            ui.add_space(6.0);
                        }
                    });
            });

        if !window_open {
            *open = false;
            actions.push(DownloadAction::Close);
        }

        actions
    }
}

fn render_download_card(ui: &mut Ui, entry: &DownloadEntry, actions: &mut Vec<DownloadAction>) {
    let reveal_label = if cfg!(target_os = "macos") {
        "Mostrar no Finder"
    } else {
        "Mostrar na pasta"
    };

    section_frame(ui).show(ui, |ui| {
        // Row 1: filename + status badge
        Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
                let name = if entry.filename.trim().is_empty() {
                    "download"
                } else {
                    entry.filename.trim()
                };
                ui.add(
                    Label::new(RichText::new(truncate_with_ellipsis(name, 48)).strong()).truncate(),
                )
                .on_hover_ui(|ui| {
                    ui.label(name);
                    ui.label(
                        RichText::new(entry.save_path.display().to_string())
                            .small()
                            .weak(),
                    );
                    ui.label(RichText::new(&entry.url).small().weak());
                });
            },
            |ui| {
                status_badge(ui, entry.status.badge_label(), entry.status.badge_tone());
            },
        );

        ui.add_space(4.0);

        // Row 2: progress bar or transfer summary
        match &entry.status {
            DownloadStatus::InProgress => {
                let bar = match entry.progress_fraction() {
                    Some(fraction) => ProgressBar::new(fraction)
                        .text(format!(
                            "{} ({:.0}%)",
                            entry.formatted_transfer(),
                            fraction * 100.0
                        ))
                        .animate(true)
                        .corner_radius(CornerRadius::same(4)),
                    None => ProgressBar::new(0.35)
                        .text(format!("{} baixados", format_bytes(entry.received_bytes)))
                        .animate(true)
                        .corner_radius(CornerRadius::same(4)),
                };
                ui.add(bar);
            },
            DownloadStatus::Completed => {
                let size_text = format_bytes(entry.total_bytes.unwrap_or(entry.received_bytes));
                let domain = extract_domain(&entry.url);
                ui.label(
                    RichText::new(format!("{size_text} · {domain}"))
                        .small()
                        .weak(),
                );
            },
            DownloadStatus::Failed(reason) => {
                let msg = if reason.trim().is_empty() {
                    "Erro ao concluir download."
                } else {
                    reason.trim()
                };
                ui.label(
                    RichText::new(truncate_with_ellipsis(msg, 88))
                        .small()
                        .color(danger_color(ui.visuals())),
                );
            },
            DownloadStatus::Cancelled => {
                let domain = extract_domain(&entry.url);
                ui.label(
                    RichText::new(format!(
                        "{} recebidos antes do cancelamento · {domain}",
                        format_bytes(entry.received_bytes)
                    ))
                    .small()
                    .weak(),
                );
            },
        }

        ui.add_space(6.0);

        // Row 3: contextual actions
        let (left_action, right_action) = Sides::new().shrink_left().show(
            ui,
            |ui| {
                let mut action = None;
                match &entry.status {
                    DownloadStatus::InProgress => {
                        if ui.small_button("Cancelar").clicked() {
                            action = Some(DownloadAction::Cancel { id: entry.id });
                        }
                    },
                    DownloadStatus::Completed => {
                        if ui.small_button("Abrir").clicked() {
                            action = Some(DownloadAction::OpenFile {
                                id: entry.id,
                                path: entry.save_path.clone(),
                            });
                        }
                        if ui.small_button(reveal_label).clicked() {
                            action = Some(DownloadAction::RevealInFinder {
                                id: entry.id,
                                path: entry.save_path.clone(),
                            });
                        }
                    },
                    DownloadStatus::Failed(_) | DownloadStatus::Cancelled => {
                        if ui.small_button("Tentar novamente").clicked() {
                            action = Some(DownloadAction::Retry {
                                id: entry.id,
                                url: entry.url.clone(),
                            });
                        }
                    },
                }
                action
            },
            |ui| {
                if !entry.status.is_active() {
                    let rm = ui
                        .add(
                            Button::new("×")
                                .frame(false)
                                .min_size(Vec2::new(20.0, 20.0)),
                        )
                        .on_hover_text("Remover da lista");
                    if rm.clicked() {
                        return Some(DownloadAction::Remove { id: entry.id });
                    }
                }
                None
            },
        );
        if let Some(action) = left_action {
            actions.push(action);
        }
        if let Some(action) = right_action {
            actions.push(action);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_fraction_and_formatting() {
        let entry = DownloadEntry {
            id: 1,
            filename: "timpim.dmg".to_owned(),
            url: "https://example.com/timpim.dmg".to_owned(),
            save_path: PathBuf::from("/tmp/timpim.dmg"),
            received_bytes: 5 * 1024 * 1024,
            total_bytes: Some(20 * 1024 * 1024),
            status: DownloadStatus::InProgress,
            started_at_ms: 1000,
        };
        assert_eq!(entry.progress_fraction(), Some(0.25));
        assert_eq!(entry.formatted_transfer(), "5.0 MB / 20.0 MB");

        let unknown = DownloadEntry {
            total_bytes: None,
            ..entry
        };
        assert_eq!(unknown.progress_fraction(), None);
        assert_eq!(unknown.formatted_transfer(), "5.0 MB");
    }

    #[test]
    fn status_active_classification() {
        assert!(DownloadStatus::InProgress.is_active());
        assert!(!DownloadStatus::Completed.is_active());
        assert!(!DownloadStatus::Cancelled.is_active());
        assert!(!DownloadStatus::Failed("timeout".to_owned()).is_active());
    }
}
