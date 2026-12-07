//! OBS Studio 28+ Yami Sources dock displaying the active edit scene's items in
//! top-to-bottom layer order, with collapsible groups, crisp 14x14 vector icons,
//! color tags, visibility/lock toggles, hover preview highlighting, context menus,
//! and a fixed 28px flat bottom toolbar (`Plus`, `Trash`, `Gear`, `ArrowUp`, `ArrowDown`).

use std::collections::{HashMap, HashSet};

use egui::{
    Align, Button, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Popup,
    PopupCloseBehavior, RichText, ScrollArea, Sense, TextEdit, Vec2,
    text::{LayoutJob, TextFormat, TextWrapping},
};
use robs_core::{OrderMove, SceneId, SceneItemId, SourceCaps, SourceId, SourceKind};
use robs_sources::SourceRegistry;

use crate::icons::{
    Icon, flat_icon_button, icon_for_source_type, inline_icon_button, paint_icon,
};
use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme;

/// Fixed height reserved for the pinned bottom toolbar panel in the Sources dock.
const TOOLBAR_HEIGHT: f32 = 28.0;

/// Uniform height in logical pixels for each source list row (OBS Yami standard).
const SOURCE_ROW_HEIGHT: f32 = 26.0;

/// Horizontal indentation in pixels applied to items nested inside a group.
const GROUP_INDENT_PX: f32 = 16.0;

/// Crisp light-grey text color for unselected source rows (`#E6E8EE`).
const TEXT_UNSELECTED: Color32 = Color32::from_rgb(0xE6, 0xE8, 0xEE);

/// Additional platform capture sources exposed in the `+` Add Source menu alongside
/// the built-in sources registered in [`SourceRegistry`].
const CAPTURE_SOURCE_ENTRIES: [(&str, &str, SourceCaps); 4] = [
    ("display_capture", "Display Capture", SourceCaps::VIDEO),
    ("window_capture", "Window Capture", SourceCaps::VIDEO),
    (
        "audio_input_capture",
        "Audio Input Capture",
        SourceCaps::AUDIO,
    ),
    (
        "audio_output_capture",
        "Audio Output Capture",
        SourceCaps::AUDIO,
    ),
];

/// Returns the compact ASCII icon glyph displayed next to a source in the Sources dock.
///
/// Covers all built-in `robs-sources`, platform capture sources, legacy OBS aliases,
/// and logical groups (`[G]`).
#[must_use]
pub fn source_type_glyph(type_id: &str, is_group: bool) -> &'static str {
    if is_group {
        return "[G]";
    }
    match type_id {
        "color_source" | "color_source_v3" => "[C]",
        "image_source" => "[I]",
        "text_source" | "text_gdiplus" | "text_gdiplus_v3" | "text_ft2_source" => "[T]",
        "slideshow" | "test_pattern" | "scene" => "[S]",
        "media_source" | "ffmpeg_source" => "[M]",
        "display_capture" | "monitor_capture" => "[D]",
        "window_capture" => "[W]",
        "audio_input_capture"
        | "audio_output_capture"
        | "wasapi_input_capture"
        | "wasapi_output_capture"
        | "pulse_input_capture"
        | "pulse_output_capture" => "[A]",
        _ => "[S]",
    }
}

/// Returns the static table of platform capture source entries `(type_id, display_name, caps)`
/// listed in the `+` Add Source popup menu.
#[must_use]
pub const fn capture_source_entries() -> &'static [(&'static str, &'static str, SourceCaps)] {
    &CAPTURE_SOURCE_ENTRIES
}

/// Produces top-to-bottom display indices for a back-to-front scene item slice of length `len`.
///
/// OBS stores scene items back-to-front (`0` = bottom layer, `len - 1` = top layer)
/// while displaying them top-to-bottom in the Sources dock.
pub fn display_order_indices(len: usize) -> impl DoubleEndedIterator<Item = usize> {
    (0..len).rev()
}

/// Computes a unique source display name based on `base` that does not collide with `existing`.
#[must_use]
pub fn next_unique_source_name(existing: &[String], base: &str) -> String {
    if !existing.iter().any(|name| name == base) {
        return base.to_owned();
    }
    let mut counter = 2usize;
    loop {
        let candidate = format!("{base} {counter}");
        if !existing.iter().any(|name| name == &candidate) {
            return candidate;
        }
        counter += 1;
    }
}

/// Lightweight UI snapshot of one row in the Sources dock.
#[derive(Clone)]
struct RowView {
    item_id: SceneItemId,
    source_id: SourceId,
    name: String,
    type_id: String,
    visible: bool,
    locked: bool,
    selected: bool,
    color_tag: Option<[u8; 4]>,
    is_group: bool,
    is_child: bool,
    children: Vec<RowView>,
}

/// Deferred action emitted by user interaction inside the Sources dock.
enum SourceAction {
    Select {
        item_id: SceneItemId,
        additive: bool,
    },
    ToggleVisible {
        item_id: SceneItemId,
        visible: bool,
    },
    ToggleLocked {
        item_id: SceneItemId,
        locked: bool,
    },
    OpenProperties(SourceId),
    OpenFilters(SourceId),
    OpenTransform(SceneItemId),
    StartRename {
        item_id: SceneItemId,
        current_name: String,
    },
    CommitRename {
        item_id: SceneItemId,
        source_id: SourceId,
        new_name: String,
    },
    CancelRename,
    GroupSelected,
    Ungroup(SceneItemId),
    Reorder {
        item_id: SceneItemId,
        movement: OrderMove,
    },
    RemoveItem(SceneItemId),
    RemoveSelected,
    AddNewSource {
        type_id: String,
        display_name: String,
    },
}

/// Renders the OBS Studio Yami Sources dock for the currently active edit scene.
///
/// Items are displayed top-to-bottom (the reverse of back-to-front draw order), with
/// `26px` row height, `14x14` crisp vector source icons, clean ellipsis truncation,
/// right-aligned visibility eye and lock buttons, preview hover sync, double-click
/// Properties opening, context menus, and a pinned `28px` flat bottom toolbar
/// (`Plus`, `Trash`, `Gear`, `ArrowUp`, `ArrowDown`).
pub fn render(ui: &mut egui::Ui, runtime: &mut StudioRuntime, ui_state: &mut UiState) {
    let (active_scene_id, show_icons, rows, selected_top_level, can_group_selected) = {
        let engine = runtime.engine.read();
        let show_icons = engine.global.ui.show_source_icons;
        let Some(scene_id) = engine.active_edit_scene_id() else {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No active scene").color(ui.visuals().weak_text_color()),
                );
            });
            return;
        };

        let type_lookup: HashMap<SourceId, String> = engine
            .collection
            .sources
            .iter()
            .map(|s| (s.id, s.type_id.clone()))
            .collect();

        let Some(scene) = engine.get_scene(scene_id) else {
            return;
        };

        let mut rows = Vec::with_capacity(scene.items.len());
        let mut selected_top_level = Vec::new();
        let mut selected_contains_group = false;

        for idx in display_order_indices(scene.items.len()) {
            let item = &scene.items[idx];
            if item.selected {
                selected_top_level.push((item.id, item.source_id));
                if item.is_group() {
                    selected_contains_group = true;
                }
            }
            let children = item
                .group_children
                .as_ref()
                .map(|kids| {
                    display_order_indices(kids.len())
                        .map(|ci| {
                            let child = &kids[ci];
                            RowView {
                                item_id: child.id,
                                source_id: child.source_id,
                                name: child.name.clone(),
                                type_id: type_lookup
                                    .get(&child.source_id)
                                    .cloned()
                                    .unwrap_or_default(),
                                visible: child.visible,
                                locked: child.locked,
                                selected: child.selected,
                                color_tag: child.color_tag,
                                is_group: false,
                                is_child: true,
                                children: Vec::new(),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            rows.push(RowView {
                item_id: item.id,
                source_id: item.source_id,
                name: item.name.clone(),
                type_id: type_lookup
                    .get(&item.source_id)
                    .cloned()
                    .unwrap_or_default(),
                visible: item.visible,
                locked: item.locked,
                selected: item.selected,
                color_tag: item.color_tag,
                is_group: item.is_group(),
                is_child: false,
                children,
            });
        }

        let can_group = !selected_top_level.is_empty() && !selected_contains_group;
        (scene_id, show_icons, rows, selected_top_level, can_group)
    };

    let collapsed_id = ui.scope_id().with("robs_collapsed_groups");
    let rename_focus_id = ui.scope_id().with("robs_source_rename_focus");

    let mut collapsed_groups: HashSet<SceneItemId> =
        ui.data_mut(|d| d.get_temp(collapsed_id).unwrap_or_default());

    let mut action: Option<SourceAction> = None;
    let mut hovered_this_frame: Option<SceneItemId> = None;

    // Pinned 28px flat bottom toolbar: Plus, Trash, Gear, ArrowUp, ArrowDown (exact 5 OBS icons).
    egui::Panel::bottom("robs_sources_toolbar")
        .exact_size(TOOLBAR_HEIGHT)
        .resizable(false)
        .show_separator_line(true)
        .frame(
            Frame::new()
                .fill(theme::BG_BASE)
                .inner_margin(Margin::symmetric(4, 2)),
        )
        .show(ui, |ui| {
            render_bottom_toolbar(ui, &selected_top_level, &mut action);
        });

    // Main scrollable source list filling the exact remaining height without expanding the dock.
    let scroll_inner_rect = egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("robs_sources_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;

                    if rows.is_empty() {
                        ui.add_space(12.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new(
                                    "No sources in this scene.\nClick '+' below to add one.",
                                )
                                .size(12.0)
                                .color(theme::TEXT_MUTED),
                            );
                        });
                        return;
                    }

                    for row in &rows {
                        let is_collapsed = collapsed_groups.contains(&row.item_id);
                        let mut toggle_collapse = false;

                        render_source_row(
                            ui,
                            row,
                            show_icons,
                            is_collapsed,
                            can_group_selected,
                            ui_state,
                            rename_focus_id,
                            &mut toggle_collapse,
                            &mut hovered_this_frame,
                            &mut action,
                        );

                        if toggle_collapse {
                            if is_collapsed {
                                collapsed_groups.remove(&row.item_id);
                            } else {
                                collapsed_groups.insert(row.item_id);
                            }
                        }

                        if row.is_group && !is_collapsed {
                            for child in &row.children {
                                let mut dummy_toggle = false;
                                render_source_row(
                                    ui,
                                    child,
                                    show_icons,
                                    false,
                                    can_group_selected,
                                    ui_state,
                                    rename_focus_id,
                                    &mut dummy_toggle,
                                    &mut hovered_this_frame,
                                    &mut action,
                                );
                            }
                        }
                    }
                })
                .inner_rect
        })
        .inner;

    ui.data_mut(|d| d.insert_temp(collapsed_id, collapsed_groups));

    // Synchronize hover state with the Preview canvas without overriding preview-originated hover.
    if let Some(hovered_id) = hovered_this_frame {
        ui_state.preview.hovered_item = Some(hovered_id);
    } else if ui
        .input(|i| i.pointer.hover_pos())
        .is_some_and(|pos| scroll_inner_rect.contains(pos))
    {
        ui_state.preview.hovered_item = None;
    }

    if let Some(act) = action {
        apply_source_action(
            ui,
            runtime,
            ui_state,
            active_scene_id,
            rename_focus_id,
            act,
        );
    }
}

/// Renders a single top-level or group-child source item row (`26px` height).
#[allow(clippy::too_many_arguments)]
fn render_source_row(
    ui: &mut egui::Ui,
    row: &RowView,
    show_icons: bool,
    is_collapsed: bool,
    can_group_selected: bool,
    ui_state: &mut UiState,
    rename_focus_id: egui::Id,
    toggle_collapse: &mut bool,
    hovered_this_frame: &mut Option<SceneItemId>,
    action: &mut Option<SourceAction>,
) {
    let row_height = SOURCE_ROW_HEIGHT;
    let indent = if row.is_child { GROUP_INDENT_PX } else { 0.0 };
    let is_renaming = ui_state
        .rename_item_target
        .as_ref()
        .is_some_and(|(target_id, _)| *target_id == row.item_id);

    let row_resp = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        let full_rect = egui::Rect::from_min_size(
            ui.cursor().min,
            Vec2::new((ui.available_width() - 2.0).max(40.0), row_height),
        );
        let row_hovered = ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| full_rect.contains(p));

        // Optional color tag tint + crisp left accent stripe.
        if let Some([r, g, b, a]) = row.color_tag {
            let tint_alpha = ((f32::from(a) / 255.0) * 48.0).round() as u8;
            ui.painter().rect_filled(
                full_rect,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(r, g, b, tint_alpha),
            );
            let stripe = egui::Rect::from_min_size(
                full_rect.min,
                Vec2::new(3.0, full_rect.height()),
            );
            ui.painter().rect_filled(
                stripe,
                CornerRadius::same(1),
                Color32::from_rgba_unmultiplied(r, g, b, a.max(180)),
            );
        }

        // Selected item highlight using OBS primary blue (#284CB8) or subtle hover highlight.
        if row.selected {
            ui.painter()
                .rect_filled(full_rect, CornerRadius::same(4), theme::PRIMARY);
        } else if row_hovered {
            ui.painter()
                .rect_filled(full_rect, CornerRadius::same(4), theme::BUTTON_HOVER);
        }

        if indent > 0.0 {
            ui.add_space(indent);
        }

        // Collapsible group chevron button.
        if row.is_group {
            let (chevron_icon, tip) = if is_collapsed {
                (Icon::ChevronRight, "Expand Group")
            } else {
                (Icon::ChevronDown, "Collapse Group")
            };
            let chevron_tint = if row.selected {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            };
            if inline_icon_button(ui, Vec2::new(16.0, 22.0), chevron_icon, chevron_tint, tip)
                .clicked()
            {
                *toggle_collapse = true;
            }
        }

        // Reserve space for Eye + Lock buttons on the right without ever overflowing the row.
        let right_controls_width = 48.0;
        let label_width = (ui.available_width() - right_controls_width - 2.0).max(16.0);

        if is_renaming {
            if let Some((_, ref mut draft)) = ui_state.rename_item_target {
                let needs_focus =
                    ui.data_mut(|d| d.get_temp::<bool>(rename_focus_id).unwrap_or(false));
                let resp = ui.add_sized(
                    Vec2::new((label_width - 4.0).max(16.0), 22.0),
                    TextEdit::singleline(draft)
                        .id(ui.scope_id().with(("source_rename_edit", row.item_id))),
                );
                if needs_focus {
                    resp.request_focus();
                    ui.data_mut(|d| d.insert_temp(rename_focus_id, false));
                }

                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    *action = Some(SourceAction::CancelRename);
                } else if ui.input(|i| i.key_pressed(Key::Enter))
                    || (resp.lost_focus() && !needs_focus)
                {
                    *action = Some(SourceAction::CommitRename {
                        item_id: row.item_id,
                        source_id: row.source_id,
                        new_name: draft.clone(),
                    });
                }
            }
        } else {
            let (label_rect, label_resp) =
                ui.allocate_exact_size(Vec2::new(label_width, row_height), Sense::click());

            if ui.is_rect_visible(label_rect) {
                let text_color = if !row.visible {
                    theme::TEXT_MUTED
                } else if row.selected {
                    theme::TEXT
                } else {
                    TEXT_UNSELECTED
                };

                let clip_painter = ui.painter_at(label_rect);
                let mut text_x = label_rect.min.x + 6.0;
                if show_icons {
                    let icon = if row.is_group {
                        Icon::GroupFolder
                    } else {
                        icon_for_source_type(&row.type_id)
                    };
                    let icon_rect = egui::Rect::from_center_size(
                        egui::pos2(label_rect.min.x + 12.0, label_rect.center().y),
                        Vec2::splat(14.0),
                    );
                    paint_icon(&clip_painter, icon_rect, icon, text_color);
                    text_x = icon_rect.max.x + 6.0;
                }

                let max_text_w = (label_rect.max.x - text_x - 4.0).max(8.0);
                let mut job = LayoutJob::single_section(
                    row.name.clone(),
                    TextFormat::simple(FontId::proportional(12.5), text_color),
                );
                job.wrap = TextWrapping::truncate_at_width(max_text_w);
                let galley = clip_painter.layout_job(job);
                let pos = egui::pos2(text_x, label_rect.center().y - galley.size().y * 0.5);
                if row.selected && row.visible {
                    clip_painter.galley(egui::pos2(pos.x + 0.4, pos.y), galley.clone(), text_color);
                }
                clip_painter.galley(pos, galley, text_color);
            }

            if label_resp.hovered() {
                *hovered_this_frame = Some(row.item_id);
            }

            if label_resp.double_clicked() {
                *action = Some(SourceAction::OpenProperties(row.source_id));
            } else if label_resp.clicked() {
                let additive = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
                *action = Some(SourceAction::Select {
                    item_id: row.item_id,
                    additive,
                });
            }

            attach_source_context_menu(&label_resp, row, can_group_selected, action);
        }

        // Right-aligned Eye visibility toggle & Lock toggle buttons.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;

            let (lock_icon, lock_color, lock_tip) = if row.locked {
                (Icon::LockClosed, theme::YELLOW, "Unlock Source")
            } else {
                (Icon::LockOpen, theme::TEXT_MUTED, "Lock Source")
            };
            if inline_icon_button(ui, Vec2::new(20.0, 20.0), lock_icon, lock_color, lock_tip)
                .clicked()
            {
                *action = Some(SourceAction::ToggleLocked {
                    item_id: row.item_id,
                    locked: !row.locked,
                });
            }

            let (eye_icon, eye_color, eye_tip) = if row.visible {
                (
                    Icon::EyeOpen,
                    if row.selected {
                        theme::TEXT
                    } else {
                        TEXT_UNSELECTED
                    },
                    "Hide Source",
                )
            } else {
                (Icon::EyeClosed, theme::TEXT_MUTED, "Show Source")
            };
            if inline_icon_button(ui, Vec2::new(20.0, 20.0), eye_icon, eye_color, eye_tip)
                .clicked()
            {
                *action = Some(SourceAction::ToggleVisible {
                    item_id: row.item_id,
                    visible: !row.visible,
                });
            }
        });
    });

    if row_resp.response.hovered() {
        *hovered_this_frame = Some(row.item_id);
    }
}

/// Attaches the right-click context menu to a source row.
fn attach_source_context_menu(
    response: &egui::Response,
    row: &RowView,
    can_group_selected: bool,
    action: &mut Option<SourceAction>,
) {
    let item_id = row.item_id;
    let source_id = row.source_id;
    let name = row.name.clone();
    let is_group = row.is_group;
    let is_child = row.is_child;

    response.context_menu(|ui| {
        if ui.button("Properties").clicked() {
            *action = Some(SourceAction::OpenProperties(source_id));
            ui.close();
        }
        if ui.button("Filters").clicked() {
            *action = Some(SourceAction::OpenFilters(source_id));
            ui.close();
        }
        if ui.button("Edit Transform").clicked() {
            *action = Some(SourceAction::OpenTransform(item_id));
            ui.close();
        }
        if ui.button("Rename").clicked() {
            *action = Some(SourceAction::StartRename {
                item_id,
                current_name: name.clone(),
            });
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(can_group_selected, Button::new("Group Selected"))
            .clicked()
        {
            *action = Some(SourceAction::GroupSelected);
            ui.close();
        }
        if ui
            .add_enabled(is_group, Button::new("Ungroup"))
            .clicked()
        {
            *action = Some(SourceAction::Ungroup(item_id));
            ui.close();
        }

        if !is_child {
            ui.menu_button("Order", |ui| {
                if ui.button("Move Up").clicked() {
                    *action = Some(SourceAction::Reorder {
                        item_id,
                        movement: OrderMove::Up,
                    });
                    ui.close();
                }
                if ui.button("Move Down").clicked() {
                    *action = Some(SourceAction::Reorder {
                        item_id,
                        movement: OrderMove::Down,
                    });
                    ui.close();
                }
                ui.separator();
                if ui.button("Move to Top").clicked() {
                    *action = Some(SourceAction::Reorder {
                        item_id,
                        movement: OrderMove::Top,
                    });
                    ui.close();
                }
                if ui.button("Move to Bottom").clicked() {
                    *action = Some(SourceAction::Reorder {
                        item_id,
                        movement: OrderMove::Bottom,
                    });
                    ui.close();
                }
            });
        }

        ui.separator();
        if ui
            .add_enabled(!is_child, Button::new("Remove"))
            .clicked()
        {
            *action = Some(SourceAction::RemoveItem(item_id));
            ui.close();
        }
    });
}

/// Renders one icon-prefixed entry inside the `+` Add Source popup menu.
fn add_source_menu_item(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    tooltip: Option<&str>,
) -> egui::Response {
    let desired = Vec2::new(ui.available_width().max(168.0), 22.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() {
            painter.rect_filled(rect, CornerRadius::same(3), theme::BUTTON_HOVER);
        }
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.min.x + 12.0, rect.center().y),
            Vec2::splat(14.0),
        );
        paint_icon(painter, icon_rect, icon, TEXT_UNSELECTED);
        painter.text(
            egui::pos2(icon_rect.max.x + 7.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.5),
            TEXT_UNSELECTED,
        );
    }
    if let Some(tip) = tooltip {
        response.on_hover_text(tip)
    } else {
        response
    }
}

/// Renders the pinned `28px` flat bottom toolbar (`Plus`, `Trash`, `Gear`, `ArrowUp`, `ArrowDown`)
/// matching OBS Studio's exact 5 Sources dock toolbar buttons.
fn render_bottom_toolbar(
    ui: &mut egui::Ui,
    selected_top_level: &[(SceneItemId, SourceId)],
    action: &mut Option<SourceAction>,
) {
    let primary_selected = selected_top_level.first().copied();
    let has_selection = !selected_top_level.is_empty();

    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let icon_btn = Vec2::new(24.0, 22.0);

        // 1. Plus — Add Source popup listing all built-in + platform capture sources.
        let add_btn = flat_icon_button(ui, icon_btn, Icon::Plus, TEXT_UNSELECTED, "Add Source");

        let add_popup_id = ui.scope_id().with("robs_add_source_popup");
        Popup::from_toggle_button_response(&add_btn)
            .id(add_popup_id)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(184.0);
                for desc in SourceRegistry::descriptors() {
                    let icon = icon_for_source_type(desc.type_id);
                    if add_source_menu_item(ui, icon, desc.display_name, Some(desc.description))
                        .clicked()
                    {
                        *action = Some(SourceAction::AddNewSource {
                            type_id: desc.type_id.to_owned(),
                            display_name: desc.display_name.to_owned(),
                        });
                        ui.close();
                    }
                }
                ui.separator();
                for &(type_id, display_name, _caps) in capture_source_entries() {
                    let icon = icon_for_source_type(type_id);
                    if add_source_menu_item(ui, icon, display_name, None).clicked() {
                        *action = Some(SourceAction::AddNewSource {
                            type_id: type_id.to_owned(),
                            display_name: display_name.to_owned(),
                        });
                        ui.close();
                    }
                }
            });

        // 2. Trash — Remove Selected Source(s).
        let remove_tint = if has_selection {
            TEXT_UNSELECTED
        } else {
            theme::TEXT_MUTED
        };
        if ui
            .add_enabled_ui(has_selection, |ui| {
                flat_icon_button(
                    ui,
                    icon_btn,
                    Icon::Trash,
                    remove_tint,
                    "Remove Selected Source(s)",
                )
            })
            .inner
            .clicked()
        {
            *action = Some(SourceAction::RemoveSelected);
        }

        let has_primary = primary_selected.is_some();
        let primary_tint = if has_primary {
            TEXT_UNSELECTED
        } else {
            theme::TEXT_MUTED
        };

        // 3. Gear — Open Source Properties.
        if ui
            .add_enabled_ui(has_primary, |ui| {
                flat_icon_button(
                    ui,
                    icon_btn,
                    Icon::Gear,
                    primary_tint,
                    "Open Source Properties",
                )
            })
            .inner
            .clicked()
        {
            if let Some((_, source_id)) = primary_selected {
                *action = Some(SourceAction::OpenProperties(source_id));
            }
        }

        // 4. ArrowUp — Move Source Up.
        if ui
            .add_enabled_ui(has_primary, |ui| {
                flat_icon_button(ui, icon_btn, Icon::ArrowUp, primary_tint, "Move Source Up")
            })
            .inner
            .clicked()
        {
            if let Some((item_id, _)) = primary_selected {
                *action = Some(SourceAction::Reorder {
                    item_id,
                    movement: OrderMove::Up,
                });
            }
        }

        // 5. ArrowDown — Move Source Down.
        if ui
            .add_enabled_ui(has_primary, |ui| {
                flat_icon_button(
                    ui,
                    icon_btn,
                    Icon::ArrowDown,
                    primary_tint,
                    "Move Source Down",
                )
            })
            .inner
            .clicked()
        {
            if let Some((item_id, _)) = primary_selected {
                *action = Some(SourceAction::Reorder {
                    item_id,
                    movement: OrderMove::Down,
                });
            }
        }
    });
}

/// Applies a queued [`SourceAction`] to the runtime, engine, and UI state.
fn apply_source_action(
    ui: &egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
    scene_id: SceneId,
    rename_focus_id: egui::Id,
    action: SourceAction,
) {
    match action {
        SourceAction::Select { item_id, additive } => {
            let mut engine = runtime.engine.write();
            if let Some(scene) = engine.get_scene_mut(scene_id) {
                scene.select_item(item_id, additive);
            }
        }
        SourceAction::ToggleVisible { item_id, visible } => {
            let mut engine = runtime.engine.write();
            let _ = engine.set_item_visible(scene_id, item_id, visible);
        }
        SourceAction::ToggleLocked { item_id, locked } => {
            let mut engine = runtime.engine.write();
            let _ = engine.set_item_locked(scene_id, item_id, locked);
        }
        SourceAction::OpenProperties(source_id) => {
            ui_state.properties_source = Some(source_id);
        }
        SourceAction::OpenFilters(source_id) => {
            ui_state.filters_source = Some(source_id);
        }
        SourceAction::OpenTransform(item_id) => {
            {
                let mut engine = runtime.engine.write();
                if let Some(scene) = engine.get_scene_mut(scene_id) {
                    scene.select_item(item_id, false);
                }
            }
            ui_state.show_transform_dialog = true;
        }
        SourceAction::StartRename {
            item_id,
            current_name,
        } => {
            ui_state.rename_item_target = Some((item_id, current_name));
            ui.data_mut(|d| {
                d.insert_temp(rename_focus_id, true);
            });
        }
        SourceAction::CommitRename {
            item_id,
            source_id,
            new_name,
        } => {
            let trimmed = new_name.trim();
            if !trimmed.is_empty() {
                let mut engine = runtime.engine.write();
                if engine.rename_source(source_id, trimmed).is_err() {
                    if let Some(scene) = engine.get_scene_mut(scene_id) {
                        if let Some(item) = scene.get_item_mut(item_id) {
                            item.name = trimmed.to_owned();
                        }
                    }
                }
            }
            ui_state.rename_item_target = None;
        }
        SourceAction::CancelRename => {
            ui_state.rename_item_target = None;
        }
        SourceAction::GroupSelected => {
            let mut engine = runtime.engine.write();
            let existing: Vec<String> = engine
                .collection
                .sources
                .iter()
                .map(|s| s.name.clone())
                .collect();
            let group_name = next_unique_source_name(&existing, "Group");
            if let Ok(group_src_id) =
                engine.create_source("group", &group_name, SourceKind::Group, SourceCaps::VIDEO)
            {
                let sizes: HashMap<SourceId, (u32, u32)> = engine
                    .collection
                    .sources
                    .iter()
                    .map(|s| (s.id, (s.width, s.height)))
                    .collect();
                engine.push_undo(format!("Group Selected into '{group_name}'"));
                if let Some(scene) = engine.get_scene_mut(scene_id) {
                    let _ = scene.group_selected_items(group_name, group_src_id, &sizes);
                }
            }
        }
        SourceAction::Ungroup(item_id) => {
            let mut engine = runtime.engine.write();
            engine.push_undo("Ungroup Items");
            if let Some(scene) = engine.get_scene_mut(scene_id) {
                let _ = scene.ungroup_item(item_id);
            }
        }
        SourceAction::Reorder { item_id, movement } => {
            let mut engine = runtime.engine.write();
            let _ = engine.reorder_scene_item(scene_id, item_id, movement);
        }
        SourceAction::RemoveItem(item_id) => {
            let mut engine = runtime.engine.write();
            let _ = engine.remove_scene_item(scene_id, item_id);
            if ui_state
                .rename_item_target
                .as_ref()
                .is_some_and(|(target_id, _)| *target_id == item_id)
            {
                ui_state.rename_item_target = None;
            }
        }
        SourceAction::RemoveSelected => {
            let mut engine = runtime.engine.write();
            let selected_ids: Vec<SceneItemId> = engine
                .get_scene(scene_id)
                .map(|scene| {
                    scene
                        .items
                        .iter()
                        .filter(|item| item.selected)
                        .map(|item| item.id)
                        .collect()
                })
                .unwrap_or_default();
            for item_id in selected_ids {
                let _ = engine.remove_scene_item(scene_id, item_id);
            }
        }
        SourceAction::AddNewSource {
            type_id,
            display_name,
        } => {
            if let Some(source_id) = runtime.create_and_add_source(&type_id, &display_name) {
                // Select the newly appended top item in the active edit scene.
                {
                    let mut engine = runtime.engine.write();
                    if let Some(scene) = engine.get_scene_mut(scene_id) {
                        if let Some(last_id) = scene.items.last().map(|i| i.id) {
                            scene.select_item(last_id, false);
                        }
                    }
                }
                ui_state.properties_source = Some(source_id);
                ui_state.set_status(format!("Added source: {display_name}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_type_glyph_covers_all_builtin_and_capture_types() {
        assert_eq!(source_type_glyph("color_source", false), "[C]");
        assert_eq!(source_type_glyph("image_source", false), "[I]");
        assert_eq!(source_type_glyph("text_source", false), "[T]");
        assert_eq!(source_type_glyph("slideshow", false), "[S]");
        assert_eq!(source_type_glyph("test_pattern", false), "[S]");
        assert_eq!(source_type_glyph("media_source", false), "[M]");
        assert_eq!(source_type_glyph("display_capture", false), "[D]");
        assert_eq!(source_type_glyph("window_capture", false), "[W]");
        assert_eq!(source_type_glyph("audio_input_capture", false), "[A]");
        assert_eq!(source_type_glyph("audio_output_capture", false), "[A]");
        assert_eq!(source_type_glyph("group", true), "[G]");

        // Every SourceRegistry descriptor produces a non-empty bracketed glyph.
        for desc in SourceRegistry::descriptors() {
            let g = source_type_glyph(desc.type_id, false);
            assert!(g.starts_with('[') && g.ends_with(']'));
        }
    }

    #[test]
    fn capture_source_entries_include_all_four_required_types() {
        let entries = capture_source_entries();
        assert_eq!(entries.len(), 4);
        let names: Vec<&str> = entries.iter().map(|(_, name, _)| *name).collect();
        assert_eq!(
            names,
            vec![
                "Display Capture",
                "Window Capture",
                "Audio Input Capture",
                "Audio Output Capture",
            ]
        );
    }

    #[test]
    fn display_order_reverses_back_to_front_draw_order() {
        let order: Vec<usize> = display_order_indices(4).collect();
        assert_eq!(order, vec![3, 2, 1, 0]);
        assert!(display_order_indices(0).next().is_none());
    }

    #[test]
    fn next_unique_source_name_avoids_collisions() {
        let existing = vec![
            "Color Source".to_owned(),
            "Color Source 2".to_owned(),
        ];
        assert_eq!(
            next_unique_source_name(&existing, "Color Source"),
            "Color Source 3"
        );
        assert_eq!(next_unique_source_name(&existing, "Image"), "Image");
    }
}
