//! OBS Studio modal and non-modal dialog windows for `robs-app`.
//!
//! This module organizes all Studio dialogs cleanly across seven submodules:
//! - [`settings`]: Full 9-tab Settings window (General, Appearance, Stream, Output,
//!   Audio, Video, Hotkeys, Accessibility, Advanced + embedded WebSocket v5 server).
//! - [`properties`]: Dynamic Source Properties dialog rendered from
//!   [`robs_core::PropertySchema`] and live capture-target enumerators.
//! - [`filters`]: Source Filters dialog managing all 9 audio DSP filters and all
//!   10 GPU video/effect filters with live parameter editors.
//! - [`adv_audio`]: Advanced Audio Properties matrix (volume dB/%, mono, balance,
//!   sync offset, monitoring, tracks 1-6).
//! - [`transform`]: Non-modal Edit Transform dialog with 3x3 alignment grids,
//!   bounding-box controls, and crop editors.
//! - [`obs_import`]: Non-destructive Legacy OBS Studio Importer, Add Source name
//!   prompt modal, and About ROBS dialog.
//! - [`tools`]: Built-in OBS 32.0.2 tools (Remux Recordings, Output Timer,
//!   Auto-Configuration Wizard, Automatic Scene Switcher, Missing Files,
//!   Multiview Window, Log Viewer, and Profile/Scene Collection name prompts).

pub mod adv_audio;
pub mod filters;
pub mod obs_import;
pub mod properties;
pub mod settings;
pub mod tools;
pub mod transform;

use std::time::Instant;

use crate::runtime::StudioRuntime;
use crate::state::UiState;

/// Minimum exact height in logical points for pinned modal dialog footer bars.
pub(crate) const DIALOG_FOOTER_MIN_HEIGHT: f32 = 42.0;

/// Maximum per-frame delta clamped when advancing background OBS tools.
const MAX_TOOL_TICK_DT_SEC: f32 = 0.25;

/// Computes a deterministic, exact footer bar height for resizable modal dialogs.
///
/// Depends solely on the active button text style and padding - never on the parent
/// window rect - so `egui::Panel::bottom(...).exact_size(...)` stays strictly pinned
/// to the bottom edge without triggering runaway window auto-growth.
#[must_use]
pub(crate) fn dialog_footer_height(ui: &egui::Ui) -> f32 {
    (ui.text_style_height(&egui::TextStyle::Button)
        + ui.spacing().button_padding.y * 2.0
        + 18.0)
        .ceil()
        .max(DIALOG_FOOTER_MIN_HEIGHT)
}

/// Safely advances live background OBS tools (`Output Timer` and `Automatic Scene Switcher`)
/// once per UI frame using a monotonic wall-clock delta stored in `ctx`.
fn tick_background_tools(
    ctx: &egui::Context,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let key = egui::Id::unique("robs_tools_last_tick_instant");
    let now = Instant::now();
    let prev = ctx.data_mut(|d| {
        let last = d.get_temp::<Instant>(key);
        d.insert_temp(key, now);
        last
    });

    if let Some(last) = prev {
        let dt = now
            .saturating_duration_since(last)
            .as_secs_f32()
            .min(MAX_TOOL_TICK_DT_SEC);
        if dt > 0.0 {
            runtime.tick_tools(dt, ui_state);
        }
    }
}

/// Renders all currently open Studio dialog windows onto `ctx`.
///
/// Each dialog reads its open flag or target identifier from `ui_state`, mutates
/// [`robs_core::StudioEngine`] and [`StudioRuntime`] live (or on `Apply`/`OK` for
/// the Settings window), and clears its flag in `ui_state` when closed.
pub fn render_dialogs(
    ctx: &egui::Context,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    tick_background_tools(ctx, runtime, ui_state);

    if ui_state.show_settings {
        settings::render_settings_dialog(ctx, runtime, ui_state);
    }

    if ui_state.properties_source.is_some() {
        properties::render_properties_dialog(ctx, runtime, ui_state);
    }

    if ui_state.filters_source.is_some() {
        filters::render_filters_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_adv_audio {
        adv_audio::render_adv_audio_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_transform_dialog {
        transform::render_transform_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_obs_import {
        obs_import::render_obs_import_dialog(ctx, runtime, ui_state);
    }

    if ui_state.add_source_modal.is_some() {
        obs_import::render_add_source_modal(ctx, runtime, ui_state);
    }

    if ui_state.show_about {
        obs_import::render_about_dialog(ctx, ui_state);
    }

    // Inline Profile / Scene Collection New / Duplicate / Rename modal.
    tools::render_name_prompt_modal(ctx, runtime, ui_state);

    if ui_state.show_remux {
        tools::render_remux_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_clip_compressor {
        tools::render_clip_compressor_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_output_timer {
        tools::render_output_timer_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_auto_config {
        tools::render_auto_config_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_scene_switcher {
        tools::render_scene_switcher_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_missing_files {
        tools::render_missing_files_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_multiview {
        tools::render_multiview_dialog(ctx, runtime, ui_state);
    }

    if ui_state.show_log_viewer {
        tools::render_log_viewer_dialog(ctx, runtime, ui_state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::SettingsTab;

    #[test]
    fn settings_tabs_contract_covers_all_nine_pages() {
        assert_eq!(SettingsTab::ALL.len(), 9);
    }

    #[test]
    fn dialog_footer_height_is_deterministic_and_bounded() {
        let ctx = egui::Context::default();
        let mut h1 = 0.0;
        let mut h2 = 0.0;

        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            h1 = dialog_footer_height(ui);
        });
        out1.textures_delta.clear();
        let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            h2 = dialog_footer_height(ui);
        });
        out2.textures_delta.clear();

        assert!(h1.is_finite());
        assert!(h1 >= DIALOG_FOOTER_MIN_HEIGHT);
        assert_eq!(h1, h2);
        assert_eq!(h1.fract(), 0.0);
    }
}
