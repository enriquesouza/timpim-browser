/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Omnibox autocomplete dropdown positioned below the location `TextEdit`.

use egui::{
    Align, Area, Color32, Context, CornerRadius, Frame, Id, Key, Label, Layout, Margin, Modifiers,
    Order, Pos2, Rect, RichText, Role, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo,
};

use super::{extract_domain, truncate_with_ellipsis, warning_color};

/// Maximum number of ranked suggestions displayed simultaneously in the omnibox popup.
pub const MAX_OMNIBOX_SUGGESTIONS: usize = 8;

/// Origin category for an omnibox suggestion row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    Bookmark,
    History,
    Search,
}

impl SuggestionKind {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Bookmark => "★",
            Self::History => "◷",
            Self::Search => "🔍",
        }
    }

    pub fn accessible_prefix(self) -> &'static str {
        match self {
            Self::Bookmark => "Favorito",
            Self::History => "Histórico",
            Self::Search => "Buscar",
        }
    }
}

/// Immutable view model for a single omnibox suggestion row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmniboxSuggestionItem {
    pub kind: SuggestionKind,
    pub title: String,
    pub url: String,
    pub subtitle: Option<String>,
}

/// Typed actions emitted by [`OmniboxDropdown`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OmniboxAction {
    Select {
        url: String,
        title: String,
        kind: SuggestionKind,
        in_new_tab: bool,
    },
    Dismiss,
}

/// Floating autocomplete dropdown rendered directly beneath the address bar `TextEdit`.
#[derive(Clone, Debug, Default)]
pub struct OmniboxDropdown {
    pub open: bool,
    pub selected_index: Option<usize>,
}

impl OmniboxDropdown {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open the dropdown and reset selection highlight.
    pub fn open(&mut self) {
        self.open = true;
        self.selected_index = None;
    }

    /// Close the dropdown and clear selection highlight.
    pub fn dismiss(&mut self) {
        self.open = false;
        self.selected_index = None;
    }

    /// Optional pre-`TextEdit` keyboard interceptor for `ArrowDown`, `ArrowUp`, `Escape`, and
    /// `Enter` (when a suggestion is highlighted). Calling this before rendering the location
    /// `TextEdit` prevents arrow keys from moving the text cursor and suppresses duplicate
    /// navigation on `Enter`.
    ///
    /// Callers should also set `EventFilter { escape: true, .. }` on the location `TextEdit`
    /// while the dropdown is open, although `Escape` is handled whenever `self.open` even if
    /// `egui`'s `Memory::begin_pass` already cleared `TextEdit` focus.
    pub fn handle_keyboard(
        &mut self,
        ctx: &Context,
        location_has_focus: bool,
        suggestions: &[OmniboxSuggestionItem],
    ) -> Option<OmniboxAction> {
        if !self.open {
            return None;
        }

        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            self.dismiss();
            return Some(OmniboxAction::Dismiss);
        }

        let count = suggestions.len().min(MAX_OMNIBOX_SUGGESTIONS);
        if !location_has_focus || count == 0 {
            return None;
        }

        // Clamp stale selection index if suggestions shrank.
        if let Some(idx) = self.selected_index
            && idx >= count
        {
            self.selected_index = Some(count - 1);
        }

        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            self.selected_index = step_selection_down(self.selected_index, count);
            return None;
        }

        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            self.selected_index = step_selection_up(self.selected_index, count);
            return None;
        }

        if let Some(idx) = self.selected_index {
            let cmd_enter =
                ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Enter));
            let plain_enter =
                !cmd_enter && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
            if cmd_enter || plain_enter {
                let item = &suggestions[idx];
                let action = OmniboxAction::Select {
                    url: item.url.clone(),
                    title: item.title.clone(),
                    kind: item.kind,
                    in_new_tab: cmd_enter,
                };
                self.dismiss();
                return Some(action);
            }
        }

        None
    }

    /// Render the floating dropdown directly under `anchor_rect` (the location `TextEdit` rect).
    ///
    /// Also processes keyboard navigation if [`Self::handle_keyboard`] was not already invoked
    /// earlier in the frame.
    pub fn show(
        &mut self,
        ctx: &Context,
        anchor_rect: Rect,
        location_has_focus: bool,
        suggestions: &[OmniboxSuggestionItem],
    ) -> Vec<OmniboxAction> {
        let mut actions = Vec::new();
        if !self.open {
            return actions;
        }

        let visible = &suggestions[..suggestions.len().min(MAX_OMNIBOX_SUGGESTIONS)];

        if let Some(action) = self.handle_keyboard(ctx, location_has_focus, visible) {
            actions.push(action);
            if !self.open {
                return actions;
            }
        }

        if visible.is_empty() {
            if !location_has_focus {
                self.dismiss();
                actions.push(OmniboxAction::Dismiss);
            }
            return actions;
        }

        let dropdown_width = anchor_rect.width().max(280.0);
        let dropdown_pos = Pos2::new(anchor_rect.left(), anchor_rect.bottom() + 4.0);
        let style = ctx.global_style();
        let frame = Frame::popup(&style)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(4, 4));

        let area_response = Area::new(Id::unique("omnibox_suggestions_dropdown"))
            .order(Order::Foreground)
            .fixed_pos(dropdown_pos)
            .constrain(true)
            .show(ctx, |ui| {
                frame.show(ui, |ui| {
                    ui.set_width(dropdown_width - 8.0);
                    ui.spacing_mut().item_spacing.y = 2.0;

                    for (index, item) in visible.iter().enumerate() {
                        let is_selected = self.selected_index == Some(index);
                        if let Some(clicked_action) = render_suggestion_row(
                            ui,
                            index,
                            item,
                            is_selected,
                            dropdown_width - 8.0,
                        ) {
                            actions.push(clicked_action);
                            self.dismiss();
                        }
                    }
                });
            })
            .response;

        // Dismiss on click outside both the address bar and the dropdown popup, or when the
        // address bar no longer has focus and the pointer is neither hovering nor pressing inside
        // the dropdown (so clicking a suggestion row completes before dismissal, while Tab / raw
        // Enter / focus loss closes the popup cleanly).
        if self.open && actions.is_empty() {
            let should_dismiss = ctx.input(|input| {
                let clicked_outside = input.pointer.any_pressed()
                    && input.pointer.interact_pos().is_some_and(|pos| {
                        !anchor_rect.contains(pos) && !area_response.rect.contains(pos)
                    });
                if clicked_outside {
                    return true;
                }
                if location_has_focus {
                    return false;
                }
                let pointer_over_dropdown = input
                    .pointer
                    .hover_pos()
                    .is_some_and(|pos| area_response.rect.contains(pos));
                let pointer_pressing_dropdown = (input.pointer.any_down()
                    || input.pointer.any_pressed())
                    && input
                        .pointer
                        .interact_pos()
                        .or_else(|| input.pointer.press_origin())
                        .is_some_and(|pos| area_response.rect.contains(pos));
                !pointer_over_dropdown && !pointer_pressing_dropdown
            });
            if should_dismiss {
                self.dismiss();
                actions.push(OmniboxAction::Dismiss);
            }
        }

        actions
    }
}

fn render_suggestion_row(
    ui: &mut Ui,
    index: usize,
    item: &OmniboxSuggestionItem,
    is_selected: bool,
    row_width: f32,
) -> Option<OmniboxAction> {
    let row_height = 30.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(row_width, row_height), Sense::click());

    let primary_label = if !item.title.trim().is_empty() {
        item.title.trim()
    } else {
        item.url.as_str()
    };
    response.widget_info(|| {
        let mut info = WidgetInfo::new(Role::ListBoxOption);
        info.label = Some(format!(
            "{}: {}",
            item.kind.accessible_prefix(),
            primary_label
        ));
        info.selected = Some(is_selected);
        info
    });

    let visuals = ui.visuals();
    let is_hovered = response.hovered();
    let bg_fill = if is_selected {
        visuals.selection.bg_fill
    } else if is_hovered {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };

    if bg_fill != Color32::TRANSPARENT {
        let stroke = if is_selected {
            visuals.selection.stroke
        } else {
            Stroke::NONE
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(5),
            bg_fill,
            stroke,
            StrokeKind::Inside,
        );
    }

    let inner_rect = rect.shrink2(Vec2::new(8.0, 3.0));
    let mut child_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner_rect)
            .id_salt(("omnibox_row", index))
            .layout(Layout::left_to_right(Align::Center)),
    );
    child_ui.style_mut().interaction.selectable_labels = false;

    let selected_fg = child_ui.visuals().selection.stroke.color;
    let icon_color = if is_selected {
        selected_fg
    } else {
        match item.kind {
            SuggestionKind::Bookmark => warning_color(child_ui.visuals()),
            SuggestionKind::History | SuggestionKind::Search => {
                child_ui.visuals().weak_text_color()
            },
        }
    };
    child_ui.add(Label::new(RichText::new(item.kind.icon()).color(icon_color)).selectable(false));
    child_ui.add_space(4.0);

    let primary_text = truncate_with_ellipsis(primary_label, 46);
    let primary_color = if is_selected {
        selected_fg
    } else {
        child_ui.visuals().strong_text_color()
    };
    child_ui.add(
        Label::new(RichText::new(primary_text).strong().color(primary_color)).selectable(false),
    );

    let secondary = item
        .subtitle
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match item.kind {
            SuggestionKind::Search => "Pesquisar".to_owned(),
            SuggestionKind::Bookmark | SuggestionKind::History => extract_domain(&item.url),
        });

    if !secondary.is_empty() {
        let dash = if is_selected {
            RichText::new("—").small().color(selected_fg)
        } else {
            RichText::new("—").small().weak()
        };
        let secondary_text = truncate_with_ellipsis(&secondary, 36);
        let secondary_rich = if is_selected {
            RichText::new(secondary_text).small().color(selected_fg)
        } else {
            RichText::new(secondary_text).small().weak()
        };
        child_ui.add(Label::new(dash).selectable(false));
        child_ui.add(Label::new(secondary_rich).selectable(false));
    }

    let cmd = ui.input(|input| input.modifiers.command);
    if response.middle_clicked() || (response.clicked() && cmd) {
        Some(OmniboxAction::Select {
            url: item.url.clone(),
            title: item.title.clone(),
            kind: item.kind,
            in_new_tab: true,
        })
    } else if response.clicked() {
        Some(OmniboxAction::Select {
            url: item.url.clone(),
            title: item.title.clone(),
            kind: item.kind,
            in_new_tab: false,
        })
    } else {
        None
    }
}

/// Move highlight downward with wrap-around across `0..count`.
pub(crate) fn step_selection_down(current: Option<usize>, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match current {
        None => Some(0),
        Some(index) => Some((index + 1) % count),
    }
}

/// Move highlight upward with wrap-around across `0..count`.
pub(crate) fn step_selection_up(current: Option<usize>, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match current {
        None => Some(count - 1),
        Some(0) => Some(count - 1),
        Some(index) => Some(index - 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_navigation_wraps_cleanly() {
        assert_eq!(step_selection_down(None, 0), None);
        assert_eq!(step_selection_up(None, 0), None);

        assert_eq!(step_selection_down(None, 3), Some(0));
        assert_eq!(step_selection_down(Some(0), 3), Some(1));
        assert_eq!(step_selection_down(Some(2), 3), Some(0));

        assert_eq!(step_selection_up(None, 3), Some(2));
        assert_eq!(step_selection_up(Some(2), 3), Some(1));
        assert_eq!(step_selection_up(Some(0), 3), Some(2));
    }

    #[test]
    fn suggestion_kind_icons_are_non_empty() {
        assert_eq!(SuggestionKind::Bookmark.icon(), "★");
        assert_eq!(SuggestionKind::History.icon(), "◷");
        assert_eq!(SuggestionKind::Search.icon(), "🔍");
    }
}
