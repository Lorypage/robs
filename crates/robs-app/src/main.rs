//! Native desktop entry point for the **ROBS Studio** binary (`robs`).
//!
//! Initializes structured logging via `tracing_subscriber`, configures the native `eframe`
//! window with the `wgpu` rendering backend, and launches [`robs_app::RobsApp`].

#![warn(missing_docs)]

use tracing_subscriber::EnvFilter;

/// Default initial window width in logical pixels.
const DEFAULT_WINDOW_WIDTH: f32 = 1360.0;

/// Default initial window height in logical pixels.
const DEFAULT_WINDOW_HEIGHT: f32 = 820.0;

/// Minimum allowed window width in logical pixels.
const MIN_WINDOW_WIDTH: f32 = 960.0;

/// Minimum allowed window height in logical pixels.
const MIN_WINDOW_HEIGHT: f32 = 600.0;

/// Application window title displayed in the OS title bar.
const APP_TITLE: &str = "ROBS Studio";

/// Initializes structured tracing logs and runs the native `eframe` desktop event loop.
fn main() -> eframe::Result {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,wgpu_core=warn,wgpu_hal=warn,naga=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .try_init();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_TITLE)
            .with_inner_size([DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT])
            .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT]),
        renderer: eframe::Renderer::Wgpu,
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        APP_TITLE,
        native_options,
        Box::new(|cc| Ok(Box::new(robs_app::RobsApp::new(cc)))),
    )
}
