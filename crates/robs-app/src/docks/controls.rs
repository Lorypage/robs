//! OBS-compatible Controls dock containing stacked full-width action buttons for
//! Streaming, Recording (with Pause/Resume), Replay Buffer (with Save), Virtual Camera,
//! Studio Mode, Settings, and Legacy OBS Settings Import.

use egui::{
    Align2, CornerRadius, FontId, Frame, Rect, Response, ScrollArea, Sense, Stroke, StrokeKind,
    Vec2, pos2,
};

use crate::icons::{Icon, paint_icon};
use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme;

/// Uniform height in logical pixels for stacked OBS control buttons.
const CONTROL_BUTTON_HEIGHT: f32 = 24.0;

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

/// Renders an OBS-styled control button with an optional crisp vector icon and blue
/// [`theme::PRIMARY`] highlight when active.
fn render_control_button(
    ui: &mut egui::Ui,
    size: Vec2,
    icon: Option<Icon>,
    label: &str,
    active: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if active {
            if response.hovered() {
                theme::PRIMARY_LIGHT
            } else {
                theme::PRIMARY
            }
        } else if response.is_pointer_button_down_on() {
            theme::PRIMARY
        } else if response.hovered() {
            theme::BUTTON_HOVER
        } else {
            theme::INPUT_BG
        };

        let stroke_color = if active || response.hovered() {
            theme::PRIMARY_LIGHT
        } else {
            theme::INPUT_BORDER
        };

        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(4), fill);
        painter.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(1.0, stroke_color),
            StrokeKind::Inside,
        );

        let text_color = theme::TEXT;
        let clip_rect = rect.shrink2(Vec2::new(6.0, 0.0));
        let clip_painter = ui.painter_at(clip_rect);
        let font = FontId::proportional(12.5);

        if let Some(ic) = icon.filter(|_| size.x >= 90.0) {
            let icon_size = 13.0;
            let icon_rect = Rect::from_center_size(
                pos2(clip_rect.min.x + icon_size * 0.5 + 2.0, rect.center().y),
                Vec2::splat(icon_size),
            );
            paint_icon(&clip_painter, icon_rect, ic, text_color);

            let text_left = icon_rect.max.x + 6.0;
            let text_center_x = ((text_left + clip_rect.max.x) * 0.5).max(text_left);
            let galley = clip_painter.layout_no_wrap(label.to_owned(), font, text_color);
            let draw_x = (text_center_x - galley.size().x * 0.5).max(text_left);
            let draw_y = rect.center().y - galley.size().y * 0.5;
            clip_painter.galley(pos2(draw_x, draw_y), galley, text_color);
        } else {
            clip_painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                font,
                text_color,
            );
        }
    }
    response
}

/// Renders the OBS-style Controls dock with full-width stacked buttons inside a bounded
/// scroll area so the dock never expands the bottom dock panel taller.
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

    egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("robs_controls_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let full_width = (ui.available_width() - 2.0).max(60.0);
                    let gap = ui.spacing().item_spacing.x;

                    // 1. Start / Stop Streaming
                    if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::Broadcast),
                        stream_button_label(snap.streaming),
                        snap.streaming,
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
                            let max_pause = ((full_width - gap) * 0.45).max(32.0);
                            let pause_w = (full_width * 0.30).clamp(44.0, 74.0).min(max_pause);
                            let main_w = (full_width - pause_w - gap).max(20.0);

                            if render_control_button(
                                ui,
                                Vec2::new(main_w, CONTROL_BUTTON_HEIGHT),
                                Some(Icon::Record),
                                record_button_label(true),
                                true,
                            )
                            .clicked()
                            {
                                match runtime.stop_recording() {
                                    Ok(msg) => ui_state.set_status(msg),
                                    Err(err) => ui_state.set_status(err),
                                }
                            }

                            if render_control_button(
                                ui,
                                Vec2::new(pause_w, CONTROL_BUTTON_HEIGHT),
                                Some(Icon::Pause),
                                pause_button_label(snap.recording_paused),
                                snap.recording_paused,
                            )
                            .clicked()
                            {
                                runtime.toggle_pause_recording();
                            }
                        });
                    } else if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::Record),
                        record_button_label(false),
                        false,
                    )
                    .clicked()
                    {
                        match runtime.start_recording() {
                            Ok(path) => {
                                ui_state.set_status(format!("Recording to {}", path.display()));
                            }
                            Err(err) => ui_state.set_status(err),
                        }
                    }

                    // 3. Start / Stop Replay Buffer (+ adjacent Save when active)
                    if snap.replay_buffer_active {
                        ui.horizontal(|ui| {
                            let max_save = ((full_width - gap) * 0.45).max(32.0);
                            let save_w = (full_width * 0.28).clamp(42.0, 68.0).min(max_save);
                            let main_w = (full_width - save_w - gap).max(20.0);

                            if render_control_button(
                                ui,
                                Vec2::new(main_w, CONTROL_BUTTON_HEIGHT),
                                Some(Icon::Replay),
                                replay_button_label(true),
                                true,
                            )
                            .clicked()
                            {
                                runtime.toggle_replay_buffer();
                                ui_state.set_status("Replay Buffer stopped");
                            }

                            if render_control_button(
                                ui,
                                Vec2::new(save_w, CONTROL_BUTTON_HEIGHT),
                                None,
                                "Save",
                                false,
                            )
                            .on_hover_text("Save Replay Buffer to Disk")
                            .clicked()
                            {
                                match runtime.save_replay_buffer() {
                                    Ok(path) => {
                                        ui_state.set_status(format!(
                                            "Saved replay: {}",
                                            path.display()
                                        ));
                                    }
                                    Err(err) => ui_state.set_status(err),
                                }
                            }
                        });
                    } else if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::Replay),
                        replay_button_label(false),
                        false,
                    )
                    .clicked()
                    {
                        runtime.toggle_replay_buffer();
                        ui_state.set_status("Replay Buffer started");
                    }

                    // 4. Start / Stop Virtual Camera
                    if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::Camera),
                        virtual_cam_button_label(snap.virtual_cam_active),
                        snap.virtual_cam_active,
                    )
                    .clicked()
                    {
                        runtime.toggle_virtual_camera();
                    }

                    // 5. Studio Mode toggle
                    if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::StudioMode),
                        "Studio Mode",
                        snap.studio_mode,
                    )
                    .clicked()
                    {
                        runtime.engine.write().set_studio_mode(!snap.studio_mode);
                    }

                    // 6. Settings
                    if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::Gear),
                        "Settings",
                        ui_state.show_settings,
                    )
                    .clicked()
                    {
                        ui_state.show_settings = true;
                    }

                    // 7. Import OBS Settings
                    if render_control_button(
                        ui,
                        Vec2::new(full_width, CONTROL_BUTTON_HEIGHT),
                        Some(Icon::Import),
                        "Import OBS Settings",
                        ui_state.show_obs_import,
                    )
                    .clicked()
                    {
                        ui_state.show_obs_import = true;
                    }
                });
        });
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
