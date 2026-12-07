//! OBS-compatible Scene Transitions dock for selecting, timing, adding, and removing
//! scene transition presets.

use egui::{ComboBox, DragValue, Frame, Margin, Popup, PopupCloseBehavior, ScrollArea, Vec2};
use robs_core::{TransitionId, TransitionRecord};

use crate::icons::{Icon, icon_button};
use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme;

/// Minimum configurable scene transition duration in milliseconds (matches OBS).
pub const MIN_TRANSITION_DURATION_MS: u32 = 50;

/// Maximum configurable scene transition duration in milliseconds (matches OBS).
pub const MAX_TRANSITION_DURATION_MS: u32 = 20_000;

/// Fixed height reserved for the pinned bottom toolbar panel in the Scene Transitions dock.
const TOOLBAR_HEIGHT: f32 = 28.0;

/// Configurable transition types offered in the `+` Add Transition popup menu.
pub const ADDABLE_TRANSITIONS: [(&str, &str); 6] = [
    ("fade_transition", "Fade"),
    ("swipe_transition", "Swipe"),
    ("slide_transition", "Slide"),
    ("fade_to_color_transition", "Fade to Color"),
    ("wipe_transition", "Luma Wipe"),
    ("obs_stinger_transition", "Stinger"),
];

/// Clamps a user-supplied transition duration in milliseconds to OBS's valid range (`50..=20_000`).
#[must_use]
pub const fn clamp_transition_duration(duration_ms: u32) -> u32 {
    if duration_ms < MIN_TRANSITION_DURATION_MS {
        MIN_TRANSITION_DURATION_MS
    } else if duration_ms > MAX_TRANSITION_DURATION_MS {
        MAX_TRANSITION_DURATION_MS
    } else {
        duration_ms
    }
}

/// Computes a unique transition preset name based on `base` that does not collide with `existing`.
#[must_use]
pub fn next_unique_transition_name(existing: &[String], base: &str) -> String {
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

/// Snapshot of transition presets captured under a short read lock.
struct TransitionsSnapshot {
    transitions: Vec<(TransitionId, String, Option<u32>)>,
    current_id: Option<TransitionId>,
    duration_ms: u32,
}

/// Deferred user mutation queued from the Scene Transitions dock.
enum TransitionAction {
    Select(TransitionId),
    SetDuration(u32),
    Add {
        type_id: &'static str,
        base_name: &'static str,
    },
    Remove(TransitionId),
}

/// Renders the OBS-style Scene Transitions dock.
///
/// Displays a dropdown for choosing the active transition from `collection.transitions`,
/// a `Duration` numeric [`DragValue`] (`50..=20000 ms`, automatically hidden when the
/// active transition has a `fixed_duration_ms`, such as `Cut`), and a bottom toolbar
/// with `+` (add custom Fade/Swipe/Slide/Fade to Color/Luma Wipe/Stinger) and `-`
/// (remove the selected custom transition).
pub fn render(ui: &mut egui::Ui, runtime: &mut StudioRuntime, _ui_state: &mut UiState) {
    let snap = {
        let engine = runtime.engine.read();
        TransitionsSnapshot {
            transitions: engine
                .collection
                .transitions
                .iter()
                .map(|t| (t.id, t.name.clone(), t.fixed_duration_ms))
                .collect(),
            current_id: engine.collection.current_transition,
            duration_ms: engine.collection.transition_duration_ms,
        }
    };

    let selected_record = snap
        .current_id
        .and_then(|id| snap.transitions.iter().find(|(tid, _, _)| *tid == id))
        .or_else(|| snap.transitions.first());

    let selected_name = selected_record
        .map(|(_, name, _)| name.as_str())
        .unwrap_or("None");
    let selected_fixed_duration = selected_record.and_then(|(_, _, fixed)| *fixed);
    let selected_id = selected_record.map(|(id, _, _)| *id);

    let mut action: Option<TransitionAction> = None;

    // Pinned bottom toolbar: +, -.
    egui::Panel::bottom("robs_transitions_toolbar")
        .exact_size(TOOLBAR_HEIGHT)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(theme::BG_BASE)
                .inner_margin(Margin {
                    left: 0,
                    right: 0,
                    top: 4,
                    bottom: 2,
                }),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let btn_size = Vec2::new(24.0, 22.0);

                let add_btn = icon_button(ui, btn_size, Icon::Plus, theme::TEXT, "Add Transition");

                let add_popup_id = ui.scope_id().with("robs_add_transition_popup");
                Popup::from_toggle_button_response(&add_btn)
                    .id(add_popup_id)
                    .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_min_width(140.0);
                        for &(type_id, label) in &ADDABLE_TRANSITIONS {
                            if ui.button(label).clicked() {
                                action = Some(TransitionAction::Add {
                                    type_id,
                                    base_name: label,
                                });
                                ui.close();
                            }
                        }
                    });

                let can_remove = selected_id.is_some()
                    && snap.transitions.len() > 1
                    && selected_fixed_duration.is_none();
                let remove_tint = if can_remove {
                    theme::TEXT
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .add_enabled_ui(can_remove, |ui| {
                        icon_button(
                            ui,
                            btn_size,
                            Icon::Minus,
                            remove_tint,
                            "Remove Selected Transition",
                        )
                    })
                    .inner
                    .clicked()
                {
                    if let Some(id) = selected_id {
                        action = Some(TransitionAction::Remove(id));
                    }
                }
            });
        });

    // Main transition controls filling the exact remaining height with strictly bounded widths.
    egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("robs_transitions_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(2.0);

                    // Active transition preset dropdown (bounded width prevents horizontal drift).
                    let combo_w = (ui.available_width() - 10.0).clamp(64.0, 260.0);
                    ComboBox::from_id_salt("robs_scene_transition_combo")
                        .selected_text(selected_name)
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            for (id, name, _) in &snap.transitions {
                                let is_selected = selected_id == Some(*id);
                                if ui.selectable_label(is_selected, name).clicked() {
                                    action = Some(TransitionAction::Select(*id));
                                }
                            }
                        });

                    // Duration control (hidden for fixed-duration transitions like Cut)
                    if selected_fixed_duration.is_none() {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label("Duration");
                            let mut duration = clamp_transition_duration(snap.duration_ms);
                            let resp = ui.add(
                                DragValue::new(&mut duration)
                                    .range(MIN_TRANSITION_DURATION_MS..=MAX_TRANSITION_DURATION_MS)
                                    .speed(10.0)
                                    .suffix(" ms"),
                            );
                            if resp.changed() {
                                action = Some(TransitionAction::SetDuration(
                                    clamp_transition_duration(duration),
                                ));
                            }
                        });
                    }
                });
        });

    if let Some(act) = action {
        let mut engine = runtime.engine.write();
        match act {
            TransitionAction::Select(id) => {
                let _ = engine.set_current_transition(id);
            }
            TransitionAction::SetDuration(ms) => {
                engine.set_transition_duration(ms);
            }
            TransitionAction::Add { type_id, base_name } => {
                let existing: Vec<String> = engine
                    .collection
                    .transitions
                    .iter()
                    .map(|t| t.name.clone())
                    .collect();
                let name = next_unique_transition_name(&existing, base_name);
                let record = TransitionRecord::new(type_id, name, None);
                if let Ok(new_id) = engine.add_transition(record) {
                    let _ = engine.set_current_transition(new_id);
                }
            }
            TransitionAction::Remove(id) => {
                let _ = engine.remove_transition(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addable_transitions_cover_all_six_configurable_types() {
        let labels: Vec<&str> = ADDABLE_TRANSITIONS.iter().map(|(_, l)| *l).collect();
        assert_eq!(
            labels,
            vec![
                "Fade",
                "Swipe",
                "Slide",
                "Fade to Color",
                "Luma Wipe",
                "Stinger",
            ]
        );
    }

    #[test]
    fn clamp_transition_duration_enforces_obs_bounds() {
        assert_eq!(clamp_transition_duration(0), MIN_TRANSITION_DURATION_MS);
        assert_eq!(clamp_transition_duration(49), MIN_TRANSITION_DURATION_MS);
        assert_eq!(clamp_transition_duration(300), 300);
        assert_eq!(
            clamp_transition_duration(20_000),
            MAX_TRANSITION_DURATION_MS
        );
        assert_eq!(
            clamp_transition_duration(99_999),
            MAX_TRANSITION_DURATION_MS
        );
    }

    #[test]
    fn next_unique_transition_name_generates_numbered_suffixes() {
        let existing = vec!["Fade".to_owned(), "Fade 2".to_owned()];
        assert_eq!(next_unique_transition_name(&existing, "Fade"), "Fade 3");
        assert_eq!(next_unique_transition_name(&existing, "Swipe"), "Swipe");
    }
}
