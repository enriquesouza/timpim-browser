/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Browsing History panel (`about:history`).

use egui::{
    Button, ComboBox, Context, Id, Label, RichText, Role, ScrollArea, Sides, TextEdit, Ui, Vec2,
    WidgetInfo, Window,
};

use super::{
    BadgeTone, danger_color, extract_domain, format_timestamp_short, now_unix_ms, section_frame,
    status_badge, truncate_with_ellipsis,
};

const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: u64 = 86_400_000;

/// Immutable view model for a browsing history entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryItem {
    pub url: String,
    pub title: String,
    pub visit_count: u64,
    pub last_visited_ms: u64,
}

impl HistoryItem {
    pub fn display_title(&self) -> String {
        let trimmed = self.title.trim();
        if !trimmed.is_empty() {
            trimmed.to_owned()
        } else {
            let domain = extract_domain(&self.url);
            if !domain.is_empty() {
                domain
            } else {
                self.url.clone()
            }
        }
    }
}

/// Chronological bucket shown in `about:history`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDayGroup {
    Today,
    Yesterday,
    Older,
}

impl HistoryDayGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Hoje",
            Self::Yesterday => "Ontem",
            Self::Older => "Anteriores",
        }
    }

    /// Classify a Unix millisecond timestamp relative to `now_ms`.
    pub fn classify(timestamp_ms: u64, now_ms: u64) -> Self {
        let ts_day = timestamp_ms / MS_PER_DAY;
        let now_day = now_ms / MS_PER_DAY;
        if ts_day >= now_day {
            Self::Today
        } else if ts_day + 1 == now_day {
            Self::Yesterday
        } else {
            Self::Older
        }
    }
}

/// Time window selector for "Limpar dados de navegação".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClearHistoryRange {
    LastHour,
    #[default]
    Last24Hours,
    Last7Days,
    AllTime,
}

impl ClearHistoryRange {
    pub const ALL: [Self; 4] = [
        Self::LastHour,
        Self::Last24Hours,
        Self::Last7Days,
        Self::AllTime,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LastHour => "Última hora",
            Self::Last24Hours => "Últimas 24 horas",
            Self::Last7Days => "Últimos 7 dias",
            Self::AllTime => "Todo o período",
        }
    }

    /// Returns `Some(cutoff_unix_ms)` for bounded ranges or `None` for [`Self::AllTime`].
    pub fn cutoff_ms(self, now_ms: u64) -> Option<u64> {
        match self {
            Self::LastHour => Some(now_ms.saturating_sub(MS_PER_HOUR)),
            Self::Last24Hours => Some(now_ms.saturating_sub(MS_PER_DAY)),
            Self::Last7Days => Some(now_ms.saturating_sub(7 * MS_PER_DAY)),
            Self::AllTime => None,
        }
    }
}

/// Typed actions emitted by [`HistoryPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryAction {
    Open { url: String, in_new_tab: bool },
    DeleteUrl { url: String },
    ClearData { range: ClearHistoryRange },
    Close,
}

/// Stateful `about:history` window with search, chronological grouping, per-item delete,
/// and confirmed "Clear browsing data".
#[derive(Clone, Debug, Default)]
pub struct HistoryPanel {
    pub search_query: String,
    pub clear_range: ClearHistoryRange,
    confirming_clear: bool,
}

impl HistoryPanel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Show the `about:history` window using the current wall-clock time for Today/Yesterday grouping.
    pub fn show(
        &mut self,
        ctx: &Context,
        open: &mut bool,
        entries: &[HistoryItem],
    ) -> Vec<HistoryAction> {
        self.show_with_now(ctx, open, entries, now_unix_ms())
    }

    /// Show the `about:history` window with an explicit `now_ms` reference timestamp.
    pub fn show_with_now(
        &mut self,
        ctx: &Context,
        open: &mut bool,
        entries: &[HistoryItem],
        now_ms: u64,
    ) -> Vec<HistoryAction> {
        let mut actions = Vec::new();
        if !*open {
            return actions;
        }

        let mut window_open = *open;
        Window::new("Histórico")
            .id(Id::unique("history_panel_window"))
            .open(&mut window_open)
            .collapsible(false)
            .default_size(Vec2::new(660.0, 480.0))
            .min_size(Vec2::new(440.0, 320.0))
            .show(ctx, |ui| {
                // Search bar + count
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
                                .desired_width((ui.available_width() - clear_reserve).max(160.0))
                                .hint_text("Buscar no histórico por título ou domínio..."),
                        );
                        if !self.search_query.is_empty() && ui.small_button("×").clicked() {
                            self.search_query.clear();
                        }
                    },
                    |ui| {
                        status_badge(ui, &format!("{} itens", entries.len()), BadgeTone::Neutral);
                    },
                );

                ui.add_space(6.0);

                // Clear browsing data strip with confirmation step
                section_frame(ui).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Limpar dados de navegação:").strong());
                        ComboBox::from_id_salt("history_clear_range")
                            .selected_text(self.clear_range.label())
                            .width(155.0)
                            .show_ui(ui, |ui| {
                                for range in ClearHistoryRange::ALL {
                                    if ui
                                        .selectable_value(
                                            &mut self.clear_range,
                                            range,
                                            range.label(),
                                        )
                                        .changed()
                                    {
                                        self.confirming_clear = false;
                                    }
                                }
                            });

                        if self.confirming_clear {
                            let danger = danger_color(ui.visuals());
                            if ui
                                .button(RichText::new("Confirmar limpeza").strong().color(danger))
                                .clicked()
                            {
                                actions.push(HistoryAction::ClearData {
                                    range: self.clear_range,
                                });
                                self.confirming_clear = false;
                            }
                            if ui.button("Cancelar").clicked() {
                                self.confirming_clear = false;
                            }
                        } else if ui
                            .add_enabled(!entries.is_empty(), Button::new("Limpar dados..."))
                            .clicked()
                        {
                            self.confirming_clear = true;
                        }
                    });
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                let grouped = filter_and_group_history(entries, &self.search_query, now_ms);
                let total_matching =
                    grouped.today.len() + grouped.yesterday.len() + grouped.older.len();

                if total_matching == 0 {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        let empty_msg = if entries.is_empty() {
                            "Seu histórico de navegação está vazio."
                        } else {
                            "Nenhuma página encontrada para esta busca."
                        };
                        ui.label(RichText::new(empty_msg).weak());
                    });
                    return;
                }

                ScrollArea::vertical()
                    .id_salt("history_panel_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        render_history_section(
                            ui,
                            HistoryDayGroup::Today,
                            &grouped.today,
                            now_ms,
                            &mut actions,
                        );
                        render_history_section(
                            ui,
                            HistoryDayGroup::Yesterday,
                            &grouped.yesterday,
                            now_ms,
                            &mut actions,
                        );
                        render_history_section(
                            ui,
                            HistoryDayGroup::Older,
                            &grouped.older,
                            now_ms,
                            &mut actions,
                        );
                    });
            });

        if !window_open {
            *open = false;
            self.confirming_clear = false;
            actions.push(HistoryAction::Close);
        }

        actions
    }
}

fn render_history_section(
    ui: &mut Ui,
    group: HistoryDayGroup,
    items: &[&HistoryItem],
    now_ms: u64,
    actions: &mut Vec<HistoryAction>,
) {
    if items.is_empty() {
        return;
    }

    ui.horizontal(|ui| {
        ui.label(RichText::new(group.label()).strong());
        ui.label(RichText::new(format!("({})", items.len())).small().weak());
    });
    ui.add_space(4.0);

    for (index, item) in items.iter().enumerate() {
        ui.push_id((group as u8, index, &item.url), |ui| {
            section_frame(ui).show(ui, |ui| {
                let full_title = item.display_title();
                let domain = extract_domain(&item.url);

                let (left_action, right_action) = Sides::new().shrink_left().truncate().show(
                    ui,
                    |ui| {
                        let mut action = None;
                        ui.vertical(|ui| {
                            let title_btn = ui
                                .add(
                                    Button::new(
                                        RichText::new(truncate_with_ellipsis(&full_title, 54))
                                            .strong(),
                                    )
                                    .frame(false)
                                    .truncate(),
                                )
                                .on_hover_text(&item.url);

                            let cmd = ui.input(|i| i.modifiers.command);
                            if title_btn.middle_clicked() || (title_btn.clicked() && cmd) {
                                action = Some(HistoryAction::Open {
                                    url: item.url.clone(),
                                    in_new_tab: true,
                                });
                            } else if title_btn.clicked() {
                                action = Some(HistoryAction::Open {
                                    url: item.url.clone(),
                                    in_new_tab: false,
                                });
                            }

                            ui.horizontal(|ui| {
                                ui.add(
                                    Label::new(
                                        RichText::new(truncate_with_ellipsis(&domain, 42))
                                            .small()
                                            .weak(),
                                    )
                                    .truncate(),
                                );
                                ui.add(Label::new(RichText::new("·").small().weak()).extend());
                                let visits_label = if item.visit_count == 1 {
                                    "1 visita".to_owned()
                                } else {
                                    format!("{} visitas", item.visit_count)
                                };
                                ui.add(
                                    Label::new(RichText::new(visits_label).small().weak()).extend(),
                                );
                            });
                        });
                        action
                    },
                    |ui| {
                        let mut action = None;
                        let delete_btn = ui
                            .add(
                                Button::new("×")
                                    .frame(false)
                                    .min_size(Vec2::new(22.0, 22.0)),
                            )
                            .on_hover_text("Remover do histórico");
                        delete_btn.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some(format!("Remover {full_title} do histórico"));
                            info
                        });
                        if delete_btn.clicked() {
                            action = Some(HistoryAction::DeleteUrl {
                                url: item.url.clone(),
                            });
                        }

                        let time_label = format_timestamp_short(item.last_visited_ms, now_ms);
                        if !time_label.is_empty() {
                            ui.label(RichText::new(time_label).small().weak());
                        }
                        action
                    },
                );
                if let Some(action) = left_action {
                    actions.push(action);
                }
                if let Some(action) = right_action {
                    actions.push(action);
                }
            });
        });
        ui.add_space(4.0);
    }

    ui.add_space(8.0);
}

#[derive(Debug, Default)]
pub(crate) struct GroupedHistory<'a> {
    pub today: Vec<&'a HistoryItem>,
    pub yesterday: Vec<&'a HistoryItem>,
    pub older: Vec<&'a HistoryItem>,
}

pub(crate) fn filter_and_group_history<'a>(
    entries: &'a [HistoryItem],
    query: &str,
    now_ms: u64,
) -> GroupedHistory<'a> {
    let needle = query.trim().to_lowercase();
    let mut matching: Vec<&HistoryItem> = entries
        .iter()
        .filter(|entry| {
            if needle.is_empty() {
                return true;
            }
            entry.title.to_lowercase().contains(&needle)
                || entry.url.to_lowercase().contains(&needle)
        })
        .collect();

    matching.sort_by(|a, b| b.last_visited_ms.cmp(&a.last_visited_ms));

    let mut grouped = GroupedHistory::default();
    for entry in matching {
        match HistoryDayGroup::classify(entry.last_visited_ms, now_ms) {
            HistoryDayGroup::Today => grouped.today.push(entry),
            HistoryDayGroup::Yesterday => grouped.yesterday.push(entry),
            HistoryDayGroup::Older => grouped.older.push(entry),
        }
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_history_by_today_yesterday_older() {
        let now_ms = 20_820 * MS_PER_DAY + 14 * MS_PER_HOUR;
        let entries = vec![
            HistoryItem {
                url: "https://older.example".to_owned(),
                title: "Older".to_owned(),
                visit_count: 1,
                last_visited_ms: 20_815 * MS_PER_DAY + MS_PER_HOUR,
            },
            HistoryItem {
                url: "https://today.example".to_owned(),
                title: "Today".to_owned(),
                visit_count: 5,
                last_visited_ms: now_ms - 5 * 60_000,
            },
            HistoryItem {
                url: "https://yesterday.example".to_owned(),
                title: "Yesterday".to_owned(),
                visit_count: 2,
                last_visited_ms: 20_819 * MS_PER_DAY + 10 * MS_PER_HOUR,
            },
        ];

        let grouped = filter_and_group_history(&entries, "", now_ms);
        assert_eq!(grouped.today.len(), 1);
        assert_eq!(grouped.today[0].title, "Today");
        assert_eq!(grouped.yesterday.len(), 1);
        assert_eq!(grouped.yesterday[0].title, "Yesterday");
        assert_eq!(grouped.older.len(), 1);
        assert_eq!(grouped.older[0].title, "Older");

        let filtered = filter_and_group_history(&entries, "yesterday", now_ms);
        assert_eq!(filtered.today.len(), 0);
        assert_eq!(filtered.yesterday.len(), 1);
        assert_eq!(filtered.older.len(), 0);
    }

    #[test]
    fn clear_history_range_cutoffs() {
        let now_ms = 10 * MS_PER_DAY;
        assert_eq!(
            ClearHistoryRange::LastHour.cutoff_ms(now_ms),
            Some(now_ms - MS_PER_HOUR)
        );
        assert_eq!(
            ClearHistoryRange::Last24Hours.cutoff_ms(now_ms),
            Some(now_ms - MS_PER_DAY)
        );
        assert_eq!(
            ClearHistoryRange::Last7Days.cutoff_ms(now_ms),
            Some(now_ms - 7 * MS_PER_DAY)
        );
        assert_eq!(ClearHistoryRange::AllTime.cutoff_ms(now_ms), None);
    }
}
