//! Full 9-tab OBS Studio Settings dialog for `robs-app`.
//!
//! Renders the classic left-sidebar (`145px`) + right-scroll-page + `OK | Apply | Cancel`
//! Settings window covering:
//! 1. **General** - confirmations, preview snapping, safe areas, spacing helpers, Studio Mode
//! 2. **Appearance** - font scaling, Yami dark theme & density info, dock/bar visibility
//! 3. **Stream** - [`ServiceRegistry`] service & server selectors, masked stream key
//! 4. **Output** - Simple & Advanced output modes, multi-track bitrates/names, replay buffer, file splitting
//! 5. **Audio** - sample rate (`44.1` / `48 kHz`) and speaker layout (`Mono`..`7.1`)
//! 6. **Video** - base/output resolution presets & custom dimensions, downscale filter, common FPS
//! 7. **Hotkeys** - searchable [`robs_core::HotkeyRegistry`] binding list with conflict indicators and clear actions
//! 8. **Accessibility** - preview swatches for selection, hover, crop, and meter color bands
//! 9. **Advanced** - color format/space/range, stream delay, auto-reconnect, DBR, low-latency, and
//!    live embedded OBS WebSocket v5 server control.

use egui::{Color32, RichText, Sense, Vec2};
use robs_core::{
    ColorFormat, ColorRange, ColorSpace, GlobalConfig, OutputMode, ProfileConfig, ScaleType,
    SpeakerLayout,
};
use robs_media::ServiceRegistry;

use crate::runtime::StudioRuntime;
use crate::state::{SettingsTab, UiState};
use crate::theme::{
    CROP_GREEN, GREEN, HOVER_BLUE, PRIMARY, RED, SELECT_RED, TEXT_MUTED, YELLOW,
};

/// Standard OBS Studio resolution presets offered in the Video settings tab.
pub const RESOLUTION_PRESETS: &[(&str, u32, u32)] = &[
    ("1920x1080 (1080p)", 1920, 1080),
    ("2560x1440 (1440p)", 2560, 1440),
    ("3840x2160 (4K UHD)", 3840, 2160),
    ("1280x720 (720p)", 1280, 720),
];

/// Standard OBS Studio common frame-rate presets `(label, numerator, denominator)`.
pub const FPS_PRESETS: &[(&str, u32, u32)] = &[
    ("24", 24, 1),
    ("29.97", 30_000, 1001),
    ("30", 30, 1),
    ("59.94", 60_000, 1001),
    ("60", 60, 1),
    ("120", 120, 1),
];

/// Supported recording container formats `(setting_value, display_label)`.
pub const RECORDING_FORMATS: &[(&str, &str)] = &[
    ("hybrid_mp4", "Hybrid MP4 (.mp4)"),
    ("fragmented_mp4", "Fragmented MP4 (.mp4)"),
    ("hybrid_mov", "Hybrid MOV (.mov)"),
    ("flv", "Flash Video (.flv)"),
];

/// Standard encoder speed/quality presets for Simple Output mode.
const ENCODER_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
];

/// Standard audio bitrate choices in Kbps.
const AUDIO_BITRATES_KBPS: &[u32] = &[64, 96, 128, 160, 192, 256, 320];

/// Transient draft state held in egui memory while the Settings dialog is open.
#[derive(Clone, Debug)]
struct SettingsDialogState {
    initialized: bool,
    global: GlobalConfig,
    profile: ProfileConfig,
    studio_swap_scenes: bool,
    show_stream_key: bool,
    show_ws_password: bool,
    ws_status_message: Option<String>,
}

impl Default for SettingsDialogState {
    fn default() -> Self {
        Self {
            initialized: false,
            global: GlobalConfig::default(),
            profile: ProfileConfig::default(),
            studio_swap_scenes: true,
            show_stream_key: false,
            show_ws_password: false,
            ws_status_message: None,
        }
    }
}

/// Returns the human-readable label for a recording format identifier.
#[must_use]
pub fn recording_format_label(format_id: &str) -> &'static str {
    RECORDING_FORMATS
        .iter()
        .find(|(id, _)| *id == format_id)
        .map_or("Hybrid MP4 (.mp4)", |(_, label)| *label)
}

/// Formats a resolution `(width, height)` as its preset name or `"Custom (WxH)"`.
#[must_use]
pub fn resolution_label(width: u32, height: u32) -> String {
    if let Some((label, _, _)) = RESOLUTION_PRESETS
        .iter()
        .find(|(_, w, h)| *w == width && *h == height)
    {
        (*label).to_owned()
    } else {
        format!("Custom ({width}x{height})")
    }
}

/// Formats a rational frame rate `(fps_num, fps_den)` matching [`FPS_PRESETS`] or decimals.
#[must_use]
pub fn fps_label(fps_num: u32, fps_den: u32) -> String {
    if let Some((label, _, _)) = FPS_PRESETS
        .iter()
        .find(|(_, n, d)| *n == fps_num && *d == fps_den)
    {
        format!("{label} FPS")
    } else if fps_den == 0 {
        "Invalid FPS".to_owned()
    } else {
        format!("{:.2} FPS", f64::from(fps_num) / f64::from(fps_den))
    }
}

/// Returns `true` if `query` matches a hotkey binding's label, identifier, or combos.
#[must_use]
pub fn hotkey_matches_query(
    id: &str,
    label: &str,
    combos: &[robs_core::KeyCombination],
    query: &str,
) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    let q_lower = q.to_ascii_lowercase();
    if label.to_ascii_lowercase().contains(&q_lower) || id.to_ascii_lowercase().contains(&q_lower) {
        return true;
    }
    combos
        .iter()
        .any(|c| c.to_string().to_ascii_lowercase().contains(&q_lower))
}

/// Toggles bit `track_index` (`0..6`) in a 6-bit audio track bitmask.
#[must_use]
pub const fn set_track_bit(mask: u8, track_index: usize, enabled: bool) -> u8 {
    if track_index >= 6 {
        return mask & 0b0011_1111;
    }
    let bit = 1u8 << track_index;
    if enabled {
        (mask | bit) & 0b0011_1111
    } else {
        (mask & !bit) & 0b0011_1111
    }
}

/// Renders the 9-tab OBS Studio Settings dialog window when `ui_state.show_settings` is `true`.
pub fn render_settings_dialog(
    ctx: &egui::Context,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let state_id = egui::Id::unique("robs_settings_dialog_state");
    let mut draft = ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<SettingsDialogState>(state_id)
            .clone()
    });

    if !draft.initialized {
        let engine = runtime.engine.read();
        draft.global = engine.global.clone();
        draft.profile = engine.profile.clone();
        draft.studio_swap_scenes = ui_state.studio_swap_scenes;
        draft.initialized = true;
    }

    let mut open = ui_state.show_settings;
    let mut should_apply = false;
    let mut should_close = false;
    let mut should_cancel = false;

    egui::Window::new("Settings")
        .id(egui::Id::unique("robs_settings_window"))
        .open(&mut open)
        .resizable(true)
        .constrain(true)
        .collapsible(false)
        .default_size(Vec2::new(840.0, 580.0))
        .min_size(Vec2::new(660.0, 440.0))
        .show(ctx, |ui| {
            let footer_height = crate::dialogs::dialog_footer_height(ui);

            // Footer strictly pinned to bottom with OK | Apply | Cancel.
            egui::Panel::bottom("robs_settings_footer")
                .exact_size(footer_height)
                .resizable(false)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 6)))
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            should_cancel = true;
                            should_close = true;
                        }
                        if ui.button("Apply").clicked() {
                            should_apply = true;
                        }
                        let ok_btn =
                            egui::Button::new(RichText::new("OK").strong()).fill(PRIMARY);
                        if ui.add(ok_btn).clicked() {
                            should_apply = true;
                            should_close = true;
                        }
                    });
                });

            // Left 145px category sidebar.
            egui::Panel::left("robs_settings_sidebar")
                .exact_size(145.0)
                .resizable(false)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 4)))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("robs_settings_sidebar_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for &tab in &SettingsTab::ALL {
                                let selected = ui_state.settings_tab == tab;
                                let resp = ui.add_sized(
                                    Vec2::new(ui.available_width(), 28.0),
                                    egui::Button::selectable(selected, tab.label()),
                                );
                                if resp.clicked() {
                                    ui_state.settings_tab = tab;
                                }
                            }
                        });
                });

            // Right scrollable active page filling 100% of remaining interior rect.
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(8)))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("robs_settings_page_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.heading(ui_state.settings_tab.label());
                            ui.separator();
                            ui.add_space(6.0);

                            match ui_state.settings_tab {
                                SettingsTab::General => {
                                    render_general_tab(
                                        ui,
                                        &mut draft.global,
                                        &mut draft.studio_swap_scenes,
                                    );
                                }
                                SettingsTab::Appearance => {
                                    render_appearance_tab(ui, &mut draft.global);
                                }
                                SettingsTab::Stream => {
                                    render_stream_tab(
                                        ui,
                                        &mut draft.profile,
                                        &mut draft.show_stream_key,
                                    );
                                }
                                SettingsTab::Output => {
                                    render_output_tab(ui, &mut draft.profile);
                                }
                                SettingsTab::Audio => {
                                    render_audio_tab(ui, &mut draft.profile);
                                }
                                SettingsTab::Video => {
                                    render_video_tab(ui, &mut draft.profile);
                                }
                                SettingsTab::Hotkeys => {
                                    render_hotkeys_tab(
                                        ui,
                                        &mut draft.profile,
                                        &mut ui_state.hotkey_filter,
                                    );
                                }
                                SettingsTab::Accessibility => {
                                    render_accessibility_tab(ui);
                                }
                                SettingsTab::Advanced => {
                                    render_advanced_tab(
                                        ui,
                                        &mut draft.profile,
                                        &mut draft.show_ws_password,
                                        &mut draft.ws_status_message,
                                        runtime,
                                    );
                                }
                            }
                            ui.add_space(12.0);
                        });
                });
        });

    if should_apply {
        {
            let mut engine = runtime.engine.write();
            engine.global = draft.global.clone();
            engine.profile = draft.profile.clone();
            engine.collection.resolution = (
                engine.profile.video.base_width,
                engine.profile.video.base_height,
            );
            engine.telemetry.target_fps = engine.profile.video.fps();
        }
        ui_state.studio_swap_scenes = draft.studio_swap_scenes;
        match runtime.save_all() {
            Ok(()) => ui_state.set_status("Settings saved"),
            Err(err) => ui_state.set_status(format!("Settings applied (save warning: {err})")),
        }
    }

    if !open || should_close || should_cancel {
        ui_state.show_settings = false;
        draft.initialized = false;
        draft.ws_status_message = None;
    }

    ctx.data_mut(|d| d.insert_temp(state_id, draft));
}

/// Tab 1: General settings.
fn render_general_tab(
    ui: &mut egui::Ui,
    global: &mut GlobalConfig,
    studio_swap_scenes: &mut bool,
) {
    section_card(ui, "Output Confirmations", |ui| {
        ui.checkbox(
            &mut global.confirm_on_exit,
            "Show confirmation dialog when exiting while outputs are active",
        );
        ui.checkbox(
            &mut global.confirm_stream_start,
            "Show confirmation dialog when starting streams",
        );
        ui.checkbox(
            &mut global.confirm_stream_stop,
            "Show confirmation dialog when stopping streams",
        );
        ui.checkbox(
            &mut global.confirm_record_stop,
            "Show confirmation dialog when stopping recordings",
        );
    });

    ui.add_space(8.0);

    section_card(ui, "Source Alignment Snapping", |ui| {
        ui.checkbox(&mut global.ui.snap.enabled, "Enable Snapping");
        ui.add_enabled_ui(global.ui.snap.enabled, |ui| {
            egui::Grid::new("settings_snap_grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Snap Sensitivity:");
                    ui.add(
                        egui::DragValue::new(&mut global.ui.snap.distance_px)
                            .speed(0.5)
                            .range(1.0..=50.0)
                            .suffix(" px"),
                    );
                    ui.end_row();
                });
            ui.checkbox(
                &mut global.ui.snap.snap_screen_edges,
                "Snap Sources to edge of screen",
            );
            ui.checkbox(
                &mut global.ui.snap.snap_center,
                "Snap Sources to horizontal and vertical center",
            );
            ui.checkbox(
                &mut global.ui.snap.snap_sources,
                "Snap Sources to other Sources",
            );
        });
    });

    ui.add_space(8.0);

    section_card(ui, "Preview Overlays", |ui| {
        ui.checkbox(
            &mut global.ui.show_safe_areas,
            "Draw safe areas (action-safe & title-safe broadcast guides)",
        );
        ui.checkbox(
            &mut global.ui.show_spacing_helpers,
            "Show pixel-distance spacing helpers while positioning items",
        );
    });

    ui.add_space(8.0);

    section_card(ui, "Studio Mode", |ui| {
        ui.checkbox(
            &mut global.ui.studio_portrait_layout,
            "Enable Portrait / Vertical Layout (stack Preview above Program)",
        );
        ui.checkbox(
            studio_swap_scenes,
            "Swap Preview / Output Scenes after transitioning",
        );
    });
}

/// Tab 2: Appearance settings.
fn render_appearance_tab(ui: &mut egui::Ui, global: &mut GlobalConfig) {
    section_card(ui, "Theme & Density", |ui| {
        egui::Grid::new("settings_theme_grid")
            .num_columns(2)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                ui.label("Active Theme:");
                ui.label(RichText::new("Yami (OBS Dark)").strong());
                ui.end_row();

                ui.label("UI Density:");
                ui.label("Default (Comfortable Studio Spacing)");
                ui.end_row();

                ui.label("Font Scale:");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Slider::new(&mut global.ui.font_scale, 0.8..=1.5)
                            .fixed_decimals(2)
                            .suffix("x"),
                    );
                    if ui.small_button("Reset").clicked() {
                        global.ui.font_scale = 1.0;
                    }
                });
                ui.end_row();
            });
    });

    ui.add_space(8.0);

    section_card(ui, "Workspace Chrome", |ui| {
        ui.checkbox(
            &mut global.ui.show_source_icons,
            "Show source type icons in the Sources dock",
        );
        ui.checkbox(
            &mut global.ui.show_context_bar,
            "Show Source Toolbar (Context Bar) below preview",
        );
        ui.checkbox(
            &mut global.ui.show_status_bar,
            "Show Status Bar with live CPU, FPS, and output telemetry",
        );
    });
}

/// Tab 3: Stream settings backed by [`ServiceRegistry`].
fn render_stream_tab(
    ui: &mut egui::Ui,
    profile: &mut ProfileConfig,
    show_stream_key: &mut bool,
) {
    let registry = ServiceRegistry::new();
    let services = registry.all();

    section_card(ui, "Streaming Destination", |ui| {
        egui::Grid::new("settings_stream_grid")
            .num_columns(2)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                ui.label("Service:");
                let mut selected_service_name = profile.stream.service.clone();
                egui::ComboBox::from_id_salt("settings_stream_service")
                    .selected_text(&selected_service_name)
                    .width(340.0)
                    .show_ui(ui, |ui| {
                        for svc in services {
                            if ui
                                .selectable_value(
                                    &mut selected_service_name,
                                    svc.name.clone(),
                                    &svc.name,
                                )
                                .changed()
                            {
                                profile.stream.service = svc.name.clone();
                                if let Some(first_srv) = svc.servers.first() {
                                    profile.stream.server = first_srv.url.clone();
                                }
                                profile.stream.protocol = format!("{:?}", svc.protocol);
                            }
                        }
                    });
                ui.end_row();

                ui.label("Server:");
                if let Some(svc) = registry.find(&profile.stream.service) {
                    if svc.name.starts_with("Custom") {
                        ui.add(
                            egui::TextEdit::singleline(&mut profile.stream.server)
                                .desired_width(340.0)
                                .hint_text("rtmp://localhost/live"),
                        );
                    } else {
                        let current_label = svc
                            .servers
                            .iter()
                            .find(|s| s.url == profile.stream.server)
                            .map(|s| s.name.as_str())
                            .unwrap_or(if profile.stream.server.is_empty() {
                                "Select server..."
                            } else {
                                profile.stream.server.as_str()
                            });
                        egui::ComboBox::from_id_salt("settings_stream_server")
                            .selected_text(current_label)
                            .width(340.0)
                            .show_ui(ui, |ui| {
                                for srv in &svc.servers {
                                    ui.selectable_value(
                                        &mut profile.stream.server,
                                        srv.url.clone(),
                                        format!("{} ({})", srv.name, srv.url),
                                    );
                                }
                            });
                    }
                } else {
                    ui.add(
                        egui::TextEdit::singleline(&mut profile.stream.server)
                            .desired_width(340.0)
                            .hint_text("rtmp://server/app"),
                    );
                }
                ui.end_row();

                ui.label("Stream Key:");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut profile.stream.stream_key)
                            .password(!*show_stream_key)
                            .desired_width(270.0)
                            .hint_text("Paste stream key..."),
                    );
                    let toggle_label = if *show_stream_key { "Hide" } else { "Show" };
                    if ui.button(toggle_label).clicked() {
                        *show_stream_key = !*show_stream_key;
                    }
                });
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.checkbox(
            &mut profile.stream.ignore_service_recommendations,
            "Ignore streaming service setting recommendations",
        );

        if let Some(svc) = registry.find(&profile.stream.service) {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "Service Recommendations - Protocol: {:?} | Max Video: {} Kbps | Max Audio: {} Kbps | Keyframe: {}s",
                    svc.protocol,
                    svc.recommended.max_video_bitrate_kbps,
                    svc.recommended.max_audio_bitrate_kbps,
                    svc.recommended.keyint_secs
                ))
                .small()
                .color(TEXT_MUTED),
            );
        }
    });
}

/// Tab 4: Output settings (Simple and Advanced modes).
fn render_output_tab(ui: &mut egui::Ui, profile: &mut ProfileConfig) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Output Mode:").strong());
        egui::ComboBox::from_id_salt("settings_output_mode")
            .selected_text(match profile.output_mode {
                OutputMode::Simple => "Simple",
                OutputMode::Advanced => "Advanced",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut profile.output_mode, OutputMode::Simple, "Simple");
                ui.selectable_value(&mut profile.output_mode, OutputMode::Advanced, "Advanced");
            });
    });

    ui.add_space(8.0);

    match profile.output_mode {
        OutputMode::Simple => {
            section_card(ui, "Streaming", |ui| {
                egui::Grid::new("settings_simple_stream_grid")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Video Bitrate:");
                        ui.add(
                            egui::DragValue::new(&mut profile.simple_output.video_bitrate_kbps)
                                .speed(50)
                                .range(500..=100_000)
                                .suffix(" Kbps"),
                        );
                        ui.end_row();

                        ui.label("Audio Bitrate:");
                        egui::ComboBox::from_id_salt("settings_simple_audio_bitrate")
                            .selected_text(format!(
                                "{} Kbps",
                                profile.simple_output.audio_bitrate_kbps
                            ))
                            .show_ui(ui, |ui| {
                                for &br in AUDIO_BITRATES_KBPS {
                                    ui.selectable_value(
                                        &mut profile.simple_output.audio_bitrate_kbps,
                                        br,
                                        format!("{br} Kbps"),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Encoder Preset:");
                        egui::ComboBox::from_id_salt("settings_simple_encoder_preset")
                            .selected_text(&profile.simple_output.encoder_preset)
                            .show_ui(ui, |ui| {
                                for &preset in ENCODER_PRESETS {
                                    ui.selectable_value(
                                        &mut profile.simple_output.encoder_preset,
                                        preset.to_owned(),
                                        preset,
                                    );
                                }
                            });
                        ui.end_row();
                    });
            });

            ui.add_space(8.0);

            section_card(ui, "Recording", |ui| {
                egui::Grid::new("settings_simple_rec_grid")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Recording Path:");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(
                                    &mut profile.simple_output.recording_path,
                                )
                                .desired_width(240.0)
                                .hint_text("Default recordings directory"),
                            );
                            if ui.button("Browse...").clicked() {
                                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                    profile.simple_output.recording_path =
                                        dir.display().to_string();
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("Recording Format:");
                        egui::ComboBox::from_id_salt("settings_simple_rec_format")
                            .selected_text(recording_format_label(
                                &profile.simple_output.recording_format,
                            ))
                            .width(240.0)
                            .show_ui(ui, |ui| {
                                for &(id, label) in RECORDING_FORMATS {
                                    ui.selectable_value(
                                        &mut profile.simple_output.recording_format,
                                        id.to_owned(),
                                        label,
                                    );
                                }
                            });
                        ui.end_row();
                    });
            });

            ui.add_space(8.0);

            section_card(ui, "Replay Buffer", |ui| {
                ui.checkbox(
                    &mut profile.simple_output.replay_buffer_enabled,
                    "Enable Replay Buffer",
                );
                ui.add_enabled_ui(profile.simple_output.replay_buffer_enabled, |ui| {
                    egui::Grid::new("settings_replay_grid")
                        .num_columns(2)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Maximum Replay Time:");
                            ui.add(
                                egui::DragValue::new(&mut profile.simple_output.replay_buffer_secs)
                                    .speed(1)
                                    .range(5..=3600)
                                    .suffix(" s"),
                            );
                            ui.end_row();

                            ui.label("Maximum Memory:");
                            ui.add(
                                egui::DragValue::new(
                                    &mut profile.simple_output.replay_buffer_max_mb,
                                )
                                .speed(16)
                                .range(64..=8192)
                                .suffix(" MB"),
                            );
                            ui.end_row();
                        });
                });
            });
        }
        OutputMode::Advanced => {
            section_card(ui, "Track Routing", |ui| {
                egui::Grid::new("settings_adv_tracks_grid")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Stream Audio Track:");
                        ui.horizontal(|ui| {
                            for track in 1u8..=6 {
                                ui.radio_value(
                                    &mut profile.advanced_output.stream_track,
                                    track,
                                    format!("{track}"),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("Recording Audio Tracks:");
                        ui.horizontal(|ui| {
                            for idx in 0..6usize {
                                let mut enabled =
                                    (profile.advanced_output.record_tracks_mask & (1 << idx)) != 0;
                                if ui.checkbox(&mut enabled, format!("{}", idx + 1)).changed() {
                                    profile.advanced_output.record_tracks_mask = set_track_bit(
                                        profile.advanced_output.record_tracks_mask,
                                        idx,
                                        enabled,
                                    );
                                }
                            }
                        });
                        ui.end_row();
                    });
            });

            ui.add_space(8.0);

            section_card(ui, "Per-Track Audio Bitrates & Names", |ui| {
                egui::Grid::new("settings_adv_per_track_grid")
                    .num_columns(3)
                    .striped(true)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("Track");
                        ui.strong("Audio Bitrate");
                        ui.strong("Track Name");
                        ui.end_row();

                        for idx in 0..6usize {
                            ui.label(format!("Track {}", idx + 1));
                            egui::ComboBox::from_id_salt(format!("adv_track_bitrate_{idx}"))
                                .selected_text(format!(
                                    "{} Kbps",
                                    profile.advanced_output.track_bitrates[idx]
                                ))
                                .show_ui(ui, |ui| {
                                    for &br in AUDIO_BITRATES_KBPS {
                                        ui.selectable_value(
                                            &mut profile.advanced_output.track_bitrates[idx],
                                            br,
                                            format!("{br} Kbps"),
                                        );
                                    }
                                });
                            ui.add(
                                egui::TextEdit::singleline(
                                    &mut profile.advanced_output.track_names[idx],
                                )
                                .desired_width(180.0),
                            );
                            ui.end_row();
                        }
                    });
            });

            ui.add_space(8.0);

            section_card(ui, "Recording & Automatic File Splitting", |ui| {
                egui::Grid::new("settings_adv_rec_grid")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Recording Path:");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(
                                    &mut profile.advanced_output.record_path,
                                )
                                .desired_width(220.0),
                            );
                            if ui.button("Browse...").clicked() {
                                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                    profile.advanced_output.record_path = dir.display().to_string();
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("Recording Format:");
                        egui::ComboBox::from_id_salt("settings_adv_rec_format")
                            .selected_text(recording_format_label(
                                &profile.advanced_output.record_format,
                            ))
                            .show_ui(ui, |ui| {
                                for &(id, label) in RECORDING_FORMATS {
                                    ui.selectable_value(
                                        &mut profile.advanced_output.record_format,
                                        id.to_owned(),
                                        label,
                                    );
                                }
                            });
                        ui.end_row();

                        let mut split_time_on = profile.advanced_output.split_time_secs.is_some();
                        if ui.checkbox(&mut split_time_on, "Split by time:").changed() {
                            profile.advanced_output.split_time_secs =
                                if split_time_on { Some(900) } else { None };
                        }
                        if let Some(secs) = &mut profile.advanced_output.split_time_secs {
                            ui.add(
                                egui::DragValue::new(secs)
                                    .speed(10)
                                    .range(10..=86_400)
                                    .suffix(" s"),
                            );
                        } else {
                            ui.label(RichText::new("Disabled").color(TEXT_MUTED));
                        }
                        ui.end_row();

                        let mut split_size_on = profile.advanced_output.split_size_mb.is_some();
                        if ui.checkbox(&mut split_size_on, "Split by size:").changed() {
                            profile.advanced_output.split_size_mb =
                                if split_size_on { Some(2048) } else { None };
                        }
                        if let Some(mb) = &mut profile.advanced_output.split_size_mb {
                            ui.add(
                                egui::DragValue::new(mb)
                                    .speed(64)
                                    .range(16..=1_048_576)
                                    .suffix(" MB"),
                            );
                        } else {
                            ui.label(RichText::new("Disabled").color(TEXT_MUTED));
                        }
                        ui.end_row();
                    });
            });
        }
    }
}

/// Tab 5: Global Audio settings.
fn render_audio_tab(ui: &mut egui::Ui, profile: &mut ProfileConfig) {
    section_card(ui, "General Audio", |ui| {
        egui::Grid::new("settings_audio_grid")
            .num_columns(2)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                ui.label("Sample Rate:");
                egui::ComboBox::from_id_salt("settings_audio_sample_rate")
                    .selected_text(format!("{} Hz", profile.audio.sample_rate))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut profile.audio.sample_rate,
                            44_100,
                            "44100 Hz (44.1 kHz)",
                        );
                        ui.selectable_value(
                            &mut profile.audio.sample_rate,
                            48_000,
                            "48000 Hz (48 kHz)",
                        );
                    });
                ui.end_row();

                ui.label("Channels:");
                let layouts = [
                    SpeakerLayout::Mono,
                    SpeakerLayout::Stereo,
                    SpeakerLayout::Surround2_1,
                    SpeakerLayout::Surround4_0,
                    SpeakerLayout::Surround4_1,
                    SpeakerLayout::Surround5_1,
                    SpeakerLayout::Surround7_1,
                ];
                egui::ComboBox::from_id_salt("settings_audio_speakers")
                    .selected_text(profile.audio.speakers.label())
                    .show_ui(ui, |ui| {
                        for layout in layouts {
                            ui.selectable_value(
                                &mut profile.audio.speakers,
                                layout,
                                format!("{} ({} ch)", layout.label(), layout.channels()),
                            );
                        }
                    });
                ui.end_row();
            });
    });
}

/// Tab 6: Video canvas, output scaling, downscale filter, and FPS settings.
fn render_video_tab(ui: &mut egui::Ui, profile: &mut ProfileConfig) {
    section_card(ui, "Video Resolution & Frame Rate", |ui| {
        egui::Grid::new("settings_video_grid")
            .num_columns(2)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                ui.label("Base (Canvas) Resolution:");
                ui.vertical(|ui| {
                    let current =
                        resolution_label(profile.video.base_width, profile.video.base_height);
                    egui::ComboBox::from_id_salt("settings_video_base_res")
                        .selected_text(current)
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for &(label, w, h) in RESOLUTION_PRESETS {
                                let selected =
                                    profile.video.base_width == w && profile.video.base_height == h;
                                if ui.selectable_label(selected, label).clicked() {
                                    profile.video.base_width = w;
                                    profile.video.base_height = h;
                                }
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.label("W:");
                        ui.add(
                            egui::DragValue::new(&mut profile.video.base_width)
                                .speed(8)
                                .range(64..=7680),
                        );
                        ui.label("H:");
                        ui.add(
                            egui::DragValue::new(&mut profile.video.base_height)
                                .speed(8)
                                .range(64..=4320),
                        );
                    });
                });
                ui.end_row();

                ui.label("Output (Scaled) Resolution:");
                ui.vertical(|ui| {
                    let current =
                        resolution_label(profile.video.output_width, profile.video.output_height);
                    egui::ComboBox::from_id_salt("settings_video_output_res")
                        .selected_text(current)
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for &(label, w, h) in RESOLUTION_PRESETS {
                                let selected = profile.video.output_width == w
                                    && profile.video.output_height == h;
                                if ui.selectable_label(selected, label).clicked() {
                                    profile.video.output_width = w;
                                    profile.video.output_height = h;
                                }
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.label("W:");
                        ui.add(
                            egui::DragValue::new(&mut profile.video.output_width)
                                .speed(8)
                                .range(64..=7680),
                        );
                        ui.label("H:");
                        ui.add(
                            egui::DragValue::new(&mut profile.video.output_height)
                                .speed(8)
                                .range(64..=4320),
                        );
                    });
                });
                ui.end_row();

                ui.label("Downscale Filter:");
                let filters = [
                    (ScaleType::Bilinear, "Bilinear (Fastest, blurry if scaling)"),
                    (ScaleType::Bicubic, "Bicubic (Sharpened scaling, 16 samples)"),
                    (ScaleType::Lanczos, "Lanczos (Sharpened scaling, 36 samples)"),
                    (ScaleType::Area, "Area (Weighted sum, 4/6/9 samples)"),
                ];
                let scale_label = filters
                    .iter()
                    .find(|(st, _)| *st == profile.video.scale_type)
                    .map_or("Bicubic", |(_, l)| *l);
                egui::ComboBox::from_id_salt("settings_video_scale_type")
                    .selected_text(scale_label)
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for (st, label) in filters {
                            ui.selectable_value(&mut profile.video.scale_type, st, label);
                        }
                    });
                ui.end_row();

                ui.label("Common FPS Values:");
                let cur_fps = fps_label(profile.video.fps_num, profile.video.fps_den);
                egui::ComboBox::from_id_salt("settings_video_fps")
                    .selected_text(cur_fps)
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for &(label, num, den) in FPS_PRESETS {
                            let selected =
                                profile.video.fps_num == num && profile.video.fps_den == den;
                            if ui.selectable_label(selected, format!("{label} FPS")).clicked() {
                                profile.video.fps_num = num;
                                profile.video.fps_den = den;
                            }
                        }
                    });
                ui.end_row();
            });
    });
}

/// Tab 7: Searchable Hotkeys binding list.
fn render_hotkeys_tab(
    ui: &mut egui::Ui,
    profile: &mut ProfileConfig,
    search_query: &mut String,
) {
    ui.horizontal(|ui| {
        ui.label("Filter:");
        ui.add(
            egui::TextEdit::singleline(search_query)
                .desired_width(280.0)
                .hint_text("Search action or key combination..."),
        );
        if !search_query.is_empty() && ui.button("Clear Filter").clicked() {
            search_query.clear();
        }
    });

    ui.add_space(8.0);

    let matching: Vec<(String, String, Vec<robs_core::KeyCombination>, bool)> = profile
        .hotkeys
        .bindings()
        .filter(|b| hotkey_matches_query(&b.id, &b.label, &b.combos, search_query))
        .map(|b| {
            let has_conflict = b
                .combos
                .iter()
                .any(|c| profile.hotkeys.find_conflicts(c).len() > 1);
            (b.id.clone(), b.label.clone(), b.combos.clone(), has_conflict)
        })
        .collect();

    if matching.is_empty() {
        section_card(ui, "Registered Hotkeys", |ui| {
            if profile.hotkeys.is_empty() {
                ui.label(
                    RichText::new("No hotkeys registered in the current profile.")
                        .color(TEXT_MUTED),
                );
            } else {
                ui.label(
                    RichText::new("No hotkey bindings match the current search filter.")
                        .color(TEXT_MUTED),
                );
            }
        });
        return;
    }

    let mut ids_to_clear: Vec<String> = Vec::new();
    section_card(ui, "Registered Hotkeys", |ui| {
        egui::Grid::new("settings_hotkeys_grid")
            .num_columns(3)
            .striped(true)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                ui.strong("Action");
                ui.strong("Binding");
                ui.strong("");
                ui.end_row();

                for (id, label, combos, has_conflict) in &matching {
                    ui.label(label);
                    let combo_text = if combos.is_empty() {
                        "Unbound".to_owned()
                    } else {
                        combos
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let mut rt = RichText::new(combo_text).monospace();
                    if combos.is_empty() {
                        rt = rt.color(TEXT_MUTED);
                    } else if *has_conflict {
                        rt = rt.color(YELLOW);
                    }
                    ui.label(rt);

                    if ui
                        .add_enabled(!combos.is_empty(), egui::Button::new("Clear"))
                        .clicked()
                    {
                        ids_to_clear.push(id.clone());
                    }
                    ui.end_row();
                }
            });
    });

    for id in ids_to_clear {
        profile.hotkeys.clear_combos(&id);
    }
}

/// Tab 8: Accessibility visual color swatches.
fn render_accessibility_tab(ui: &mut egui::Ui) {
    section_card(ui, "Studio Indicator & Meter Color Swatches", |ui| {
        ui.label(
            RichText::new(
                "High-contrast color assignments used across the preview canvas and audio volmeters.",
            )
            .small()
            .color(TEXT_MUTED),
        );
        ui.add_space(6.0);

        let swatches: &[(&str, Color32, &str)] = &[
            ("Selection Border", SELECT_RED, "Selected item outline & handles"),
            ("Hover / Focus Border", HOVER_BLUE, "Hovered source & interactive focus"),
            ("Crop Border", CROP_GREEN, "Active edge crop indicator"),
            ("Audio Meter - Nominal", GREEN, "-60 dB to -20 dB safe level"),
            ("Audio Meter - Warning", YELLOW, "-20 dB to -9 dB high level"),
            ("Audio Meter - Peak / Clip", RED, "-9 dB to 0 dB peak warning"),
        ];

        egui::Grid::new("settings_accessibility_swatches")
            .num_columns(3)
            .striped(true)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                ui.strong("Element");
                ui.strong("Color");
                ui.strong("Usage");
                ui.end_row();

                for &(name, color, usage) in swatches {
                    ui.label(name);
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(36.0, 16.0), Sense::hover());
                        ui.painter().rect_filled(rect, 3.0, color);
                        ui.label(
                            RichText::new(format!(
                                "#{:02X}{:02X}{:02X}",
                                color.r(),
                                color.g(),
                                color.b()
                            ))
                            .monospace()
                            .small(),
                        );
                    });
                    ui.label(RichText::new(usage).small().color(TEXT_MUTED));
                    ui.end_row();
                }
            });
    });
}

/// Tab 9: Advanced color pipeline, stream delay, auto-reconnect, network, and WebSocket v5 server.
fn render_advanced_tab(
    ui: &mut egui::Ui,
    profile: &mut ProfileConfig,
    show_ws_password: &mut bool,
    ws_status_message: &mut Option<String>,
    runtime: &mut StudioRuntime,
) {
    section_card(ui, "Video Color Pipeline", |ui| {
        egui::Grid::new("settings_adv_color_grid")
            .num_columns(2)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                ui.label("Color Format:");
                let formats = [
                    (ColorFormat::Nv12, "NV12 (8-bit, 4:2:0, 2 planes)"),
                    (ColorFormat::I420, "I420 (8-bit, 4:2:0, 3 planes)"),
                    (ColorFormat::I444, "I444 (8-bit, 4:4:4, 3 planes)"),
                    (ColorFormat::Rgba, "RGBA (8-bit, packed)"),
                    (ColorFormat::Bgra, "BGRA (8-bit, packed)"),
                    (ColorFormat::P010, "P010 (10-bit, 4:2:0, 2 planes)"),
                    (ColorFormat::I010, "I010 (10-bit, 4:2:0, 3 planes)"),
                ];
                let fmt_label = formats
                    .iter()
                    .find(|(f, _)| *f == profile.video.color_format)
                    .map_or("NV12", |(_, l)| *l);
                egui::ComboBox::from_id_salt("settings_adv_color_format")
                    .selected_text(fmt_label)
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for (fmt, label) in formats {
                            ui.selectable_value(&mut profile.video.color_format, fmt, label);
                        }
                    });
                ui.end_row();

                ui.label("Color Space:");
                let spaces = [
                    (ColorSpace::Srgb, "sRGB"),
                    (ColorSpace::Bt601, "Rec. 601"),
                    (ColorSpace::Bt709, "Rec. 709"),
                    (ColorSpace::Bt709Extended, "Rec. 709 (Extended)"),
                    (ColorSpace::ScRgb, "scRGB (Linear)"),
                    (ColorSpace::Bt2100Pq, "Rec. 2100 (PQ)"),
                    (ColorSpace::Bt2100Hlg, "Rec. 2100 (HLG)"),
                ];
                let space_label = spaces
                    .iter()
                    .find(|(s, _)| *s == profile.video.color_space)
                    .map_or("Rec. 709", |(_, l)| *l);
                egui::ComboBox::from_id_salt("settings_adv_color_space")
                    .selected_text(space_label)
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for (sp, label) in spaces {
                            ui.selectable_value(&mut profile.video.color_space, sp, label);
                        }
                    });
                ui.end_row();

                ui.label("Color Range:");
                egui::ComboBox::from_id_salt("settings_adv_color_range")
                    .selected_text(match profile.video.color_range {
                        ColorRange::Partial => "Limited (Partial)",
                        ColorRange::Full => "Full",
                    })
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut profile.video.color_range,
                            ColorRange::Partial,
                            "Limited (Partial)",
                        );
                        ui.selectable_value(
                            &mut profile.video.color_range,
                            ColorRange::Full,
                            "Full",
                        );
                    });
                ui.end_row();
            });
    });

    ui.add_space(8.0);

    section_card(ui, "Stream Delay", |ui| {
        ui.checkbox(&mut profile.network.stream_delay_enabled, "Enable");
        ui.add_enabled_ui(profile.network.stream_delay_enabled, |ui| {
            ui.horizontal(|ui| {
                ui.label("Duration:");
                ui.add(
                    egui::DragValue::new(&mut profile.network.stream_delay_secs)
                        .speed(1)
                        .range(0..=1800)
                        .suffix(" s"),
                );
            });
        });
    });

    ui.add_space(8.0);

    section_card(ui, "Automatically Reconnect & Network", |ui| {
        ui.checkbox(&mut profile.network.auto_reconnect, "Enable Auto Reconnect");
        ui.add_enabled_ui(profile.network.auto_reconnect, |ui| {
            egui::Grid::new("settings_adv_reconnect_grid")
                .num_columns(2)
                .spacing([14.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Retry Delay:");
                    ui.add(
                        egui::DragValue::new(&mut profile.network.reconnect_retry_delay_secs)
                            .speed(1)
                            .range(1..=60)
                            .suffix(" s"),
                    );
                    ui.end_row();

                    ui.label("Maximum Retries:");
                    ui.add(
                        egui::DragValue::new(&mut profile.network.reconnect_max_retries)
                            .speed(1)
                            .range(1..=100),
                    );
                    ui.end_row();
                });
        });
        ui.add_space(4.0);
        ui.checkbox(
            &mut profile.network.dynamic_bitrate,
            "Dynamically change bitrate to manage congestion (Beta)",
        );
        ui.checkbox(
            &mut profile.network.low_latency_mode,
            "Enable Low Latency Mode (TCP pacing optimizations)",
        );
    });

    ui.add_space(8.0);

    section_card(ui, "OBS WebSocket v5 Server", |ui| {
        let running = runtime.websocket_running;
        ui.horizontal(|ui| {
            ui.checkbox(&mut profile.websocket.enabled, "Enable WebSocket server");
            ui.add_space(12.0);
            let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            if running {
                let addr_str = runtime
                    .websocket_addr
                    .as_deref()
                    .unwrap_or("listening");
                ui.painter().circle_filled(dot_rect.center(), 4.0, GREEN);
                ui.label(
                    RichText::new(format!("Running ({addr_str})"))
                        .strong()
                        .color(GREEN),
                );
            } else {
                ui.painter().circle_stroke(
                    dot_rect.center(),
                    4.0,
                    egui::Stroke::new(1.5, TEXT_MUTED),
                );
                ui.label(RichText::new("Stopped").strong().color(TEXT_MUTED));
            }
        });

        egui::Grid::new("settings_adv_ws_grid")
            .num_columns(2)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                ui.label("Bind Address:");
                ui.add(
                    egui::TextEdit::singleline(&mut profile.websocket.bind_address)
                        .desired_width(220.0),
                );
                ui.end_row();

                ui.label("Server Port:");
                ui.add(
                    egui::DragValue::new(&mut profile.websocket.port)
                        .speed(1)
                        .range(1024..=65535),
                );
                ui.end_row();

                ui.label("Authentication:");
                ui.checkbox(
                    &mut profile.websocket.auth_enabled,
                    "Enable SHA-256 Challenge Authentication",
                );
                ui.end_row();

                ui.label("Server Password:");
                ui.add_enabled_ui(profile.websocket.auth_enabled, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut profile.websocket.password)
                                .password(!*show_ws_password)
                                .desired_width(200.0),
                        );
                        let lbl = if *show_ws_password { "Hide" } else { "Show" };
                        if ui.button(lbl).clicked() {
                            *show_ws_password = !*show_ws_password;
                        }
                    });
                });
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if running {
                if ui.button("Stop Server").clicked() {
                    match runtime.toggle_websocket_server() {
                        Ok(_) => {
                            profile.websocket.enabled = false;
                            *ws_status_message = Some("WebSocket server stopped.".to_owned());
                        }
                        Err(err) => {
                            *ws_status_message = Some(format!("Error stopping server: {err}"));
                        }
                    }
                }
            } else {
                let start_btn =
                    egui::Button::new(RichText::new("Start Server").strong()).fill(PRIMARY);
                if ui.add(start_btn).clicked() {
                    // Sync draft websocket config into engine before starting live server.
                    {
                        let mut engine = runtime.engine.write();
                        engine.profile.websocket = profile.websocket.clone();
                        engine.profile.websocket.enabled = true;
                    }
                    match runtime.toggle_websocket_server() {
                        Ok(true) => {
                            profile.websocket.enabled = true;
                            let addr = runtime
                                .websocket_addr
                                .clone()
                                .unwrap_or_else(|| {
                                    format!(
                                        "{}:{}",
                                        profile.websocket.bind_address, profile.websocket.port
                                    )
                                });
                            *ws_status_message = Some(format!("Listening on ws://{addr}"));
                        }
                        Ok(false) => {
                            profile.websocket.enabled = false;
                            *ws_status_message = Some("WebSocket server stopped.".to_owned());
                        }
                        Err(err) => {
                            *ws_status_message = Some(format!("Failed to start: {err}"));
                        }
                    }
                }
            }

            if let Some(msg) = ws_status_message {
                ui.label(RichText::new(msg.as_str()).small().color(TEXT_MUTED));
            }
        });
    });
}

/// Helper rendering a clean framed settings card with a bold title header.
fn section_card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_min_width((ui.available_width() - 2.0).max(0.0));
        ui.label(RichText::new(title).strong());
        ui.add_space(4.0);
        body(ui);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::{KeyCombination, KeyModifiers};

    #[test]
    fn resolution_and_fps_labels_handle_presets_and_custom_values() {
        assert_eq!(resolution_label(1920, 1080), "1920x1080 (1080p)");
        assert_eq!(resolution_label(3840, 2160), "3840x2160 (4K UHD)");
        assert_eq!(resolution_label(1600, 900), "Custom (1600x900)");

        assert_eq!(fps_label(60, 1), "60 FPS");
        assert_eq!(fps_label(60_000, 1001), "59.94 FPS");
        assert_eq!(fps_label(30_000, 1001), "29.97 FPS");
        assert_eq!(fps_label(48, 1), "48.00 FPS");
        assert_eq!(fps_label(60, 0), "Invalid FPS");
    }

    #[test]
    fn recording_format_and_track_bit_helpers_work() {
        assert_eq!(recording_format_label("hybrid_mp4"), "Hybrid MP4 (.mp4)");
        assert_eq!(recording_format_label("flv"), "Flash Video (.flv)");
        assert_eq!(recording_format_label("unknown"), "Hybrid MP4 (.mp4)");

        let mut mask = 0u8;
        for i in 0..6 {
            mask = set_track_bit(mask, i, true);
        }
        assert_eq!(mask, 0b0011_1111);
        mask = set_track_bit(mask, 2, false);
        assert_eq!(mask, 0b0011_1011);
        assert_eq!(set_track_bit(mask, 7, true), 0b0011_1011);
    }

    #[test]
    fn hotkey_search_matches_id_label_and_combo_case_insensitively() {
        let combos = vec![KeyCombination::new(
            "F9",
            KeyModifiers {
                ctrl: true,
                shift: true,
                ..KeyModifiers::NONE
            },
        )];
        assert!(hotkey_matches_query("stream.start", "Start Streaming", &combos, ""));
        assert!(hotkey_matches_query(
            "stream.start",
            "Start Streaming",
            &combos,
            "streaming"
        ));
        assert!(hotkey_matches_query(
            "stream.start",
            "Start Streaming",
            &combos,
            "ctrl+shift+f9"
        ));
        assert!(!hotkey_matches_query(
            "stream.start",
            "Start Streaming",
            &combos,
            "replay"
        ));
    }

    #[test]
    fn settings_window_panel_layout_has_zero_runaway_growth() {
        let ctx = egui::Context::default();
        let mut sizes: Vec<Vec2> = Vec::new();
        let mut global = GlobalConfig::default();
        let mut swap_scenes = true;

        for _ in 0..8 {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1280.0, 800.0),
            ));
            let mut out = ctx.run_ui(raw, |root_ui| {
                let win_resp = egui::Window::new("Settings")
                    .id(egui::Id::unique("test_settings_stability_window"))
                    .resizable(true)
                    .constrain(true)
                    .collapsible(false)
                    .default_size(Vec2::new(840.0, 580.0))
                    .min_size(Vec2::new(660.0, 440.0))
                    .show(root_ui.ctx(), |ui| {
                        let footer_h = crate::dialogs::dialog_footer_height(ui);
                        egui::Panel::bottom("test_settings_footer")
                            .exact_size(footer_h)
                            .resizable(false)
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 6)))
                            .show(ui, |ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let _ = ui.button("Cancel");
                                        let _ = ui.button("Apply");
                                        let _ = ui.button("OK");
                                    },
                                );
                            });
                        egui::Panel::left("test_settings_sidebar")
                            .exact_size(145.0)
                            .resizable(false)
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 4)))
                            .show(ui, |ui| {
                                for &tab in &SettingsTab::ALL {
                                    let _ = ui.add_sized(
                                        Vec2::new(ui.available_width(), 28.0),
                                        egui::Button::selectable(
                                            tab == SettingsTab::General,
                                            tab.label(),
                                        ),
                                    );
                                }
                            });
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(8)))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("test_settings_scroll")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        render_general_tab(ui, &mut global, &mut swap_scenes);
                                    });
                            });
                    });
                if let Some(ir) = win_resp {
                    sizes.push(ir.response.rect.size());
                }
            });
            out.textures_delta.clear();
        }

        assert_eq!(sizes.len(), 8);
        let settled = sizes[2];
        for &sz in &sizes[3..] {
            assert!(
                (sz.x - settled.x).abs() < 0.5 && (sz.y - settled.y).abs() < 0.5,
                "Settings window drifted from {settled:?} to {sz:?}: all={sizes:?}"
            );
        }
    }
}
