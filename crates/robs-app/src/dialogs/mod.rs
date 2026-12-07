//! OBS Studio modal and non-modal dialog windows for `robs-app`.
//!
//! This module organizes all Studio dialogs cleanly across six submodules:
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

pub mod adv_audio;
pub mod filters;
pub mod obs_import;
pub mod properties;
pub mod settings;
pub mod transform;

use crate::runtime::StudioRuntime;
use crate::state::UiState;

/// Minimum exact height in logical points for pinned modal dialog footer bars.
pub(crate) const DIALOG_FOOTER_MIN_HEIGHT: f32 = 38.0;

/// Computes a deterministic, exact footer bar height for resizable modal dialogs.
///
/// Depends solely on the active button text style and padding - never on the parent
/// window rect - so `egui::Panel::bottom(...).exact_size(...)` stays strictly pinned
/// to the bottom edge without triggering runaway window auto-growth.
#[must_use]
pub(crate) fn dialog_footer_height(ui: &egui::Ui) -> f32 {
    (ui.text_style_height(&egui::TextStyle::Button)
        + ui.spacing().button_padding.y * 2.0
        + 16.0)
        .ceil()
        .max(DIALOG_FOOTER_MIN_HEIGHT)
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
