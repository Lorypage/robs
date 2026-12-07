//! Top-level 8-menu OBS Studio menu bar and global keyboard shortcut dispatcher.
//!
//! Provides the complete OBS-compatible menu hierarchy (`File`, `Edit`, `View`, `Docks`,
//! `Profile`, `Scene Collection`, `Tools`, `Help`) as well as non-intrusive global keyboard
//! shortcuts that automatically yield when any text field has keyboard focus.

use glam::Vec2;
use robs_core::{OrderMove, SceneId, SceneItemId, StudioEngine};

use crate::docks::default_dock_state;
use crate::icons::{Icon, paint_icon};
use crate::preview::{MAX_ZOOM_LEVEL, MIN_ZOOM_LEVEL};
use crate::runtime::StudioRuntime;
use crate::state::{DockKind, PreviewScaleMode, SettingsTab, UiState};
use crate::theme::{PRIMARY, PRIMARY_LIGHTER, TEXT, TEXT_MUTED};

/// Discrete zoom exponent step applied by `Edit -> Preview Scaling -> Zoom In / Out`.
const MENU_ZOOM_STEP: i32 = 4;

/// Discrete 2D transform operation triggered from `Edit -> Transform` or global hotkeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransformAction {
    /// Reset position, rotation, scale, alignment, bounds, and crop to defaults (`Ctrl+R`).
    Reset,
    /// Rotate 90 degrees clockwise.
    RotateCw90,
    /// Rotate 90 degrees counter-clockwise.
    RotateCcw90,
    /// Rotate 180 degrees.
    Rotate180,
    /// Mirror horizontally by negating `scale.x`.
    FlipHorizontal,
    /// Mirror vertically by negating `scale.y`.
    FlipVertical,
    /// Aspect-preserving fit inside the base canvas (`Ctrl+F`).
    FitToScreen,
    /// Non-uniform stretch to cover the entire base canvas (`Ctrl+S`).
    StretchToScreen,
    /// Center item AABB on both canvas axes (`Ctrl+D`).
    CenterToScreen,
    /// Center item AABB horizontally on the canvas.
    CenterHorizontally,
    /// Center item AABB vertically on the canvas.
    CenterVertically,
}

impl TransformAction {
    /// Human-readable status description for this transform action.
    #[must_use]
    pub const fn status_label(self) -> &'static str {
        match self {
            Self::Reset => "Transform reset",
            Self::RotateCw90 => "Rotated 90° CW",
            Self::RotateCcw90 => "Rotated 90° CCW",
            Self::Rotate180 => "Rotated 180°",
            Self::FlipHorizontal => "Flipped horizontally",
            Self::FlipVertical => "Flipped vertically",
            Self::FitToScreen => "Fit to screen",
            Self::StretchToScreen => "Stretched to screen",
            Self::CenterToScreen => "Centered to screen",
            Self::CenterHorizontally => "Centered horizontally",
            Self::CenterVertically => "Centered vertically",
        }
    }
}

/// Renders the full 8-menu OBS Studio top menu bar.
///
/// Menus rendered left-to-right:
/// 1. **File**
/// 2. **Edit**
/// 3. **View**
/// 4. **Docks**
/// 5. **Profile**
/// 6. **Scene Collection**
/// 7. **Tools**
/// 8. **Help**
pub fn render_menu_bar(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    egui::MenuBar::new().ui(ui, |ui| {
        render_file_menu(ctx, ui, runtime, ui_state);
        render_edit_menu(ui, runtime, ui_state);
        render_view_menu(ctx, ui, runtime, ui_state);
        render_docks_menu(ui, runtime, ui_state);
        render_profile_menu(ui, runtime, ui_state);
        render_scene_collection_menu(ui, runtime, ui_state);
        render_tools_menu(ui, runtime, ui_state);
        render_help_menu(ui, ui_state);

        // Non-intrusive right-aligned update pill whenever a newer release or hotfix is available.
        if let Some(tag) = ui_state
            .updater
            .available_release()
            .map(|rel| rel.tag_name.clone())
        {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let pill_resp = egui::Frame::new()
                    .fill(PRIMARY)
                    .stroke(egui::Stroke::new(1.0, PRIMARY_LIGHTER))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(8, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let (icon_rect, _) = ui.allocate_exact_size(
                                egui::vec2(12.0, 12.0),
                                egui::Sense::hover(),
                            );
                            paint_icon(ui.painter(), icon_rect, Icon::Import, TEXT);
                            ui.label(
                                egui::RichText::new(format!("Update available ({tag})"))
                                    .size(11.5)
                                    .strong()
                                    .color(TEXT),
                            );
                        });
                    })
                    .response
                    .interact(egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to review and install the latest ROBS Studio update");

                if pill_resp.clicked() {
                    ui_state.show_updater = true;
                }
            });
        }
    });
}

/// Handles global Studio keyboard shortcuts when no text input owns keyboard focus.
///
/// Supported shortcuts:
/// - `Ctrl+Z` — Undo
/// - `Ctrl+Shift+Z` / `Ctrl+Y` — Redo
/// - `Ctrl+F` — Fit selected source(s) to screen
/// - `Ctrl+S` — Stretch selected source(s) to screen
/// - `Ctrl+D` — Center selected source(s) to screen
/// - `Ctrl+R` — Reset selected source(s) transform
/// - `Ctrl+E` — Open Edit Transform dialog
/// - `F11` — Toggle Fullscreen Interface
pub fn handle_global_shortcuts(
    ctx: &egui::Context,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    if ctx.egui_wants_keyboard_input() {
        return;
    }

    let (
        toggle_fullscreen,
        do_redo,
        do_undo,
        do_fit,
        do_stretch,
        do_center,
        do_reset,
        do_edit_transform,
    ) = ctx.input(|i| {
        let cmd = i.modifiers.command;
        let shift = i.modifiers.shift;
        let alt = i.modifiers.alt;

        let f11 = !cmd && !alt && i.key_pressed(egui::Key::F11);
        let redo = cmd
            && !alt
            && ((shift && i.key_pressed(egui::Key::Z)) || (!shift && i.key_pressed(egui::Key::Y)));
        let undo = cmd && !shift && !alt && i.key_pressed(egui::Key::Z);
        let fit = cmd && !shift && !alt && i.key_pressed(egui::Key::F);
        let stretch = cmd && !shift && !alt && i.key_pressed(egui::Key::S);
        let center = cmd && !shift && !alt && i.key_pressed(egui::Key::D);
        let reset = cmd && !shift && !alt && i.key_pressed(egui::Key::R);
        let edit_tf = cmd && !shift && !alt && i.key_pressed(egui::Key::E);

        (f11, redo, undo, fit, stretch, center, reset, edit_tf)
    });

    if toggle_fullscreen {
        toggle_fullscreen_interface(ctx, ui_state);
    }

    if do_redo {
        execute_redo(runtime, ui_state);
    } else if do_undo {
        execute_undo(runtime, ui_state);
    }

    if do_fit {
        execute_transform(runtime, ui_state, TransformAction::FitToScreen);
    } else if do_stretch {
        execute_transform(runtime, ui_state, TransformAction::StretchToScreen);
    } else if do_center {
        execute_transform(runtime, ui_state, TransformAction::CenterToScreen);
    } else if do_reset {
        execute_transform(runtime, ui_state, TransformAction::Reset);
    } else if do_edit_transform && has_selected_scene_items(runtime) {
        ui_state.show_transform_dialog = true;
    }
}

/// Renders the **File** menu.
fn render_file_menu(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    ui.menu_button("File", |ui| {
        if ui.button("Import Legacy OBS Settings...").clicked() {
            ui_state.show_obs_import = true;
            ui.close();
        }
        if ui.button("Save Scene Collection").clicked() {
            save_with_status(runtime, ui_state, "Scene collection saved");
            ui.close();
        }

        ui.separator();

        if ui.button("Settings...").clicked() {
            ui_state.show_settings = true;
            ui.close();
        }

        ui.separator();

        if ui.button("Exit").clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            ui.close();
        }
    });
}

/// Renders the **Edit** menu.
fn render_edit_menu(
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let (can_undo, undo_label, can_redo, redo_label, has_selection, mut preview_locked) = {
        let engine = runtime.engine.read();
        let has_sel = active_scene_has_selection(&engine);
        (
            engine.undo_stack.can_undo(),
            engine.undo_stack.undo_label().map(str::to_owned),
            engine.undo_stack.can_redo(),
            engine.undo_stack.redo_label().map(str::to_owned),
            has_sel,
            engine.global.ui.preview_locked,
        )
    };

    ui.menu_button("Edit", |ui| {
        let undo_text = match &undo_label {
            Some(label) => format!("Undo {label}"),
            None => "Undo".to_owned(),
        };
        if ui
            .add_enabled(can_undo, egui::Button::new(undo_text).shortcut_text("Ctrl+Z"))
            .clicked()
        {
            execute_undo(runtime, ui_state);
            ui.close();
        }

        let redo_text = match &redo_label {
            Some(label) => format!("Redo {label}"),
            None => "Redo".to_owned(),
        };
        if ui
            .add_enabled(
                can_redo,
                egui::Button::new(redo_text).shortcut_text("Ctrl+Shift+Z"),
            )
            .clicked()
        {
            execute_redo(runtime, ui_state);
            ui.close();
        }

        ui.separator();

        // Transform submenu
        ui.menu_button("Transform", |ui| {
            if ui
                .add_enabled(
                    has_selection,
                    egui::Button::new("Edit Transform...").shortcut_text("Ctrl+E"),
                )
                .clicked()
            {
                ui_state.show_transform_dialog = true;
                ui.close();
            }
            if ui
                .add_enabled(
                    has_selection,
                    egui::Button::new("Reset Transform").shortcut_text("Ctrl+R"),
                )
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::Reset);
                ui.close();
            }

            ui.separator();

            if ui
                .add_enabled(has_selection, egui::Button::new("Rotate 90 degrees CW"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::RotateCw90);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Rotate 90 degrees CCW"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::RotateCcw90);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Rotate 180 degrees"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::Rotate180);
                ui.close();
            }

            ui.separator();

            if ui
                .add_enabled(has_selection, egui::Button::new("Flip Horizontal"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::FlipHorizontal);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Flip Vertical"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::FlipVertical);
                ui.close();
            }

            ui.separator();

            if ui
                .add_enabled(
                    has_selection,
                    egui::Button::new("Fit to screen").shortcut_text("Ctrl+F"),
                )
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::FitToScreen);
                ui.close();
            }
            if ui
                .add_enabled(
                    has_selection,
                    egui::Button::new("Stretch to screen").shortcut_text("Ctrl+S"),
                )
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::StretchToScreen);
                ui.close();
            }
            if ui
                .add_enabled(
                    has_selection,
                    egui::Button::new("Center to screen").shortcut_text("Ctrl+D"),
                )
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::CenterToScreen);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Center Horizontally"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::CenterHorizontally);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Center Vertically"))
                .clicked()
            {
                execute_transform(runtime, ui_state, TransformAction::CenterVertically);
                ui.close();
            }
        });

        // Order submenu
        ui.menu_button("Order", |ui| {
            if ui
                .add_enabled(has_selection, egui::Button::new("Move Up"))
                .clicked()
            {
                execute_order_move(runtime, ui_state, OrderMove::Up);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Move Down"))
                .clicked()
            {
                execute_order_move(runtime, ui_state, OrderMove::Down);
                ui.close();
            }

            ui.separator();

            if ui
                .add_enabled(has_selection, egui::Button::new("Move to Top"))
                .clicked()
            {
                execute_order_move(runtime, ui_state, OrderMove::Top);
                ui.close();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new("Move to Bottom"))
                .clicked()
            {
                execute_order_move(runtime, ui_state, OrderMove::Bottom);
                ui.close();
            }
        });

        ui.separator();

        // Preview Scaling submenu
        ui.menu_button("Preview Scaling", |ui| {
            if ui
                .radio_value(
                    &mut ui_state.preview.scale_mode,
                    PreviewScaleMode::ScaleToWindow,
                    "Scale to Window",
                )
                .clicked()
            {
                ui_state.preview.zoom_level = 0;
                ui_state.preview.pan_offset = egui::Vec2::ZERO;
                ui.close();
            }
            if ui
                .radio_value(
                    &mut ui_state.preview.scale_mode,
                    PreviewScaleMode::Canvas,
                    "Canvas",
                )
                .clicked()
            {
                ui.close();
            }
            if ui
                .radio_value(
                    &mut ui_state.preview.scale_mode,
                    PreviewScaleMode::Output,
                    "Output",
                )
                .clicked()
            {
                ui.close();
            }

            ui.separator();

            if ui.button("Zoom In").clicked() {
                ui_state.preview.zoom_level = (ui_state.preview.zoom_level + MENU_ZOOM_STEP)
                    .clamp(MIN_ZOOM_LEVEL, MAX_ZOOM_LEVEL);
                ui.close();
            }
            if ui.button("Zoom Out").clicked() {
                ui_state.preview.zoom_level = (ui_state.preview.zoom_level - MENU_ZOOM_STEP)
                    .clamp(MIN_ZOOM_LEVEL, MAX_ZOOM_LEVEL);
                ui.close();
            }
            if ui.button("Reset Zoom").clicked() {
                ui_state.preview.zoom_level = 0;
                ui_state.preview.pan_offset = egui::Vec2::ZERO;
                ui.close();
            }
        });

        if ui.checkbox(&mut preview_locked, "Lock Preview").changed() {
            runtime.engine.write().global.ui.preview_locked = preview_locked;
            ui_state.set_status(if preview_locked {
                "Preview locked"
            } else {
                "Preview unlocked"
            });
            ui.close();
        }

        ui.separator();

        if ui.button("Advanced Audio Properties").clicked() {
            ui_state.show_adv_audio = true;
            ui.close();
        }
    });
}

/// Renders the **View** menu.
fn render_view_menu(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let (
        mut scenes_grid_mode,
        mut show_context_bar,
        mut show_source_icons,
        mut show_status_bar,
        mut show_safe_areas,
        mut show_spacing_helpers,
    ) = {
        let ui_cfg = &runtime.engine.read().global.ui;
        (
            ui_cfg.scenes_grid_mode,
            ui_cfg.show_context_bar,
            ui_cfg.show_source_icons,
            ui_cfg.show_status_bar,
            ui_cfg.show_safe_areas,
            ui_cfg.show_spacing_helpers,
        )
    };

    ui.menu_button("View", |ui| {
        if ui.button("Reset UI").clicked() {
            ui_state.dock_state = default_dock_state();
            ui_state.preview.scale_mode = PreviewScaleMode::ScaleToWindow;
            ui_state.preview.zoom_level = 0;
            ui_state.preview.pan_offset = egui::Vec2::ZERO;
            {
                let mut engine = runtime.engine.write();
                engine.global.ui.docks_locked = false;
                engine.global.ui.preview_locked = false;
                engine.global.ui.show_context_bar = true;
                engine.global.ui.show_source_icons = true;
                engine.global.ui.show_status_bar = true;
                engine.global.ui.scenes_grid_mode = false;
            }
            ui_state.set_status("UI layout reset to defaults");
            ui.close();
        }

        let mut fullscreen = ui_state.fullscreen;
        if ui.checkbox(&mut fullscreen, "Fullscreen Interface (F11)").changed() {
            toggle_fullscreen_interface(ctx, ui_state);
            ui.close();
        }

        ui.separator();

        if ui.checkbox(&mut scenes_grid_mode, "Scenes Grid Mode").changed() {
            runtime.engine.write().global.ui.scenes_grid_mode = scenes_grid_mode;
            ui.close();
        }
        if ui.checkbox(&mut show_context_bar, "Source Context Bar").changed() {
            runtime.engine.write().global.ui.show_context_bar = show_context_bar;
            ui.close();
        }
        if ui.checkbox(&mut show_source_icons, "Source Icons").changed() {
            runtime.engine.write().global.ui.show_source_icons = show_source_icons;
            ui.close();
        }
        if ui.checkbox(&mut show_status_bar, "Status Bar").changed() {
            runtime.engine.write().global.ui.show_status_bar = show_status_bar;
            ui.close();
        }

        ui.separator();

        if ui.checkbox(&mut show_safe_areas, "Safe Areas").changed() {
            runtime.engine.write().global.ui.show_safe_areas = show_safe_areas;
            ui.close();
        }
        if ui.checkbox(&mut show_spacing_helpers, "Spacing Helpers").changed() {
            runtime.engine.write().global.ui.show_spacing_helpers = show_spacing_helpers;
            ui.close();
        }

        ui.separator();

        if ui.button("Stats").clicked() {
            ensure_dock_visible(&mut ui_state.dock_state, DockKind::Stats);
            ui.close();
        }
    });
}

/// Renders the **Docks** menu.
fn render_docks_menu(
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let mut docks_locked = runtime.engine.read().global.ui.docks_locked;

    ui.menu_button("Docks", |ui| {
        if ui.checkbox(&mut docks_locked, "Lock Docks").changed() {
            runtime.engine.write().global.ui.docks_locked = docks_locked;
            ui_state.set_status(if docks_locked {
                "Docks locked"
            } else {
                "Docks unlocked"
            });
            ui.close();
        }
        if ui.button("Reset Docks").clicked() {
            ui_state.dock_state = default_dock_state();
            ui_state.set_status("Dock layout reset to defaults");
            ui.close();
        }

        ui.separator();

        for kind in DockKind::ALL {
            let mut is_open = ui_state.dock_state.find_tab(&kind).is_some();
            if ui.checkbox(&mut is_open, kind.title()).changed() {
                toggle_dock(&mut ui_state.dock_state, kind);
                ui.close();
            }
        }
    });
}

/// Renders the **Profile** menu.
fn render_profile_menu(
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let profile_name = runtime.engine.read().profile.name.clone();

    ui.menu_button("Profile", |ui| {
        ui.label(
            egui::RichText::new(format!("Active Profile: {profile_name}")).color(TEXT_MUTED),
        );
        ui.separator();
        if ui.button("Save Profile").clicked() {
            save_with_status(runtime, ui_state, format!("Profile '{profile_name}' saved"));
            ui.close();
        }
    });
}

/// Renders the **Scene Collection** menu.
fn render_scene_collection_menu(
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let collection_name = runtime.engine.read().collection.name.clone();

    ui.menu_button("Scene Collection", |ui| {
        ui.label(
            egui::RichText::new(format!("Active Collection: {collection_name}"))
                .color(TEXT_MUTED),
        );
        ui.separator();

        if ui.button("New Scene").clicked() {
            let created = {
                let mut engine = runtime.engine.write();
                let next_name = next_scene_name(&engine);
                match engine.create_scene(next_name.clone()) {
                    Ok(id) => {
                        if engine.global.ui.studio_mode {
                            let _ = engine.set_preview_scene(id);
                        } else {
                            let _ = engine.set_program_scene(id);
                        }
                        Ok(next_name)
                    }
                    Err(err) => Err(err.to_string()),
                }
            };
            match created {
                Ok(name) => ui_state.set_status(format!("Created scene '{name}'")),
                Err(err) => ui_state.set_status(format!("Failed to create scene: {err}")),
            }
            ui.close();
        }

        if ui.button("Import from OBS Studio...").clicked() {
            ui_state.show_obs_import = true;
            ui.close();
        }

        ui.separator();

        if ui.button("Save Collection").clicked() {
            save_with_status(
                runtime,
                ui_state,
                format!("Collection '{collection_name}' saved"),
            );
            ui.close();
        }
    });
}

/// Renders the **Tools** menu.
fn render_tools_menu(
    ui: &mut egui::Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    ui.menu_button("Tools", |ui| {
        if ui.button("WebSocket Server Settings").clicked() {
            ui_state.settings_tab = SettingsTab::Advanced;
            ui_state.show_settings = true;
            ui.close();
        }

        let ws_label = if runtime.websocket_running {
            "Stop WebSocket Server"
        } else {
            "Start WebSocket Server"
        };
        if ui.button(ws_label).clicked() {
            match runtime.toggle_websocket_server() {
                Ok(true) => {
                    let addr = runtime
                        .websocket_addr
                        .as_deref()
                        .unwrap_or("127.0.0.1:4455");
                    ui_state.set_status(format!("WebSocket server started on {addr}"));
                }
                Ok(false) => {
                    ui_state.set_status("WebSocket server stopped");
                }
                Err(err) => {
                    ui_state.set_status(format!("WebSocket error: {err}"));
                }
            }
            ui.close();
        }

        ui.separator();

        if ui.button("Reset Telemetry Stats").clicked() {
            runtime.reset_stats();
            ui_state.set_status("Telemetry stats reset");
            ui.close();
        }
    });
}

/// Renders the **Help** menu.
fn render_help_menu(ui: &mut egui::Ui, ui_state: &mut UiState) {
    ui.menu_button("Help", |ui| {
        if ui.button("Check for Updates...").clicked() {
            ui_state.show_updater = true;
            ui_state.updater.check_for_updates(false);
            ui.close();
        }
        ui.separator();
        if ui.button("About ROBS").clicked() {
            ui_state.show_about = true;
            ui.close();
        }
    });
}

/// Toggles fullscreen viewport state and updates `ui_state.fullscreen`.
fn toggle_fullscreen_interface(ctx: &egui::Context, ui_state: &mut UiState) {
    ui_state.fullscreen = !ui_state.fullscreen;
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(ui_state.fullscreen));
    ui_state.set_status(if ui_state.fullscreen {
        "Entered fullscreen interface"
    } else {
        "Exited fullscreen interface"
    });
}

/// Saves profile, global config, and scene collection and posts a status bar notification.
fn save_with_status(runtime: &StudioRuntime, ui_state: &mut UiState, ok_msg: impl Into<String>) {
    match runtime.save_all() {
        Ok(()) => ui_state.set_status(ok_msg),
        Err(err) => ui_state.set_status(format!("Save failed: {err}")),
    }
}

/// Performs an engine undo and reports the reverted action label in the status bar.
fn execute_undo(runtime: &mut StudioRuntime, ui_state: &mut UiState) {
    let undone = runtime.engine.write().undo();
    if let Some(label) = undone {
        ui_state.set_status(format!("Undid: {label}"));
    }
}

/// Performs an engine redo and reports the reapplied action label in the status bar.
fn execute_redo(runtime: &mut StudioRuntime, ui_state: &mut UiState) {
    let redone = runtime.engine.write().redo();
    if let Some(label) = redone {
        ui_state.set_status(format!("Redid: {label}"));
    }
}

/// Applies `action` to all unlocked selected items in the active edit scene and updates status.
fn execute_transform(
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
    action: TransformAction,
) {
    let updated = {
        let mut engine = runtime.engine.write();
        apply_transform_action(&mut engine, action)
    };
    if updated > 0 {
        ui_state.set_status(action.status_label());
    }
}

/// Applies `movement` to selected items in the active edit scene and updates status.
fn execute_order_move(runtime: &mut StudioRuntime, ui_state: &mut UiState, movement: OrderMove) {
    let moved = {
        let mut engine = runtime.engine.write();
        apply_order_move(&mut engine, movement)
    };
    if moved > 0 {
        let msg = match movement {
            OrderMove::Up => "Moved source up",
            OrderMove::Down => "Moved source down",
            OrderMove::Top => "Moved source to top",
            OrderMove::Bottom => "Moved source to bottom",
        };
        ui_state.set_status(msg);
    }
}

/// Returns `true` if the active edit scene currently has at least one selected item.
fn has_selected_scene_items(runtime: &StudioRuntime) -> bool {
    let engine = runtime.engine.read();
    active_scene_has_selection(&engine)
}

/// Returns `true` if `engine`'s active edit scene has at least one selected item.
fn active_scene_has_selection(engine: &StudioEngine) -> bool {
    let Some(scene_id) = engine.active_edit_scene_id() else {
        return false;
    };
    engine
        .get_scene(scene_id)
        .is_some_and(|scene| scene.items.iter().any(|item| item.selected))
}

/// Applies a [`TransformAction`] to every unlocked selected item in `engine`'s active edit scene.
///
/// Returns the number of scene items whose transform was updated.
pub fn apply_transform_action(engine: &mut StudioEngine, action: TransformAction) -> usize {
    let Some(scene_id) = engine.active_edit_scene_id() else {
        return 0;
    };

    let canvas_size = Vec2::new(
        engine.profile.video.base_width.max(1) as f32,
        engine.profile.video.base_height.max(1) as f32,
    );

    let targets: Vec<(SceneItemId, Vec2, robs_core::Transform2D)> = {
        let Some(scene) = engine.get_scene(scene_id) else {
            return 0;
        };
        scene
            .items
            .iter()
            .filter(|item| item.selected && !item.locked)
            .map(|item| {
                let src_size = resolve_source_size(engine, item.source_id, canvas_size);
                (item.id, src_size, item.transform.clone())
            })
            .collect()
    };

    let mut updated = 0;
    for (item_id, src_size, mut transform) in targets {
        match action {
            TransformAction::Reset => transform.reset(),
            TransformAction::RotateCw90 => transform.rotate_by(90.0),
            TransformAction::RotateCcw90 => transform.rotate_by(-90.0),
            TransformAction::Rotate180 => transform.rotate_by(180.0),
            TransformAction::FlipHorizontal => transform.flip_horizontal(),
            TransformAction::FlipVertical => transform.flip_vertical(),
            TransformAction::FitToScreen => transform.fit_to_screen(src_size, canvas_size),
            TransformAction::StretchToScreen => transform.stretch_to_screen(src_size, canvas_size),
            TransformAction::CenterToScreen => transform.center_to_screen(src_size, canvas_size),
            TransformAction::CenterHorizontally => {
                transform.center_horizontally(src_size, canvas_size);
            }
            TransformAction::CenterVertically => {
                transform.center_vertically(src_size, canvas_size);
            }
        }
        if engine.set_item_transform(scene_id, item_id, transform).is_ok() {
            updated += 1;
        }
    }

    updated
}

/// Resolves a source's nominal pixel dimensions from its settings, falling back to `canvas_size`.
fn resolve_source_size(
    engine: &StudioEngine,
    source_id: robs_core::SourceId,
    canvas_size: Vec2,
) -> Vec2 {
    if let Some(source) = engine.get_source(source_id) {
        let w = source.settings.get_i64("width");
        let h = source.settings.get_i64("height");
        if w > 0 && h > 0 {
            return Vec2::new(w as f32, h as f32);
        }
    }
    canvas_size
}

/// Reorders all selected items in `engine`'s active edit scene according to `movement`.
///
/// Preserves relative ordering among multi-selected items when shifting up or down.
/// Returns the number of reordered items.
pub fn apply_order_move(engine: &mut StudioEngine, movement: OrderMove) -> usize {
    let Some(scene_id) = engine.active_edit_scene_id() else {
        return 0;
    };

    let mut selected_ids: Vec<SceneItemId> = {
        let Some(scene) = engine.get_scene(scene_id) else {
            return 0;
        };
        scene
            .items
            .iter()
            .filter(|item| item.selected)
            .map(|item| item.id)
            .collect()
    };

    // When moving upward or to the bottom, iterate in the order that preserves multi-selection order.
    if matches!(movement, OrderMove::Up | OrderMove::Bottom) {
        selected_ids.reverse();
    }

    let mut moved = 0;
    for item_id in selected_ids {
        if engine
            .reorder_scene_item(scene_id, item_id, movement)
            .is_ok()
        {
            moved += 1;
        }
    }
    moved
}

/// Toggles the visibility of `kind` inside `dock_state`.
///
/// If the dock tab is currently open, it is removed and `false` is returned.
/// Otherwise, it is appended to the focused leaf and `true` is returned.
pub fn toggle_dock(dock_state: &mut egui_dock::DockState<DockKind>, kind: DockKind) -> bool {
    if let Some(path) = dock_state.find_tab(&kind) {
        dock_state.remove_tab(path);
        false
    } else {
        dock_state.push_to_focused_leaf(kind);
        true
    }
}

/// Ensures `kind` is open and active inside `dock_state`.
pub fn ensure_dock_visible(dock_state: &mut egui_dock::DockState<DockKind>, kind: DockKind) {
    if let Some(path) = dock_state.find_tab(&kind) {
        let _ = dock_state.set_active_tab(path);
    } else {
        dock_state.push_to_focused_leaf(kind);
    }
}

/// Generates the next unique default scene name (`"Scene 2"`, `"Scene 3"`, ...).
#[must_use]
pub fn next_scene_name(engine: &StudioEngine) -> String {
    let mut index = engine.collection.scenes.len().saturating_add(1).max(1);
    loop {
        let candidate = if index == 1 {
            "Scene".to_owned()
        } else {
            format!("Scene {index}")
        };
        if !engine.collection.scenes.iter().any(|s| s.name == candidate) {
            return candidate;
        }
        index += 1;
    }
}

/// Helper for tests and callers wanting the active scene ID if present.
#[allow(dead_code)]
fn active_scene_id(engine: &StudioEngine) -> Option<SceneId> {
    engine.active_edit_scene_id()
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::{BoundsType, SourceCaps, SourceKind};

    fn engine_with_single_selected_item(width: i64, height: i64) -> (StudioEngine, SceneId, SceneItemId) {
        let mut engine = StudioEngine::new_default();
        let scene_id = engine.active_edit_scene_id().expect("default scene");
        let src_id = engine
            .create_source("color_source", "Color", SourceKind::Input, SourceCaps::VIDEO)
            .expect("create source");
        if let Some(src) = engine.get_source_mut(src_id) {
            src.settings.set_i64("width", width);
            src.settings.set_i64("height", height);
        }
        let item_id = engine
            .add_source_to_scene(scene_id, src_id)
            .expect("add item");
        engine
            .get_scene_mut(scene_id)
            .expect("scene")
            .select_item(item_id, false);
        (engine, scene_id, item_id)
    }

    #[test]
    fn transform_actions_update_selected_item_and_respect_locks() {
        let (mut engine, scene_id, item_id) = engine_with_single_selected_item(640, 360);

        // Rotate CW 90, CCW 90, 180.
        assert_eq!(apply_transform_action(&mut engine, TransformAction::RotateCw90), 1);
        assert_eq!(
            engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform.rot_deg,
            90.0
        );
        assert_eq!(apply_transform_action(&mut engine, TransformAction::RotateCcw90), 1);
        assert_eq!(
            engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform.rot_deg,
            0.0
        );
        assert_eq!(apply_transform_action(&mut engine, TransformAction::Rotate180), 1);
        assert_eq!(
            engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform.rot_deg,
            180.0
        );

        // Flip horizontal & vertical.
        assert_eq!(apply_transform_action(&mut engine, TransformAction::FlipHorizontal), 1);
        assert_eq!(apply_transform_action(&mut engine, TransformAction::FlipVertical), 1);
        let tf = &engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform;
        assert_eq!(tf.scale, Vec2::new(-1.0, -1.0));

        // Reset restores identity.
        assert_eq!(apply_transform_action(&mut engine, TransformAction::Reset), 1);
        let tf = &engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform;
        assert_eq!(tf.pos, Vec2::ZERO);
        assert_eq!(tf.rot_deg, 0.0);
        assert_eq!(tf.scale, Vec2::ONE);

        // Center horizontally, vertically, and to screen on 1920x1080 canvas with 640x360 source.
        assert_eq!(apply_transform_action(&mut engine, TransformAction::CenterHorizontally), 1);
        let tf = &engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform;
        assert!((tf.pos.x - 640.0).abs() < 1e-3);
        assert!((tf.pos.y - 0.0).abs() < 1e-3);

        assert_eq!(apply_transform_action(&mut engine, TransformAction::CenterVertically), 1);
        let tf = &engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform;
        assert!((tf.pos.x - 640.0).abs() < 1e-3);
        assert!((tf.pos.y - 360.0).abs() < 1e-3);

        // Fit & Stretch set expected bounds types.
        assert_eq!(apply_transform_action(&mut engine, TransformAction::FitToScreen), 1);
        assert_eq!(
            engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform.bounds_type,
            BoundsType::ScaleInner
        );
        assert_eq!(apply_transform_action(&mut engine, TransformAction::StretchToScreen), 1);
        assert_eq!(
            engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform.bounds_type,
            BoundsType::Stretch
        );

        // Locked items are never mutated by transform actions.
        engine.set_item_locked(scene_id, item_id, true).expect("lock");
        assert_eq!(apply_transform_action(&mut engine, TransformAction::Reset), 0);
        assert_eq!(
            engine.get_scene(scene_id).unwrap().get_item(item_id).unwrap().transform.bounds_type,
            BoundsType::Stretch
        );
    }

    #[test]
    fn order_move_reorders_selected_items_in_scene() {
        let mut engine = StudioEngine::new_default();
        let scene_id = active_scene_id(&engine).expect("scene");
        let s1 = engine
            .create_source("color_source", "S1", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        let s2 = engine
            .create_source("color_source", "S2", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();
        let s3 = engine
            .create_source("color_source", "S3", SourceKind::Input, SourceCaps::VIDEO)
            .unwrap();

        let id1 = engine.add_source_to_scene(scene_id, s1).unwrap();
        let id2 = engine.add_source_to_scene(scene_id, s2).unwrap();
        let id3 = engine.add_source_to_scene(scene_id, s3).unwrap();

        // Select bottommost item (id1) and move it up -> [id2, id1, id3].
        engine.get_scene_mut(scene_id).unwrap().select_item(id1, false);
        assert_eq!(apply_order_move(&mut engine, OrderMove::Up), 1);
        let ids: Vec<_> = engine.get_scene(scene_id).unwrap().items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![id2, id1, id3]);

        // Move to Top -> [id2, id3, id1].
        assert_eq!(apply_order_move(&mut engine, OrderMove::Top), 1);
        let ids: Vec<_> = engine.get_scene(scene_id).unwrap().items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![id2, id3, id1]);

        // Move Down -> [id2, id1, id3].
        assert_eq!(apply_order_move(&mut engine, OrderMove::Down), 1);
        let ids: Vec<_> = engine.get_scene(scene_id).unwrap().items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![id2, id1, id3]);

        // Move to Bottom -> [id1, id2, id3].
        assert_eq!(apply_order_move(&mut engine, OrderMove::Bottom), 1);
        let ids: Vec<_> = engine.get_scene(scene_id).unwrap().items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![id1, id2, id3]);
    }

    #[test]
    fn toggle_and_ensure_dock_visibility_work_for_all_docks() {
        let mut dock_state = default_dock_state();

        // Default layout opens the 5 classic OBS bottom docks and omits Stats until toggled.
        assert!(dock_state.find_tab(&DockKind::Stats).is_none());
        for kind in [
            DockKind::Scenes,
            DockKind::Sources,
            DockKind::AudioMixer,
            DockKind::Transitions,
            DockKind::Controls,
        ] {
            assert!(
                dock_state.find_tab(&kind).is_some(),
                "default layout should include {kind:?}"
            );
            // Toggle off.
            assert!(!toggle_dock(&mut dock_state, kind));
            assert!(dock_state.find_tab(&kind).is_none());
            // Toggle back on.
            assert!(toggle_dock(&mut dock_state, kind));
            assert!(dock_state.find_tab(&kind).is_some());
        }

        // Toggle Stats on, off, then restore via ensure_dock_visible.
        assert!(toggle_dock(&mut dock_state, DockKind::Stats));
        assert!(dock_state.find_tab(&DockKind::Stats).is_some());
        assert!(!toggle_dock(&mut dock_state, DockKind::Stats));
        assert!(dock_state.find_tab(&DockKind::Stats).is_none());
        ensure_dock_visible(&mut dock_state, DockKind::Stats);
        assert!(dock_state.find_tab(&DockKind::Stats).is_some());
    }

    #[test]
    fn next_scene_name_skips_existing_names() {
        let mut engine = StudioEngine::new_default();
        assert_eq!(next_scene_name(&engine), "Scene 2");
        engine.create_scene("Scene 2").unwrap();
        assert_eq!(next_scene_name(&engine), "Scene 3");
        engine.create_scene("Scene 4").unwrap();
        // Still picks "Scene 3" or next unused slot cleanly without collision.
        let candidate = next_scene_name(&engine);
        assert!(!engine.collection.scenes.iter().any(|s| s.name == candidate));
    }
}
