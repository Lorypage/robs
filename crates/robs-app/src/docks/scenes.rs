//! OBS Studio 28+ Yami Scenes dock supporting List Mode, Grid Mode, inline rename,
//! right-click context menu actions, and scene reordering.

use egui::{
    Button, Color32, CornerRadius, FontId, Frame, Key, Margin, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, Vec2,
    text::{LayoutJob, TextFormat, TextWrapping},
};
use robs_core::SceneId;

use crate::icons::{Icon, flat_icon_button};
use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme;

/// Fixed height reserved for the pinned bottom toolbar panel in the Scenes dock.
const TOOLBAR_HEIGHT: f32 = 28.0;

/// Uniform height in logical pixels for each scene list row (OBS Yami standard).
const SCENE_ROW_HEIGHT: f32 = 26.0;

/// Minimum width per tile when laying out scenes in Grid Mode.
const GRID_MIN_TILE_WIDTH: f32 = 96.0;

/// Crisp light-grey text color for unselected scene rows (`#E6E8EE`).
const TEXT_UNSELECTED: Color32 = Color32::from_rgb(0xE6, 0xE8, 0xEE);

/// Computes a unique scene name based on `base` that does not collide with `existing`.
///
/// If `base` is already unused, returns `base`. Otherwise appends `" 2"`, `" 3"`, etc.
#[must_use]
pub fn next_unique_scene_name(existing: &[String], base: &str) -> String {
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

/// Calculates the responsive column count for Scenes Grid Mode given `available_width`.
///
/// Always returns at least `2` columns and at most `4` columns so scene tiles remain legible.
#[must_use]
pub fn grid_column_count(available_width: f32) -> usize {
    if !available_width.is_finite() || available_width <= 0.0 {
        return 2;
    }
    let cols = (available_width / GRID_MIN_TILE_WIDTH).floor() as usize;
    cols.clamp(2, 4)
}

/// Snapshot of scene list metadata captured under a short read lock.
struct ScenesSnapshot {
    scenes: Vec<(SceneId, String)>,
    program_scene: Option<SceneId>,
    preview_scene: Option<SceneId>,
    studio_mode: bool,
    grid_mode: bool,
}

/// Deferred user mutation collected during UI rendering and applied outside the read lock.
enum SceneAction {
    Select(SceneId),
    Create,
    StartRename(SceneId, String),
    CommitRename(SceneId, String),
    CancelRename,
    Duplicate(SceneId),
    MoveUp(SceneId),
    MoveDown(SceneId),
    Remove(SceneId),
    ToggleGridMode,
}

/// Renders the OBS Studio Yami Scenes dock.
///
/// Supports both **List Mode** and **Grid Mode** (`engine.global.ui.scenes_grid_mode`,
/// toggled via right-click context menu or View menu), single-click scene switching
/// (`set_preview_scene` in Studio Mode, `set_program_scene` otherwise), inline renaming
/// via `ui_state.rename_scene_target`, and a fixed `28px` flat bottom toolbar
/// (`Plus`, `Trash`, `ArrowUp`, `ArrowDown`).
pub fn render(ui: &mut egui::Ui, runtime: &mut StudioRuntime, ui_state: &mut UiState) {
    let snap = {
        let engine = runtime.engine.read();
        ScenesSnapshot {
            scenes: engine
                .collection
                .scenes
                .iter()
                .map(|s| (s.id, s.name.clone()))
                .collect(),
            program_scene: engine.collection.current_scene,
            preview_scene: engine.collection.current_preview_scene,
            studio_mode: engine.global.ui.studio_mode,
            grid_mode: engine.global.ui.scenes_grid_mode,
        }
    };

    let active_scene_id = if snap.studio_mode {
        snap.preview_scene.or(snap.program_scene)
    } else {
        snap.program_scene
    };

    let rename_focus_id = ui.scope_id().with("scene_inline_rename_needs_focus");
    let mut action: Option<SceneAction> = None;

    // Pinned 28px flat bottom toolbar: Plus, Trash, ArrowUp, ArrowDown.
    egui::Panel::bottom("robs_scenes_toolbar")
        .exact_size(TOOLBAR_HEIGHT)
        .resizable(false)
        .show_separator_line(true)
        .frame(
            Frame::new()
                .fill(theme::BG_BASE)
                .inner_margin(Margin::symmetric(4, 2)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let btn_size = Vec2::new(24.0, 22.0);

                if flat_icon_button(ui, btn_size, Icon::Plus, TEXT_UNSELECTED, "Add Scene")
                    .clicked()
                {
                    action = Some(SceneAction::Create);
                }

                let can_remove = active_scene_id.is_some() && snap.scenes.len() > 1;
                let remove_tint = if can_remove {
                    TEXT_UNSELECTED
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .add_enabled_ui(can_remove, |ui| {
                        flat_icon_button(
                            ui,
                            btn_size,
                            Icon::Trash,
                            remove_tint,
                            "Remove Selected Scene",
                        )
                    })
                    .inner
                    .clicked()
                {
                    if let Some(id) = active_scene_id {
                        action = Some(SceneAction::Remove(id));
                    }
                }

                let active_idx = active_scene_id
                    .and_then(|id| snap.scenes.iter().position(|(sid, _)| *sid == id));

                let can_up = active_idx.is_some_and(|idx| idx > 0);
                let up_tint = if can_up {
                    TEXT_UNSELECTED
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .add_enabled_ui(can_up, |ui| {
                        flat_icon_button(ui, btn_size, Icon::ArrowUp, up_tint, "Move Scene Up")
                    })
                    .inner
                    .clicked()
                {
                    if let Some(id) = active_scene_id {
                        action = Some(SceneAction::MoveUp(id));
                    }
                }

                let can_down = active_idx.is_some_and(|idx| idx + 1 < snap.scenes.len());
                let down_tint = if can_down {
                    TEXT_UNSELECTED
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .add_enabled_ui(can_down, |ui| {
                        flat_icon_button(
                            ui,
                            btn_size,
                            Icon::ArrowDown,
                            down_tint,
                            "Move Scene Down",
                        )
                    })
                    .inner
                    .clicked()
                {
                    if let Some(id) = active_scene_id {
                        action = Some(SceneAction::MoveDown(id));
                    }
                }
            });
        });

    // Main scrollable scene list/grid filling the exact remaining height without expanding the dock.
    egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("robs_scenes_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if snap.grid_mode {
                        render_grid_mode(
                            ui,
                            &snap,
                            active_scene_id,
                            ui_state,
                            rename_focus_id,
                            &mut action,
                        );
                    } else {
                        render_list_mode(
                            ui,
                            &snap,
                            active_scene_id,
                            ui_state,
                            rename_focus_id,
                            &mut action,
                        );
                    }
                });
        });

    if let Some(act) = action {
        apply_scene_action(ui, runtime, ui_state, rename_focus_id, act);
    }
}

/// Renders scenes in OBS's vertical list view with `26px` rows and `#284CB8` selection.
fn render_list_mode(
    ui: &mut egui::Ui,
    snap: &ScenesSnapshot,
    active_scene_id: Option<SceneId>,
    ui_state: &mut UiState,
    rename_focus_id: egui::Id,
    action: &mut Option<SceneAction>,
) {
    ui.spacing_mut().item_spacing.y = 2.0;
    let scene_count = snap.scenes.len();

    for (idx, (scene_id, name)) in snap.scenes.iter().enumerate() {
        let is_active = active_scene_id == Some(*scene_id);
        let is_program_in_studio = snap.studio_mode && snap.program_scene == Some(*scene_id);

        if ui_state
            .rename_scene_target
            .as_ref()
            .is_some_and(|(target_id, _)| *target_id == *scene_id)
        {
            render_inline_rename_editor(ui, *scene_id, ui_state, rename_focus_id, action);
            continue;
        }

        let desired_size = Vec2::new((ui.available_width() - 2.0).max(40.0), SCENE_ROW_HEIGHT);
        let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click());

        if ui.is_rect_visible(rect) {
            let bg = if is_active {
                theme::PRIMARY
            } else if response.hovered() {
                theme::BUTTON_HOVER
            } else {
                Color32::TRANSPARENT
            };

            if bg != Color32::TRANSPARENT {
                ui.painter().rect_filled(rect, CornerRadius::same(4), bg);
            }

            let text_color = if is_active {
                theme::TEXT
            } else {
                TEXT_UNSELECTED
            };

            let mut text_x = rect.min.x + 8.0;
            if is_program_in_studio {
                let dot_center = egui::pos2(rect.min.x + 10.0, rect.center().y);
                ui.painter().circle_filled(dot_center, 3.5, theme::GREEN);
                text_x += 10.0;
            }

            let max_text_w = (rect.max.x - text_x - 8.0).max(12.0);
            paint_truncated_label(
                ui.painter(),
                egui::pos2(text_x, rect.center().y),
                max_text_w,
                name,
                FontId::proportional(13.0),
                text_color,
                is_active,
            );
        }

        if response.double_clicked() {
            *action = Some(SceneAction::StartRename(*scene_id, name.clone()));
        } else if response.clicked() {
            *action = Some(SceneAction::Select(*scene_id));
        }

        attach_scene_context_menu(
            &response,
            *scene_id,
            name,
            idx,
            scene_count,
            snap.grid_mode,
            action,
        );
    }
}

/// Renders scenes in OBS's multi-column button grid view.
fn render_grid_mode(
    ui: &mut egui::Ui,
    snap: &ScenesSnapshot,
    active_scene_id: Option<SceneId>,
    ui_state: &mut UiState,
    rename_focus_id: egui::Id,
    action: &mut Option<SceneAction>,
) {
    let scene_count = snap.scenes.len();
    let avail_w = (ui.available_width() - 2.0).max(48.0);
    let cols = grid_column_count(avail_w);
    let spacing = ui.spacing().item_spacing.x;
    let tile_width =
        ((avail_w - spacing * (cols.saturating_sub(1) as f32)) / cols as f32).max(24.0);
    let tile_height = 34.0;

    for row_start in (0..scene_count).step_by(cols) {
        ui.horizontal(|ui| {
            for idx in row_start..(row_start + cols).min(scene_count) {
                let (scene_id, name) = &snap.scenes[idx];
                let is_active = active_scene_id == Some(*scene_id);
                let is_program_in_studio =
                    snap.studio_mode && snap.program_scene == Some(*scene_id);

                if ui_state
                    .rename_scene_target
                    .as_ref()
                    .is_some_and(|(target_id, _)| *target_id == *scene_id)
                {
                    ui.allocate_ui(Vec2::new(tile_width, tile_height), |ui| {
                        render_inline_rename_editor(
                            ui,
                            *scene_id,
                            ui_state,
                            rename_focus_id,
                            action,
                        );
                    });
                    continue;
                }

                let mut label = RichText::new(name).size(12.5);
                if is_active {
                    label = label.color(theme::TEXT).strong();
                } else {
                    label = label.color(TEXT_UNSELECTED);
                }

                let mut btn = Button::new(label)
                    .corner_radius(CornerRadius::same(4))
                    .wrap_mode(egui::TextWrapMode::Truncate);

                if is_active {
                    btn = btn.fill(theme::PRIMARY);
                }

                let response = ui.add_sized(Vec2::new(tile_width, tile_height), btn);

                if is_program_in_studio {
                    ui.painter().rect_stroke(
                        response.rect,
                        CornerRadius::same(4),
                        Stroke::new(1.5, theme::GREEN),
                        StrokeKind::Inside,
                    );
                }

                if response.double_clicked() {
                    *action = Some(SceneAction::StartRename(*scene_id, name.clone()));
                } else if response.clicked() {
                    *action = Some(SceneAction::Select(*scene_id));
                }

                attach_scene_context_menu(
                    &response,
                    *scene_id,
                    name,
                    idx,
                    scene_count,
                    snap.grid_mode,
                    action,
                );
            }
        });
    }
}

/// Paints a single-line label left-aligned vertically centered at `left_center`,
/// cleanly truncated with an ellipsis when wider than `max_width`.
fn paint_truncated_label(
    painter: &egui::Painter,
    left_center: egui::Pos2,
    max_width: f32,
    text: &str,
    font_id: FontId,
    color: Color32,
    bold: bool,
) {
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font_id, color));
    job.wrap = TextWrapping::truncate_at_width(max_width.max(8.0));
    let galley = painter.layout_job(job);
    let pos = egui::pos2(left_center.x, left_center.y - galley.size().y * 0.5);
    if bold {
        painter.galley(egui::pos2(pos.x + 0.45, pos.y), galley.clone(), color);
    }
    painter.galley(pos, galley, color);
}

/// Renders an inline single-line `TextEdit` editing `ui_state.rename_scene_target`.
fn render_inline_rename_editor(
    ui: &mut egui::Ui,
    scene_id: SceneId,
    ui_state: &mut UiState,
    rename_focus_id: egui::Id,
    action: &mut Option<SceneAction>,
) {
    let Some((_, ref mut draft)) = ui_state.rename_scene_target else {
        return;
    };
    let needs_focus = ui.data_mut(|d| d.get_temp::<bool>(rename_focus_id).unwrap_or(false));

    let resp = ui.add(
        TextEdit::singleline(draft)
            .desired_width((ui.available_width() - 8.0).max(32.0))
            .id(ui.scope_id().with(("scene_rename_edit", scene_id))),
    );

    if needs_focus {
        resp.request_focus();
        ui.data_mut(|d| d.insert_temp(rename_focus_id, false));
    }

    let escape_pressed = ui.input(|i| i.key_pressed(Key::Escape));
    let enter_pressed = ui.input(|i| i.key_pressed(Key::Enter));

    if escape_pressed {
        *action = Some(SceneAction::CancelRename);
    } else if enter_pressed || (resp.lost_focus() && !needs_focus) {
        *action = Some(SceneAction::CommitRename(scene_id, draft.clone()));
    }
}

/// Attaches the right-click context menu (`Rename`, `Duplicate`, `Move Up`, `Move Down`,
/// `Grid Mode` / `List Mode`, `Remove`) to a scene row or tile.
fn attach_scene_context_menu(
    response: &egui::Response,
    scene_id: SceneId,
    name: &str,
    idx: usize,
    scene_count: usize,
    grid_mode: bool,
    action: &mut Option<SceneAction>,
) {
    let scene_name = name.to_owned();
    response.context_menu(|ui| {
        if ui.button("Rename").clicked() {
            *action = Some(SceneAction::StartRename(scene_id, scene_name.clone()));
            ui.close();
        }
        if ui.button("Duplicate").clicked() {
            *action = Some(SceneAction::Duplicate(scene_id));
            ui.close();
        }
        ui.separator();
        if ui.add_enabled(idx > 0, Button::new("Move Up")).clicked() {
            *action = Some(SceneAction::MoveUp(scene_id));
            ui.close();
        }
        if ui
            .add_enabled(idx + 1 < scene_count, Button::new("Move Down"))
            .clicked()
        {
            *action = Some(SceneAction::MoveDown(scene_id));
            ui.close();
        }
        ui.separator();
        let mode_label = if grid_mode { "List Mode" } else { "Grid Mode" };
        if ui.button(mode_label).clicked() {
            *action = Some(SceneAction::ToggleGridMode);
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(scene_count > 1, Button::new("Remove"))
            .clicked()
        {
            *action = Some(SceneAction::Remove(scene_id));
            ui.close();
        }
    });
}

/// Executes a queued [`SceneAction`] against [`StudioRuntime`] and [`UiState`].
fn apply_scene_action(
    ui: &egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
    rename_focus_id: egui::Id,
    action: SceneAction,
) {
    match action {
        SceneAction::Select(id) => {
            let mut engine = runtime.engine.write();
            if engine.global.ui.studio_mode {
                let _ = engine.set_preview_scene(id);
            } else {
                let _ = engine.set_program_scene(id);
            }
        }
        SceneAction::Create => {
            let mut engine = runtime.engine.write();
            let existing: Vec<String> = engine
                .collection
                .scenes
                .iter()
                .map(|s| s.name.clone())
                .collect();
            let name = next_unique_scene_name(&existing, "Scene");
            if let Ok(new_id) = engine.create_scene(name) {
                if engine.global.ui.studio_mode {
                    let _ = engine.set_preview_scene(new_id);
                } else {
                    let _ = engine.set_program_scene(new_id);
                }
            }
        }
        SceneAction::StartRename(id, current_name) => {
            ui_state.rename_scene_target = Some((id, current_name));
            ui.data_mut(|d| {
                d.insert_temp(rename_focus_id, true);
            });
        }
        SceneAction::CommitRename(id, new_name) => {
            let trimmed = new_name.trim();
            if !trimmed.is_empty() {
                let mut engine = runtime.engine.write();
                let _ = engine.rename_scene(id, trimmed);
            }
            ui_state.rename_scene_target = None;
        }
        SceneAction::CancelRename => {
            ui_state.rename_scene_target = None;
        }
        SceneAction::Duplicate(id) => {
            let mut engine = runtime.engine.write();
            let base = engine
                .get_scene(id)
                .map(|s| format!("{} Copy", s.name))
                .unwrap_or_else(|| "Scene Copy".to_owned());
            let existing: Vec<String> = engine
                .collection
                .scenes
                .iter()
                .map(|s| s.name.clone())
                .collect();
            let new_name = next_unique_scene_name(&existing, &base);
            let _ = engine.duplicate_scene(id, new_name);
        }
        SceneAction::MoveUp(id) => {
            let mut engine = runtime.engine.write();
            if let Some(idx) = engine.collection.scenes.iter().position(|s| s.id == id) {
                if idx > 0 {
                    let _ = engine.reorder_scene(id, idx - 1);
                }
            }
        }
        SceneAction::MoveDown(id) => {
            let mut engine = runtime.engine.write();
            if let Some(idx) = engine.collection.scenes.iter().position(|s| s.id == id) {
                if idx + 1 < engine.collection.scenes.len() {
                    let _ = engine.reorder_scene(id, idx + 1);
                }
            }
        }
        SceneAction::Remove(id) => {
            let mut engine = runtime.engine.write();
            let _ = engine.remove_scene(id);
            if ui_state
                .rename_scene_target
                .as_ref()
                .is_some_and(|(target_id, _)| *target_id == id)
            {
                ui_state.rename_scene_target = None;
            }
        }
        SceneAction::ToggleGridMode => {
            let mut engine = runtime.engine.write();
            engine.global.ui.scenes_grid_mode = !engine.global.ui.scenes_grid_mode;
        }
    }
}

#[cfg(test)]
mod tests {
    use robs_core::StudioEngine;

    use super::*;

    #[test]
    fn next_unique_scene_name_avoids_collisions() {
        let existing = vec!["Scene".to_owned(), "Scene 2".to_owned()];
        assert_eq!(next_unique_scene_name(&existing, "Scene"), "Scene 3");
        assert_eq!(next_unique_scene_name(&existing, "Gameplay"), "Gameplay");
        assert_eq!(next_unique_scene_name(&[], "Scene"), "Scene");
    }

    #[test]
    fn grid_column_count_clamps_to_ergonomic_bounds() {
        assert_eq!(grid_column_count(0.0), 2);
        assert_eq!(grid_column_count(-10.0), 2);
        assert_eq!(grid_column_count(f32::NAN), 2);
        assert_eq!(grid_column_count(140.0), 2);
        assert_eq!(grid_column_count(300.0), 3);
        assert_eq!(grid_column_count(900.0), 4);
    }

    #[test]
    fn studio_mode_vs_standard_scene_switching_invariants() {
        let mut engine = StudioEngine::new_default();
        let s1 = engine.collection.scenes[0].id;
        let s2 = engine.create_scene("Scene 2").expect("create Scene 2");

        // Standard mode switches Program scene.
        assert!(!engine.global.ui.studio_mode);
        engine.set_program_scene(s2).expect("program switch");
        assert_eq!(engine.collection.current_scene, Some(s2));

        // Studio mode switches Preview scene without changing Program scene.
        engine.set_studio_mode(true);
        engine.set_preview_scene(s1).expect("preview switch");
        assert_eq!(engine.collection.current_preview_scene, Some(s1));
        assert_eq!(engine.collection.current_scene, Some(s2));
    }
}
