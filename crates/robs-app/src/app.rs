//! Main [`RobsApp`] desktop application implementing [`eframe::App`].
//!
//! Coordinates the OBS 28+ Yami dark theme, `wgpu` GPU compositor initialization, zero-mouse-lag
//! non-blocking FPS pacing, dynamic OBS window title updates, global keyboard shortcuts, the
//! 8-menu OBS top bar, multi-area (Left/Right/Top/Bottom) rounded OBS Yami dock cards synced
//! with migrated OBS `DockState`, central interactive Preview/Studio Mode viewport, modal
//! dialogs, bottom telemetry status bar, and clean RAII shutdown.

use std::time::{Duration, Instant};

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use robs_core::{DockAreaPosition, DockLayoutConfig, DockPlacement, save_toml_atomic};
use robs_migrate::MigrationReport;

use crate::dialogs::render_dialogs;
use crate::docks::{default_dock_state, dock_kind_from_key, render_dock_by_kind};
use crate::icons::{Icon, flat_icon_button};
use crate::menubar::{handle_global_shortcuts, render_menu_bar};
use crate::preview::render_preview_workspace;
use crate::runtime::StudioRuntime;
use crate::state::{DockKind, UiState};
use crate::statusbar::{STATUS_BAR_HEIGHT, render_status_bar};
use crate::theme::{BG_BASE, BG_WINDOW, GREY5, INPUT_BG, RED, TEXT, TEXT_MUTED, apply_yami_theme};
use crate::updater::{cleanup_old_executable, render_updater_dialog};

/// Minimum allowed UI font scale multiplier.
const MIN_FONT_SCALE: f32 = 0.75;

/// Maximum allowed UI font scale multiplier.
const MAX_FONT_SCALE: f32 = 2.0;

/// Minimum clamped frame delta time in seconds.
const MIN_DT_SEC: f32 = 0.0001;

/// Maximum clamped frame delta time in seconds (guards against sleep/debugger pauses).
const MAX_DT_SEC: f32 = 0.25;

/// Maximum enforced frame pacing cap in frames per second.
const MAX_PACER_FPS: f64 = 240.0;

/// Minimum width (in logical pixels) of Left/Right dock areas.
const SIDE_DOCK_MIN_WIDTH: f32 = 160.0;

/// Maximum width (in logical pixels) of Left/Right dock areas.
const SIDE_DOCK_MAX_WIDTH: f32 = 520.0;

/// Default width (in logical pixels) of Left/Right dock areas.
const SIDE_DOCK_DEFAULT_WIDTH: f32 = 250.0;

/// Minimum height (in logical pixels) of the Top dock area.
const TOP_DOCK_MIN_HEIGHT: f32 = 120.0;

/// Maximum height (in logical pixels) of the Top dock area.
const TOP_DOCK_MAX_HEIGHT: f32 = 380.0;

/// Default height (in logical pixels) of the Top dock area.
const TOP_DOCK_DEFAULT_HEIGHT: f32 = 180.0;

/// Minimum height (in logical pixels) of the resizable Bottom dock area.
const DOCKS_PANEL_MIN_HEIGHT: f32 = 160.0;

/// Maximum height (in logical pixels) of the resizable Bottom dock area.
const DOCKS_PANEL_MAX_HEIGHT: f32 = 480.0;

/// Default height (in logical pixels) of the resizable Bottom dock area.
const DOCKS_PANEL_DEFAULT_HEIGHT: f32 = 250.0;

/// Gap (in logical pixels) between adjacent OBS dock cards showing `#1D1F26` window backdrop.
const DOCK_CARD_GAP: f32 = 4.0;

/// Fixed height (in logical pixels) of each OBS Yami dock card header strip.
const DOCK_HEADER_HEIGHT: f32 = 26.0;

/// Subtle lifted fill for the 26px OBS Yami dock card title bar (`#2C2F3A`).
const DOCK_HEADER_BG: Color32 = Color32::from_rgb(0x2C, 0x2F, 0x3A);

/// Fallback proportional weights for the classic 5-dock OBS bottom row when no layout is saved.
const FALLBACK_BOTTOM_DOCKS: [(DockKind, f32); 5] = [
    (DockKind::Scenes, 0.18),
    (DockKind::Sources, 0.20),
    (DockKind::AudioMixer, 0.28),
    (DockKind::Transitions, 0.16),
    (DockKind::Controls, 0.18),
];

/// RAII guard enabling 1 ms OS timer resolution on Windows (`winmm!timeBeginPeriod(1)`).
///
/// Paired with non-blocking `egui::Context::request_repaint_after`, this gives `winit`'s native
/// `WaitUntil` event loop accurate 1 ms wakeups while keeping mouse input completely unblocked.
struct HighResTimerGuard {
    #[cfg(target_os = "windows")]
    active: bool,
}

impl HighResTimerGuard {
    fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(u_period: u32) -> u32;
            }
            // SAFETY: Standard Win32 multimedia timer call requesting 1 ms timer granularity.
            let ok = unsafe { timeBeginPeriod(1) } == 0;
            Self { active: ok }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if self.active {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(u_period: u32) -> u32;
            }
            // SAFETY: Pairs with the successful `timeBeginPeriod(1)` call in `acquire()`.
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// Non-blocking deadline-based FPS pacer that enforces a strict `target_fps` ceiling without
/// ever sleeping or spinning inside the UI event loop.
///
/// Extra `WM_MOUSEMOVE` / UI repaints render immediately at full input rate without ticking
/// `StudioRuntime::tick_and_render` early, keeping mouse responsiveness lag-free while locking
/// compositor FPS cleanly at or below `target_fps`.
struct FramePacer {
    _timer_guard: HighResTimerGuard,
    next_deadline: Option<Instant>,
}

impl FramePacer {
    fn new() -> Self {
        Self {
            _timer_guard: HighResTimerGuard::acquire(),
            next_deadline: None,
        }
    }

    /// Computes the frame interval for `target_fps`, clamped to `[1.0, 240.0]` Hz (default `60.0`).
    #[must_use]
    fn target_period(target_fps: f64) -> Duration {
        let fps = if target_fps.is_finite() && target_fps > 0.0 {
            target_fps.clamp(1.0, MAX_PACER_FPS)
        } else {
            60.0
        };
        Duration::from_secs_f64(1.0 / fps)
    }

    /// Returns `true` if `StudioRuntime::tick_and_render` has run at least once.
    #[must_use]
    fn has_ticked_once(&self) -> bool {
        self.next_deadline.is_some()
    }

    /// Returns `true` when the runtime should advance and render a new video frame.
    #[must_use]
    fn should_tick(&self, elapsed: Duration, target_period: Duration) -> bool {
        self.next_deadline.is_none() || elapsed >= target_period
    }

    /// Records a completed runtime tick at `now` and schedules the next deadline `target_period` ahead.
    fn mark_ticked(&mut self, now: Instant, target_period: Duration) {
        self.next_deadline = Some(now + target_period);
    }

    /// Returns the non-blocking delay to pass to [`egui::Context::request_repaint_after`].
    #[must_use]
    fn remaining_until_next(&self, now: Instant, target_period: Duration) -> Duration {
        match self.next_deadline {
            Some(deadline) => deadline.saturating_duration_since(now).min(target_period),
            None => Duration::ZERO,
        }
    }
}

/// Resolved dock entry ready for layout splitting inside one of the 4 dock areas.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedDock {
    kind: DockKind,
    weight: f32,
    order: usize,
}

/// Grouping of visible docks across the 4 OBS main window dock areas.
#[derive(Clone, Debug, Default, PartialEq)]
struct DockAreaGroups {
    left: Vec<ResolvedDock>,
    right: Vec<ResolvedDock>,
    top: Vec<ResolvedDock>,
    bottom: Vec<ResolvedDock>,
}

/// Action triggered by a dock card header button (close or cycle area).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockCardAction {
    Close(DockKind),
    CycleArea(DockKind),
}

/// Root ROBS desktop Studio application owned by `eframe`.
pub struct RobsApp {
    /// Backend runtime coordinating `StudioEngine`, GPU compositor, audio, outputs, and WebSocket.
    pub runtime: StudioRuntime,
    /// Frontend UI state (dock visibility, preview viewport, modal dialogs, status notifications).
    pub ui_state: UiState,
    /// Timestamp of the previous runtime frame tick used to compute real `dt_sec`.
    last_frame: Instant,
    /// Non-blocking FPS pacer enforcing the configured `profile.video.fps()` ceiling.
    frame_pacer: FramePacer,
    /// Tracks whether `runtime.init_gpu` has succeeded against the active `wgpu` render state.
    gpu_initialized: bool,
    /// Most recently applied UI font scale multiplier to avoid redundant theme rebuilds.
    last_font_scale: f32,
    /// Most recently sent OS window title to avoid redundant `ViewportCommand::Title` updates.
    last_window_title: String,
}

impl RobsApp {
    /// Constructs [`RobsApp`], applies the Yami dark theme, auto-syncs any legacy OBS `DockState`
    /// layout from `%APPDATA%\obs-studio\user.ini` when no layout is saved yet, initializes the
    /// `wgpu` compositor when available, and displays a startup or migration status banner.
    #[must_use]
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cleanup_old_executable();
        let mut runtime = StudioRuntime::new();

        // Auto-sync the user's exact OBS Studio dock layout and mixer orientation on startup
        // whenever no ROBS dock layout has been saved yet.
        let layout_is_empty = runtime
            .engine
            .read()
            .global
            .ui
            .dock_layout
            .placements
            .is_empty();
        if layout_is_empty {
            if let Some((dock_layout, mixer_vertical)) =
                robs_migrate::load_obs_ui_layout_from_default()
            {
                if !dock_layout.placements.is_empty() {
                    let global_snapshot = {
                        let mut eng = runtime.engine.write();
                        eng.global.ui.dock_layout = dock_layout;
                        eng.global.ui.mixer_vertical = mixer_vertical;
                        eng.global.clone()
                    };
                    let _ = std::fs::create_dir_all(&runtime.config_dir);
                    let global_path = runtime.config_dir.join("global.toml");
                    let _ = save_toml_atomic(&global_path, &global_snapshot);
                }
            }
        }

        let (initial_font_scale, initial_dock_layout, profile_name, collection_name) = {
            let eng = runtime.engine.read();
            (
                clamp_font_scale(eng.global.ui.font_scale),
                eng.global.ui.dock_layout.clone(),
                eng.profile.name.clone(),
                eng.collection.name.clone(),
            )
        };

        apply_yami_theme(&cc.egui_ctx, initial_font_scale);

        let initial_title = format_window_title(&profile_name, &collection_name);
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::Title(initial_title.clone()));

        let gpu_initialized = if let Some(ref render_state) = cc.wgpu_render_state {
            runtime.init_gpu(render_state);
            true
        } else {
            false
        };

        let initial_dock_state = build_initial_dock_state(&initial_dock_layout);
        let mut ui_state = UiState::new(initial_dock_state);
        let banner = format_startup_banner(runtime.auto_migrated_report.as_ref());
        ui_state.set_status(banner);
        ui_state.updater.check_for_updates(true);

        Self {
            runtime,
            ui_state,
            last_frame: Instant::now(),
            frame_pacer: FramePacer::new(),
            gpu_initialized,
            last_font_scale: initial_font_scale,
            last_window_title: initial_title,
        }
    }

    /// Synchronizes dock visibility toggles modified by the `Docks` / `View` menus in
    /// `self.ui_state.dock_state` back into `engine.global.ui.dock_layout.placements`.
    fn sync_dock_visibility_from_menu(&mut self) {
        let open_flags: [(DockKind, bool); 6] = DockKind::ALL
            .map(|kind| (kind, self.ui_state.dock_state.find_tab(&kind).is_some()));

        let mut eng = self.runtime.engine.write();
        let placements = &mut eng.global.ui.dock_layout.placements;
        if placements.is_empty() {
            return;
        }

        for (kind, is_open) in open_flags {
            if let Some(existing) = placements
                .iter_mut()
                .find(|p| dock_kind_from_key(&p.kind) == Some(kind))
            {
                existing.visible = is_open;
            } else if is_open {
                let next_order = placements
                    .iter()
                    .map(|p| p.order)
                    .max()
                    .map_or(0, |o| o.saturating_add(1));
                placements.push(DockPlacement {
                    kind: dock_key_for_kind(kind).to_owned(),
                    area: default_area_for_kind(kind),
                    visible: true,
                    order: next_order,
                    size_px: default_size_weight_for_kind(kind),
                });
            }
        }
    }

    /// Applies a dock card header action (close or move to next dock area).
    fn apply_dock_card_action(&mut self, action: DockCardAction) {
        match action {
            DockCardAction::Close(kind) => {
                if let Some(path) = self.ui_state.dock_state.find_tab(&kind) {
                    self.ui_state.dock_state.remove_tab(path);
                }
                let mut eng = self.runtime.engine.write();
                for placement in &mut eng.global.ui.dock_layout.placements {
                    if dock_kind_from_key(&placement.kind) == Some(kind) {
                        placement.visible = false;
                    }
                }
                self.ui_state
                    .set_status(format!("Hidden '{}' dock (restore in Docks menu)", kind.title()));
            }
            DockCardAction::CycleArea(kind) => {
                let next_area = {
                    let mut eng = self.runtime.engine.write();
                    let placements = &mut eng.global.ui.dock_layout.placements;
                    if placements.is_empty() {
                        seed_default_placements(placements, &self.ui_state.dock_state);
                    }
                    if let Some(p) = placements
                        .iter_mut()
                        .find(|p| dock_kind_from_key(&p.kind) == Some(kind))
                    {
                        p.area = next_dock_area(p.area);
                        p.visible = true;
                        p.area
                    } else {
                        let next_order = placements
                            .iter()
                            .map(|p| p.order)
                            .max()
                            .map_or(0, |o| o.saturating_add(1));
                        let area = DockAreaPosition::Left;
                        placements.push(DockPlacement {
                            kind: dock_key_for_kind(kind).to_owned(),
                            area,
                            visible: true,
                            order: next_order,
                            size_px: default_size_weight_for_kind(kind),
                        });
                        area
                    }
                };
                self.ui_state.set_status(format!(
                    "Moved '{}' dock to {}",
                    kind.title(),
                    dock_area_label(next_area)
                ));
            }
        }
    }

    /// Renders a list of OBS Yami rounded dock cards inside a strictly bounded, clipped rect.
    fn render_dock_cards_in_area(
        &mut self,
        ui: &mut egui::Ui,
        area_salt: &str,
        docks: &[ResolvedDock],
        horizontal: bool,
        docks_locked: bool,
        pending_actions: &mut Vec<DockCardAction>,
    ) {
        let area_rect = ui.available_rect_before_wrap();
        ui.allocate_rect(area_rect, Sense::hover());

        let mut area_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(area_salt)
                .max_rect(area_rect),
        );
        area_ui.set_clip_rect(area_rect);

        let weights: Vec<f32> = docks.iter().map(|d| d.weight).collect();
        let card_rects = compute_card_rects(area_rect, &weights, horizontal, DOCK_CARD_GAP);

        for (dock, card_rect) in docks.iter().zip(card_rects) {
            if card_rect.width() < 24.0 || card_rect.height() < DOCK_HEADER_HEIGHT + 8.0 {
                continue;
            }
            if let Some(action) = render_dock_card(
                &mut area_ui,
                card_rect,
                dock.kind,
                docks_locked,
                &mut self.runtime,
                &mut self.ui_state,
            ) {
                pending_actions.push(action);
            }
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

        // Snapshot UI layout preferences, target FPS cap, and title bar metadata under one short lock.
        let (font_scale, show_status_bar, docks_locked, target_fps, profile_name, collection_name) = {
            let eng = self.runtime.engine.read();
            let ui_cfg = &eng.global.ui;
            (
                clamp_font_scale(ui_cfg.font_scale),
                ui_cfg.show_status_bar,
                ui_cfg.docks_locked,
                eng.profile.video.fps(),
                eng.profile.name.clone(),
                eng.collection.name.clone(),
            )
        };

        // Keep OS window title synchronized with active Profile and Scene Collection like OBS.
        let desired_title = format_window_title(&profile_name, &collection_name);
        if desired_title != self.last_window_title {
            self.last_window_title = desired_title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title));
        }

        // Reapply Yami theme only when the user updates font scaling.
        if should_reapply_font_scale(self.last_font_scale, font_scale) {
            apply_yami_theme(&ctx, font_scale);
            self.last_font_scale = font_scale;
        }

        // Non-blocking FPS pacer: only advance and composite a video frame when the configured
        // frame period has elapsed. Input-driven repaints (WM_MOUSEMOVE) execute immediately with
        // zero sleep/spin blocking while active_fps stays strictly capped at <= target_fps.
        let now = Instant::now();
        let target_period = FramePacer::target_period(target_fps);
        let elapsed = now.saturating_duration_since(self.last_frame);
        if self.frame_pacer.should_tick(elapsed, target_period) {
            let dt_sec = if self.frame_pacer.has_ticked_once() {
                clamp_dt_sec(elapsed.as_secs_f32())
            } else {
                clamp_dt_sec(target_period.as_secs_f32())
            };
            self.last_frame = now;
            self.frame_pacer.mark_ticked(now, target_period);
            self.runtime
                .tick_and_render(dt_sec, frame.wgpu_render_state());
        }

        // Poll background GitHub Releases auto-updater without blocking the UI thread.
        let update_poll = self.ui_state.updater.poll();
        if update_poll.open_dialog {
            self.ui_state.show_updater = true;
        }
        if let Some(msg) = update_poll.status_message {
            self.ui_state.set_status(msg);
        }
        if update_poll.close_app_for_restart {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Dispatch global Studio shortcuts (automatically suppressed during text entry).
        handle_global_shortcuts(&ctx, &mut self.runtime, &mut self.ui_state);

        // 1. Top Panel — 8-menu OBS Studio Menu Bar.
        egui::Panel::top("robs_menu_bar")
            .frame(
                egui::Frame::new()
                    .fill(BG_WINDOW)
                    .inner_margin(Margin::symmetric(6, 2)),
            )
            .show(ui, |ui| {
                render_menu_bar(&ctx, ui, &mut self.runtime, &mut self.ui_state);
            });

        // Reflect any Docks/View menu visibility changes into the persisted dock layout.
        self.sync_dock_visibility_from_menu();

        // 2. Bottom Panel — Fixed-height OBS Status Bar (shown when enabled).
        if show_status_bar {
            egui::Panel::bottom("robs_status_bar")
                .exact_size(STATUS_BAR_HEIGHT)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(BG_WINDOW)
                        .inner_margin(Margin::symmetric(8, 2)),
                )
                .show(ui, |ui| {
                    render_status_bar(ui, &self.runtime, &self.ui_state);
                });
        }

        // Snapshot resolved dock areas and persisted area sizes.
        let dock_layout = self.runtime.engine.read().global.ui.dock_layout.clone();
        let groups = resolve_dock_areas(&dock_layout, &self.ui_state.dock_state);
        let mut pending_actions: Vec<DockCardAction> = Vec::new();
        let mut resized_top: Option<f32> = None;
        let mut resized_bottom: Option<f32> = None;
        let mut resized_left: Option<f32> = None;
        let mut resized_right: Option<f32> = None;

        // 3. Multi-Area OBS Rounded Dock Cards (Top -> Bottom -> Left -> Right, matching Qt QMainWindow).
        if !groups.top.is_empty() {
            let default_h = sanitize_panel_size(
                dock_layout.top_height,
                TOP_DOCK_DEFAULT_HEIGHT,
                TOP_DOCK_MIN_HEIGHT,
                TOP_DOCK_MAX_HEIGHT,
            );
            let resp = egui::Panel::top("robs_dock_area_top")
                .resizable(!docks_locked)
                .default_size(default_h)
                .min_size(TOP_DOCK_MIN_HEIGHT)
                .max_size(TOP_DOCK_MAX_HEIGHT)
                .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(4)))
                .show(ui, |ui| {
                    self.render_dock_cards_in_area(
                        ui,
                        "robs_dock_area_top_bounded",
                        &groups.top,
                        true,
                        docks_locked,
                        &mut pending_actions,
                    );
                });
            let measured = resp.response.rect.height();
            if (measured - dock_layout.top_height).abs() > 1.0 {
                resized_top = Some(measured);
            }
        }

        if !groups.bottom.is_empty() {
            let default_h = sanitize_panel_size(
                dock_layout.bottom_height,
                DOCKS_PANEL_DEFAULT_HEIGHT,
                DOCKS_PANEL_MIN_HEIGHT,
                DOCKS_PANEL_MAX_HEIGHT,
            );
            let resp = egui::Panel::bottom("robs_dock_area_bottom")
                .resizable(!docks_locked)
                .default_size(default_h)
                .min_size(DOCKS_PANEL_MIN_HEIGHT)
                .max_size(DOCKS_PANEL_MAX_HEIGHT)
                .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(4)))
                .show(ui, |ui| {
                    self.render_dock_cards_in_area(
                        ui,
                        "robs_dock_area_bottom_bounded",
                        &groups.bottom,
                        true,
                        docks_locked,
                        &mut pending_actions,
                    );
                });
            let measured = resp.response.rect.height();
            if (measured - dock_layout.bottom_height).abs() > 1.0 {
                resized_bottom = Some(measured);
            }
        }

        if !groups.left.is_empty() {
            let default_w = sanitize_panel_size(
                dock_layout.left_width,
                SIDE_DOCK_DEFAULT_WIDTH,
                SIDE_DOCK_MIN_WIDTH,
                SIDE_DOCK_MAX_WIDTH,
            );
            let resp = egui::Panel::left("robs_dock_area_left")
                .resizable(!docks_locked)
                .default_size(default_w)
                .min_size(SIDE_DOCK_MIN_WIDTH)
                .max_size(SIDE_DOCK_MAX_WIDTH)
                .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(4)))
                .show(ui, |ui| {
                    self.render_dock_cards_in_area(
                        ui,
                        "robs_dock_area_left_bounded",
                        &groups.left,
                        false,
                        docks_locked,
                        &mut pending_actions,
                    );
                });
            let measured = resp.response.rect.width();
            if (measured - dock_layout.left_width).abs() > 1.0 {
                resized_left = Some(measured);
            }
        }

        if !groups.right.is_empty() {
            let default_w = sanitize_panel_size(
                dock_layout.right_width,
                SIDE_DOCK_DEFAULT_WIDTH,
                SIDE_DOCK_MIN_WIDTH,
                SIDE_DOCK_MAX_WIDTH,
            );
            let resp = egui::Panel::right("robs_dock_area_right")
                .resizable(!docks_locked)
                .default_size(default_w)
                .min_size(SIDE_DOCK_MIN_WIDTH)
                .max_size(SIDE_DOCK_MAX_WIDTH)
                .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(4)))
                .show(ui, |ui| {
                    self.render_dock_cards_in_area(
                        ui,
                        "robs_dock_area_right_bounded",
                        &groups.right,
                        false,
                        docks_locked,
                        &mut pending_actions,
                    );
                });
            let measured = resp.response.rect.width();
            if (measured - dock_layout.right_width).abs() > 1.0 {
                resized_right = Some(measured);
            }
        }

        // Persist user-dragged area sizes back to engine config without triggering layout feedback.
        if resized_top.is_some()
            || resized_bottom.is_some()
            || resized_left.is_some()
            || resized_right.is_some()
        {
            let mut eng = self.runtime.engine.write();
            let layout = &mut eng.global.ui.dock_layout;
            if let Some(h) = resized_top {
                layout.top_height = h;
            }
            if let Some(h) = resized_bottom {
                layout.bottom_height = h;
            }
            if let Some(w) = resized_left {
                layout.left_width = w;
            }
            if let Some(w) = resized_right {
                layout.right_width = w;
            }
        }

        for action in pending_actions {
            self.apply_dock_card_action(action);
        }

        // 4. Central Panel — Interactive GPU Preview / Studio Mode workspace.
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::ZERO))
            .show(ui, |ui| {
                render_preview_workspace(ui, &mut self.runtime, &mut self.ui_state);
            });

        // 5. Floating Dialogs (Settings, Properties, Filters, Advanced Audio, Transform, Importer, About, Updates).
        render_dialogs(&ctx, &mut self.runtime, &mut self.ui_state);
        render_updater_dialog(&ctx, &mut self.ui_state);

        // 6. Schedule the next frame non-blockingly so mouse events wake immediately with zero lag.
        let remaining = self
            .frame_pacer
            .remaining_until_next(Instant::now(), target_period);
        ctx.request_repaint_after(remaining);
    }

    fn on_exit(&mut self) {
        self.runtime.shutdown();
    }
}

/// Renders a single authentic OBS Yami rounded dock card (`BG_BASE` fill, 6px radius, 1px `GREY5`
/// border) with a sleek 26px header strip and strictly clipped body hosting `render_dock_by_kind`.
fn render_dock_card(
    parent_ui: &mut egui::Ui,
    card_rect: Rect,
    kind: DockKind,
    docks_locked: bool,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) -> Option<DockCardAction> {
    let rounding = CornerRadius::same(6);
    let header_rounding = CornerRadius {
        nw: 6,
        ne: 6,
        sw: 0,
        se: 0,
    };

    let painter = parent_ui.painter();
    painter.rect_filled(card_rect, rounding, BG_BASE);

    let header_bottom = (card_rect.min.y + DOCK_HEADER_HEIGHT).min(card_rect.max.y);
    let header_rect = Rect::from_min_max(card_rect.min, Pos2::new(card_rect.max.x, header_bottom));
    painter.rect_filled(header_rect, header_rounding, DOCK_HEADER_BG);
    painter.line_segment(
        [
            Pos2::new(card_rect.min.x + 1.0, header_bottom),
            Pos2::new(card_rect.max.x - 1.0, header_bottom),
        ],
        Stroke::new(1.0, GREY5),
    );

    // Header strip contents (bold white title on left, subtle Undock & Close controls on right).
    let mut action = None;
    let header_inner = Rect::from_min_max(
        Pos2::new(header_rect.min.x + 9.0, header_rect.min.y + 2.0),
        Pos2::new(
            (header_rect.max.x - 5.0).max(header_rect.min.x + 9.0),
            (header_rect.max.y - 2.0).max(header_rect.min.y + 2.0),
        ),
    );
    let mut header_ui = parent_ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("robs_dock_header", kind))
            .max_rect(header_inner),
    );
    header_ui.set_clip_rect(header_rect);
    header_ui.horizontal_centered(|ui| {
        ui.label(
            egui::RichText::new(kind.title())
                .strong()
                .color(TEXT)
                .size(12.5),
        );

        if !docks_locked {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if dock_header_close_button(ui, Vec2::splat(18.0)).clicked() {
                    action = Some(DockCardAction::Close(kind));
                }
                if flat_icon_button(
                    ui,
                    Vec2::splat(18.0),
                    Icon::Undock,
                    TEXT_MUTED,
                    "Move dock to next area",
                )
                .clicked()
                {
                    action = Some(DockCardAction::CycleArea(kind));
                }
            });
        }
    });

    // Strictly bounded and clipped dock body rect below the header strip.
    let body_min_x = (card_rect.min.x + 6.0).min(card_rect.max.x);
    let body_max_x = (card_rect.max.x - 6.0).max(body_min_x);
    let body_min_y = (header_bottom + 4.0).min(card_rect.max.y);
    let body_max_y = (card_rect.max.y - 5.0).max(body_min_y);
    let body_rect = Rect::from_min_max(
        Pos2::new(body_min_x, body_min_y),
        Pos2::new(body_max_x, body_max_y),
    );

    if body_rect.width() > 4.0 && body_rect.height() > 4.0 {
        let mut body_ui = parent_ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("robs_dock_body", kind))
                .max_rect(body_rect),
        );
        body_ui.set_clip_rect(body_rect);
        render_dock_by_kind(&mut body_ui, kind, runtime, ui_state);
    }

    // Crisp outer 1px `#323540` border around the rounded OBS card.
    parent_ui
        .painter()
        .rect_stroke(card_rect, rounding, Stroke::new(1.0, GREY5), StrokeKind::Inside);

    action
}

/// Renders a crisp borderless OBS dock header close (`×`) button using pure vector lines.
fn dock_header_close_button(ui: &mut egui::Ui, size: Vec2) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let rounding = CornerRadius::same(4);
        let icon_color = if response.is_pointer_button_down_on() {
            ui.painter().rect_filled(rect, rounding, RED);
            TEXT
        } else if response.hovered() || response.has_focus() {
            ui.painter().rect_filled(rect, rounding, INPUT_BG);
            TEXT
        } else {
            TEXT_MUTED
        };

        let inset = (rect.width().min(rect.height()) * 0.30).max(4.0);
        let inner = rect.shrink(inset);
        let stroke = Stroke::new(1.4, icon_color);
        ui.painter()
            .line_segment([inner.left_top(), inner.right_bottom()], stroke);
        ui.painter()
            .line_segment([inner.right_top(), inner.left_bottom()], stroke);
    }
    response.on_hover_text("Close dock")
}

/// Builds the initial [`egui_dock::DockState`] reflecting visible docks from `layout` so the
/// `Docks` menu checkboxes start accurately synced with migrated OBS dock visibility.
#[must_use]
fn build_initial_dock_state(layout: &DockLayoutConfig) -> egui_dock::DockState<DockKind> {
    if layout.placements.is_empty() {
        return default_dock_state();
    }

    let mut visible_kinds = Vec::new();
    for placement in &layout.placements {
        if !placement.visible {
            continue;
        }
        if let Some(kind) = dock_kind_from_key(&placement.kind) {
            if !visible_kinds.contains(&kind) {
                visible_kinds.push(kind);
            }
        }
    }
    egui_dock::DockState::new(visible_kinds)
}

/// Resolves visible docks grouped by [`DockAreaPosition`] and sorted by `order`.
///
/// Falls back to the classic 5-dock OBS bottom row (`[Scenes, Sources, AudioMixer, Transitions,
/// Controls]` with weights `[0.18, 0.20, 0.28, 0.16, 0.18]`, filtered by `dock_state` visibility,
/// plus `Stats` on the right when toggled on) when `layout.placements` is empty.
#[must_use]
fn resolve_dock_areas(
    layout: &DockLayoutConfig,
    dock_state: &egui_dock::DockState<DockKind>,
) -> DockAreaGroups {
    let mut groups = DockAreaGroups::default();

    if layout.placements.is_empty() {
        for (order, &(kind, weight)) in FALLBACK_BOTTOM_DOCKS.iter().enumerate() {
            if dock_state.find_tab(&kind).is_some() {
                groups.bottom.push(ResolvedDock {
                    kind,
                    weight,
                    order,
                });
            }
        }
        if dock_state.find_tab(&DockKind::Stats).is_some() {
            groups.right.push(ResolvedDock {
                kind: DockKind::Stats,
                weight: 1.0,
                order: 0,
            });
        }
        return groups;
    }

    let mut seen = Vec::new();
    for placement in &layout.placements {
        if !placement.visible {
            continue;
        }
        let Some(kind) = dock_kind_from_key(&placement.kind) else {
            continue;
        };
        if seen.contains(&kind) || dock_state.find_tab(&kind).is_none() {
            continue;
        }
        seen.push(kind);

        let weight = if placement.size_px.is_finite() && placement.size_px > 0.0 {
            placement.size_px
        } else {
            default_size_weight_for_kind(kind)
        };
        let entry = ResolvedDock {
            kind,
            weight,
            order: placement.order,
        };
        match placement.area {
            DockAreaPosition::Left => groups.left.push(entry),
            DockAreaPosition::Right => groups.right.push(entry),
            DockAreaPosition::Top => groups.top.push(entry),
            DockAreaPosition::Bottom | DockAreaPosition::Floating => groups.bottom.push(entry),
        }
    }

    groups.left.sort_by_key(|d| d.order);
    groups.right.sort_by_key(|d| d.order);
    groups.top.sort_by_key(|d| d.order);
    groups.bottom.sort_by_key(|d| d.order);
    groups
}

/// Seeds default OBS bottom-row placements into `placements` when mutating an empty layout.
fn seed_default_placements(
    placements: &mut Vec<DockPlacement>,
    dock_state: &egui_dock::DockState<DockKind>,
) {
    for (order, &(kind, weight)) in FALLBACK_BOTTOM_DOCKS.iter().enumerate() {
        placements.push(DockPlacement {
            kind: dock_key_for_kind(kind).to_owned(),
            area: DockAreaPosition::Bottom,
            visible: dock_state.find_tab(&kind).is_some(),
            order,
            size_px: weight * 1000.0,
        });
    }
    if dock_state.find_tab(&DockKind::Stats).is_some() {
        placements.push(DockPlacement {
            kind: dock_key_for_kind(DockKind::Stats).to_owned(),
            area: DockAreaPosition::Right,
            visible: true,
            order: 0,
            size_px: 260.0,
        });
    }
}

/// Splits `area_rect` into `weights.len()` card rectangles separated by `gap` pixels.
///
/// When `horizontal` is `true` (Top/Bottom areas), cards are laid out left-to-right;
/// otherwise (Left/Right areas), cards are stacked top-to-bottom. Non-positive or non-finite
/// weights fall back to `1.0`, and the final card snaps cleanly to `area_rect.max`.
#[must_use]
pub fn compute_card_rects(
    area_rect: Rect,
    weights: &[f32],
    horizontal: bool,
    gap: f32,
) -> Vec<Rect> {
    let count = weights.len();
    if count == 0 {
        return Vec::new();
    }

    let safe_gap = if gap.is_finite() && gap > 0.0 { gap } else { 0.0 };
    let sanitized: Vec<f32> = weights
        .iter()
        .map(|&w| if w.is_finite() && w > 0.0 { w } else { 1.0 })
        .collect();
    let total_weight: f32 = sanitized.iter().sum::<f32>().max(f32::EPSILON);

    let total_gap = safe_gap * (count.saturating_sub(1) as f32);
    let total_span = if horizontal {
        area_rect.width()
    } else {
        area_rect.height()
    };
    let usable_span = (total_span - total_gap).max(0.0);

    let mut rects = Vec::with_capacity(count);
    let mut cursor = if horizontal {
        area_rect.min.x
    } else {
        area_rect.min.y
    };

    for (idx, &w) in sanitized.iter().enumerate() {
        let is_last = idx + 1 == count;
        let next_end = if is_last {
            if horizontal {
                area_rect.max.x
            } else {
                area_rect.max.y
            }
        } else {
            cursor + usable_span * (w / total_weight)
        };

        let card_rect = if horizontal {
            Rect::from_min_max(
                Pos2::new(cursor, area_rect.min.y),
                Pos2::new(next_end.max(cursor), area_rect.max.y),
            )
        } else {
            Rect::from_min_max(
                Pos2::new(area_rect.min.x, cursor),
                Pos2::new(area_rect.max.x, next_end.max(cursor)),
            )
        };
        rects.push(card_rect);
        cursor = next_end + safe_gap;
    }

    rects
}

/// Maps a [`DockKind`] to its canonical persisted dock key string.
#[must_use]
fn dock_key_for_kind(kind: DockKind) -> &'static str {
    match kind {
        DockKind::Scenes => "scenes",
        DockKind::Sources => "sources",
        DockKind::AudioMixer => "mixer",
        DockKind::Transitions => "transitions",
        DockKind::Controls => "controls",
        DockKind::Stats => "stats",
    }
}

/// Returns the default [`DockAreaPosition`] for a dock when added dynamically.
#[must_use]
fn default_area_for_kind(kind: DockKind) -> DockAreaPosition {
    match kind {
        DockKind::Stats => DockAreaPosition::Right,
        _ => DockAreaPosition::Bottom,
    }
}

/// Returns a sensible fallback size weight for a dock when `size_px` is unset.
#[must_use]
fn default_size_weight_for_kind(kind: DockKind) -> f32 {
    match kind {
        DockKind::Scenes => 180.0,
        DockKind::Sources => 200.0,
        DockKind::AudioMixer => 280.0,
        DockKind::Transitions => 160.0,
        DockKind::Controls => 180.0,
        DockKind::Stats => 260.0,
    }
}

/// Cycles a [`DockAreaPosition`] clockwise around the main window (`Bottom -> Left -> Top -> Right -> Bottom`).
#[must_use]
fn next_dock_area(area: DockAreaPosition) -> DockAreaPosition {
    match area {
        DockAreaPosition::Bottom | DockAreaPosition::Floating => DockAreaPosition::Left,
        DockAreaPosition::Left => DockAreaPosition::Top,
        DockAreaPosition::Top => DockAreaPosition::Right,
        DockAreaPosition::Right => DockAreaPosition::Bottom,
    }
}

/// Returns a human-readable label for a [`DockAreaPosition`].
#[must_use]
fn dock_area_label(area: DockAreaPosition) -> &'static str {
    match area {
        DockAreaPosition::Left => "Left",
        DockAreaPosition::Right => "Right",
        DockAreaPosition::Top => "Top",
        DockAreaPosition::Bottom => "Bottom",
        DockAreaPosition::Floating => "Floating",
    }
}

/// Sanitizes a persisted dock panel dimension into `[min_size, max_size]` with a safe fallback.
#[must_use]
fn sanitize_panel_size(raw: f32, default: f32, min_size: f32, max_size: f32) -> f32 {
    if raw.is_finite() && raw > 0.0 {
        raw.clamp(min_size, max_size)
    } else {
        default.clamp(min_size, max_size)
    }
}

/// Formats the authentic OBS Studio window title bar string for the active profile and collection.
#[must_use]
pub fn format_window_title(profile_name: &str, collection_name: &str) -> String {
    format!(
        "ROBS {} (64-bit, {}) - Profile: {} - Scenes: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        profile_name,
        collection_name
    )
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
    fn window_title_matches_obs_format() {
        let title = format_window_title("Streaming", "Main Collection");
        assert!(title.starts_with(&format!(
            "ROBS {} (64-bit, {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS
        )));
        assert!(title.ends_with(" - Profile: Streaming - Scenes: Main Collection"));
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

    #[test]
    fn non_blocking_frame_pacer_gates_ticks_and_clamps_fps() {
        let p60 = FramePacer::target_period(60.0);
        assert!((p60.as_secs_f64() - 1.0 / 60.0).abs() < 1e-6);

        // FPS clamps to [1.0, 240.0] and sanitizes non-finite/zero inputs to 60 FPS.
        assert!((FramePacer::target_period(1000.0).as_secs_f64() - 1.0 / 240.0).abs() < 1e-6);
        assert!((FramePacer::target_period(0.2).as_secs_f64() - 1.0).abs() < 1e-6);
        assert!((FramePacer::target_period(f64::NAN).as_secs_f64() - 1.0 / 60.0).abs() < 1e-6);

        let mut pacer = FramePacer::new();
        assert!(!pacer.has_ticked_once());
        assert!(pacer.should_tick(Duration::ZERO, p60));

        let t0 = Instant::now();
        pacer.mark_ticked(t0, p60);
        assert!(pacer.has_ticked_once());

        // Simulated WM_MOUSEMOVE 2ms later must NOT trigger a runtime tick.
        assert!(!pacer.should_tick(Duration::from_millis(2), p60));
        let remaining = pacer.remaining_until_next(t0 + Duration::from_millis(2), p60);
        assert!(remaining > Duration::from_millis(10) && remaining <= p60);

        // Once elapsed >= target_period, tick is permitted again.
        assert!(pacer.should_tick(p60, p60));
    }

    #[test]
    fn compute_card_rects_splits_horizontally_and_vertically_with_exact_gaps() {
        let area = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(1008.0, 200.0));
        let rects = compute_card_rects(area, &[1.0, 2.0, 1.0], true, 4.0);
        assert_eq!(rects.len(), 3);
        // Usable width = 1008 - 8 = 1000 -> [250, 500, 250].
        assert!((rects[0].width() - 250.0).abs() < 1e-3);
        assert!((rects[1].width() - 500.0).abs() < 1e-3);
        assert!((rects[2].width() - 250.0).abs() < 1e-3);
        assert!((rects[1].min.x - rects[0].max.x - 4.0).abs() < 1e-3);
        assert!((rects[2].min.x - rects[1].max.x - 4.0).abs() < 1e-3);
        assert!((rects[2].max.x - area.max.x).abs() < 1e-3);

        // Vertical stack in Left/Right dock area.
        let side = Rect::from_min_size(Pos2::ZERO, Vec2::new(240.0, 404.0));
        let v_rects = compute_card_rects(side, &[1.0, 3.0], false, 4.0);
        assert_eq!(v_rects.len(), 2);
        assert!((v_rects[0].height() - 100.0).abs() < 1e-3);
        assert!((v_rects[1].height() - 300.0).abs() < 1e-3);
        assert!((v_rects[1].min.y - v_rects[0].max.y - 4.0).abs() < 1e-3);
        assert!((v_rects[1].max.y - side.max.y).abs() < 1e-3);

        // Empty weights return empty rects.
        assert!(compute_card_rects(area, &[], true, 4.0).is_empty());
    }

    #[test]
    fn resolve_dock_areas_falls_back_to_five_obs_bottom_docks_and_respects_custom_placements() {
        let empty_layout = DockLayoutConfig::default();
        let default_state = default_dock_state();
        let fallback = resolve_dock_areas(&empty_layout, &default_state);
        assert!(fallback.left.is_empty());
        assert!(fallback.right.is_empty());
        assert!(fallback.top.is_empty());
        assert_eq!(fallback.bottom.len(), 5);
        assert_eq!(fallback.bottom[0].kind, DockKind::Scenes);
        assert_eq!(fallback.bottom[4].kind, DockKind::Controls);

        // Custom OBS migrated layout: Sources on Left, Scenes + Mixer on Bottom.
        let custom_layout = DockLayoutConfig {
            left_width: 260.0,
            right_width: 240.0,
            top_height: 160.0,
            bottom_height: 240.0,
            placements: vec![
                DockPlacement {
                    kind: "sources".to_owned(),
                    area: DockAreaPosition::Left,
                    visible: true,
                    order: 0,
                    size_px: 260.0,
                },
                DockPlacement {
                    kind: "mixer".to_owned(),
                    area: DockAreaPosition::Bottom,
                    visible: true,
                    order: 2,
                    size_px: 380.0,
                },
                DockPlacement {
                    kind: "scenes".to_owned(),
                    area: DockAreaPosition::Bottom,
                    visible: true,
                    order: 1,
                    size_px: 220.0,
                },
            ],
        };
        let resolved = resolve_dock_areas(&custom_layout, &default_state);
        assert_eq!(resolved.left.len(), 1);
        assert_eq!(resolved.left[0].kind, DockKind::Sources);
        assert_eq!(resolved.bottom.len(), 2);
        // Sorted by order: Scenes (1) before AudioMixer (2).
        assert_eq!(resolved.bottom[0].kind, DockKind::Scenes);
        assert_eq!(resolved.bottom[1].kind, DockKind::AudioMixer);
    }

    #[test]
    fn bounded_bottom_dock_panel_height_never_grows_across_frames() {
        let ctx = egui::Context::default();
        let raw_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))),
            ..egui::RawInput::default()
        };

        let mut recorded_heights = Vec::new();
        for _ in 0..12 {
            let mut panel_h = 0.0_f32;
            let mut out = ctx.run_ui(raw_input.clone(), |ui| {
                let resp = egui::Panel::bottom("robs_dock_area_bottom")
                    .resizable(true)
                    .default_size(DOCKS_PANEL_DEFAULT_HEIGHT)
                    .min_size(DOCKS_PANEL_MIN_HEIGHT)
                    .max_size(DOCKS_PANEL_MAX_HEIGHT)
                    .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(Margin::same(4)))
                    .show(ui, |ui| {
                        let dock_rect = ui.available_rect_before_wrap();
                        ui.allocate_rect(dock_rect, Sense::hover());
                        let mut dock_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .id_salt("robs_dock_area_bottom_bounded")
                                .max_rect(dock_rect),
                        );
                        dock_ui.set_clip_rect(dock_rect);
                        // Simulate tall inner dock content attempting to overflow `dock_rect`.
                        dock_ui.allocate_space(Vec2::new(dock_rect.width(), 400.0));
                    });
                panel_h = resp.response.rect.height();
            });
            out.textures_delta.clear();
            recorded_heights.push(panel_h);
        }

        let first = recorded_heights[0];
        assert!(
            (first - DOCKS_PANEL_DEFAULT_HEIGHT).abs() <= 1.0,
            "expected initial dock height ~{DOCKS_PANEL_DEFAULT_HEIGHT}, got {first}"
        );
        for (frame_idx, &h) in recorded_heights.iter().enumerate() {
            assert!(
                (h - first).abs() < 0.01,
                "panel height drifted on frame {frame_idx}: first={first}, current={h}"
            );
        }
    }
}
