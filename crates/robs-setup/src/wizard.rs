//! Native 5-step Yami-themed `egui` installation, hardware auto-configuration, and
//! 1-click legacy OBS Studio migration wizard (`SetupWizardApp`).

use std::path::PathBuf;
use std::process::Command;

use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Vec2};
use robs_migrate::{ObsInstallation, inspect_obs_dir};

use crate::installer::{
    AUTOCONFIG_PROFILE_NAME, HardwareRecommendation, InstallOptions, InstallReport,
    execute_install, recommend_hardware_config,
};

/// Yami dark theme color palette matching ROBS Studio's desktop aesthetic.
pub mod yami {
    use egui::Color32;

    /// Primary window canvas background (`#1D1F26`).
    pub const BG_WINDOW: Color32 = Color32::from_rgb(29, 31, 38);
    /// Elevated panel and card background (`#272A34`).
    pub const BG_CARD: Color32 = Color32::from_rgb(39, 42, 52);
    /// Deep recessed input and log surface (`#16181E`).
    pub const BG_SURFACE: Color32 = Color32::from_rgb(22, 24, 30);
    /// Subtle structural border (`#3C404F`).
    pub const BORDER: Color32 = Color32::from_rgb(60, 64, 79);
    /// Primary Yami accent blue (`#3B68E8`).
    pub const ACCENT: Color32 = Color32::from_rgb(59, 104, 232);
    /// Deep Yami accent fill (`#284CB8`).
    pub const ACCENT_DARK: Color32 = Color32::from_rgb(40, 76, 184);
    /// Positive / success status green (`#2EB872`).
    pub const SUCCESS: Color32 = Color32::from_rgb(46, 184, 114);
    /// Warning status amber (`#E5A530`).
    pub const WARNING: Color32 = Color32::from_rgb(229, 165, 48);
    /// Error status crimson (`#E05252`).
    pub const ERROR: Color32 = Color32::from_rgb(224, 82, 82);
    /// Primary high-contrast foreground text (`#EBEEF5`).
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(235, 238, 245);
    /// Muted secondary label text (`#9DA3B4`).
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(157, 163, 180);
}

/// Applies the ROBS Yami dark visual theme to an [`egui::Context`].
pub fn apply_yami_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = yami::BG_WINDOW;
    visuals.panel_fill = yami::BG_WINDOW;
    visuals.faint_bg_color = yami::BG_CARD;
    visuals.extreme_bg_color = yami::BG_SURFACE;
    visuals.override_text_color = Some(yami::TEXT_PRIMARY);
    visuals.selection.bg_fill = yami::ACCENT_DARK;
    visuals.selection.stroke = Stroke::new(1.0, yami::ACCENT);

    visuals.widgets.noninteractive.bg_fill = yami::BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = yami::BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, yami::BORDER);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(46, 50, 62);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(46, 50, 62);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, yami::BORDER);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(56, 61, 76);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(56, 61, 76);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, yami::ACCENT);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

    visuals.widgets.active.bg_fill = yami::ACCENT_DARK;
    visuals.widgets.active.weak_bg_fill = yami::ACCENT_DARK;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, yami::ACCENT);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);

    ctx.set_visuals(visuals);
}

/// Ordered stages of the 5-step ROBS setup wizard.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WizardStep {
    /// Step 1: Welcome banner, clean-room Rust/wgpu/egui highlights, and OBS detection status.
    Welcome,
    /// Step 2: Install directory selection, shortcut toggles, and uninstaller registration.
    InstallLocation,
    /// Step 3: Legacy OBS Studio profile & scene collection discovery and migration options.
    ObsMigration,
    /// Step 4: Live hardware auto-configuration recommendation preview and toggle.
    HardwareAutoConfig,
    /// Step 5: Installation execution, detailed log & migration report, and Launch ROBS button.
    InstallAndComplete,
}

impl WizardStep {
    /// All wizard steps in display order.
    pub const ALL: [Self; 5] = [
        Self::Welcome,
        Self::InstallLocation,
        Self::ObsMigration,
        Self::HardwareAutoConfig,
        Self::InstallAndComplete,
    ];

    /// Returns the zero-based step index (`0..=4`).
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Welcome => 0,
            Self::InstallLocation => 1,
            Self::ObsMigration => 2,
            Self::HardwareAutoConfig => 3,
            Self::InstallAndComplete => 4,
        }
    }

    /// Returns the concise label shown in the top step progress bar.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::InstallLocation => "Location",
            Self::ObsMigration => "OBS Migrate",
            Self::HardwareAutoConfig => "Auto-Config",
            Self::InstallAndComplete => "Finish",
        }
    }

    /// Returns the next wizard step, or `None` on the final step.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self {
            Self::Welcome => Some(Self::InstallLocation),
            Self::InstallLocation => Some(Self::ObsMigration),
            Self::ObsMigration => Some(Self::HardwareAutoConfig),
            Self::HardwareAutoConfig => Some(Self::InstallAndComplete),
            Self::InstallAndComplete => None,
        }
    }

    /// Returns the previous wizard step, or `None` on the first step.
    #[must_use]
    pub const fn prev(self) -> Option<Self> {
        match self {
            Self::Welcome => None,
            Self::InstallLocation => Some(Self::Welcome),
            Self::ObsMigration => Some(Self::InstallLocation),
            Self::HardwareAutoConfig => Some(Self::ObsMigration),
            Self::InstallAndComplete => Some(Self::HardwareAutoConfig),
        }
    }
}

/// Interactive 5-step `egui` / `eframe` setup wizard for ROBS Studio.
pub struct SetupWizardApp {
    /// Currently displayed wizard step.
    step: WizardStep,
    /// Mutable installation options edited across steps 2–4.
    options: InstallOptions,
    /// Editable string backing the install directory text input.
    install_dir_input: String,
    /// Editable string backing the custom OBS Studio config directory text input.
    obs_dir_input: String,
    /// Inspected legacy OBS Studio installation, if present and valid.
    detected_obs: Option<ObsInstallation>,
    /// Error message when inspecting a user-supplied OBS directory failed.
    obs_inspect_error: Option<String>,
    /// Live hardware auto-configuration recommendation for this host.
    recommendation: HardwareRecommendation,
    /// Outcome of [`execute_install`] once triggered on Step 5.
    install_result: Option<Result<InstallReport, String>>,
    /// Non-fatal error shown if launching ROBS Studio after installation fails.
    launch_error: Option<String>,
}

impl SetupWizardApp {
    /// Creates a new [`SetupWizardApp`] initialized with `options` and live hardware &
    /// legacy OBS Studio inspection.
    #[must_use]
    pub fn new(options: InstallOptions) -> Self {
        let install_dir_input = options.install_dir.to_string_lossy().into_owned();
        let obs_dir_input = options
            .obs_config_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let (detected_obs, obs_inspect_error) = match &options.obs_config_dir {
            Some(dir) => match inspect_obs_dir(dir) {
                Ok(install) => (Some(install), None),
                Err(err) => (None, Some(err.to_string())),
            },
            None => (None, None),
        };

        let recommendation = recommend_hardware_config();

        Self {
            step: WizardStep::Welcome,
            options,
            install_dir_input,
            obs_dir_input,
            detected_obs,
            obs_inspect_error,
            recommendation,
            install_result: None,
            launch_error: None,
        }
    }

    /// Returns the currently active [`WizardStep`].
    #[must_use]
    pub const fn current_step(&self) -> WizardStep {
        self.step
    }

    /// Returns the current [`InstallOptions`].
    #[must_use]
    pub const fn options(&self) -> &InstallOptions {
        &self.options
    }

    /// Returns the completed installation result, if installation has been executed.
    #[must_use]
    pub const fn install_result(&self) -> Option<&Result<InstallReport, String>> {
        self.install_result.as_ref()
    }

    /// Re-inspects the custom or auto-detected OBS Studio directory string.
    pub fn rescan_obs_directory(&mut self) {
        let trimmed = self.obs_dir_input.trim();
        if trimmed.is_empty() {
            self.options.obs_config_dir = None;
            self.detected_obs = None;
            self.obs_inspect_error = None;
            return;
        }

        let path = PathBuf::from(trimmed);
        self.options.obs_config_dir = Some(path.clone());
        match inspect_obs_dir(&path) {
            Ok(install) => {
                self.detected_obs = Some(install);
                self.obs_inspect_error = None;
            }
            Err(err) => {
                self.detected_obs = None;
                self.obs_inspect_error = Some(err.to_string());
            }
        }
    }

    /// Commits text inputs, transitions to [`WizardStep::InstallAndComplete`], and runs
    /// [`execute_install`].
    pub fn trigger_install(&mut self) {
        let trimmed_install = self.install_dir_input.trim();
        if !trimmed_install.is_empty() {
            self.options.install_dir = PathBuf::from(trimmed_install);
        }
        if !self.obs_dir_input.trim().is_empty() {
            self.options.obs_config_dir = Some(PathBuf::from(self.obs_dir_input.trim()));
        } else {
            self.options.obs_config_dir = None;
        }

        self.step = WizardStep::InstallAndComplete;
        self.launch_error = None;
        self.install_result = Some(execute_install(&self.options));
    }

    /// Attempts to spawn the installed ROBS Studio executable and closes the wizard on success.
    fn launch_robs(&mut self, ctx: &egui::Context) {
        let binary = self
            .install_result
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .and_then(|rep| rep.installed_binary.clone())
            .or_else(|| self.options.source_binary.clone());

        let Some(bin_path) = binary else {
            self.launch_error = Some(
                "ROBS Studio executable was not copied (standalone dev build). \
                 Run `cargo run -p robs-app` or place `robs.exe` next to `robs-setup.exe`."
                    .to_owned(),
            );
            return;
        };

        if !bin_path.is_file() {
            self.launch_error = Some(format!(
                "Executable not found at '{}'.",
                bin_path.display()
            ));
            return;
        }

        match Command::new(&bin_path).spawn() {
            Ok(_) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(err) => {
                self.launch_error = Some(format!(
                    "Failed to launch '{}': {err}",
                    bin_path.display()
                ));
            }
        }
    }

    /// Renders the top wizard header and 5-step progress stepper.
    fn render_header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("ROBS Studio Setup")
                    .size(18.0)
                    .strong()
                    .color(yami::TEXT_PRIMARY),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .size(12.0)
                    .color(yami::TEXT_MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("Step {} of 5", self.step.index() + 1))
                        .size(12.0)
                        .color(yami::TEXT_MUTED),
                );
            });
        });

        ui.add_space(8.0);

        ui.horizontal(|ui| {
            let current_idx = self.step.index();
            for (idx, step) in WizardStep::ALL.iter().enumerate() {
                let (badge_bg, text_color) = if idx < current_idx {
                    (yami::SUCCESS, yami::TEXT_PRIMARY)
                } else if idx == current_idx {
                    (yami::ACCENT, yami::TEXT_PRIMARY)
                } else {
                    (yami::BG_SURFACE, yami::TEXT_MUTED)
                };

                Frame::new()
                    .fill(badge_bg)
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{}. {}", idx + 1, step.short_label()))
                                .size(11.5)
                                .strong()
                                .color(text_color),
                        );
                    });

                if idx + 1 < WizardStep::ALL.len() {
                    ui.label(RichText::new("›").size(14.0).color(yami::BORDER));
                }
            }
        });
    }

    /// Renders Step 1: Welcome screen and detected legacy OBS Studio banner.
    fn render_step_welcome(&self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Welcome to ROBS Studio")
                .size(21.0)
                .strong()
                .color(yami::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "A clean-room Rust broadcast and recording studio engineered for low-latency \
                 compositing, rock-solid Hybrid MP4 recording, and seamless OBS Studio migration.",
            )
            .color(yami::TEXT_MUTED),
        );
        ui.add_space(12.0);

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Architecture Highlights")
                    .strong()
                    .color(yami::TEXT_PRIMARY),
            );
            ui.add_space(6.0);
            highlight_row(
                ui,
                "Pure Clean-Room Rust Core",
                "Zero C/FFI libobs bindings — memory-safe scene graph, audio mixer, and atomic TOML/JSON persistence.",
            );
            ui.add_space(4.0);
            highlight_row(
                ui,
                "wgpu Compositor & Native egui UI",
                "Hardware-accelerated GPU rendering paired with a responsive Yami-themed docking workspace.",
            );
            ui.add_space(4.0);
            highlight_row(
                ui,
                "1-Click Legacy OBS Migration",
                "Imports global settings, profiles, stream services, and scene collections non-destructively.",
            );
        });

        ui.add_space(12.0);

        // Detected legacy OBS Studio banner
        if let Some(obs) = &self.detected_obs {
            banner_frame(Color32::from_rgb(26, 52, 42), yami::SUCCESS).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Legacy OBS Studio Installation Detected!")
                        .strong()
                        .color(yami::SUCCESS),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!(
                        "Found {} profile(s) and {} scene collection(s) at {}",
                        obs.profiles.len(),
                        obs.collections.len(),
                        obs.config_root.display()
                    ))
                    .size(12.5)
                    .color(yami::TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "You can review and enable 1:1 non-destructive migration in Step 3.",
                    )
                    .size(11.5)
                    .color(yami::TEXT_MUTED),
                );
            });
        } else {
            banner_frame(yami::BG_CARD, yami::BORDER).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No Legacy OBS Studio Configuration Auto-Detected")
                        .strong()
                        .color(yami::TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "ROBS will set up a fresh workspace with Hardware Auto-Configuration. \
                         You can still pick a custom OBS folder manually in Step 3.",
                    )
                    .size(12.0)
                    .color(yami::TEXT_MUTED),
                );
            });
        }
    }

    /// Renders Step 2: Install Location & Shortcuts configuration.
    fn render_step_location(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Install Location & Shortcuts")
                .size(18.0)
                .strong()
                .color(yami::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Choose where ROBS Studio and its desktop shortcuts should be installed.")
                .color(yami::TEXT_MUTED),
        );
        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Installation Folder").strong());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.install_dir_input)
                    .desired_width(ui.available_width() - 96.0);
                if ui.add(edit).changed() {
                    self.options.install_dir = PathBuf::from(self.install_dir_input.trim());
                }
                if ui.button("Browse...").clicked() {
                    let mut dialog =
                        rfd::FileDialog::new().set_title("Select ROBS Installation Directory");
                    if self.options.install_dir.is_dir() {
                        dialog = dialog.set_directory(&self.options.install_dir);
                    }
                    if let Some(folder) = dialog.pick_folder() {
                        self.install_dir_input = folder.to_string_lossy().into_owned();
                        self.options.install_dir = folder;
                    }
                }
            });

            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "User Configuration Folder: {}",
                    self.options.robs_config_dir.display()
                ))
                .size(12.0)
                .color(yami::TEXT_MUTED),
            );

            ui.add_space(4.0);
            match &self.options.source_binary {
                Some(bin) if bin.is_file() => {
                    ui.label(
                        RichText::new(format!("Bundled binary found: {}", bin.display()))
                            .size(12.0)
                            .color(yami::SUCCESS),
                    );
                }
                _ => {
                    ui.label(
                        RichText::new(
                            "Standalone dev mode: no adjacent `robs` binary detected (configuration & shortcuts will still be set up).",
                        )
                        .size(12.0)
                        .color(yami::WARNING),
                    );
                }
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Desktop Integration").strong());
            ui.add_space(6.0);
            ui.checkbox(
                &mut self.options.create_start_menu_shortcut,
                "Create Start Menu / Applications launcher shortcut",
            );
            ui.checkbox(
                &mut self.options.create_desktop_shortcut,
                "Create Desktop shortcut for ROBS Studio",
            );
            ui.checkbox(
                &mut self.options.register_uninstaller,
                "Create uninstaller script & register in Add/Remove Programs",
            );
        });
    }

    /// Renders Step 3: Legacy OBS Studio Migration preview and folder selector.
    fn render_step_obs_migration(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Legacy OBS Studio Migration")
                .size(18.0)
                .strong()
                .color(yami::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Import your existing OBS Studio settings, profiles, and scene collections 1:1. \
                 Your original OBS Studio folder is strictly read-only and is never modified.",
            )
            .color(yami::TEXT_MUTED),
        );
        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.checkbox(
                &mut self.options.migrate_legacy_obs,
                RichText::new("Enable 1:1 non-destructive migration from legacy OBS Studio").strong(),
            );
            ui.add_space(6.0);

            ui.add_enabled_ui(self.options.migrate_legacy_obs, |ui| {
                ui.label(RichText::new("OBS Studio Configuration Folder").size(12.5));
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    let edit = egui::TextEdit::singleline(&mut self.obs_dir_input)
                        .desired_width(ui.available_width() - 165.0);
                    ui.add(edit);

                    if ui.button("Browse...").clicked() {
                        let mut dialog = rfd::FileDialog::new()
                            .set_title("Select Legacy OBS Studio Config Folder");
                        if let Some(existing) = &self.options.obs_config_dir {
                            if existing.is_dir() {
                                dialog = dialog.set_directory(existing);
                            }
                        }
                        if let Some(folder) = dialog.pick_folder() {
                            self.obs_dir_input = folder.to_string_lossy().into_owned();
                            self.rescan_obs_directory();
                        }
                    }

                    if ui.button("Re-scan").clicked() {
                        self.rescan_obs_directory();
                    }
                });
            });
        });

        ui.add_space(10.0);

        if let Some(err) = &self.obs_inspect_error {
            banner_frame(Color32::from_rgb(56, 36, 24), yami::WARNING).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(err).size(12.0).color(yami::WARNING));
            });
        } else if let Some(obs) = &self.detected_obs {
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Discovered: {} Profile(s) • {} Scene Collection(s)",
                            obs.profiles.len(),
                            obs.collections.len()
                        ))
                        .strong()
                        .color(yami::SUCCESS),
                    );
                });
                ui.add_space(6.0);

                ui.columns(2, |cols| {
                    cols[0].label(RichText::new("Profiles").strong().color(yami::TEXT_MUTED));
                    if obs.profiles.is_empty() {
                        cols[0].label(RichText::new("(none)").color(yami::TEXT_MUTED));
                    } else {
                        for profile in &obs.profiles {
                            let badge = if profile.has_service_json {
                                " [service.json]"
                            } else {
                                ""
                            };
                            cols[0].label(format!("• {}{badge}", profile.display_name));
                        }
                    }

                    cols[1].label(
                        RichText::new("Scene Collections")
                            .strong()
                            .color(yami::TEXT_MUTED),
                    );
                    if obs.collections.is_empty() {
                        cols[1].label(RichText::new("(none)").color(yami::TEXT_MUTED));
                    } else {
                        for col in &obs.collections {
                            let kb = (col.size_bytes + 1023) / 1024;
                            cols[1].label(format!("• {} ({kb} KB)", col.display_name));
                        }
                    }
                });
            });
        } else {
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(
                        "No OBS Studio directory selected. Use Browse... to locate an existing \
                         `obs-studio` config folder, or proceed without migration.",
                    )
                    .size(12.0)
                    .color(yami::TEXT_MUTED),
                );
            });
        }
    }

    /// Renders Step 4: Live Hardware Auto-Configuration recommendation.
    fn render_step_autoconfig(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Hardware Auto-Configuration")
                .size(18.0)
                .strong()
                .color(yami::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "ROBS inspected your CPU and memory to recommend balanced broadcast and \
                 crash-resilient Hybrid MP4 recording defaults.",
            )
            .color(yami::TEXT_MUTED),
        );
        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.checkbox(
                &mut self.options.apply_hardware_autoconfig,
                RichText::new(format!(
                    "Generate tuned hardware profile (profiles/{AUTOCONFIG_PROFILE_NAME}.toml)"
                ))
                .strong(),
            );
            ui.add_space(8.0);

            egui::Grid::new("hardware_spec_grid")
                .num_columns(2)
                .spacing([24.0, 6.0])
                .show(ui, |ui| {
                    spec_row(ui, "Detected CPU", &format!("{} logical core(s)", self.recommendation.cpu_cores));
                    spec_row(ui, "Detected RAM", &format!("{} GB", self.recommendation.total_memory_gb));
                    spec_row(
                        ui,
                        "Base Canvas",
                        &format!(
                            "{} × {}",
                            self.recommendation.canvas_width, self.recommendation.canvas_height
                        ),
                    );
                    spec_row(
                        ui,
                        "Scaled Output",
                        &format!(
                            "{} × {} @ {} FPS",
                            self.recommendation.output_width,
                            self.recommendation.output_height,
                            self.recommendation.fps
                        ),
                    );
                    spec_row(
                        ui,
                        "Bitrate (Video / Audio)",
                        &format!(
                            "{} kbps / {} kbps",
                            self.recommendation.video_bitrate_kbps,
                            self.recommendation.audio_bitrate_kbps
                        ),
                    );
                    spec_row(
                        ui,
                        "Recording Format",
                        &format!("Hybrid MP4 ({})", self.recommendation.recording_format),
                    );
                });
        });

        ui.add_space(10.0);

        banner_frame(Color32::from_rgb(28, 38, 62), yami::ACCENT).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(&self.recommendation.summary)
                    .size(12.5)
                    .color(yami::TEXT_PRIMARY),
            );
            ui.label(
                RichText::new(
                    "Note: If legacy OBS migration creates global.toml, your migrated active profile is preserved.",
                )
                .size(11.5)
                .color(yami::TEXT_MUTED),
            );
        });
    }

    /// Renders Step 5: Installation outcome, step-by-step log, and migration summary.
    fn render_step_complete(&self, ui: &mut egui::Ui) {
        match &self.install_result {
            Some(Ok(report)) => {
                banner_frame(Color32::from_rgb(26, 52, 42), yami::SUCCESS).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("ROBS Studio Installation Complete!")
                            .size(16.0)
                            .strong()
                            .color(yami::SUCCESS),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} step(s) completed • {} shortcut(s) • {} warning(s)",
                            report.steps_log.len(),
                            report.shortcuts_created.len(),
                            report.warnings.len()
                        ))
                        .size(12.0)
                        .color(yami::TEXT_PRIMARY),
                    );
                });

                if let Some(err) = &self.launch_error {
                    ui.add_space(6.0);
                    banner_frame(Color32::from_rgb(58, 28, 32), yami::ERROR).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(err).size(12.0).color(yami::ERROR));
                    });
                }

                ui.add_space(8.0);

                if let Some(mig) = &report.migration_report {
                    card_frame().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("Legacy OBS Migration Report")
                                .strong()
                                .color(yami::ACCENT),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "Global config migrated: {} • Profiles: {} • Scene Collections: {}",
                                if mig.global_migrated { "Yes" } else { "Preserved" },
                                mig.profiles_migrated.len(),
                                mig.collections_migrated.len()
                            ))
                            .size(12.0),
                        );
                        for (name, stats) in &mig.collections_migrated {
                            ui.label(
                                RichText::new(format!(
                                    "  • {name}: {} scene(s), {} source(s), {} filter(s), {} transition(s)",
                                    stats.scenes_imported,
                                    stats.sources_imported,
                                    stats.filters_imported,
                                    stats.transitions_imported
                                ))
                                .size(11.5)
                                .color(yami::TEXT_MUTED),
                            );
                        }
                    });
                    ui.add_space(8.0);
                }

                card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("Installation Log").strong());
                    ui.add_space(4.0);
                    Frame::new()
                        .fill(yami::BG_SURFACE)
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            for step in &report.steps_log {
                                ui.label(
                                    RichText::new(format!("✓ {step}"))
                                        .size(11.5)
                                        .color(yami::TEXT_PRIMARY),
                                );
                            }
                            for warn in &report.warnings {
                                ui.label(
                                    RichText::new(format!("! {warn}"))
                                        .size(11.5)
                                        .color(yami::WARNING),
                                );
                            }
                        });
                });
            }
            Some(Err(err)) => {
                banner_frame(Color32::from_rgb(58, 28, 32), yami::ERROR).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Installation Failed")
                            .size(16.0)
                            .strong()
                            .color(yami::ERROR),
                    );
                    ui.add_space(4.0);
                    ui.label(RichText::new(err).color(yami::TEXT_PRIMARY));
                });
            }
            None => {
                ui.label("Preparing installation...");
            }
        }
    }

    /// Renders the bottom navigation bar (`Cancel`, `Back`, `Next` / `Install` / `Launch` / `Finish`).
    fn render_footer(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        ui.horizontal(|ui| {
            if self.step != WizardStep::InstallAndComplete {
                if ui.button("Cancel").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            } else if self.options.dry_run {
                ui.label(
                    RichText::new("Dry-run preview mode — no disk changes made")
                        .size(11.5)
                        .color(yami::WARNING),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                match self.step {
                    WizardStep::Welcome | WizardStep::InstallLocation | WizardStep::ObsMigration => {
                        if accent_button(ui, "Next ›").clicked() {
                            if let Some(next) = self.step.next() {
                                self.step = next;
                            }
                        }
                        if let Some(prev) = self.step.prev() {
                            ui.add_space(6.0);
                            if ui.button("‹ Back").clicked() {
                                self.step = prev;
                            }
                        }
                    }
                    WizardStep::HardwareAutoConfig => {
                        let install_label = if self.options.dry_run {
                            "Preview Install"
                        } else {
                            "Install ROBS"
                        };
                        if accent_button(ui, install_label).clicked() {
                            self.trigger_install();
                        }
                        ui.add_space(6.0);
                        if ui.button("‹ Back").clicked() {
                            self.step = WizardStep::ObsMigration;
                        }
                    }
                    WizardStep::InstallAndComplete => {
                        let succeeded = matches!(self.install_result, Some(Ok(_)));
                        if succeeded {
                            if accent_button(ui, "Finish").clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            ui.add_space(6.0);
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Launch ROBS Studio")
                                            .strong()
                                            .color(yami::TEXT_PRIMARY),
                                    )
                                    .fill(yami::SUCCESS)
                                    .min_size(Vec2::new(145.0, 28.0)),
                                )
                                .clicked()
                            {
                                self.launch_robs(&ctx);
                            }
                        } else {
                            if ui.button("Close").clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            ui.add_space(6.0);
                            if accent_button(ui, "Retry Install").clicked() {
                                self.trigger_install();
                            }
                            ui.add_space(6.0);
                            if ui.button("‹ Back").clicked() {
                                self.step = WizardStep::HardwareAutoConfig;
                            }
                        }
                    }
                }
            });
        });
    }
}

impl eframe::App for SetupWizardApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("wizard_header")
            .frame(
                Frame::new()
                    .fill(yami::BG_CARD)
                    .inner_margin(Margin::symmetric(18, 12))
                    .stroke(Stroke::new(1.0, yami::BORDER)),
            )
            .show(ui, |ui| {
                self.render_header(ui);
            });

        egui::Panel::bottom("wizard_footer")
            .frame(
                Frame::new()
                    .fill(yami::BG_CARD)
                    .inner_margin(Margin::symmetric(18, 12))
                    .stroke(Stroke::new(1.0, yami::BORDER)),
            )
            .show(ui, |ui| {
                self.render_footer(ui);
            });

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(yami::BG_WINDOW)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    match self.step {
                        WizardStep::Welcome => self.render_step_welcome(ui),
                        WizardStep::InstallLocation => self.render_step_location(ui),
                        WizardStep::ObsMigration => self.render_step_obs_migration(ui),
                        WizardStep::HardwareAutoConfig => self.render_step_autoconfig(ui),
                        WizardStep::InstallAndComplete => self.render_step_complete(ui),
                    }
                });
            });
    }
}

/// Launches the native `egui` setup wizard window (`720×520`, Yami dark theme).
///
/// # Errors
///
/// Propagates any windowing or graphics initialization error from [`eframe::run_native`].
pub fn run_wizard(initial_options: InstallOptions) -> eframe::Result {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ROBS Studio Setup")
            .with_inner_size([720.0, 520.0])
            .with_min_inner_size([640.0, 460.0]),
        ..Default::default()
    };

    eframe::run_native(
        "ROBS Studio Setup",
        native_options,
        Box::new(move |cc| {
            apply_yami_theme(&cc.egui_ctx);
            Ok(Box::new(SetupWizardApp::new(initial_options)))
        }),
    )
}

/// Standard Yami card container frame.
fn card_frame() -> Frame {
    Frame::new()
        .fill(yami::BG_CARD)
        .stroke(Stroke::new(1.0, yami::BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

/// Highlighted banner container frame with custom fill and border color.
fn banner_frame(fill: Color32, border: Color32) -> Frame {
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

/// Primary Yami-accent action button.
fn accent_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).strong().color(yami::TEXT_PRIMARY))
            .fill(yami::ACCENT)
            .min_size(Vec2::new(105.0, 28.0)),
    )
}

/// Renders a bulleted architecture highlight row.
fn highlight_row(ui: &mut egui::Ui, title: &str, body: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("▪").color(yami::ACCENT).strong());
        ui.label(RichText::new(title).strong().color(yami::TEXT_PRIMARY));
        ui.label(RichText::new("—").color(yami::TEXT_MUTED));
        ui.label(RichText::new(body).color(yami::TEXT_MUTED));
    });
}

/// Renders a two-column hardware specification row inside an [`egui::Grid`].
fn spec_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(RichText::new(label).color(yami::TEXT_MUTED));
    ui.label(RichText::new(value).strong().color(yami::TEXT_PRIMARY));
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    static WIZARD_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = WIZARD_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "robs_wizard_test_{label}_{}_{}_{}",
            std::process::id(),
            nanos,
            id
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn wizard_step_navigation_invariants() {
        assert_eq!(WizardStep::Welcome.prev(), None);
        assert_eq!(WizardStep::Welcome.next(), Some(WizardStep::InstallLocation));
        assert_eq!(
            WizardStep::InstallLocation.next(),
            Some(WizardStep::ObsMigration)
        );
        assert_eq!(
            WizardStep::ObsMigration.next(),
            Some(WizardStep::HardwareAutoConfig)
        );
        assert_eq!(
            WizardStep::HardwareAutoConfig.next(),
            Some(WizardStep::InstallAndComplete)
        );
        assert_eq!(WizardStep::InstallAndComplete.next(), None);

        for (i, step) in WizardStep::ALL.iter().enumerate() {
            assert_eq!(step.index(), i);
            assert!(!step.short_label().is_empty());
        }
    }

    #[test]
    fn wizard_app_rescan_and_dry_run_install_flow() {
        let sandbox = unique_temp_dir("wizard_flow");
        let obs_dir = sandbox.join("obs");
        fs::create_dir_all(obs_dir.join("basic/profiles/Default")).unwrap();
        fs::write(
            obs_dir.join("basic/profiles/Default/basic.ini"),
            "[General]\nName=Default Stream\n",
        )
        .unwrap();

        let opts = InstallOptions {
            install_dir: sandbox.join("install"),
            robs_config_dir: sandbox.join("config"),
            source_binary: None,
            create_start_menu_shortcut: false,
            create_desktop_shortcut: false,
            register_uninstaller: false,
            migrate_legacy_obs: true,
            obs_config_dir: None,
            apply_hardware_autoconfig: true,
            dry_run: true,
        };

        let mut app = SetupWizardApp::new(opts);
        assert_eq!(app.current_step(), WizardStep::Welcome);
        assert!(app.install_result().is_none());

        app.obs_dir_input = obs_dir.to_string_lossy().into_owned();
        app.rescan_obs_directory();
        assert!(app.detected_obs.is_some());
        assert!(app.obs_inspect_error.is_none());

        app.trigger_install();
        assert_eq!(app.current_step(), WizardStep::InstallAndComplete);
        let res = app
            .install_result()
            .expect("install_result populated")
            .as_ref()
            .expect("dry-run succeeds");
        assert!(res.autoconfig_applied.is_some());

        let _ = fs::remove_dir_all(&sandbox);
    }
}
