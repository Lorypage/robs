//! Main [`RobsApp`] desktop application implementing [`eframe::App`].
//!
//! Coordinates the Yami dark theme, `wgpu` GPU compositor initialization, real-time frame
//! ticking, global keyboard shortcuts, the 8-menu OBS top bar, resizable `egui_dock` bottom
//! docks, central interactive Preview/Studio Mode viewport, modal dialogs, bottom status bar,
//! and clean RAII shutdown.

use std::time::{Duration, Instant};

use robs_migrate::MigrationReport;

use crate::dialogs::render_dialogs;
use crate::docks::{RobsDockViewer, default_dock_state};
use crate::menubar::{handle_global_shortcuts, render_menu_bar};
use crate::preview::render_preview_workspace;
use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::statusbar::{STATUS_BAR_HEIGHT, render_status_bar};
use crate::theme::{BG_BASE, BG_WINDOW, apply_yami_theme, yami_dock_style};

/// Minimum allowed UI font scale multiplier.
const MIN_FONT_SCALE: f32 = 0.75;

/// Maximum allowed UI font scale multiplier.
const MAX_FONT_SCALE: f32 = 2.0;

/// Minimum clamped frame delta time in seconds.
const MIN_DT_SEC: f32 = 0.0001;

/// Maximum clamped frame delta time in seconds (guards against sleep/debugger pauses).
const MAX_DT_SEC: f32 = 0.25;

/// Target repaint interval for smooth 60 FPS GPU preview and live audio meters.
const FRAME_REPAINT_INTERVAL: Duration = Duration::from_millis(16);

/// Root ROBS desktop Studio application owned by `eframe`.
pub struct RobsApp {
    /// Backend runtime coordinating `StudioEngine`, GPU compositor, audio, outputs, and WebSocket.
    pub runtime: StudioRuntime,
    /// Frontend UI state (dock layout, preview viewport, modal dialogs, status notifications).
    pub ui_state: UiState,
    /// Timestamp of the previous frame used to compute real `dt_sec`.
    last_frame: Instant,
    /// Tracks whether `runtime.init_gpu` has succeeded against the active `wgpu` render state.
    gpu_initialized: bool,
    /// Most recently applied UI font scale multiplier to avoid redundant theme rebuilds.
    last_font_scale: f32,
}

impl RobsApp {
    /// Constructs [`RobsApp`], applies the Yami dark theme, initializes the `wgpu` compositor
    /// when available, builds the default OBS dock layout, and displays a startup or legacy
    /// OBS auto-migration banner.
    #[must_use]
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut runtime = StudioRuntime::new();

        let initial_font_scale = clamp_font_scale(runtime.engine.read().global.ui.font_scale);
        apply_yami_theme(&cc.egui_ctx, initial_font_scale);

        let gpu_initialized = if let Some(ref render_state) = cc.wgpu_render_state {
            runtime.init_gpu(render_state);
            true
        } else {
            false
        };

        let mut ui_state = UiState::new(default_dock_state());
        let banner = format_startup_banner(runtime.auto_migrated_report.as_ref());
        ui_state.set_status(banner);

        Self {
            runtime,
            ui_state,
            last_frame: Instant::now(),
            gpu_initialized,
            last_font_scale: initial_font_scale,
        }
    }
}

impl eframe::App for RobsApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Lazy-initialize GPU resources if render state was unavailable during CreationContext.
        if !self.gpu_initialized {
            if let Some(render_state) = frame.wgpu_render_state() {
                self.runtime.init_gpu(render_state);
                self.gpu_initialized = true;
            }
        }

        // Snapshot UI layout preferences under a short read lock.
        let (font_scale, show_status_bar, docks_locked) = {
            let ui_cfg = &self.runtime.engine.read().global.ui;
            (
                clamp_font_scale(ui_cfg.font_scale),
                ui_cfg.show_status_bar,
                ui_cfg.docks_locked,
            )
        };

        // Reapply Yami theme only when the user updates font scaling.
        if should_reapply_font_scale(self.last_font_scale, font_scale) {
            apply_yami_theme(&ctx, font_scale);
            self.last_font_scale = font_scale;
        }

        // Compute bounded wall-clock frame delta and advance runtime + GPU compositor.
        let now = Instant::now();
        let dt_sec = clamp_dt_sec(now.saturating_duration_since(self.last_frame).as_secs_f32());
        self.last_frame = now;
        self.runtime.tick_and_render(dt_sec, frame.wgpu_render_state());

        // Dispatch global Studio shortcuts (automatically suppressed during text entry).
        handle_global_shortcuts(&ctx, &mut self.runtime, &mut self.ui_state);

        // 1. Top Panel — 8-menu OBS Studio Menu Bar.
        egui::Panel::top("robs_menu_bar")
            .frame(
                egui::Frame::new()
                    .fill(BG_WINDOW)
                    .inner_margin(egui::Margin::symmetric(6, 2)),
            )
            .show(ui, |ui| {
                render_menu_bar(&ctx, ui, &mut self.runtime, &mut self.ui_state);
            });

        // 2. Bottom Panel — Fixed-height OBS Status Bar (shown when enabled).
        if show_status_bar {
            egui::Panel::bottom("robs_status_bar")
                .exact_size(STATUS_BAR_HEIGHT)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(BG_WINDOW)
                        .inner_margin(egui::Margin::symmetric(8, 2)),
                )
                .show(ui, |ui| {
                    render_status_bar(ui, &self.runtime, &self.ui_state);
                });
        }

        // 3. Bottom Resizable Panel — `egui_dock::DockArea` hosting OBS Studio docks.
        let has_open_docks = self.ui_state.dock_state.iter_all_tabs().next().is_some();
        if has_open_docks {
            egui::Panel::bottom("robs_docks_panel")
                .resizable(!docks_locked)
                .default_size(260.0)
                .min_size(140.0)
                .max_size(560.0)
                .frame(
                    egui::Frame::new()
                        .fill(BG_BASE)
                        .inner_margin(egui::Margin::same(2)),
                )
                .show(ui, |ui| {
                    let dock_style = yami_dock_style(ui.style().as_ref());
                    let mut dock_state = std::mem::replace(
                        &mut self.ui_state.dock_state,
                        egui_dock::DockState::new(Vec::new()),
                    );
                    let mut viewer = RobsDockViewer {
                        runtime: &mut self.runtime,
                        ui_state: &mut self.ui_state,
                    };
                    egui_dock::DockArea::new(&mut dock_state)
                        .id(egui::Id::unique("robs_studio_docks"))
                        .style(dock_style)
                        .draggable_tabs(!docks_locked)
                        .show_close_buttons(!docks_locked)
                        .show_leaf_close_all_buttons(false)
                        .show_leaf_collapse_buttons(false)
                        .show_inside(ui, &mut viewer);
                    self.ui_state.dock_state = dock_state;
                });
        }

        // 4. Central Panel — Interactive GPU Preview / Studio Mode workspace.
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_BASE)
                    .inner_margin(egui::Margin::ZERO),
            )
            .show(ui, |ui| {
                render_preview_workspace(ui, &mut self.runtime, &mut self.ui_state);
            });

        // 5. Floating Dialogs (Settings, Properties, Filters, Advanced Audio, Transform, Importer, About).
        render_dialogs(&ctx, &mut self.runtime, &mut self.ui_state);

        // 6. Schedule smooth 60 FPS repaint for live GPU compositor preview and audio meters.
        ctx.request_repaint_after(FRAME_REPAINT_INTERVAL);
    }

    fn on_exit(&mut self) {
        self.runtime.shutdown();
    }
}

/// Clamps the UI font scaling factor to a safe, legible range.
#[must_use]
pub fn clamp_font_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(MIN_FONT_SCALE, MAX_FONT_SCALE)
    } else {
        1.0
    }
}

/// Clamps raw wall-clock frame delta into `[0.0001, 0.25]` seconds.
#[must_use]
pub fn clamp_dt_sec(raw_dt: f32) -> f32 {
    if raw_dt.is_finite() {
        raw_dt.clamp(MIN_DT_SEC, MAX_DT_SEC)
    } else {
        1.0 / 60.0
    }
}

/// Returns `true` when `next_scale` differs enough from `last_scale` to warrant rebuilding the theme.
#[must_use]
pub fn should_reapply_font_scale(last_scale: f32, next_scale: f32) -> bool {
    (next_scale - last_scale).abs() > 0.005
}

/// Builds the startup status bar banner, highlighting any auto-migrated legacy OBS Studio settings.
#[must_use]
pub fn format_startup_banner(report: Option<&MigrationReport>) -> String {
    match report {
        Some(rep) => {
            let profiles = rep.profiles_migrated.len();
            let collections = rep.collections_migrated.len();
            format!(
                "Auto-migrated OBS Studio settings ({profiles} profile(s), {collections} scene collection(s))"
            )
        }
        None => "ROBS Studio ready".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_migrate::CollectionImportStats;

    #[test]
    fn font_scale_and_dt_clamping_handle_bounds_and_nans() {
        assert_eq!(clamp_font_scale(1.0), 1.0);
        assert_eq!(clamp_font_scale(0.1), MIN_FONT_SCALE);
        assert_eq!(clamp_font_scale(5.0), MAX_FONT_SCALE);
        assert_eq!(clamp_font_scale(f32::NAN), 1.0);

        assert_eq!(clamp_dt_sec(0.016), 0.016);
        assert_eq!(clamp_dt_sec(0.0), MIN_DT_SEC);
        assert_eq!(clamp_dt_sec(10.0), MAX_DT_SEC);
        assert!((clamp_dt_sec(f32::NAN) - 1.0 / 60.0).abs() < 1e-6);

        assert!(!should_reapply_font_scale(1.0, 1.001));
        assert!(should_reapply_font_scale(1.0, 1.1));
    }

    #[test]
    fn startup_banner_reflects_migration_report() {
        assert_eq!(format_startup_banner(None), "ROBS Studio ready");

        let report = MigrationReport {
            profiles_migrated: vec!["Streaming".to_owned(), "Recording".to_owned()],
            collections_migrated: vec![("Main".to_owned(), CollectionImportStats::default())],
            ..MigrationReport::default()
        };
        assert_eq!(
            format_startup_banner(Some(&report)),
            "Auto-migrated OBS Studio settings (2 profile(s), 1 scene collection(s))"
        );
    }
}
