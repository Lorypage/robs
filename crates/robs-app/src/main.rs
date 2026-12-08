//! Native desktop entry point for the **ROBS Studio** binary (`robs`).
//!
//! Initializes structured logging via `tracing_subscriber`, configures the native `eframe`
//! window with the `wgpu` rendering backend, and launches [`robs_app::RobsApp`].

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(missing_docs)]

use tracing_subscriber::EnvFilter;

/// Instructs NVIDIA Optimus laptops to bind `robs.exe` to the discrete high-performance GPU
/// (matching OBS Studio) so 240/360 FPS GPU compositing and NV12 packing never run on the iGPU.
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
#[allow(non_upper_case_globals)]
pub static NvOptimusEnablement: u32 = 1;

/// Instructs AMD Switchable Graphics laptops to bind `robs.exe` to the discrete GPU.
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
#[allow(non_upper_case_globals)]
pub static AmdPowerXpressRequestHighPerformance: i32 = 1;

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

/// Embedded 256×256 transparent RGBA PNG bytes for the ROBS application icon.
const APP_ICON_PNG: &[u8] = include_bytes!("../../../docs/robs-logo-icon.png");

/// Decodes the embedded ROBS application icon PNG into an [`egui::IconData`] buffer
/// for the native window title bar and OS taskbar.
fn load_app_icon() -> Option<egui::IconData> {
    let rgba_image = image::load_from_memory(APP_ICON_PNG).ok()?.into_rgba8();
    let (width, height) = rgba_image.dimensions();
    Some(egui::IconData {
        rgba: rgba_image.into_raw(),
        width,
        height,
    })
}

/// Builds the native `eframe` window and `wgpu` surface options.
///
/// Selects [`wgpu::PresentMode::AutoNoVsync`] because ROBS's dedicated high-resolution
/// `robs-video-thread` already paces UI repaints cleanly to the configured canvas FPS, while
/// Windows DWM flip-model composition stays tear-free without `Fifo` VSync halving or
/// mixed-refresh-rate 60 Hz throttling on 144/165/240/300 Hz monitors.
fn build_native_options(viewport: egui::ViewportBuilder) -> eframe::NativeOptions {
    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    wgpu_options.surface.present_mode = wgpu::PresentMode::AutoNoVsync;

    eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options,
        ..eframe::NativeOptions::default()
    }
}

/// Initializes structured tracing logs and runs the native `eframe` desktop event loop
/// (or headless MCP JSON-RPC stdio bridge when invoked with `--mcp`).
fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--mcp") {
        // Keep stdout 100% pure JSON-RPC 2.0 for MCP clients by routing logs to stderr
        // and avoiding GUI/audio/Tokio initialization in the stdio bridge process.
        let env_filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("error"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .try_init();

        let port = args
            .windows(2)
            .find(|w| w[0] == "--mcp-port")
            .and_then(|w| w[1].parse::<u16>().ok())
            .unwrap_or(robs_websocket::DEFAULT_MCP_PORT);
        let config_dir = robs_migrate::default_robs_config_dir();
        let mut engine = robs_core::StudioEngine::new_default();
        let global_path = config_dir.join("global.toml");
        if let Ok(global) = robs_core::load_toml::<robs_core::GlobalConfig>(&global_path) {
            let prof_path = config_dir
                .join("profiles")
                .join(format!("{}.toml", global.active_profile.trim()));
            let _ = engine.load_profile(&prof_path);
            let col_path = config_dir
                .join("scenes")
                .join(format!("{}.json", global.active_collection.trim()));
            let _ = engine.load_collection(&col_path);
            engine.global = global;
        }
        let engine_arc = std::sync::Arc::new(parking_lot::RwLock::new(engine));
        robs_websocket::run_mcp_stdio_bridge(port, engine_arc, move |eng| {
            let _ = std::fs::create_dir_all(&config_dir);
            let _ = robs_core::save_toml_atomic(config_dir.join("global.toml"), &eng.global);
            let prof_path = config_dir
                .join("profiles")
                .join(format!("{}.toml", eng.profile.name.trim()));
            let _ = eng.save_profile(&prof_path);
            let col_path = config_dir
                .join("scenes")
                .join(format!("{}.json", eng.collection.name.trim()));
            let _ = eng.save_collection(&col_path);
        });
        return Ok(());
    }

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,wgpu_core=warn,wgpu_hal=warn,naga=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .try_init();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
        .with_inner_size([DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT])
        .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let native_options = build_native_options(viewport);

    let start_studio_mode = args.iter().any(|a| a == "--studio-mode");
    let start_settings = args.iter().any(|a| a == "--settings");

    eframe::run_native(
        APP_TITLE,
        native_options,
        Box::new(move |cc| {
            let mut app = robs_app::RobsApp::new(cc);
            if start_studio_mode {
                app.runtime.lock().engine.write().set_studio_mode(true);
            }
            if start_settings {
                app.ui_state.show_settings = true;
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_app_icon_decodes_cleanly_with_transparent_corners() {
        let icon = load_app_icon().expect("embedded ROBS icon PNG must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), (256 * 256 * 4) as usize);

        // Top-left corner must be fully transparent.
        assert_eq!(icon.rgba[3], 0, "corner pixel (0, 0) must be transparent");

        // Center pixel (128, 128) must be fully opaque and bright orange core.
        let center_idx = ((128 * 256 + 128) * 4) as usize;
        assert_eq!(
            icon.rgba[center_idx + 3],
            255,
            "center pixel (128, 128) must be opaque"
        );
    }

    #[test]
    fn native_options_uses_wgpu_renderer_with_safe_present_mode() {
        let options = build_native_options(egui::ViewportBuilder::default());
        assert!(matches!(options.renderer, eframe::Renderer::Wgpu));
        assert_eq!(
            options.wgpu_options.surface.present_mode,
            wgpu::PresentMode::AutoNoVsync
        );
    }
}
