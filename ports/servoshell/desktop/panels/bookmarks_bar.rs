/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Bookmarks Bar and `about:bookmarks` Manager Window.

use std::collections::BTreeSet;

use egui::containers::menu::{MenuButton, MenuConfig};
use egui::{
    Align, Button, ComboBox, Context, CornerRadius, Frame, Id, Key, Label, Layout, Margin,
    Modifiers, Panel, PopupCloseBehavior, Response, RichText, Role, ScrollArea, Sides, TextEdit,
    TextStyle, Ui, Vec2, WidgetInfo, Window,
};

use super::{
    BadgeTone, contains_ignore_case, extract_domain, section_frame, status_badge,
    truncate_with_ellipsis,
};

/// Height of the compact bookmarks strip rendered below the address bar.
pub const BOOKMARKS_BAR_HEIGHT: f32 = 26.0;
const BAR_ITEM_MAX_CHARS: usize = 22;
const OVERFLOW_BUTTON_RESERVE_PX: f32 = 34.0;
const BAR_ITEM_PADDING_PX: f32 = 16.0;

/// Immutable view model for a single bookmark item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkItem {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub folder: String,
}

impl BookmarkItem {
    /// Display label falling back to the URL host or full URL when title is empty.
    #[inline]
    pub fn display_title(&self) -> &str {
        let trimmed = self.title.trim();
        if !trimmed.is_empty() {
            trimmed
        } else {
            let domain = extract_domain(&self.url);
            if !domain.is_empty() {
                domain
            } else {
                &self.url
            }
        }
    }
}

/// Typed actions emitted by [`BookmarksBar`] and [`BookmarksManagerWindow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BookmarkAction {
    Open { url: String, in_new_tab: bool },
    AddCurrentPage { folder: Option<String> },
    Rename { url: String, new_title: String },
    Remove { url: String },
    MoveToFolder { url: String, folder: String },
    ExportHtml,
    CloseManager,
}

/// Output returned by [`BookmarksBar::show`], including the panel [`Response`] so callers
/// can update `toolbar_height` from `output.response.rect.max.y`.
pub struct BookmarksBarOutput {
    pub actions: Vec<BookmarkAction>,
    pub response: Response,
}

/// Compact 26px horizontal bookmarks strip rendered below the address bar.
#[derive(Clone, Debug, Default)]
pub struct BookmarksBar {
    /// Inline rename modal triggered from a bookmark's right-click context menu: `(url, draft_title)`.
    renaming: Option<(String, String)>,
    rename_focus_requested: bool,
}

impl BookmarksBar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Render the compact 26px bookmarks strip inside a top [`Panel`].
    ///
    /// Note: in `egui` 0.38, `Panel::top(...).show(...)` takes `&mut egui::Ui` (the root `Ui`
    /// passed to `EguiGlow::run`).
    pub fn show(&mut self, ui: &mut Ui, bookmarks: &[BookmarkItem]) -> BookmarksBarOutput {
        let mut actions = Vec::new();
        let frame = Frame::new()
            .fill(ui.visuals().window_fill)
            .inner_margin(Margin::symmetric(6, 2));

        let panel_response = Panel::top("bookmarks_bar")
            .exact_size(BOOKMARKS_BAR_HEIGHT)
            .frame(frame)
            .show_separator_line(true)
            .show(ui, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    if bookmarks.is_empty() {
                        let empty_hint = if cfg!(target_os = "macos") {
                            "★ Sem favoritos — pressione ⌘D para adicionar esta página"
                        } else {
                            "★ Sem favoritos — pressione Ctrl+D para adicionar esta página"
                        };
                        ui.label(RichText::new(empty_hint).small().weak());
                        return;
                    }

                    let available_width = ui.available_width().max(0.0);
                    let spacing = ui.spacing().item_spacing.x;
                    let font_id = TextStyle::Small.resolve(ui.style());
                    let text_color = ui.visuals().text_color();

                    // Stop measuring text layouts as soon as cumulative width exceeds
                    // `available_width` so large bookmark collections stay O(visible).
                    let mut item_widths = Vec::with_capacity(bookmarks.len().min(32));
                    let mut running_width = 0.0_f32;
                    for item in bookmarks {
                        let label =
                            truncate_with_ellipsis(item.display_title(), BAR_ITEM_MAX_CHARS);
                        let width = ui
                            .painter()
                            .layout_no_wrap(label.into_owned(), font_id.clone(), text_color)
                            .size()
                            .x +
                            BAR_ITEM_PADDING_PX;
                        running_width += if item_widths.is_empty() {
                            width
                        } else {
                            spacing + width
                        };
                        item_widths.push(width);
                        if running_width > available_width {
                            break;
                        }
                    }

                    let visible_count = if item_widths.len() == bookmarks.len() &&
                        running_width <= available_width
                    {
                        bookmarks.len()
                    } else {
                        compute_visible_bookmark_count(
                            &item_widths,
                            available_width,
                            spacing,
                            OVERFLOW_BUTTON_RESERVE_PX,
                        )
                    };
                    let (visible, overflow) = bookmarks.split_at(visible_count);

                    for item in visible {
                        self.render_bar_item(ui, item, &mut actions);
                    }

                    if !overflow.is_empty() {
                        let overflow_len = overflow.len();
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (overflow_resp, _) = MenuButton::new(RichText::new("»").strong())
                                .config(
                                    MenuConfig::new()
                                        .close_behavior(PopupCloseBehavior::CloseOnClickOutside),
                                )
                                .ui(ui, |ui| {
                                    ui.set_min_width(220.0);
                                    ScrollArea::vertical()
                                        .max_height(320.0)
                                        .id_salt("bookmarks_bar_overflow_scroll")
                                        .show(ui, |ui| {
                                            for item in overflow {
                                                self.render_overflow_item(ui, item, &mut actions);
                                            }
                                        });
                                });
                            overflow_resp.widget_info(|| {
                                let mut info = WidgetInfo::new(Role::Button);
                                info.label = Some(format!("Mais favoritos ({overflow_len})"));
                                info
                            });
                            overflow_resp.on_hover_ui(|ui| {
                                ui.label(format!("Mais {overflow_len} favorito(s)"));
                            });
                        });
                    }
                });
            })
            .response;

        self.show_rename_dialog(ui.ctx(), &mut actions);

        BookmarksBarOutput {
            actions,
            response: panel_response,
        }
    }

    fn render_bar_item(
        &mut self,
        ui: &mut Ui,
        item: &BookmarkItem,
        actions: &mut Vec<BookmarkAction>,
    ) {
        let full_title = item.display_title();
        let short_label = truncate_with_ellipsis(full_title, BAR_ITEM_MAX_CHARS);
        let button = Button::new(RichText::new(short_label).small())
            .frame(false)
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(0.0, 20.0));

        let response = ui.add(button).on_hover_ui(|ui| {
            ui.label(RichText::new(full_title).strong());
            ui.label(RichText::new(&item.url).small().weak());
        });

        let command_down = ui.input(|i| i.modifiers.command);
        if response.middle_clicked() || (response.clicked() && command_down) {
            actions.push(BookmarkAction::Open {
                url: item.url.clone(),
                in_new_tab: true,
            });
        } else if response.clicked() {
            actions.push(BookmarkAction::Open {
                url: item.url.clone(),
                in_new_tab: false,
            });
        }

        response.context_menu(|ui| {
            if ui.button("Abrir em nova aba").clicked() {
                actions.push(BookmarkAction::Open {
                    url: item.url.clone(),
                    in_new_tab: true,
                });
                ui.close();
            }
            if ui.button("Renomear").clicked() {
                self.renaming = Some((item.url.clone(), full_title.to_owned()));
                self.rename_focus_requested = true;
                ui.close();
            }
            ui.separator();
            if ui.button("Remover").clicked() {
                actions.push(BookmarkAction::Remove {
                    url: item.url.clone(),
                });
                ui.close();
            }
        });
    }

    fn render_overflow_item(
        &mut self,
        ui: &mut Ui,
        item: &BookmarkItem,
        actions: &mut Vec<BookmarkAction>,
    ) {
        let full_title = item.display_title();
        let short_label = truncate_with_ellipsis(full_title, 34);
        let button = Button::new(short_label)
            .frame(false)
            .min_size(Vec2::new(200.0, 22.0));
        let response = ui.add(button).on_hover_ui(|ui| {
            ui.label(RichText::new(full_title).strong());
            ui.label(RichText::new(&item.url).small().weak());
        });

        let command_down = ui.input(|i| i.modifiers.command);
        if response.middle_clicked() || (response.clicked() && command_down) {
            actions.push(BookmarkAction::Open {
                url: item.url.clone(),
                in_new_tab: true,
            });
            ui.close();
        } else if response.clicked() {
            actions.push(BookmarkAction::Open {
                url: item.url.clone(),
                in_new_tab: false,
            });
            ui.close();
        }

        response.context_menu(|ui| {
            if ui.button("Abrir em nova aba").clicked() {
                actions.push(BookmarkAction::Open {
                    url: item.url.clone(),
                    in_new_tab: true,
                });
                ui.close();
            }
            if ui.button("Renomear").clicked() {
                self.renaming = Some((item.url.clone(), full_title.to_owned()));
                self.rename_focus_requested = true;
                ui.close();
            }
            ui.separator();
            if ui.button("Remover").clicked() {
                actions.push(BookmarkAction::Remove {
                    url: item.url.clone(),
                });
                ui.close();
            }
        });
    }

    fn show_rename_dialog(&mut self, ctx: &Context, actions: &mut Vec<BookmarkAction>) {
        let Some((url, mut draft_title)) = self.renaming.take() else {
            return;
        };

        let mut keep_open = true;
        let mut cancel = false;
        let mut commit = false;

        Window::new("Renomear favorito")
            .id(Id::unique("bookmarks_bar_rename_dialog"))
            .collapsible(false)
            .resizable(false)
            .default_width(320.0)
            .open(&mut keep_open)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(truncate_with_ellipsis(&url, 56))
                        .small()
                        .weak(),
                );
                ui.add_space(4.0);
                let input_id = Id::unique("bookmarks_bar_rename_input");
                let resp = ui.add(
                    TextEdit::singleline(&mut draft_title)
                        .id(input_id)
                        .desired_width(290.0)
                        .hint_text("Título do favorito"),
                );
                if self.rename_focus_requested {
                    resp.request_focus();
                    self.rename_focus_requested = false;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    commit = true;
                }
                if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    cancel = true;
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!draft_title.trim().is_empty(), Button::new("Salvar"))
                        .clicked()
                    {
                        commit = true;
                    }
                    if ui.button("Cancelar").clicked() {
                        cancel = true;
                    }
                });
            });
        if cancel {
            keep_open = false;
        }

        if commit {
            let trimmed = draft_title.trim().to_owned();
            if !trimmed.is_empty() {
                actions.push(BookmarkAction::Rename {
                    url,
                    new_title: trimmed,
                });
            }
        } else if keep_open {
            self.renaming = Some((url, draft_title));
        }
    }
}

/// Full `about:bookmarks` manager window with search, folder filter, inline rename,
/// folder move, delete, "Add current page", and Netscape HTML export.
#[derive(Clone, Debug, Default)]
pub struct BookmarksManagerWindow {
    pub search_query: String,
    pub selected_folder: Option<String>,
    /// Currently edited bookmark row: `(url, draft_title)`.
    editing: Option<(String, String)>,
    edit_focus_requested: bool,
    /// Currently moving bookmark row to another folder: `(url, draft_folder)`.
    moving_folder: Option<(String, String)>,
    move_focus_requested: bool,
}

impl BookmarksManagerWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Show the `about:bookmarks` window.
    ///
    /// `current_page` optionally carries `(url, title)` of the active tab so the user can
    /// bookmark it directly from the manager.
    pub fn show(
        &mut self,
        ctx: &Context,
        open: &mut bool,
        bookmarks: &[BookmarkItem],
        current_page: Option<(&str, &str)>,
    ) -> Vec<BookmarkAction> {
        let mut actions = Vec::new();
        if !*open {
            return actions;
        }

        let folders = collect_distinct_folders(bookmarks);
        if let Some(selected) = &self.selected_folder &&
            !folders.iter().any(|folder| folder == selected)
        {
            self.selected_folder = None;
        }

        let mut window_open = *open;
        Window::new("Favoritos")
            .id(Id::unique("bookmarks_manager_window"))
            .open(&mut window_open)
            .collapsible(false)
            .default_size(Vec2::new(620.0, 460.0))
            .min_size(Vec2::new(420.0, 300.0))
            .show(ctx, |ui| {
                // Top controls row: search + folder filter
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.search_query)
                            .desired_width(220.0)
                            .hint_text("Buscar favoritos por título ou URL..."),
                    );
                    if !self.search_query.is_empty() && ui.small_button("×").clicked() {
                        self.search_query.clear();
                    }

                    ui.add_space(6.0);
                    let selected_label =
                        self.selected_folder.as_deref().unwrap_or("Todas as pastas");
                    ComboBox::from_id_salt("bookmarks_folder_filter")
                        .selected_text(selected_label)
                        .width(150.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.selected_folder, None, "Todas as pastas");
                            for folder in &folders {
                                ui.selectable_value(
                                    &mut self.selected_folder,
                                    Some(folder.clone()),
                                    folder,
                                );
                            }
                        });
                });

                ui.add_space(6.0);

                // Action toolbar: Add current page + Export HTML + counter
                Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        let can_add_current =
                            current_page.is_some_and(|(url, _)| !url.trim().is_empty());
                        let add_button = ui
                            .add_enabled(can_add_current, Button::new("★ Adicionar página atual"))
                            .on_hover_ui(|ui| {
                                ui.label(
                                    current_page
                                        .map(|(url, _)| url)
                                        .unwrap_or("Nenhuma página ativa"),
                                );
                            });
                        if add_button.clicked() {
                            actions.push(BookmarkAction::AddCurrentPage {
                                folder: self.selected_folder.clone(),
                            });
                        }

                        if ui
                            .button("Exportar HTML")
                            .on_hover_text("Exportar todos os favoritos em formato Netscape HTML")
                            .clicked()
                        {
                            actions.push(BookmarkAction::ExportHtml);
                        }
                    },
                    |ui| {
                        status_badge(
                            ui,
                            &format!("{} favorito(s)", bookmarks.len()),
                            BadgeTone::Neutral,
                        );
                    },
                );

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                let filtered = filter_bookmarks(
                    bookmarks,
                    &self.search_query,
                    self.selected_folder.as_deref(),
                );

                if filtered.is_empty() {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        let empty_msg = if bookmarks.is_empty() {
                            "Nenhum favorito salvo ainda."
                        } else {
                            "Nenhum favorito corresponde à busca ou pasta selecionada."
                        };
                        ui.label(RichText::new(empty_msg).weak());
                    });
                    return;
                }

                ScrollArea::vertical()
                    .id_salt("bookmarks_manager_list")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for item in filtered {
                            ui.push_id(item.id, |ui| {
                                self.render_manager_row(ui, item, &folders, &mut actions);
                            });
                            ui.add_space(4.0);
                        }
                    });
            });

        if !window_open {
            *open = false;
            self.editing = None;
            self.moving_folder = None;
            actions.push(BookmarkAction::CloseManager);
        }

        actions
    }

    fn render_manager_row(
        &mut self,
        ui: &mut Ui,
        item: &BookmarkItem,
        folders: &[String],
        actions: &mut Vec<BookmarkAction>,
    ) {
        let is_editing = self
            .editing
            .as_ref()
            .is_some_and(|(editing_url, _)| editing_url == &item.url);
        let is_moving = self
            .moving_folder
            .as_ref()
            .is_some_and(|(moving_url, _)| moving_url == &item.url);

        section_frame(ui).show(ui, |ui| {
            if is_editing {
                if let Some((url, mut draft)) = self.editing.take() {
                    let mut commit = false;
                    let mut cancel = false;

                    ui.horizontal(|ui| {
                        let edit_resp = ui.add(
                            TextEdit::singleline(&mut draft)
                                .desired_width((ui.available_width() - 150.0).max(160.0))
                                .hint_text("Novo título"),
                        );
                        if self.edit_focus_requested {
                            edit_resp.request_focus();
                            self.edit_focus_requested = false;
                        }
                        if edit_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            commit = true;
                        }
                        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                            cancel = true;
                        }
                        if ui
                            .add_enabled(!draft.trim().is_empty(), Button::new("Salvar"))
                            .clicked()
                        {
                            commit = true;
                        }
                        if ui.button("Cancelar").clicked() {
                            cancel = true;
                        }
                    });
                    ui.label(RichText::new(&url).small().weak());

                    if commit {
                        let trimmed = draft.trim().to_owned();
                        if !trimmed.is_empty() {
                            actions.push(BookmarkAction::Rename {
                                url,
                                new_title: trimmed,
                            });
                        }
                    } else if !cancel {
                        self.editing = Some((url, draft));
                    }
                }
                return;
            }

            if is_moving {
                if let Some((url, mut draft_folder)) = self.moving_folder.take() {
                    let mut commit = false;
                    let mut cancel = false;

                    ui.horizontal_wrapped(|ui| {
                        let edit_resp = ui.add(
                            TextEdit::singleline(&mut draft_folder)
                                .desired_width(180.0)
                                .hint_text("Nome da pasta"),
                        );
                        if self.move_focus_requested {
                            edit_resp.request_focus();
                            self.move_focus_requested = false;
                        }
                        if edit_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            commit = true;
                        }
                        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                            cancel = true;
                        }

                        if !folders.is_empty() {
                            ComboBox::from_id_salt(("bookmark_move_folder_pick", item.id))
                                .selected_text("Pastas existentes")
                                .width(130.0)
                                .show_ui(ui, |ui| {
                                    for folder in folders {
                                        if ui
                                            .selectable_label(
                                                draft_folder.trim() == folder.as_str(),
                                                folder.as_str(),
                                            )
                                            .clicked()
                                        {
                                            draft_folder = folder.clone();
                                        }
                                    }
                                });
                        }

                        if ui
                            .add_enabled(!draft_folder.trim().is_empty(), Button::new("Mover"))
                            .clicked()
                        {
                            commit = true;
                        }
                        if ui.button("Cancelar").clicked() {
                            cancel = true;
                        }
                    });
                    ui.label(RichText::new(&url).small().weak());

                    if commit {
                        let trimmed = draft_folder.trim().to_owned();
                        if !trimmed.is_empty() {
                            actions.push(BookmarkAction::MoveToFolder {
                                url,
                                folder: trimmed,
                            });
                        }
                    } else if !cancel {
                        self.moving_folder = Some((url, draft_folder));
                    }
                }
                return;
            }

            let full_title = item.display_title();
            let (left_action, right_action) = Sides::new().shrink_left().truncate().show(
                ui,
                |ui| {
                    let mut action = None;
                    ui.vertical(|ui| {
                        let title_btn = ui
                            .add(
                                Button::new(
                                    RichText::new(truncate_with_ellipsis(&full_title, 48)).strong(),
                                )
                                .frame(false)
                                .truncate(),
                            )
                            .on_hover_text(&item.url);

                        let cmd = ui.input(|i| i.modifiers.command);
                        if title_btn.middle_clicked() || (title_btn.clicked() && cmd) {
                            action = Some(BookmarkAction::Open {
                                url: item.url.clone(),
                                in_new_tab: true,
                            });
                        } else if title_btn.clicked() {
                            action = Some(BookmarkAction::Open {
                                url: item.url.clone(),
                                in_new_tab: false,
                            });
                        }

                        ui.horizontal(|ui| {
                            if !item.folder.trim().is_empty() {
                                status_badge(ui, item.folder.trim(), BadgeTone::Accent);
                            }
                            ui.add(
                                Label::new(
                                    RichText::new(truncate_with_ellipsis(&item.url, 64))
                                        .small()
                                        .weak(),
                                )
                                .truncate(),
                            );
                        });
                    });
                    action
                },
                |ui| {
                    let mut action = None;
                    let remove_btn = ui
                        .small_button("Remover")
                        .on_hover_text("Remover este favorito");
                    if remove_btn.clicked() {
                        action = Some(BookmarkAction::Remove {
                            url: item.url.clone(),
                        });
                    }

                    if ui.small_button("Renomear").clicked() {
                        self.editing = Some((item.url.clone(), full_title.to_owned()));
                        self.moving_folder = None;
                        self.edit_focus_requested = true;
                    }

                    if ui
                        .small_button("Pasta")
                        .on_hover_text("Mover para outra pasta")
                        .clicked()
                    {
                        self.moving_folder = Some((item.url.clone(), item.folder.clone()));
                        self.editing = None;
                        self.move_focus_requested = true;
                    }

                    if ui
                        .small_button("Nova aba")
                        .on_hover_text("Abrir em nova aba")
                        .clicked()
                    {
                        action = Some(BookmarkAction::Open {
                            url: item.url.clone(),
                            in_new_tab: true,
                        });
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
    }
}

/// Compute how many bookmarks fit inline on the bar before reserving space for the `»` overflow button.
pub(crate) fn compute_visible_bookmark_count(
    item_widths: &[f32],
    available_width: f32,
    spacing: f32,
    overflow_reserve: f32,
) -> usize {
    if item_widths.is_empty() {
        return 0;
    }

    let total_width: f32 =
        item_widths.iter().sum::<f32>() + spacing * item_widths.len().saturating_sub(1) as f32;
    if total_width <= available_width {
        return item_widths.len();
    }

    let budget = (available_width - overflow_reserve).max(0.0);
    let mut used = 0.0;
    let mut count = 0;
    for &width in item_widths {
        let extra = if count == 0 { width } else { spacing + width };
        if used + extra <= budget {
            used += extra;
            count += 1;
        } else {
            break;
        }
    }
    count
}

fn collect_distinct_folders(bookmarks: &[BookmarkItem]) -> Vec<String> {
    let set: BTreeSet<String> = bookmarks
        .iter()
        .map(|item| item.folder.trim().to_owned())
        .filter(|folder| !folder.is_empty())
        .collect();
    set.into_iter().collect()
}

pub(crate) fn filter_bookmarks<'a>(
    bookmarks: &'a [BookmarkItem],
    query: &str,
    folder_filter: Option<&str>,
) -> Vec<&'a BookmarkItem> {
    let needle = query.trim().to_lowercase();
    bookmarks
        .iter()
        .filter(|item| {
            if let Some(folder) = folder_filter &&
                item.folder.trim() != folder
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            contains_ignore_case(&item.title, &needle) ||
                contains_ignore_case(&item.url, &needle) ||
                contains_ignore_case(&item.folder, &needle)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bookmarks() -> Vec<BookmarkItem> {
        vec![
            BookmarkItem {
                id: 1,
                url: "https://servo.org".to_owned(),
                title: "Servo Engine".to_owned(),
                folder: "Dev".to_owned(),
            },
            BookmarkItem {
                id: 2,
                url: "https://www.rust-lang.org".to_owned(),
                title: String::new(),
                folder: "Dev".to_owned(),
            },
            BookmarkItem {
                id: 3,
                url: "https://alugue.io".to_owned(),
                title: "Alugue.io".to_owned(),
                folder: "Trabalho".to_owned(),
            },
        ]
    }

    #[test]
    fn visible_count_fits_all_or_reserves_overflow_button() {
        let widths = [80.0, 90.0, 70.0];
        // Fits completely: 80 + 4 + 90 + 4 + 70 = 248
        assert_eq!(compute_visible_bookmark_count(&widths, 250.0, 4.0, 34.0), 3);
        // Does not fit all -> budget = 220 - 34 = 186 -> 80 + 4 + 90 = 174 fits 2 items
        assert_eq!(compute_visible_bookmark_count(&widths, 220.0, 4.0, 34.0), 2);
        // Very narrow -> 0 inline, all in overflow
        assert_eq!(compute_visible_bookmark_count(&widths, 50.0, 4.0, 34.0), 0);
    }

    #[test]
    fn filter_bookmarks_by_query_and_folder() {
        let list = sample_bookmarks();
        assert_eq!(filter_bookmarks(&list, "", None).len(), 3);
        assert_eq!(filter_bookmarks(&list, "", Some("Dev")).len(), 2);
        assert_eq!(filter_bookmarks(&list, "alugue", None).len(), 1);
        assert_eq!(filter_bookmarks(&list, "alugue", Some("Dev")).len(), 0);
    }

    #[test]
    fn display_title_falls_back_to_domain() {
        let list = sample_bookmarks();
        assert_eq!(list[0].display_title(), "Servo Engine");
        assert_eq!(list[1].display_title(), "rust-lang.org");
    }
}
