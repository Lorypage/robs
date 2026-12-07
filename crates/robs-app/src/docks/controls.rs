//! OBS-compatible Controls dock containing stacked full-width action buttons for
//! Streaming, Recording (with Pause/Resume), Replay Buffer (with Save), Virtual Camera,
//! Studio Mode, Settings, and Legacy OBS Settings Import.

use egui::{Button, CornerRadius, RichText, Vec2};

use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme;

/// Uniform height in logical pixels for stacked OBS control buttons.
const CONTROL_BUTTON_HEIGHT: f32 = 26.0;

/// Returns the label for the primary streaming toggle button.
#[must_use]
pub const fn stream_button_label(streaming: bool) -> &'static str {
    if streaming {
        "Stop Streaming"
    } else {
        "Start Streaming"
    }
}

/// Returns the label for the primary recording toggle button.
#[must_use]
pub const fn record_button_label(recording: bool) -> &'static str {
    if recording {
        "Stop Recording"
    } else {
        "Start Recording"
    }
}

/// Returns the label for the adjacent recording pause/resume button.
#[must_use]
pub const fn pause_button_label(paused: bool) -> &'static str {
    if paused {
        "Resume"
    } else {
        "Pause"
    }
}

/// Returns the label for the primary replay buffer toggle button.
#[must_use]
pub const fn replay_button_label(active: bool) -> &'static str {
    if active {
        "Stop Replay Buffer"
    } else {
        "Start Replay Buffer"
    }
}

/// Returns the label for the virtual camera toggle button.
#[must_use]
pub const fn virtual_cam_button_label(active: bool) -> &'static str {
    if active {
        "Stop Virtual Camera"
    } else {
        "Start Virtual Camera"
    }
}

/// Snapshot of live output and Studio Mode flags read from the engine.
struct ControlsSnapshot {
    streaming: bool,
    recording: bool,
    recording_paused: bool,
    replay_buffer_active: bool,
    virtual_cam_active: bool,
    studio_mode: bool,
}

/// Helper building an OBS-styled button with blue [`theme::PRIMARY`] highlight when active.
fn styled_control_button(label: &str, active: bool) -> Button<'_> {
    let text = if active {
        RichText::new(label).color(theme::TEXT).strong()
    } else {
        RichText::new(label)
    };
    let mut btn = Button::new(text).corner_radius(CornerRadius::same(4));
    if active {
        btn = btn.fill(theme::PRIMARY);
    }
    btn
}

/// Renders the OBS-style Controls dock with full-width stacked buttons.
///
/// Active outputs and Studio Mode are highlighted in [`theme::PRIMARY`] blue.
/// When recording is active, a secondary `Pause` / `Resume` button sits beside
/// `Stop Recording`; when the replay buffer is active, a `Save` button sits beside
/// `Stop Replay Buffer`.
pub fn render(ui: &mut egui::Ui, runtime: &mut StudioRuntime, ui_state: &mut UiState) {
    let snap = {
        let engine = runtime.engine.read();
        ControlsSnapshot {
            streaming: engine.streaming,
            recording: engine.recording,
            recording_paused: engine.recording_paused,
            replay_buffer_active: engine.replay_buffer_active,
            virtual_cam_active: engine.virtual_cam_active,
            studio_mode: engine.global.ui.studio_mode,
        }
    };

    ui.spacing_mut().item_spacing.y = 4.0;
    let full_width = ui.available_width();
    let gap = ui.spacing().item_spacing.x;

    // 1. Start / Stop Streaming
    if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button(stream_button_label(snap.streaming), snap.streaming),
        )
        .clicked()
    {
        if snap.streaming {
            runtime.stop_streaming();
            ui_state.set_status("Streaming stopped");
        } else {
            match runtime.start_streaming() {
                Ok(()) => ui_state.set_status("Streaming started"),
                Err(err) => ui_state.set_status(err),
            }
        }
    }

    // 2. Start / Stop Recording (+ adjacent Pause / Resume when recording)
    if snap.recording {
        ui.horizontal(|ui| {
            let pause_w = (full_width * 0.30).clamp(52.0, 74.0);
            let main_w = (full_width - pause_w - gap).max(60.0);

            if ui
                .add_sized(
                    Vec2::new(main_w, CONTROL_BUTTON_HEIGHT),
                    styled_control_button(record_button_label(true), true),
                )
                .clicked()
            {
                match runtime.stop_recording() {
                    Ok(msg) => ui_state.set_status(msg),
                    Err(err) => ui_state.set_status(err),
                }
            }

            if ui
                .add_sized(
                    Vec2::new(pause_w, CONTROL_BUTTON_HEIGHT),
                    styled_control_button(
                        pause_button_label(snap.recording_paused),
                        snap.recording_paused,
                    ),
                )
                .clicked()
            {
                runtime.toggle_pause_recording();
            }
        });
    } else if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button(record_button_label(false), false),
        )
        .clicked()
    {
        match runtime.start_recording() {
            Ok(path) => ui_state.set_status(format!("Recording to {}", path.display())),
            Err(err) => ui_state.set_status(err),
        }
    }

    // 3. Start / Stop Replay Buffer (+ adjacent Save when active)
    if snap.replay_buffer_active {
        ui.horizontal(|ui| {
            let save_w = (full_width * 0.28).clamp(48.0, 68.0);
            let main_w = (full_width - save_w - gap).max(60.0);

            if ui
                .add_sized(
                    Vec2::new(main_w, CONTROL_BUTTON_HEIGHT),
                    styled_control_button(replay_button_label(true), true),
                )
                .clicked()
            {
                runtime.toggle_replay_buffer();
                ui_state.set_status("Replay Buffer stopped");
            }

            if ui
                .add_sized(
                    Vec2::new(save_w, CONTROL_BUTTON_HEIGHT),
                    styled_control_button("Save", false),
                )
                .on_hover_text("Save Replay Buffer to Disk")
                .clicked()
            {
                match runtime.save_replay_buffer() {
                    Ok(path) => ui_state.set_status(format!("Saved replay: {}", path.display())),
                    Err(err) => ui_state.set_status(err),
                }
            }
        });
    } else if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button(replay_button_label(false), false),
        )
        .clicked()
    {
        runtime.toggle_replay_buffer();
        ui_state.set_status("Replay Buffer started");
    }

    // 4. Start / Stop Virtual Camera
    if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button(
                virtual_cam_button_label(snap.virtual_cam_active),
                snap.virtual_cam_active,
            ),
        )
        .clicked()
    {
        runtime.toggle_virtual_camera();
    }

    // 5. Studio Mode toggle
    if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button("Studio Mode", snap.studio_mode),
        )
        .clicked()
    {
        runtime.engine.write().set_studio_mode(!snap.studio_mode);
    }

    // 6. Settings
    if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button("Settings", ui_state.show_settings),
        )
        .clicked()
    {
        ui_state.show_settings = true;
    }

    // 7. Import OBS Settings
    if ui
        .add_sized(
            Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
            styled_control_button("Import OBS Settings", ui_state.show_obs_import),
        )
        .clicked()
    {
        ui_state.show_obs_import = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_button_labels_reflect_active_and_paused_states() {
        assert_eq!(stream_button_label(false), "Start Streaming");
        assert_eq!(stream_button_label(true), "Stop Streaming");

        assert_eq!(record_button_label(false), "Start Recording");
        assert_eq!(record_button_label(true), "Stop Recording");

        assert_eq!(pause_button_label(false), "Pause");
        assert_eq!(pause_button_label(true), "Resume");

        assert_eq!(replay_button_label(false), "Start Replay Buffer");
        assert_eq!(replay_button_label(true), "Stop Replay Buffer");

        assert_eq!(virtual_cam_button_label(false), "Start Virtual Camera");
        assert_eq!(virtual_cam_button_label(true), "Stop Virtual Camera");
    }
}
