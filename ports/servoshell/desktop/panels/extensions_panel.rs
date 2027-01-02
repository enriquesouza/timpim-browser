/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust `egui` Extensions & UserScripts panel (`about:extensions`).

use egui::{Button, Context, Id, Label, RichText, ScrollArea, Sides, TextEdit, Ui, Vec2, Window};

use super::{
    BadgeTone, contains_ignore_case, danger_color, section_frame, status_badge, toggle_switch,
    truncate_with_ellipsis,
};

/// Kind of installed extension or script mirrored from `extensions::ExtensionKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionKindView {
    WebExtensionMv3,
    UserScript,
}

impl ExtensionKindView {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::WebExtensionMv3 => "MV3",
            Self::UserScript => "UserScript",
        }
    }

    pub(crate) fn badge_tone(self) -> BadgeTone {
        match self {
            Self::WebExtensionMv3 => BadgeTone::Accent,
            Self::UserScript => BadgeTone::Success,
        }
    }
}

/// Immutable view model for an installed extension or `.user.js` script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionItem {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub kind: ExtensionKindView,
    pub enabled: bool,
    pub script_count: usize,
    pub permissions: Vec<String>,
}

/// Typed actions emitted by [`ExtensionsPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionAction {
    SetEnabled { id: String, enabled: bool },
    Uninstall { id: String },
    InstallFromPicker,
    ReloadAll,
    Close,
}

/// Stateful `about:extensions` window listing installed MV3 extensions and `.user.js` scripts.
#[derive(Clone, Debug, Default)]
pub struct ExtensionsPanel {
    pub search_query: String,
    confirm_uninstall_id: Option<String>,
}

impl ExtensionsPanel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn show(
        &mut self,
        ctx: &Context,
        open: &mut bool,
        extensions: &[ExtensionItem],
    ) -> Vec<ExtensionAction> {
        let mut actions = Vec::new();
        if !*open {
            return actions;
        }

        // Clear stale confirmation if the extension was already removed.
        if let Some(pending_id) = &self.confirm_uninstall_id &&
            !extensions.iter().any(|item| &item.id == pending_id)
        {
            self.confirm_uninstall_id = None;
        }

        let enabled_count = extensions.iter().filter(|item| item.enabled).count();
        let mut window_open = *open;

        Window::new("Extensões & Scripts")
            .id(Id::unique("extensions_panel_window"))
            .open(&mut window_open)
            .collapsible(false)
            .default_size(Vec2::new(640.0, 460.0))
            .min_size(Vec2::new(440.0, 300.0))
            .show(ctx, |ui| {
                // Header actions: Install + Reload all + count badge
                Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Instalar extensão / script...").clicked() {
                                actions.push(ExtensionAction::InstallFromPicker);
                            }
                            if ui.button("Recarregar todas").clicked() {
                                actions.push(ExtensionAction::ReloadAll);
                            }
                        });
                    },
                    |ui| {
                        status_badge(
                            ui,
                            &format!("{enabled_count} de {} ativas", extensions.len()),
                            BadgeTone::Neutral,
                        );
                    },
                );

                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.search_query)
                            .desired_width((ui.available_width() - 32.0).max(180.0))
                            .hint_text("Buscar extensões MV3 ou scripts .user.js..."),
                    );
                    if !self.search_query.is_empty() && ui.small_button("×").clicked() {
                        self.search_query.clear();
                    }
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                let filtered = filter_extensions(extensions, &self.search_query);

                if filtered.is_empty() {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        if extensions.is_empty() {
                            ui.label(RichText::new("Nenhuma extensão ou script instalado.").strong());
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Clique em \"Instalar extensão / script...\" para carregar uma pasta WebExtension MV3 (manifest.json) ou um arquivo .user.js.",
                                )
                                .small()
                                .weak(),
                            );
                        } else {
                            ui.label(
                                RichText::new("Nenhuma extensão corresponde à busca.")
                                    .weak(),
                            );
                        }
                    });
                    return;
                }

                ScrollArea::vertical()
                    .id_salt("extensions_panel_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for item in filtered {
                            ui.push_id(&item.id, |ui| {
                                self.render_extension_card(ui, item, &mut actions);
                            });
                            ui.add_space(6.0);
                        }
                    });
            });

        if !window_open {
            *open = false;
            self.confirm_uninstall_id = None;
            actions.push(ExtensionAction::Close);
        }

        actions
    }

    fn render_extension_card(
        &mut self,
        ui: &mut Ui,
        item: &ExtensionItem,
        actions: &mut Vec<ExtensionAction>,
    ) {
        let confirming_this = self
            .confirm_uninstall_id
            .as_deref()
            .is_some_and(|id| id == item.id);

        section_frame(ui).show(ui, |ui| {
            // Row 1: Name + version + kind badge + Enable/Disable switch
            Sides::new().shrink_left().truncate().show(
                ui,
                |ui| {
                    ui.add(
                        Label::new(RichText::new(truncate_with_ellipsis(&item.name, 42)).strong())
                            .truncate(),
                    );
                    if !item.version.trim().is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(format!("v{}", item.version.trim()))
                                    .small()
                                    .weak(),
                            )
                            .extend(),
                        );
                    }
                    status_badge(ui, item.kind.badge_label(), item.kind.badge_tone());
                },
                |ui| {
                    let mut enabled = item.enabled;
                    let label = format!("Ativar ou desativar {}", item.name);
                    if toggle_switch(ui, &mut enabled, &label).changed() {
                        actions.push(ExtensionAction::SetEnabled {
                            id: item.id.clone(),
                            enabled,
                        });
                    }
                    ui.label(
                        RichText::new(if item.enabled { "Ativa" } else { "Inativa" })
                            .small()
                            .weak(),
                    );
                },
            );

            ui.add_space(4.0);

            // Row 2: description
            let description = if item.description.trim().is_empty() {
                "Sem descrição informada."
            } else {
                item.description.trim()
            };
            ui.label(RichText::new(description).small().weak());

            ui.add_space(6.0);

            // Row 3: script count / permissions metadata + Uninstall action
            Sides::new().shrink_left().truncate().show(
                ui,
                |ui| {
                    let scripts_label = if item.script_count == 1 {
                        "1 script".to_owned()
                    } else {
                        format!("{} scripts", item.script_count)
                    };
                    ui.add(Label::new(RichText::new(scripts_label).small().weak()).extend());

                    if !item.permissions.is_empty() {
                        ui.add(Label::new(RichText::new("·").small().weak()).extend());
                        let perms_joined = item.permissions.join(", ");
                        let perms_summary = truncate_with_ellipsis(&perms_joined, 48);
                        ui.add(
                            Label::new(
                                RichText::new(format!("Permissões: {perms_summary}"))
                                    .small()
                                    .weak(),
                            )
                            .truncate(),
                        )
                        .on_hover_ui(|ui| {
                            for perm in &item.permissions {
                                ui.label(perm);
                            }
                        });
                    }
                },
                |ui| {
                    if confirming_this {
                        if ui.small_button("Cancelar").clicked() {
                            self.confirm_uninstall_id = None;
                        }
                        let danger = danger_color(ui.visuals());
                        if ui
                            .add(Button::new(
                                RichText::new("Confirmar remoção")
                                    .small()
                                    .strong()
                                    .color(danger),
                            ))
                            .clicked()
                        {
                            self.confirm_uninstall_id = None;
                            actions.push(ExtensionAction::Uninstall {
                                id: item.id.clone(),
                            });
                        }
                    } else if ui.small_button("Desinstalar").clicked() {
                        self.confirm_uninstall_id = Some(item.id.clone());
                    }
                },
            );
        });
    }
}

pub(crate) fn filter_extensions<'a>(
    extensions: &'a [ExtensionItem],
    query: &str,
) -> Vec<&'a ExtensionItem> {
    let needle = query.trim().to_lowercase();
    extensions
        .iter()
        .filter(|item| {
            if needle.is_empty() {
                return true;
            }
            contains_ignore_case(&item.name, &needle) ||
                contains_ignore_case(&item.description, &needle) ||
                contains_ignore_case(&item.id, &needle)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_extensions_by_name_and_description() {
        let items = vec![
            ExtensionItem {
                id: "dark-reader".to_owned(),
                name: "Dark Reader".to_owned(),
                version: "4.9.0".to_owned(),
                description: "Modo escuro em qualquer site".to_owned(),
                kind: ExtensionKindView::WebExtensionMv3,
                enabled: true,
                script_count: 2,
                permissions: vec!["storage".to_owned()],
            },
            ExtensionItem {
                id: "yt-clean".to_owned(),
                name: "YouTube Clean".to_owned(),
                version: "1.2".to_owned(),
                description: "Remove recomendações laterais".to_owned(),
                kind: ExtensionKindView::UserScript,
                enabled: false,
                script_count: 1,
                permissions: Vec::new(),
            },
        ];

        assert_eq!(filter_extensions(&items, "").len(), 2);
        assert_eq!(filter_extensions(&items, "escuro").len(), 1);
        assert_eq!(filter_extensions(&items, "youtube").len(), 1);
        assert_eq!(filter_extensions(&items, "missing").len(), 0);
    }
}
