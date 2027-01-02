/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` floating Find-in-Page bar (`Cmd+F` / `Ctrl+F`).

use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Align, Align2, Area, Button, Context, CornerRadius, EventFilter, Frame, Id, Key, Layout,
    Margin, Modifiers, Order, Popup, Pos2, Rect, RichText, Role, TextEdit, Vec2, WidgetInfo,
};

use super::danger_color;

/// Typed actions emitted by [`FindBar`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindAction {
    QueryChanged { query: String, case_sensitive: bool },
    FindNext,
    FindPrevious,
    Close,
}

/// Sleek top-right floating Find-in-Page bar anchored over the active webview viewport.
#[derive(Clone, Debug, Default)]
pub struct FindBar {
    pub open: bool,
    pub query: String,
    pub case_sensitive: bool,
    /// 1-based index of the active match, or `0` when there are no matches.
    pub active_match: usize,
    pub total_matches: usize,
    focus_requested: bool,
}

impl FindBar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open the find bar and request keyboard focus (selecting any existing query text).
    pub fn open(&mut self) {
        self.open = true;
        self.focus_requested = true;
    }

    /// Open the find bar pre-populated with `query` and focus the text field.
    pub fn open_with_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.open = true;
        self.focus_requested = true;
    }

    /// Close the find bar and clear pending focus requests.
    pub fn close(&mut self) {
        self.open = false;
        self.focus_requested = false;
    }

    /// Update the live match counter reported by the active `WebView`.
    pub fn set_matches(&mut self, active_match: usize, total_matches: usize) {
        self.total_matches = total_matches;
        self.active_match = if total_matches == 0 {
            0
        } else {
            active_match.clamp(1, total_matches)
        };
    }

    /// Format the match counter string (`"3 / 12"`, `"0 matches"`, or empty when query is empty).
    pub fn format_match_counter(&self) -> String {
        format_match_counter(&self.query, self.active_match, self.total_matches)
    }

    /// Render the floating top-right find bar inside `webview_rect`.
    pub fn show(&mut self, ctx: &Context, webview_rect: Rect) -> Vec<FindAction> {
        let mut actions = Vec::new();
        if !self.open {
            return actions;
        }

        let input_id = Id::unique("find_bar_input");
        let had_focus = ctx.memory(|memory| memory.has_focus(input_id));

        // Gate Escape so FindBar never steals Esc from active modals (`dialog.rs`), popups,
        // combo boxes, context menus, or other focused widgets (e.g. Omnibox / rename dialogs).
        let no_modal_or_popup =
            ctx.memory(|memory| memory.top_modal_layer().is_none()) && !Popup::is_any_open(ctx);
        let can_handle_escape =
            no_modal_or_popup && (had_focus || ctx.memory(|memory| memory.focused().is_none()));
        if can_handle_escape
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.close();
            actions.push(FindAction::Close);
            return actions;
        }

        // Intercept Shift+Enter and Enter whenever the search input is focused so pressing
        // Enter keeps keyboard focus inside the find bar (even when the query is empty),
        // emitting FindNext/FindPrevious only when the query is non-empty.
        let mut keyboard_nav = None;
        let mut enter_consumed = false;
        if had_focus {
            let shift_enter =
                ctx.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::Enter));
            if shift_enter {
                enter_consumed = true;
                if !self.query.is_empty() {
                    keyboard_nav = Some(FindAction::FindPrevious);
                }
            } else if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                enter_consumed = true;
                if !self.query.is_empty() {
                    keyboard_nav = Some(FindAction::FindNext);
                }
            }
        }

        let anchor_pos = Pos2::new(webview_rect.right() - 12.0, webview_rect.top() + 8.0);
        let style = ctx.global_style();
        let frame = Frame::popup(&style)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(8, 6));

        Area::new(Id::unique("find_in_page_bar"))
            .order(Order::Foreground)
            .fixed_pos(anchor_pos)
            .pivot(Align2::RIGHT_TOP)
            .constrain_to(webview_rect)
            .show(ctx, |ui| {
                frame.show(ui, |ui| {
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        let find_event_filter = EventFilter {
                            escape: true,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            ..Default::default()
                        };
                        let text_resp = ui.add(
                            TextEdit::singleline(&mut self.query)
                                .id(input_id)
                                .event_filter(find_event_filter)
                                .desired_width(196.0)
                                .hint_text("Buscar na página..."),
                        );
                        if text_resp.has_focus() {
                            ui.ctx().memory_mut(|memory| {
                                memory.set_focus_lock_filter(text_resp.id, find_event_filter);
                            });
                        }

                        if self.focus_requested {
                            text_resp.request_focus();
                            if let Some(mut state) = TextEditState::load(ui.ctx(), input_id) {
                                let char_count = self.query.chars().count();
                                state.cursor.set_char_range(Some(CCursorRange::two(
                                    CCursor::new(0),
                                    CCursor::new(char_count),
                                )));
                                state.store(ui.ctx(), input_id);
                            }
                            self.focus_requested = false;
                        }

                        if text_resp.changed() {
                            if self.query.is_empty() {
                                self.active_match = 0;
                                self.total_matches = 0;
                            }
                            actions.push(FindAction::QueryChanged {
                                query: self.query.clone(),
                                case_sensitive: self.case_sensitive,
                            });
                        }

                        if let Some(nav_action) = keyboard_nav.take() {
                            actions.push(nav_action);
                            text_resp.request_focus();
                        } else if enter_consumed {
                            text_resp.request_focus();
                        } else if text_resp.lost_focus() {
                            let (enter, shift) = ui.input(|input| {
                                (input.key_pressed(Key::Enter), input.modifiers.shift)
                            });
                            if enter {
                                if !self.query.is_empty() {
                                    actions.push(if shift {
                                        FindAction::FindPrevious
                                    } else {
                                        FindAction::FindNext
                                    });
                                }
                                text_resp.request_focus();
                            }
                        }

                        // Match counter ("3 / 12" or "0 matches")
                        let counter = self.format_match_counter();
                        if !counter.is_empty() {
                            let counter_text = if self.total_matches == 0 {
                                RichText::new(counter)
                                    .small()
                                    .color(danger_color(ui.visuals()))
                            } else {
                                RichText::new(counter).small().weak()
                            };
                            ui.add_space(2.0);
                            ui.label(counter_text);
                            ui.add_space(2.0);
                        }

                        // Case-sensitive Aa toggle
                        let case_btn = ui
                            .add(
                                Button::selectable(
                                    self.case_sensitive,
                                    RichText::new("Aa").small(),
                                )
                                .min_size(Vec2::new(24.0, 22.0)),
                            )
                            .on_hover_text("Diferenciar maiúsculas e minúsculas");
                        case_btn.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some("Diferenciar maiúsculas e minúsculas".to_owned());
                            info.selected = Some(self.case_sensitive);
                            info
                        });
                        if case_btn.clicked() {
                            self.case_sensitive = !self.case_sensitive;
                            actions.push(FindAction::QueryChanged {
                                query: self.query.clone(),
                                case_sensitive: self.case_sensitive,
                            });
                        }

                        let has_query = !self.query.is_empty();

                        // Previous match (↑)
                        let prev_btn = ui
                            .add_enabled(
                                has_query,
                                Button::new("↑")
                                    .frame(false)
                                    .min_size(Vec2::new(22.0, 22.0)),
                            )
                            .on_hover_text("Resultado anterior (Shift+Enter)");
                        prev_btn.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some("Resultado anterior".to_owned());
                            info
                        });
                        if prev_btn.clicked() {
                            actions.push(FindAction::FindPrevious);
                        }

                        // Next match (↓)
                        let next_btn = ui
                            .add_enabled(
                                has_query,
                                Button::new("↓")
                                    .frame(false)
                                    .min_size(Vec2::new(22.0, 22.0)),
                            )
                            .on_hover_text("Próximo resultado (Enter)");
                        next_btn.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some("Próximo resultado".to_owned());
                            info
                        });
                        if next_btn.clicked() {
                            actions.push(FindAction::FindNext);
                        }

                        // Close (×)
                        let close_btn = ui
                            .add(
                                Button::new("×")
                                    .frame(false)
                                    .min_size(Vec2::new(22.0, 22.0)),
                            )
                            .on_hover_text("Fechar busca (Esc)");
                        close_btn.widget_info(|| {
                            let mut info = WidgetInfo::new(Role::Button);
                            info.label = Some("Fechar busca na página".to_owned());
                            info
                        });
                        if close_btn.clicked() {
                            self.close();
                            actions.push(FindAction::Close);
                        }
                    });
                });
            });

        actions
    }
}

pub(crate) fn format_match_counter(
    query: &str,
    active_match: usize,
    total_matches: usize,
) -> String {
    if query.is_empty() {
        String::new()
    } else if total_matches == 0 {
        "0 matches".to_owned()
    } else {
        format!(
            "{} / {}",
            active_match.clamp(1, total_matches),
            total_matches
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_counter_formatting() {
        assert_eq!(format_match_counter("", 0, 0), "");
        assert_eq!(format_match_counter("servo", 0, 0), "0 matches");
        assert_eq!(format_match_counter("servo", 3, 12), "3 / 12");
        assert_eq!(format_match_counter("servo", 0, 5), "1 / 5");
        assert_eq!(format_match_counter("servo", 99, 5), "5 / 5");
    }

    #[test]
    fn open_and_close_state_transitions() {
        let mut bar = FindBar::new();
        assert!(!bar.open);
        bar.open_with_query("rust");
        assert!(bar.open);
        assert_eq!(bar.query, "rust");
        bar.set_matches(2, 7);
        assert_eq!(bar.format_match_counter(), "2 / 7");
        bar.close();
        assert!(!bar.open);
    }
}
