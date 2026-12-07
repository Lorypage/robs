//! Bottom OBS Studio telemetry status bar.
//!
//! Renders a compact 28px strip at the bottom of the main window showing transient status
//! notifications (or an active WebSocket server badge) on the left and live output/performance
//! metrics (`Dropped Frames`, bitrate `kb/s`, `LIVE`, `REC`, `CPU`, and `active / target FPS`)
//! separated by vertical dividers on the right.

use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme::{GREEN, RED, TEXT, TEXT_MUTED, YELLOW};

/// Fixed height (in logical pixels) of the OBS Studio bottom status bar.
pub const STATUS_BAR_HEIGHT: f32 = 28.0;

/// Muted neutral color used for inactive LIVE/REC status indicator dots.
const DOT_INACTIVE: egui::Color32 = egui::Color32::from_rgb(0x6C, 0x72, 0x82);

/// Point-in-time snapshot of engine fields rendered by [`render_status_bar`].
#[derive(Clone, Copy, Debug)]
struct StatusSnapshot {
    streaming: bool,
    recording: bool,
    recording_paused: bool,
    cpu_usage_percent: f32,
    active_fps: f64,
    target_fps: f64,
    dropped_frames: u64,
    dropped_percent: f64,
    bitrate_kbps: f64,
}

/// Renders the fixed-height OBS Studio status bar.
///
/// Layout:
/// - **Left**: transient status banner when active, otherwise a live `"WS :<port>"` badge
///   when the embedded WebSocket v5 server is running.
/// - **Right** (separated by vertical dividers):
///   `Dropped Frames` (while streaming) | `XXXX kb/s` | `LIVE 00:00:00` | `REC 00:00:00` |
///   `CPU: X.X%` | `XX.XX / XX.XX FPS`.
pub fn render_status_bar(ui: &mut egui::Ui, runtime: &StudioRuntime, ui_state: &UiState) {
    let snap = {
        let engine = runtime.engine.read();
        let t = &engine.telemetry;
        let active_bitrate = if engine.streaming {
            t.stream.bitrate_kbps
        } else if engine.recording {
            t.record.bitrate_kbps
        } else {
            0.0
        };
        StatusSnapshot {
            streaming: engine.streaming,
            recording: engine.recording,
            recording_paused: engine.recording_paused,
            cpu_usage_percent: t.cpu_usage_percent,
            active_fps: t.active_fps,
            target_fps: t.target_fps,
            dropped_frames: t.stream.dropped_frames,
            dropped_percent: t.stream.dropped_percent(),
            bitrate_kbps: active_bitrate,
        }
    };

    let live_hms = runtime.streaming_elapsed_hms();
    let rec_hms = runtime.recording_elapsed_hms();
    let status_text = ui_state.current_status_text();
    let ws_badge = runtime
        .websocket_running
        .then(|| format_ws_badge(runtime.websocket_addr.as_deref()));

    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;

        // Left region: transient status banner or active WebSocket badge.
        if let Some(message) = status_text {
            ui.label(egui::RichText::new(message).color(TEXT).size(12.0));
        } else if let Some(badge) = ws_badge {
            paint_status_dot(ui, GREEN);
            ui.label(
                egui::RichText::new(badge)
                    .color(GREEN)
                    .monospace()
                    .strong()
                    .size(11.5),
            );
        } else {
            ui.label(egui::RichText::new("Ready").color(TEXT_MUTED).size(12.0));
        }

        // Right-aligned telemetry segments (added in reverse order due to right-to-left layout).
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            // 1. Active / Target FPS
            let fps_color = fps_health_color(snap.active_fps, snap.target_fps);
            ui.label(
                egui::RichText::new(format_fps_pair(snap.active_fps, snap.target_fps))
                    .monospace()
                    .color(fps_color)
                    .size(12.0),
            );

            ui.separator();

            // 2. CPU usage
            let cpu_color = cpu_usage_color(snap.cpu_usage_percent);
            ui.label(
                egui::RichText::new(format_cpu_percent(snap.cpu_usage_percent))
                    .monospace()
                    .color(cpu_color)
                    .size(12.0),
            );

            ui.separator();

            // 3. REC timer + indicator dot (red when recording, amber when paused, muted idle)
            if snap.recording && snap.recording_paused {
                ui.label(
                    egui::RichText::new("(PAUSED)")
                        .color(YELLOW)
                        .strong()
                        .size(11.5),
                );
            }
            let rec_text_color = if snap.recording { TEXT } else { TEXT_MUTED };
            let rec_dot_color = if snap.recording {
                if snap.recording_paused { YELLOW } else { RED }
            } else {
                DOT_INACTIVE
            };
            ui.label(
                egui::RichText::new(format!("REC: {rec_hms}"))
                    .monospace()
                    .color(rec_text_color)
                    .size(12.0),
            );
            paint_status_dot(ui, rec_dot_color);

            ui.separator();

            // 4. LIVE timer + indicator dot (red when streaming, muted idle)
            let live_text_color = if snap.streaming { TEXT } else { TEXT_MUTED };
            let live_dot_color = if snap.streaming { RED } else { DOT_INACTIVE };
            ui.label(
                egui::RichText::new(format!("LIVE: {live_hms}"))
                    .monospace()
                    .color(live_text_color)
                    .size(12.0),
            );
            paint_status_dot(ui, live_dot_color);

            ui.separator();

            // 5. Bitrate (kb/s) + network health indicator square
            let bitrate_color =
                bitrate_health_color(snap.streaming, snap.recording, snap.dropped_percent);
            ui.label(
                egui::RichText::new(format_bitrate_kbps(snap.bitrate_kbps))
                    .monospace()
                    .color(if snap.streaming || snap.recording {
                        TEXT
                    } else {
                        TEXT_MUTED
                    })
                    .size(12.0),
            );
            paint_health_square(ui, bitrate_color);

            // 6. Dropped frames (displayed only while streaming)
            if snap.streaming {
                ui.separator();
                let drop_color = dropped_frames_color(snap.dropped_percent);
                ui.label(
                    egui::RichText::new(format_dropped_frames(
                        snap.dropped_frames,
                        snap.dropped_percent,
                    ))
                    .monospace()
                    .color(drop_color)
                    .size(12.0),
                );
            }
        });
    });
}

/// Paints a crisp circular hardware-style status LED dot centered vertically in the current row.
///
/// Uses `egui::Painter::circle_filled` directly (never a Unicode bullet glyph) so the indicator
/// renders cleanly on every platform and font configuration.
fn paint_status_dot(ui: &mut egui::Ui, color: egui::Color32) {
    let (rect, _resp) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    if color != DOT_INACTIVE {
        let [r, g, b, _] = color.to_srgba_unmultiplied();
        painter.circle_filled(
            center,
            4.8,
            egui::Color32::from_rgba_unmultiplied(r, g, b, 55),
        );
    }
    painter.circle_filled(center, 3.6, color);
}

/// Paints the classic OBS square bitrate health indicator using vector primitives.
fn paint_health_square(ui: &mut egui::Ui, color: egui::Color32) {
    let (rect, _resp) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 2.0, color);
    ui.painter().rect_stroke(
        rect,
        2.0,
        egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 80),
        ),
        egui::StrokeKind::Inside,
    );
}

/// Formats a bitrate in kilobits per second as `"<N> kb/s"`.
#[must_use]
pub fn format_bitrate_kbps(kbps: f64) -> String {
    let clamped = if kbps.is_finite() && kbps > 0.0 {
        kbps.round() as u64
    } else {
        0
    };
    format!("{clamped} kb/s")
}

/// Formats CPU utilization percentage as `"CPU: X.X%"`.
#[must_use]
pub fn format_cpu_percent(cpu_percent: f32) -> String {
    let clamped = if cpu_percent.is_finite() {
        cpu_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    format!("CPU: {clamped:.1}%")
}

/// Formats active and target frame rates as `"XX.XX / XX.XX FPS"`.
#[must_use]
pub fn format_fps_pair(active_fps: f64, target_fps: f64) -> String {
    let active = if active_fps.is_finite() && active_fps >= 0.0 {
        active_fps
    } else {
        0.0
    };
    let target = if target_fps.is_finite() && target_fps > 0.0 {
        target_fps
    } else {
        60.0
    };
    format!("{active:.2} / {target:.2} FPS")
}

/// Formats dropped frame count and percentage as `"Dropped Frames: N (X.X%)"`.
#[must_use]
pub fn format_dropped_frames(dropped_frames: u64, dropped_percent: f64) -> String {
    let pct = if dropped_percent.is_finite() {
        dropped_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    format!("Dropped Frames: {dropped_frames} ({pct:.1}%)")
}

/// Formats the compact WebSocket status badge (`"WS :4455"`) from a bind address string.
#[must_use]
pub fn format_ws_badge(addr: Option<&str>) -> String {
    if let Some(addr) = addr {
        if let Some((_, port)) = addr.rsplit_once(':') {
            if !port.is_empty() {
                return format!("WS :{port}");
            }
        }
    }
    "WS :4455".to_owned()
}

/// Returns the status indicator color for output bitrate health.
#[must_use]
pub fn bitrate_health_color(
    streaming: bool,
    recording: bool,
    dropped_percent: f64,
) -> egui::Color32 {
    if streaming {
        if dropped_percent >= 5.0 {
            RED
        } else if dropped_percent >= 1.0 {
            YELLOW
        } else {
            GREEN
        }
    } else if recording {
        GREEN
    } else {
        DOT_INACTIVE
    }
}

/// Returns the highlight color for CPU usage percentages.
#[must_use]
pub fn cpu_usage_color(cpu_percent: f32) -> egui::Color32 {
    if cpu_percent >= 85.0 {
        RED
    } else if cpu_percent >= 65.0 {
        YELLOW
    } else {
        TEXT
    }
}

/// Returns the highlight color for dropped frame readouts.
#[must_use]
pub fn dropped_frames_color(dropped_percent: f64) -> egui::Color32 {
    if dropped_percent >= 5.0 {
        RED
    } else if dropped_percent >= 1.0 {
        YELLOW
    } else {
        TEXT_MUTED
    }
}

/// Returns the highlight color for active FPS relative to target FPS.
#[must_use]
pub fn fps_health_color(active_fps: f64, target_fps: f64) -> egui::Color32 {
    if active_fps > 0.5 && target_fps > 0.0 && active_fps < target_fps * 0.85 {
        YELLOW
    } else {
        TEXT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers_handle_normal_and_edge_values() {
        assert_eq!(format_bitrate_kbps(6000.4), "6000 kb/s");
        assert_eq!(format_bitrate_kbps(-10.0), "0 kb/s");
        assert_eq!(format_bitrate_kbps(f64::NAN), "0 kb/s");

        assert_eq!(format_cpu_percent(12.34), "CPU: 12.3%");
        assert_eq!(format_cpu_percent(150.0), "CPU: 100.0%");
        assert_eq!(format_cpu_percent(-5.0), "CPU: 0.0%");
        assert_eq!(format_cpu_percent(f32::NAN), "CPU: 0.0%");

        assert_eq!(format_fps_pair(59.94, 60.0), "59.94 / 60.00 FPS");
        assert_eq!(format_fps_pair(-1.0, 0.0), "0.00 / 60.00 FPS");

        assert_eq!(
            format_dropped_frames(12, 2.345),
            "Dropped Frames: 12 (2.3%)"
        );
        assert_eq!(format_dropped_frames(0, f64::NAN), "Dropped Frames: 0 (0.0%)");
    }

    #[test]
    fn ws_badge_extracts_port_with_safe_fallback() {
        assert_eq!(format_ws_badge(Some("127.0.0.1:4455")), "WS :4455");
        assert_eq!(format_ws_badge(Some("0.0.0.0:49152")), "WS :49152");
        assert_eq!(format_ws_badge(Some("[::1]:4466")), "WS :4466");
        assert_eq!(format_ws_badge(Some("invalid")), "WS :4455");
        assert_eq!(format_ws_badge(None), "WS :4455");
    }

    #[test]
    fn health_colors_match_thresholds() {
        assert_eq!(bitrate_health_color(false, false, 0.0), DOT_INACTIVE);
        assert_eq!(bitrate_health_color(false, true, 0.0), GREEN);
        assert_eq!(bitrate_health_color(true, false, 0.0), GREEN);
        assert_eq!(bitrate_health_color(true, false, 1.5), YELLOW);
        assert_eq!(bitrate_health_color(true, false, 6.0), RED);

        assert_eq!(cpu_usage_color(20.0), TEXT);
        assert_eq!(cpu_usage_color(70.0), YELLOW);
        assert_eq!(cpu_usage_color(90.0), RED);

        assert_eq!(fps_health_color(60.0, 60.0), TEXT);
        assert_eq!(fps_health_color(40.0, 60.0), YELLOW);
        assert_eq!(fps_health_color(0.0, 60.0), TEXT);
    }
}
