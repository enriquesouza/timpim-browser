/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` browser chrome panels for `timpim`.
//!
//! Every panel is completely self-contained, consuming immutable view models and returning
//! typed action enums so `gui.rs` and `running_app_state.rs` can wire them without circular
//! dependencies.

pub mod ai_panel;
pub mod bookmarks_bar;
pub mod downloads_panel;
pub mod extensions_panel;
pub mod find_bar;
pub mod history_panel;
pub mod omnibox;
pub mod settings_panel;

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

use egui::{
    Color32, CornerRadius, Frame, Margin, Pos2, RichText, Role, Sense, Stroke, StrokeKind, Ui,
    Vec2, Visuals, WidgetInfo,
};

pub use self::ai_panel::{
    AiActiveTabBadge, AiChatMessage, AiChatRole, AiConnectionStatus, AiEnvironmentChoice,
    AiPanelAction, AiPendingRemoteApproval, AiSidebarPanel, AiSidebarState,
};
pub use self::bookmarks_bar::{
    BookmarkAction, BookmarkItem, BookmarksBar, BookmarksBarOutput, BookmarksManagerWindow,
};
pub use self::downloads_panel::{
    DownloadAction, DownloadEntry, DownloadStatus, DownloadsPanel, download_toolbar_badge,
};
pub use self::extensions_panel::{
    ExtensionAction, ExtensionItem, ExtensionKindView, ExtensionsPanel,
};
pub use self::find_bar::{FindAction, FindBar};
pub use self::history_panel::{
    ClearHistoryRange, HistoryAction, HistoryDayGroup, HistoryItem, HistoryPanel,
};
pub use self::omnibox::{OmniboxAction, OmniboxDropdown, OmniboxSuggestionItem, SuggestionKind};
pub use self::settings_panel::{
    SearchEngineChoice, SettingsAction, SettingsPanel, SettingsTab, SettingsViewModel,
    StartupBehaviorChoice, UpdateStateView,
};

/// Unified action enum aggregating actions emitted by every browser chrome panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelAction {
    Ai(AiPanelAction),
    Bookmark(BookmarkAction),
    History(HistoryAction),
    Download(DownloadAction),
    Find(FindAction),
    Settings(SettingsAction),
    Extension(ExtensionAction),
    Omnibox(OmniboxAction),
}

impl From<AiPanelAction> for PanelAction {
    fn from(action: AiPanelAction) -> Self {
        Self::Ai(action)
    }
}

impl From<BookmarkAction> for PanelAction {
    fn from(action: BookmarkAction) -> Self {
        Self::Bookmark(action)
    }
}

impl From<HistoryAction> for PanelAction {
    fn from(action: HistoryAction) -> Self {
        Self::History(action)
    }
}

impl From<DownloadAction> for PanelAction {
    fn from(action: DownloadAction) -> Self {
        Self::Download(action)
    }
}

impl From<FindAction> for PanelAction {
    fn from(action: FindAction) -> Self {
        Self::Find(action)
    }
}

impl From<SettingsAction> for PanelAction {
    fn from(action: SettingsAction) -> Self {
        Self::Settings(action)
    }
}

impl From<ExtensionAction> for PanelAction {
    fn from(action: ExtensionAction) -> Self {
        Self::Extension(action)
    }
}

impl From<OmniboxAction> for PanelAction {
    fn from(action: OmniboxAction) -> Self {
        Self::Omnibox(action)
    }
}

/// Returns `true` when `pos` lies over any floating `egui` chrome layer (`Window`, `Area`,
/// `Popup`, `ComboBox`, or context menu) above `Order::Background`.
///
/// Excluding `Order::Background` avoids `egui 0.38`'s `root_ui_available_rect` background-layer
/// hit-test bug when deciding whether pointer/scroll events belong to floating chrome or to the
/// underlying `WebView`.
#[allow(dead_code)]
pub fn is_pointer_over_floating_chrome(ctx: &egui::Context, pos: egui::Pos2) -> bool {
    ctx.layer_id_at(pos)
        .is_some_and(|layer| layer.order != egui::Order::Background)
}

/// Visual tone for compact status pills and badges, automatically adapted to light/dark themes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BadgeTone {
    Neutral,
    Accent,
    Success,
    Danger,
}

pub(crate) fn accent_color(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(96, 165, 250)
    } else {
        Color32::from_rgb(29, 78, 216)
    }
}

pub(crate) fn success_color(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(74, 222, 128)
    } else {
        Color32::from_rgb(21, 128, 61)
    }
}

pub(crate) fn warning_color(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(251, 191, 36)
    } else {
        Color32::from_rgb(180, 83, 9)
    }
}

pub(crate) fn danger_color(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(248, 113, 113)
    } else {
        Color32::from_rgb(185, 28, 28)
    }
}

/// Subtle rounded card container that adapts to both light and dark `egui` themes.
pub(crate) fn section_frame(ui: &Ui) -> Frame {
    let visuals = ui.visuals();
    Frame::new()
        .fill(visuals.faint_bg_color)
        .stroke(visuals.widgets.noninteractive.bg_stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
}

/// Compact pill badge with high-contrast text and subtle tinted background.
pub(crate) fn status_badge(ui: &mut Ui, text: &str, tone: BadgeTone) {
    let visuals = ui.visuals();
    let (fg, bg) = match tone {
        BadgeTone::Neutral => (visuals.text_color(), visuals.widgets.inactive.weak_bg_fill),
        BadgeTone::Accent => {
            let color = accent_color(visuals);
            let bg = if visuals.dark_mode {
                Color32::from_rgba_unmultiplied(59, 130, 246, 46)
            } else {
                Color32::from_rgba_unmultiplied(37, 99, 235, 28)
            };
            (color, bg)
        },
        BadgeTone::Success => {
            let color = success_color(visuals);
            let bg = if visuals.dark_mode {
                Color32::from_rgba_unmultiplied(34, 197, 94, 46)
            } else {
                Color32::from_rgba_unmultiplied(22, 163, 74, 28)
            };
            (color, bg)
        },
        BadgeTone::Danger => {
            let color = danger_color(visuals);
            let bg = if visuals.dark_mode {
                Color32::from_rgba_unmultiplied(239, 68, 68, 48)
            } else {
                Color32::from_rgba_unmultiplied(220, 38, 38, 28)
            };
            (color, bg)
        },
    };

    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).small().strong().color(fg))
                    .selectable(false)
                    .extend(),
            );
        });
}

/// Native-feeling animated pill toggle switch compatible with VoiceOver/AccessKit.
pub(crate) fn toggle_switch(ui: &mut Ui, on: &mut bool, accessible_label: &str) -> egui::Response {
    let desired_size = Vec2::new(34.0, 18.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| {
        let mut info = WidgetInfo::new(Role::Switch);
        info.label = Some(accessible_label.to_owned());
        info.selected = Some(*on);
        info
    });

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
        let visuals = ui.style().interact_selectable(&response, *on);
        let track_rect = rect.expand(visuals.expansion);
        let radius = 0.5 * track_rect.height();
        let corner = CornerRadius::same(radius.round().clamp(0.0, 255.0) as u8);

        let dark_mode = ui.visuals().dark_mode;
        // Ensure WCAG 1.4.11 (>= 3.0:1) non-text contrast in both light and dark themes:
        // light OFF uses gray(144) (~3.14:1 on #FDFDFD card, ~3.19:1 under white thumb);
        // dark OFF uses a visible stroke on the inactive track; dark ON pairs #60A5FA with
        // a slate-900 (#0F172A) thumb (7.02:1, matching `download_toolbar_badge`).
        let track_fill = if *on {
            accent_color(ui.visuals())
        } else if dark_mode {
            ui.visuals().widgets.inactive.bg_fill
        } else {
            Color32::from_gray(144)
        };
        let track_stroke = if response.hovered() || response.has_focus() {
            visuals.bg_stroke
        } else if !*on && dark_mode {
            Stroke::new(1.0, Color32::from_gray(118))
        } else {
            Stroke::NONE
        };

        ui.painter().rect(
            track_rect,
            corner,
            track_fill,
            track_stroke,
            StrokeKind::Inside,
        );

        let circle_x = egui::lerp(
            (track_rect.left() + radius)..=(track_rect.right() - radius),
            how_on,
        );
        let center = Pos2::new(circle_x, track_rect.center().y);
        let thumb_color = if dark_mode {
            if *on {
                Color32::from_rgb(15, 23, 42)
            } else {
                Color32::from_rgb(245, 247, 250)
            }
        } else {
            Color32::WHITE
        };
        ui.painter()
            .circle_filled(center, 0.72 * radius, thumb_color);
    }

    response
}

/// Truncate a string by Unicode scalar values, appending `…` when it exceeds `max_chars`.
///
/// Borrows `input` with zero allocation whenever it already fits within `max_chars`.
pub(crate) fn truncate_with_ellipsis(input: &str, max_chars: usize) -> Cow<'_, str> {
    if max_chars == 0 {
        return Cow::Borrowed("");
    }
    if input.len() <= max_chars {
        return Cow::Borrowed(input);
    }
    let mut iter = input.char_indices();
    let keep = max_chars - 1;
    let mut cut_byte = 0;
    for _ in 0..keep {
        let Some((idx, ch)) = iter.next() else {
            return Cow::Borrowed(input);
        };
        cut_byte = idx + ch.len_utf8();
    }
    if iter.next().is_none() || iter.next().is_none() {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(cut_byte + '…'.len_utf8());
    out.push_str(&input[..cut_byte]);
    out.push('…');
    Cow::Owned(out)
}

/// Extract a clean, human-readable host/domain slice from a URL string without heap allocation.
#[inline]
pub(crate) fn extract_domain(url: &str) -> &str {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return "";
    }
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host_port = authority
            .rsplit_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(authority);
        let cleaned = host_port.strip_prefix("www.").unwrap_or(host_port);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    trimmed
}

/// Case-insensitive substring check where `needle_lower` is already lowercased.
/// Uses a zero-allocation byte window scan when both strings are ASCII.
#[inline]
pub(crate) fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        return h
            .windows(n.len())
            .any(|window| window.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// Format a byte count into a clean human-readable string (`B`, `KB`, `MB`, `GB`).
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a Unix millisecond timestamp as a compact human-readable label relative to `now_ms`.
pub(crate) fn format_timestamp_short(timestamp_ms: u64, now_ms: u64) -> String {
    if timestamp_ms == 0 {
        return String::new();
    }
    let delta_secs = now_ms.saturating_sub(timestamp_ms) / 1000;
    if delta_secs < 60 {
        return "agora".to_owned();
    }
    if delta_secs < 3600 {
        return format!("há {} min", delta_secs / 60);
    }

    let total_secs = timestamp_ms / 1000;
    let secs_in_day = total_secs % 86_400;
    let hour = secs_in_day / 3600;
    let minute = (secs_in_day % 3600) / 60;

    let ts_day = timestamp_ms / 86_400_000;
    let now_day = now_ms / 86_400_000;
    if ts_day >= now_day {
        format!("{hour:02}:{minute:02}")
    } else if ts_day + 1 == now_day {
        format!("ontem {hour:02}:{minute:02}")
    } else {
        let days_ago = now_day.saturating_sub(ts_day);
        if days_ago < 30 {
            format!("há {days_ago} d")
        } else {
            let (year, month, day) = civil_from_days(ts_day as i64);
            format!("{day:02}/{month:02}/{year:04}")
        }
    }
}

/// Return the current wall-clock time as milliseconds since Unix epoch.
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Convert days since 1970-01-01 into a `(year, month, day)` Gregorian tuple (Howard Hinnant algorithm).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_handles_unicode_and_short_strings() {
        assert_eq!(truncate_with_ellipsis("timpim", 10), "timpim");
        assert_eq!(truncate_with_ellipsis("Configurações", 6), "Confi…");
        assert_eq!(truncate_with_ellipsis("abc", 0), "");
    }

    #[test]
    fn extract_domain_strips_scheme_www_and_path() {
        assert_eq!(
            extract_domain("https://www.servo.org/docs/guide?x=1#top"),
            "servo.org"
        );
        assert_eq!(
            extract_domain("http://localhost:8080/api/v1"),
            "localhost:8080"
        );
        assert_eq!(extract_domain("about:settings"), "about:settings");
        assert_eq!(extract_domain(""), "");
    }

    #[test]
    fn format_bytes_scales_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn format_timestamp_short_buckets_correctly() {
        let day_ms = 86_400_000_u64;
        // 2027-01-02 15:30:00 UTC
        let now_ms = 20_820 * day_ms + 15 * 3_600_000 + 30 * 60_000;
        assert_eq!(format_timestamp_short(now_ms - 10_000, now_ms), "agora");
        assert_eq!(
            format_timestamp_short(now_ms - 15 * 60_000, now_ms),
            "há 15 min"
        );
        assert_eq!(
            format_timestamp_short(now_ms - 3 * 3_600_000, now_ms),
            "12:30"
        );
        assert_eq!(
            format_timestamp_short(20_819 * day_ms + 9 * 3_600_000 + 5 * 60_000, now_ms),
            "ontem 09:05"
        );
        assert_eq!(
            format_timestamp_short(20_815 * day_ms + 3_600_000, now_ms),
            "há 5 d"
        );
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_820), (2027, 1, 2));
    }

    #[test]
    fn panel_action_from_conversions() {
        let action: PanelAction = FindAction::FindNext.into();
        assert_eq!(action, PanelAction::Find(FindAction::FindNext));
        let action: PanelAction = BookmarkAction::ExportHtml.into();
        assert_eq!(action, PanelAction::Bookmark(BookmarkAction::ExportHtml));
    }
}
