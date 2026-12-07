//! OBS 32-style Audio Mixer dock with multi-channel 3-zone dB volume meters,
//! logarithmic fader sliders, horizontal/vertical layouts, and per-source controls.
//!
//! Each audio-capable source in [`robs_core::engine::StudioEngine`] is rendered
//! with:
//! - Source name header, category pills (`Pinned`, `Hidden`, `Unassigned`, `Locked`),
//!   and a live monospace dB readout (`-XX.X dB` or `-inf dB`).
//! - A custom [`egui::Painter`] multi-channel volume meter ([`paint_volume_meter`])
//!   mapping `-60.0..=0.0 dB` across OBS's three color zones (green `[-60..-20]`,
//!   yellow `[-20..-9]`, red `[-9..0]`) with a `3px` peak-hold tick, `3px` dark
//!   RMS magnitude tick, clip flash indicator (`>= 0 dB`), and dB scale labels.
//! - A logarithmic fader slider driven by [`FaderCurve::Logarithmic`] that
//!   respects `volume_locked` and propagates changes immediately to both
//!   `StudioEngine` and [`StudioRuntime::sync_source_audio`].
//! - Mute, audio monitoring, and gear popup menu controls, plus a persistent
//!   bottom toolbar for revealing hidden sources, switching between Horizontal
//!   and Vertical layouts, and opening Advanced Audio Properties.

use egui::{
    Align, Align2, Button, Color32, CornerRadius, FontId, Frame, Layout, Margin, Painter, Popup,
    PopupCloseBehavior, Pos2, Rect, Response, RichText, ScrollArea, Sense, Slider, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};
use robs_audio::fader::{FaderCurve, db_to_mul, mul_to_db};
use robs_audio::volmeter::{ChannelMeter, VolmeterSnapshot};
use robs_core::ids::SourceId;
use robs_core::source::SourceRecord;
use robs_core::types::MonitoringType;

use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme::{
    BG_BASE, GREEN, GREEN_BG, GREY5, INPUT_BG, PRIMARY, PRIMARY_LIGHT, RED, RED_BG, TEAL, TEXT,
    TEXT_MUTED, YELLOW, YELLOW_BG,
};

/// Minimum display floor of the audio volume meter in decibels (`-60.0 dBFS`).
pub const METER_MIN_DB: f32 = -60.0;

/// Nominal-to-warning zone boundary in decibels (`-20.0 dBFS`).
pub const METER_WARNING_DB: f32 = -20.0;

/// Warning-to-error (peak) zone boundary in decibels (`-9.0 dBFS`).
pub const METER_ERROR_DB: f32 = -9.0;

/// Maximum full-scale ceiling of the audio volume meter in decibels (`0.0 dBFS`).
pub const METER_MAX_DB: f32 = 0.0;

/// Thickness of each individual audio channel bar in logical pixels.
const CHANNEL_BAR_THICKNESS: f32 = 4.0;

/// Spacing between adjacent channel bars in logical pixels.
const CHANNEL_BAR_GAP: f32 = 1.0;

/// Thickness of peak-hold and RMS magnitude indicator ticks in logical pixels.
const INDICATOR_THICKNESS: f32 = 3.0;

/// Length of the clip-flash indicator segment at the `0 dB` end of each bar.
const CLIP_INDICATOR_LENGTH: f32 = 4.0;

/// Gap between the main `0 dB` bar edge and the clip-flash indicator segment.
const CLIP_INDICATOR_GAP: f32 = 1.0;

/// Maximum number of discrete channels displayed in a single volume meter (7.1 = 8ch).
const MAX_DISPLAY_CHANNELS: usize = 8;

/// Major scale tick positions in decibels displayed alongside the volume meter.
const METER_SCALE_TICKS_DB: [f32; 7] = [-60.0, -48.0, -36.0, -24.0, -12.0, -6.0, 0.0];

/// Silent fallback channel reading used when a source has not yet produced audio frames.
const SILENT_CHANNEL: ChannelMeter = ChannelMeter {
    magnitude_db: f32::NEG_INFINITY,
    peak_db: f32::NEG_INFINITY,
    peak_hold_db: f32::NEG_INFINITY,
    input_peak_db: f32::NEG_INFINITY,
    clipped: false,
};

/// Dark RMS magnitude indicator notch color (matching OBS Studio's black magnitude bar).
const MAGNITUDE_TICK_COLOR: Color32 = Color32::from_rgb(12, 13, 18);

/// Desaturated background colors used when a source is muted or inactive.
const MUTED_BG_NOMINAL: Color32 = Color32::from_rgb(54, 56, 64);
const MUTED_BG_WARNING: Color32 = Color32::from_rgb(68, 70, 78);
const MUTED_BG_ERROR: Color32 = Color32::from_rgb(46, 48, 56);

/// Desaturated foreground colors used when a source is muted or inactive.
const MUTED_FG_NOMINAL: Color32 = Color32::from_rgb(132, 136, 148);
const MUTED_FG_WARNING: Color32 = Color32::from_rgb(164, 168, 180);
const MUTED_FG_ERROR: Color32 = Color32::from_rgb(112, 116, 128);

/// Maps a decibel value onto the normalized `[0.0, 1.0]` volume meter bar span
/// covering [`METER_MIN_DB`] (`-60.0 dB`) through [`METER_MAX_DB`] (`0.0 dB`).
///
/// - Values at or below `-60.0 dB`, `-inf`, and `NaN` map to `0.0`.
/// - `-20.0 dB` maps to `2.0 / 3.0` (`~0.6667`).
/// - `-9.0 dB` maps to `51.0 / 60.0` (`0.85`).
/// - Values at or above `0.0 dB` (including `+inf`) map to `1.0`.
#[must_use]
pub fn db_to_meter_fraction(db: f32) -> f32 {
    if db.is_nan() || db <= METER_MIN_DB {
        0.0
    } else if db >= METER_MAX_DB {
        1.0
    } else {
        ((db - METER_MIN_DB) / (METER_MAX_DB - METER_MIN_DB)).clamp(0.0, 1.0)
    }
}

/// Formats a linear audio volume multiplier into a human-readable dB readout
/// string (`"-XX.X dB"`, `"0.0 dB"`, or `"-inf dB"`).
///
/// Near-zero values (`|db| < 0.05`) are normalized to `"0.0 dB"` to avoid
/// displaying `"-0.0 dB"`.
#[must_use]
pub fn format_db_readout(volume_mul: f32) -> String {
    let db = mul_to_db(volume_mul);
    if !db.is_finite() {
        "-inf dB".to_owned()
    } else if db.abs() < 0.05 {
        "0.0 dB".to_owned()
    } else {
        format!("{db:.1} dB")
    }
}

/// Color zone classification for a decibel level on the 3-zone volume meter.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MeterZone {
    /// Nominal operating region (`< -20.0 dB`).
    Nominal,
    /// Warning region (`[-20.0, -9.0) dB`).
    Warning,
    /// Peak / error region (`>= -9.0 dB`).
    Error,
}

/// Classifies a decibel reading into its corresponding OBS 3-zone color band.
#[must_use]
fn meter_zone_for_db(db: f32) -> MeterZone {
    if db >= METER_ERROR_DB {
        MeterZone::Error
    } else if db >= METER_WARNING_DB {
        MeterZone::Warning
    } else {
        MeterZone::Nominal
    }
}

/// Lightweight UI snapshot of an audio-capable source rendered in the mixer.
#[derive(Clone, Debug, PartialEq)]
struct MixerEntry {
    id: SourceId,
    name: String,
    volume: f32,
    muted: bool,
    monitoring: MonitoringType,
    mixers_mask: u8,
    hidden_in_mixer: bool,
    pinned_in_mixer: bool,
    volume_locked: bool,
    enabled: bool,
}

impl MixerEntry {
    fn from_source(source: &SourceRecord) -> Self {
        Self {
            id: source.id,
            name: source.name.clone(),
            volume: source.audio.volume,
            muted: source.audio.muted,
            monitoring: source.audio.monitoring,
            mixers_mask: source.audio.mixers_mask,
            hidden_in_mixer: source.audio.hidden_in_mixer,
            pinned_in_mixer: source.audio.pinned_in_mixer,
            volume_locked: source.audio.volume_locked,
            enabled: source.enabled,
        }
    }

    fn is_unassigned(&self) -> bool {
        self.mixers_mask == 0
    }

    fn is_monitored(&self) -> bool {
        matches!(
            self.monitoring,
            MonitoringType::MonitorOnly | MonitoringType::MonitorAndOutput
        )
    }
}

/// Extracts audio-capable mixer entries, counts hidden audio sources, filters
/// hidden entries unless `show_hidden` is `true`, and orders pinned sources first
/// while preserving relative collection order.
fn collect_mixer_entries(sources: &[SourceRecord], show_hidden: bool) -> (Vec<MixerEntry>, usize) {
    let mut hidden_count = 0usize;
    let mut entries = Vec::new();

    for source in sources {
        if !source.has_audio() {
            continue;
        }
        if source.audio.hidden_in_mixer {
            hidden_count += 1;
            if !show_hidden {
                continue;
            }
        }
        entries.push(MixerEntry::from_source(source));
    }

    // Stable sort keeps pinned sources at the front while preserving order within each group.
    entries.sort_by_key(|entry| !entry.pinned_in_mixer);
    (entries, hidden_count)
}

/// Deferred mixer user interaction applied cleanly after releasing read locks.
enum MixerAction {
    SetVolume(SourceId, f32),
    SetMuted(SourceId, bool),
    SetMonitoring(SourceId, MonitoringType),
    ToggleVolumeLock(SourceId),
    TogglePinned(SourceId),
    ToggleHidden(SourceId),
    OpenProperties(SourceId),
    OpenFilters(SourceId),
    OpenAdvAudio,
    SetVerticalLayout(bool),
}

/// Renders the OBS 32-style Audio Mixer dock inside `ui`.
///
/// Supports both horizontal stacked source rows and vertical console-style
/// columns controlled by `engine.global.ui.mixer_vertical`. All audio mutations
/// immediately update [`robs_core::engine::StudioEngine`] and synchronize the
/// live audio pipeline via [`StudioRuntime::sync_source_audio`].
pub fn render_audio_mixer_dock(
    ui: &mut Ui,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let (entries, hidden_count, mixer_vertical) = {
        let engine = runtime.engine.read();
        let (entries, hidden_count) = collect_mixer_entries(
            &engine.collection.sources,
            ui_state.show_hidden_mixer_sources,
        );
        (entries, hidden_count, engine.global.ui.mixer_vertical)
    };

    let mut actions: Vec<MixerAction> = Vec::new();

    // Reserve fixed height for the pinned bottom toolbar so it remains accessible
    // regardless of how many audio channels are listed.
    let toolbar_height = 32.0;
    let body_height = (ui.available_height() - toolbar_height).max(80.0);

    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), body_height),
        Layout::top_down(Align::LEFT),
        |ui| {
            if entries.is_empty() {
                render_empty_state(ui, hidden_count);
            } else if mixer_vertical {
                render_vertical_mixer(ui, runtime, &entries, body_height, &mut actions);
            } else {
                render_horizontal_mixer(ui, runtime, &entries, &mut actions);
            }
        },
    );

    ui.separator();
    render_bottom_toolbar(ui, ui_state, hidden_count, mixer_vertical, &mut actions);

    apply_mixer_actions(runtime, ui_state, actions);
}

/// Renders a clean placeholder when no visible audio sources are present.
fn render_empty_state(ui: &mut Ui, hidden_count: usize) {
    ui.centered_and_justified(|ui| {
        let msg = if hidden_count > 0 {
            format!(
                "All {hidden_count} audio source(s) are hidden.\nClick \"Hidden ({hidden_count})\" below to reveal them."
            )
        } else {
            "No audio sources in the current scene collection.".to_owned()
        };
        ui.label(RichText::new(msg).color(TEXT_MUTED));
    });
}

/// Renders audio sources as stacked horizontal rows (OBS default layout).
fn render_horizontal_mixer(
    ui: &mut Ui,
    runtime: &StudioRuntime,
    entries: &[MixerEntry],
    actions: &mut Vec<MixerAction>,
) {
    ScrollArea::vertical()
        .id_salt("audio_mixer_horizontal_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 5.0;
            for entry in entries {
                let snapshot = runtime.volmeter_for(entry.id);
                render_horizontal_source_card(ui, entry, &snapshot, actions);
            }
        });
}

/// Renders audio sources as side-by-side vertical console strips.
fn render_vertical_mixer(
    ui: &mut Ui,
    runtime: &StudioRuntime,
    entries: &[MixerEntry],
    body_height: f32,
    actions: &mut Vec<MixerAction>,
) {
    // Keep meter and fader height uniform across every column so bottom controls align.
    let meter_height = (body_height - 118.0).clamp(96.0, 220.0);

    ScrollArea::horizontal()
        .id_salt("audio_mixer_vertical_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for entry in entries {
                    let snapshot = runtime.volmeter_for(entry.id);
                    render_vertical_source_column(ui, entry, &snapshot, meter_height, actions);
                }
            });
        });
}

/// Renders a single audio source strip in horizontal row layout.
fn render_horizontal_source_card(
    ui: &mut Ui,
    entry: &MixerEntry,
    snapshot: &VolmeterSnapshot,
    actions: &mut Vec<MixerAction>,
) {
    let border_color = if entry.is_unassigned() {
        YELLOW.gamma_multiply(0.65)
    } else if entry.pinned_in_mixer {
        PRIMARY.gamma_multiply(0.75)
    } else {
        GREY5
    };

    let card_resp = Frame::new()
        .fill(BG_BASE)
        .stroke(Stroke::new(1.0, border_color))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Row 1: Source name + category pills (left) and live dB readout (right).
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let db_text = format_db_readout(entry.volume);
                    let db_color = if entry.muted || entry.volume <= 0.0 {
                        TEXT_MUTED
                    } else {
                        TEXT
                    };
                    let db_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(db_text)
                                    .font(FontId::monospace(11.0))
                                    .color(db_color),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_text(if entry.volume_locked {
                            "Volume is locked"
                        } else {
                            "Double-click to reset to 0.0 dB"
                        });
                    if !entry.volume_locked && db_resp.double_clicked() {
                        actions.push(MixerAction::SetVolume(entry.id, db_to_mul(0.0)));
                    }

                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let pill_count = usize::from(entry.is_unassigned())
                            + usize::from(entry.pinned_in_mixer)
                            + usize::from(entry.hidden_in_mixer)
                            + usize::from(entry.volume_locked);
                        let pills_reserve = (pill_count as f32) * 58.0;
                        let max_name_w = (ui.available_width() - pills_reserve).max(48.0);
                        let name_color = if entry.hidden_in_mixer {
                            TEXT_MUTED
                        } else {
                            TEXT
                        };
                        ui.scope(|ui| {
                            ui.set_max_width(max_name_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.name)
                                        .strong()
                                        .size(12.5)
                                        .color(name_color),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&entry.name);
                        });

                        render_category_pills(ui, entry);
                    });
                });
            });

            ui.add_space(3.0);

            // Row 2: Custom multi-channel 3-zone dB volume meter.
            paint_volume_meter(ui, snapshot, entry.muted, entry.enabled, false);

            ui.add_space(3.0);

            // Row 3: Logarithmic fader slider + Mute / Monitor / Gear buttons.
            ui.horizontal(|ui| {
                let controls_reserve = 92.0;
                let slider_w = (ui.available_width() - controls_reserve).max(56.0);
                ui.spacing_mut().slider_width = slider_w;

                let mut def = FaderCurve::Logarithmic.mul_to_deflection(entry.volume);
                let slider_resp = ui.add_enabled(
                    !entry.volume_locked,
                    Slider::new(&mut def, 0.0..=1.0)
                        .show_value(false)
                        .trailing_fill(true),
                );
                if slider_resp.changed() {
                    let new_mul = FaderCurve::Logarithmic.deflection_to_mul(def);
                    actions.push(MixerAction::SetVolume(entry.id, new_mul));
                }
                if !entry.volume_locked && slider_resp.double_clicked() {
                    actions.push(MixerAction::SetVolume(entry.id, db_to_mul(0.0)));
                }
                if entry.volume_locked {
                    slider_resp.on_disabled_hover_text("Volume locked — unlock from the gear menu");
                } else {
                    slider_resp.on_hover_text(format!(
                        "{} (double-click to reset to 0.0 dB)",
                        format_db_readout(entry.volume)
                    ));
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    render_gear_menu_button(ui, entry, actions);
                    render_monitor_button(ui, entry, actions);
                    render_mute_button(ui, entry, actions);
                });
            });
        })
        .response;

    card_resp.context_menu(|ui| {
        render_source_menu_items(ui, entry, actions);
    });
}

/// Renders a single audio source strip in vertical column layout.
fn render_vertical_source_column(
    ui: &mut Ui,
    entry: &MixerEntry,
    snapshot: &VolmeterSnapshot,
    meter_height: f32,
    actions: &mut Vec<MixerAction>,
) {
    let column_width = 116.0;
    let border_color = if entry.is_unassigned() {
        YELLOW.gamma_multiply(0.65)
    } else if entry.pinned_in_mixer {
        PRIMARY.gamma_multiply(0.75)
    } else {
        GREY5
    };

    let card_resp = Frame::new()
        .fill(BG_BASE)
        .stroke(Stroke::new(1.0, border_color))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(6, 6))
        .show(ui, |ui| {
            ui.set_width(column_width);

            ui.vertical_centered(|ui| {
                // Header name (single truncated line with full-name tooltip).
                let name_color = if entry.hidden_in_mixer {
                    TEXT_MUTED
                } else {
                    TEXT
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&entry.name)
                            .strong()
                            .size(12.0)
                            .color(name_color),
                    )
                    .truncate(),
                )
                .on_hover_text(&entry.name);

                // Fixed-height pill slot so every vertical column aligns cleanly.
                ui.allocate_ui_with_layout(
                    vec2(column_width, 18.0),
                    Layout::centered_and_justified(egui::Direction::LeftToRight),
                    |ui| {
                        render_vertical_primary_pill(ui, entry);
                    },
                );

                // Live dB readout.
                let db_text = format_db_readout(entry.volume);
                let db_color = if entry.muted || entry.volume <= 0.0 {
                    TEXT_MUTED
                } else {
                    TEXT
                };
                let db_resp = ui
                    .add(
                        egui::Label::new(
                            RichText::new(db_text)
                                .font(FontId::monospace(10.5))
                                .color(db_color),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_text(if entry.volume_locked {
                        "Volume is locked"
                    } else {
                        "Double-click to reset to 0.0 dB"
                    });
                if !entry.volume_locked && db_resp.double_clicked() {
                    actions.push(MixerAction::SetVolume(entry.id, db_to_mul(0.0)));
                }

                ui.add_space(4.0);

                // Center body: Vertical logarithmic fader beside vertical volume meter.
                ui.allocate_ui_with_layout(
                    vec2(column_width, meter_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add_space(6.0);
                        ui.spacing_mut().slider_width = meter_height;

                        let mut def = FaderCurve::Logarithmic.mul_to_deflection(entry.volume);
                        let slider_resp = ui.add_enabled(
                            !entry.volume_locked,
                            Slider::new(&mut def, 0.0..=1.0)
                                .vertical()
                                .show_value(false)
                                .trailing_fill(true),
                        );
                        if slider_resp.changed() {
                            let new_mul = FaderCurve::Logarithmic.deflection_to_mul(def);
                            actions.push(MixerAction::SetVolume(entry.id, new_mul));
                        }
                        if !entry.volume_locked && slider_resp.double_clicked() {
                            actions.push(MixerAction::SetVolume(entry.id, db_to_mul(0.0)));
                        }
                        if entry.volume_locked {
                            slider_resp
                                .on_disabled_hover_text("Volume locked — unlock from the gear menu");
                        } else {
                            slider_resp.on_hover_text(format!(
                                "{} (double-click to reset to 0.0 dB)",
                                format_db_readout(entry.volume)
                            ));
                        }

                        ui.add_space(4.0);
                        paint_volume_meter_sized(
                            ui,
                            snapshot,
                            entry.muted,
                            entry.enabled,
                            true,
                            meter_height,
                        );
                    },
                );

                ui.add_space(6.0);

                // Bottom control buttons row: Mute | Monitor | Gear.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let total_btn_w = 24.0 * 3.0 + 4.0 * 2.0;
                    let pad = ((column_width - total_btn_w) * 0.5).max(0.0);
                    ui.add_space(pad);
                    render_mute_button(ui, entry, actions);
                    render_monitor_button(ui, entry, actions);
                    render_gear_menu_button(ui, entry, actions);
                });
            });
        })
        .response;

    card_resp.context_menu(|ui| {
        render_source_menu_items(ui, entry, actions);
    });
}

/// Renders all applicable status/category pills inline (used in horizontal rows).
fn render_category_pills(ui: &mut Ui, entry: &MixerEntry) {
    if entry.is_unassigned() {
        draw_pill(
            ui,
            "Unassigned",
            YELLOW_BG,
            YELLOW,
            Some("Warning: this source is not assigned to any output audio track (Tracks 1-6)."),
        );
    }
    if entry.pinned_in_mixer {
        draw_pill(
            ui,
            "Pinned",
            PRIMARY.gamma_multiply(0.32),
            PRIMARY_LIGHT,
            Some("Pinned to the top of the Audio Mixer"),
        );
    }
    if entry.hidden_in_mixer {
        draw_pill(
            ui,
            "Hidden",
            INPUT_BG,
            TEXT_MUTED,
            Some("Hidden in Audio Mixer (revealed via Hidden toggle)"),
        );
    }
    if entry.volume_locked {
        draw_pill(
            ui,
            "Locked",
            TEAL.gamma_multiply(0.22),
            TEAL,
            Some("Volume fader is locked"),
        );
    }
}

/// Renders the highest-priority status pill inside a compact vertical mixer column.
fn render_vertical_primary_pill(ui: &mut Ui, entry: &MixerEntry) {
    if entry.is_unassigned() {
        draw_pill(
            ui,
            "Unassigned",
            YELLOW_BG,
            YELLOW,
            Some("Warning: not assigned to any output audio track (Tracks 1-6)."),
        );
    } else if entry.hidden_in_mixer {
        draw_pill(ui, "Hidden", INPUT_BG, TEXT_MUTED, Some("Hidden in mixer"));
    } else if entry.pinned_in_mixer {
        draw_pill(
            ui,
            "Pinned",
            PRIMARY.gamma_multiply(0.32),
            PRIMARY_LIGHT,
            Some("Pinned source"),
        );
    } else if entry.volume_locked {
        draw_pill(
            ui,
            "Locked",
            TEAL.gamma_multiply(0.22),
            TEAL,
            Some("Volume fader is locked"),
        );
    }
}

/// Paints a compact rounded category pill badge with optional hover tooltip.
fn draw_pill(ui: &mut Ui, label: &str, fill: Color32, text_color: Color32, tooltip: Option<&str>) {
    let resp = Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, text_color.gamma_multiply(0.65)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(label).size(9.5).strong().color(text_color));
        })
        .response;

    if let Some(tip) = tooltip {
        resp.on_hover_text(tip);
    }
}

/// Renders the Mute toggle button (red when muted, yellow warning when `mixers_mask == 0`).
fn render_mute_button(ui: &mut Ui, entry: &MixerEntry, actions: &mut Vec<MixerAction>) {
    let (fill, stroke, icon_color, tooltip) = if entry.muted {
        (
            RED_BG,
            Stroke::new(1.0, RED),
            RED,
            if entry.is_unassigned() {
                "Muted (Warning: not assigned to any output track) — click to unmute"
            } else {
                "Muted — click to unmute"
            },
        )
    } else if entry.is_unassigned() {
        (
            YELLOW_BG,
            Stroke::new(1.0, YELLOW),
            YELLOW,
            "Warning: not assigned to any audio track — click to mute",
        )
    } else {
        (
            INPUT_BG,
            Stroke::new(1.0, GREY5),
            TEXT,
            "Click to mute source",
        )
    };

    let resp = icon_button(
        ui,
        vec2(24.0, 22.0),
        fill,
        stroke,
        icon_color,
        tooltip,
        |painter, rect, color| paint_speaker_icon(painter, rect, color, entry.muted),
    );
    if resp.clicked() {
        actions.push(MixerAction::SetMuted(entry.id, !entry.muted));
    }
}

/// Renders the Audio Monitoring headphones toggle button (green when active).
fn render_monitor_button(ui: &mut Ui, entry: &MixerEntry, actions: &mut Vec<MixerAction>) {
    let monitored = entry.is_monitored();
    let (fill, stroke, icon_color, tooltip) = match entry.monitoring {
        MonitoringType::MonitorAndOutput => (
            GREEN_BG,
            Stroke::new(1.0, GREEN),
            GREEN,
            "Monitoring: Monitor and Output — click to turn off",
        ),
        MonitoringType::MonitorOnly => (
            GREEN_BG,
            Stroke::new(1.0, GREEN),
            GREEN,
            "Monitoring: Monitor Only (mute output) — click to turn off",
        ),
        MonitoringType::None => (
            INPUT_BG,
            Stroke::new(1.0, GREY5),
            TEXT_MUTED,
            "Monitoring: Off — click to enable Monitor and Output",
        ),
    };

    let resp = icon_button(
        ui,
        vec2(24.0, 22.0),
        fill,
        stroke,
        icon_color,
        tooltip,
        paint_headphones_icon,
    );
    if resp.clicked() {
        let next = if monitored {
            MonitoringType::None
        } else {
            MonitoringType::MonitorAndOutput
        };
        actions.push(MixerAction::SetMonitoring(entry.id, next));
    }
}

/// Renders the Gear button and its popup menu for a mixer source.
fn render_gear_menu_button(ui: &mut Ui, entry: &MixerEntry, actions: &mut Vec<MixerAction>) {
    let gear_resp = icon_button(
        ui,
        vec2(24.0, 22.0),
        INPUT_BG,
        Stroke::new(1.0, GREY5),
        TEXT_MUTED,
        "Source mixer options",
        paint_gear_icon,
    );

    let popup_id = ui.scope_id().with(("audio_mixer_gear_popup", entry.id));
    Popup::from_toggle_button_response(&gear_resp)
        .id(popup_id)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(175.0);
            render_source_menu_items(ui, entry, actions);
        });
}

/// Populates the per-source gear/context menu items.
fn render_source_menu_items(ui: &mut Ui, entry: &MixerEntry, actions: &mut Vec<MixerAction>) {
    if ui.button("Filters").clicked() {
        actions.push(MixerAction::OpenFilters(entry.id));
        ui.close();
    }
    if ui.button("Properties").clicked() {
        actions.push(MixerAction::OpenProperties(entry.id));
        ui.close();
    }

    ui.separator();

    let lock_label = if entry.volume_locked {
        "Unlock Volume"
    } else {
        "Lock Volume"
    };
    if ui.button(lock_label).clicked() {
        actions.push(MixerAction::ToggleVolumeLock(entry.id));
        ui.close();
    }

    let pin_label = if entry.pinned_in_mixer {
        "Unpin"
    } else {
        "Pin"
    };
    if ui.button(pin_label).clicked() {
        actions.push(MixerAction::TogglePinned(entry.id));
        ui.close();
    }

    let hide_label = if entry.hidden_in_mixer {
        "Unhide"
    } else {
        "Hide"
    };
    if ui.button(hide_label).clicked() {
        actions.push(MixerAction::ToggleHidden(entry.id));
        ui.close();
    }

    ui.separator();

    if ui.button("Advanced Audio Properties").clicked() {
        actions.push(MixerAction::OpenAdvAudio);
        ui.close();
    }
}

/// Renders the persistent Audio Mixer bottom toolbar.
fn render_bottom_toolbar(
    ui: &mut Ui,
    ui_state: &mut UiState,
    hidden_count: usize,
    mixer_vertical: bool,
    actions: &mut Vec<MixerAction>,
) {
    ui.horizontal(|ui| {
        // Left: Hidden (N) toggle pill.
        let show_hidden = ui_state.show_hidden_mixer_sources;
        let (pill_fill, pill_stroke, pill_text_color) = if show_hidden {
            (PRIMARY.gamma_multiply(0.35), Stroke::new(1.0, PRIMARY_LIGHT), TEXT)
        } else {
            (INPUT_BG, Stroke::new(1.0, GREY5), TEXT_MUTED)
        };
        let hidden_btn = Button::new(
            RichText::new(format!("Hidden ({hidden_count})"))
                .size(11.0)
                .color(pill_text_color),
        )
        .fill(pill_fill)
        .stroke(pill_stroke)
        .corner_radius(CornerRadius::same(10));

        if ui
            .add(hidden_btn)
            .on_hover_text("Toggle visibility of hidden audio mixer sources")
            .clicked()
        {
            ui_state.show_hidden_mixer_sources = !ui_state.show_hidden_mixer_sources;
        }

        // Right: Horizontal / Vertical layout switch | Advanced Audio Properties button.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            let adv_btn = Button::new(RichText::new("Advanced Audio Properties").size(11.0))
                .fill(INPUT_BG)
                .stroke(Stroke::new(1.0, GREY5))
                .corner_radius(CornerRadius::same(4));
            if ui
                .add(adv_btn)
                .on_hover_text("Configure per-source volume, balance, sync offset, monitoring, and track routing")
                .clicked()
            {
                actions.push(MixerAction::OpenAdvAudio);
            }

            let layout_label = if mixer_vertical {
                "Horizontal"
            } else {
                "Vertical"
            };
            let layout_btn = Button::new(RichText::new(layout_label).size(11.0).color(TEXT))
                .fill(if mixer_vertical {
                    PRIMARY.gamma_multiply(0.30)
                } else {
                    INPUT_BG
                })
                .stroke(Stroke::new(
                    1.0,
                    if mixer_vertical { PRIMARY_LIGHT } else { GREY5 },
                ))
                .corner_radius(CornerRadius::same(4));
            if ui
                .add(layout_btn)
                .on_hover_text("Switch between Horizontal rows and Vertical columns")
                .clicked()
            {
                actions.push(MixerAction::SetVerticalLayout(!mixer_vertical));
            }
        });
    });
}

/// Applies all collected mixer actions to [`robs_core::engine::StudioEngine`], [`UiState`], and
/// synchronizes audio-modified sources with [`StudioRuntime`].
fn apply_mixer_actions(
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
    actions: Vec<MixerAction>,
) {
    if actions.is_empty() {
        return;
    }

    let mut dirty_audio_sources: Vec<SourceId> = Vec::new();

    {
        let mut engine = runtime.engine.write();
        for action in actions {
            match action {
                MixerAction::SetVolume(id, mul) => {
                    if engine.set_source_volume(id, mul).is_ok() {
                        push_unique(&mut dirty_audio_sources, id);
                    }
                }
                MixerAction::SetMuted(id, muted) => {
                    if engine.set_source_muted(id, muted).is_ok() {
                        push_unique(&mut dirty_audio_sources, id);
                    }
                }
                MixerAction::SetMonitoring(id, monitoring) => {
                    if engine.set_source_monitoring(id, monitoring).is_ok() {
                        push_unique(&mut dirty_audio_sources, id);
                    }
                }
                MixerAction::ToggleVolumeLock(id) => {
                    if let Some(src) = engine.get_source_mut(id) {
                        src.audio.volume_locked = !src.audio.volume_locked;
                    }
                }
                MixerAction::TogglePinned(id) => {
                    if let Some(src) = engine.get_source_mut(id) {
                        src.audio.pinned_in_mixer = !src.audio.pinned_in_mixer;
                    }
                }
                MixerAction::ToggleHidden(id) => {
                    if let Some(src) = engine.get_source_mut(id) {
                        src.audio.hidden_in_mixer = !src.audio.hidden_in_mixer;
                    }
                }
                MixerAction::OpenProperties(id) => {
                    ui_state.properties_source = Some(id);
                }
                MixerAction::OpenFilters(id) => {
                    ui_state.filters_source = Some(id);
                }
                MixerAction::OpenAdvAudio => {
                    ui_state.show_adv_audio = true;
                }
                MixerAction::SetVerticalLayout(vertical) => {
                    engine.global.ui.mixer_vertical = vertical;
                }
            }
        }
    }

    for id in dirty_audio_sources {
        runtime.sync_source_audio(id);
    }
}

/// Pushes `id` into `list` only if not already present.
fn push_unique(list: &mut Vec<SourceId>, id: SourceId) {
    if !list.contains(&id) {
        list.push(id);
    }
}

/// Paints an OBS-style multi-channel 3-zone dB volume meter using [`egui::Painter`].
///
/// Renders each channel bar (`4px` thickness, `1px` gap) over OBS's three dB zones:
/// - Nominal (`-60..=-20 dB`): [`GREEN_BG`] background / [`GREEN`] foreground
/// - Warning (`-20..=-9 dB`): [`YELLOW_BG`] background / [`YELLOW`] foreground
/// - Error (`-9..=0 dB`): [`RED_BG`] background / [`RED`] foreground
///
/// When `muted` is `true` or `active` is `false`, bars render in desaturated grey
/// while retaining peak-hold, RMS magnitude, and scale geometry. Each channel also
/// renders a `3px` peak-hold tick, a `3px` dark RMS magnitude tick, a clip-flash
/// indicator (`>= 0 dB` or latched clip), and `-60, -48, -36, -24, -12, -6, 0` dB
/// scale labels.
pub fn paint_volume_meter(
    ui: &mut Ui,
    snapshot: &VolmeterSnapshot,
    muted: bool,
    active: bool,
    vertical: bool,
) {
    let default_v_height = ui.available_height().clamp(110.0, 200.0);
    paint_volume_meter_sized(ui, snapshot, muted, active, vertical, default_v_height);
}

/// Internal volume meter painter allowing explicit vertical bar height alignment.
fn paint_volume_meter_sized(
    ui: &mut Ui,
    snapshot: &VolmeterSnapshot,
    muted: bool,
    active: bool,
    vertical: bool,
    vertical_height: f32,
) {
    let fallback_stereo = [SILENT_CHANNEL, SILENT_CHANNEL];
    let channels: &[ChannelMeter] = if snapshot.channels.is_empty() {
        &fallback_stereo
    } else {
        let count = snapshot.channels.len().min(MAX_DISPLAY_CHANNELS);
        &snapshot.channels[..count]
    };
    let nr_channels = channels.len();
    let bars_cross_span = (nr_channels as f32) * CHANNEL_BAR_THICKNESS
        + (nr_channels.saturating_sub(1) as f32) * CHANNEL_BAR_GAP;

    let muted_palette = muted || !active;
    let (bg_nom, bg_warn, bg_err) = if muted_palette {
        (MUTED_BG_NOMINAL, MUTED_BG_WARNING, MUTED_BG_ERROR)
    } else {
        (GREEN_BG, YELLOW_BG, RED_BG)
    };
    let (fg_nom, fg_warn, fg_err) = if muted_palette {
        (MUTED_FG_NOMINAL, MUTED_FG_WARNING, MUTED_FG_ERROR)
    } else {
        (GREEN, YELLOW, RED)
    };

    let warn_frac = db_to_meter_fraction(METER_WARNING_DB);
    let err_frac = db_to_meter_fraction(METER_ERROR_DB);

    let desired_size = if vertical {
        let label_column_w = 24.0;
        vec2(bars_cross_span + 6.0 + label_column_w, vertical_height.max(60.0))
    } else {
        let avail_w = ui.available_width().max(80.0);
        let scale_h = 15.0;
        vec2(avail_w, bars_cross_span + scale_h)
    };

    let (rect, response) = ui.allocate_exact_size(desired_size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }

    let painter = ui.painter();

    if vertical {
        // Vertical layout: -60 dB at bottom, 0 dB at top, clip cap above 0 dB, scale on right.
        let clip_top = rect.top();
        let clip_bottom = clip_top + CLIP_INDICATOR_LENGTH;
        let bar_top = clip_bottom + CLIP_INDICATOR_GAP;
        let bar_bottom = rect.bottom();
        let bar_len = (bar_bottom - bar_top).max(1.0);

        let y_for_frac = |frac: f32| -> f32 { bar_bottom - frac.clamp(0.0, 1.0) * bar_len };

        for (idx, ch) in channels.iter().enumerate() {
            let x0 = rect.left() + (idx as f32) * (CHANNEL_BAR_THICKNESS + CHANNEL_BAR_GAP);
            let x1 = x0 + CHANNEL_BAR_THICKNESS;

            let y_warn = y_for_frac(warn_frac);
            let y_err = y_for_frac(err_frac);

            // 3-zone background track.
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, y_warn), pos2(x1, bar_bottom)),
                CornerRadius::ZERO,
                bg_nom,
            );
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, y_err), pos2(x1, y_warn)),
                CornerRadius::ZERO,
                bg_warn,
            );
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, bar_top), pos2(x1, y_err)),
                CornerRadius::ZERO,
                bg_err,
            );

            // 3-zone active foreground peak fill.
            let peak_frac = db_to_meter_fraction(ch.peak_db);
            if peak_frac > 0.0 {
                let nom_top = y_for_frac(peak_frac.min(warn_frac));
                painter.rect_filled(
                    Rect::from_min_max(pos2(x0, nom_top), pos2(x1, bar_bottom)),
                    CornerRadius::ZERO,
                    fg_nom,
                );
                if peak_frac > warn_frac {
                    let warn_top = y_for_frac(peak_frac.min(err_frac));
                    painter.rect_filled(
                        Rect::from_min_max(pos2(x0, warn_top), pos2(x1, y_warn)),
                        CornerRadius::ZERO,
                        fg_warn,
                    );
                }
                if peak_frac > err_frac {
                    let err_top = y_for_frac(peak_frac);
                    painter.rect_filled(
                        Rect::from_min_max(pos2(x0, err_top), pos2(x1, y_err)),
                        CornerRadius::ZERO,
                        fg_err,
                    );
                }
            }

            // 3px dark RMS magnitude tick.
            if ch.magnitude_db.is_finite() && ch.magnitude_db > METER_MIN_DB {
                let mag_y = y_for_frac(db_to_meter_fraction(ch.magnitude_db));
                let tick_top = (mag_y - INDICATOR_THICKNESS * 0.5)
                    .clamp(bar_top, (bar_bottom - INDICATOR_THICKNESS).max(bar_top));
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(x0, tick_top),
                        pos2(x1, (tick_top + INDICATOR_THICKNESS).min(bar_bottom)),
                    ),
                    CornerRadius::ZERO,
                    MAGNITUDE_TICK_COLOR,
                );
            }

            // 3px peak-hold tick.
            if ch.peak_hold_db.is_finite() && ch.peak_hold_db > METER_MIN_DB {
                let hold_y = y_for_frac(db_to_meter_fraction(ch.peak_hold_db));
                let tick_top = (hold_y - INDICATOR_THICKNESS * 0.5)
                    .clamp(bar_top, (bar_bottom - INDICATOR_THICKNESS).max(bar_top));
                let hold_color = if !muted_palette && ch.peak_hold_db >= METER_MAX_DB {
                    Color32::WHITE
                } else {
                    match meter_zone_for_db(ch.peak_hold_db) {
                        MeterZone::Nominal => fg_nom,
                        MeterZone::Warning => fg_warn,
                        MeterZone::Error => fg_err,
                    }
                };
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(x0, tick_top),
                        pos2(x1, (tick_top + INDICATOR_THICKNESS).min(bar_bottom)),
                    ),
                    CornerRadius::ZERO,
                    hold_color,
                );
            }

            // Clip flash indicator at the 0 dB end (>= 0 dB or latched).
            let is_clipped = ch.clipped || ch.peak_db >= METER_MAX_DB;
            let clip_color = if is_clipped {
                if muted_palette { MUTED_FG_ERROR } else { RED }
            } else {
                bg_err.gamma_multiply(0.7)
            };
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, clip_top), pos2(x1, clip_bottom)),
                CornerRadius::ZERO,
                clip_color,
            );
        }

        // Right-hand dB scale ticks and labels (-60, -48, -36, -24, -12, -6, 0).
        let tick_x0 = rect.left() + bars_cross_span + 2.0;
        let tick_x1 = tick_x0 + 3.0;
        let label_x = tick_x1 + 2.0;
        let font = FontId::proportional(8.5);
        for &db in &METER_SCALE_TICKS_DB {
            let y = y_for_frac(db_to_meter_fraction(db));
            painter.line_segment([pos2(tick_x0, y), pos2(tick_x1, y)], Stroke::new(1.0, GREY5));
            let align = if (db - METER_MAX_DB).abs() < f32::EPSILON {
                Align2::LEFT_TOP
            } else if (db - METER_MIN_DB).abs() < f32::EPSILON {
                Align2::LEFT_BOTTOM
            } else {
                Align2::LEFT_CENTER
            };
            painter.text(
                pos2(label_x, y),
                align,
                format!("{}", db as i32),
                font.clone(),
                TEXT_MUTED,
            );
        }
    } else {
        // Horizontal layout: -60 dB at left, 0 dB at right, clip cap on far right, scale below.
        let bar_left = rect.left();
        let clip_right = rect.right();
        let clip_left = (clip_right - CLIP_INDICATOR_LENGTH).max(bar_left);
        let bar_right = (clip_left - CLIP_INDICATOR_GAP).max(bar_left + 1.0);
        let bar_len = (bar_right - bar_left).max(1.0);

        let x_for_frac = |frac: f32| -> f32 { bar_left + frac.clamp(0.0, 1.0) * bar_len };

        for (idx, ch) in channels.iter().enumerate() {
            let y0 = rect.top() + (idx as f32) * (CHANNEL_BAR_THICKNESS + CHANNEL_BAR_GAP);
            let y1 = y0 + CHANNEL_BAR_THICKNESS;

            let x_warn = x_for_frac(warn_frac);
            let x_err = x_for_frac(err_frac);

            // 3-zone background track.
            painter.rect_filled(
                Rect::from_min_max(pos2(bar_left, y0), pos2(x_warn, y1)),
                CornerRadius::ZERO,
                bg_nom,
            );
            painter.rect_filled(
                Rect::from_min_max(pos2(x_warn, y0), pos2(x_err, y1)),
                CornerRadius::ZERO,
                bg_warn,
            );
            painter.rect_filled(
                Rect::from_min_max(pos2(x_err, y0), pos2(bar_right, y1)),
                CornerRadius::ZERO,
                bg_err,
            );

            // 3-zone active foreground peak fill.
            let peak_frac = db_to_meter_fraction(ch.peak_db);
            if peak_frac > 0.0 {
                let nom_right = x_for_frac(peak_frac.min(warn_frac));
                painter.rect_filled(
                    Rect::from_min_max(pos2(bar_left, y0), pos2(nom_right, y1)),
                    CornerRadius::ZERO,
                    fg_nom,
                );
                if peak_frac > warn_frac {
                    let warn_right = x_for_frac(peak_frac.min(err_frac));
                    painter.rect_filled(
                        Rect::from_min_max(pos2(x_warn, y0), pos2(warn_right, y1)),
                        CornerRadius::ZERO,
                        fg_warn,
                    );
                }
                if peak_frac > err_frac {
                    let err_right = x_for_frac(peak_frac);
                    painter.rect_filled(
                        Rect::from_min_max(pos2(x_err, y0), pos2(err_right, y1)),
                        CornerRadius::ZERO,
                        fg_err,
                    );
                }
            }

            // 3px dark RMS magnitude tick.
            if ch.magnitude_db.is_finite() && ch.magnitude_db > METER_MIN_DB {
                let mag_x = x_for_frac(db_to_meter_fraction(ch.magnitude_db));
                let tick_left = (mag_x - INDICATOR_THICKNESS * 0.5)
                    .clamp(bar_left, (bar_right - INDICATOR_THICKNESS).max(bar_left));
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(tick_left, y0),
                        pos2((tick_left + INDICATOR_THICKNESS).min(bar_right), y1),
                    ),
                    CornerRadius::ZERO,
                    MAGNITUDE_TICK_COLOR,
                );
            }

            // 3px peak-hold tick.
            if ch.peak_hold_db.is_finite() && ch.peak_hold_db > METER_MIN_DB {
                let hold_x = x_for_frac(db_to_meter_fraction(ch.peak_hold_db));
                let tick_left = (hold_x - INDICATOR_THICKNESS * 0.5)
                    .clamp(bar_left, (bar_right - INDICATOR_THICKNESS).max(bar_left));
                let hold_color = if !muted_palette && ch.peak_hold_db >= METER_MAX_DB {
                    Color32::WHITE
                } else {
                    match meter_zone_for_db(ch.peak_hold_db) {
                        MeterZone::Nominal => fg_nom,
                        MeterZone::Warning => fg_warn,
                        MeterZone::Error => fg_err,
                    }
                };
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(tick_left, y0),
                        pos2((tick_left + INDICATOR_THICKNESS).min(bar_right), y1),
                    ),
                    CornerRadius::ZERO,
                    hold_color,
                );
            }

            // Clip flash indicator at the 0 dB end (>= 0 dB or latched).
            let is_clipped = ch.clipped || ch.peak_db >= METER_MAX_DB;
            let clip_color = if is_clipped {
                if muted_palette { MUTED_FG_ERROR } else { RED }
            } else {
                bg_err.gamma_multiply(0.7)
            };
            painter.rect_filled(
                Rect::from_min_max(pos2(clip_left, y0), pos2(clip_right, y1)),
                CornerRadius::ZERO,
                clip_color,
            );
        }

        // Bottom dB scale ticks and labels (-60, -48, -36, -24, -12, -6, 0).
        let tick_y0 = rect.top() + bars_cross_span + 1.0;
        let tick_y1 = tick_y0 + 3.0;
        let label_y = tick_y1 + 1.0;
        let font = FontId::proportional(8.5);
        let compact_labels = bar_len < 135.0;

        for &db in &METER_SCALE_TICKS_DB {
            let x = x_for_frac(db_to_meter_fraction(db));
            painter.line_segment([pos2(x, tick_y0), pos2(x, tick_y1)], Stroke::new(1.0, GREY5));

            // In very narrow docks, skip intermediate labels that would collide.
            if compact_labels && matches!(db as i32, -48 | -36 | -6) {
                continue;
            }

            let align = if (db - METER_MIN_DB).abs() < f32::EPSILON {
                Align2::LEFT_TOP
            } else if (db - METER_MAX_DB).abs() < f32::EPSILON {
                Align2::RIGHT_TOP
            } else {
                Align2::CENTER_TOP
            };
            painter.text(
                pos2(x, label_y),
                align,
                format!("{}", db as i32),
                font.clone(),
                TEXT_MUTED,
            );
        }
    }

    // Hover tooltip summarizing live peak / hold dB per channel.
    if response.hovered() {
        let mut tip = String::new();
        for (i, ch) in channels.iter().enumerate() {
            if i > 0 {
                tip.push('\n');
            }
            let peak_s = if ch.peak_db.is_finite() {
                format!("{:.1} dB", ch.peak_db)
            } else {
                "-inf dB".to_owned()
            };
            let hold_s = if ch.peak_hold_db.is_finite() {
                format!("{:.1} dB", ch.peak_hold_db)
            } else {
                "-inf dB".to_owned()
            };
            let clip_tag = if ch.clipped || ch.peak_db >= METER_MAX_DB {
                " [CLIP]"
            } else {
                ""
            };
            tip.push_str(&format!("Ch {}: Peak {peak_s} | Hold {hold_s}{clip_tag}", i + 1));
        }
        response.on_hover_text(tip);
    }
}

/// Allocates and paints a crisp vector-icon button with hover highlight and tooltip.
fn icon_button(
    ui: &mut Ui,
    size: Vec2,
    fill: Color32,
    stroke: Stroke,
    icon_color: Color32,
    tooltip: &str,
    draw_icon: impl FnOnce(&Painter, Rect, Color32),
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let bg = if response.is_pointer_button_down_on() {
            fill.gamma_multiply(1.25)
        } else if response.hovered() {
            fill.gamma_multiply(1.15)
        } else {
            fill
        };
        let border = if response.hovered() {
            Stroke::new(stroke.width, stroke.color.gamma_multiply(1.25))
        } else {
            stroke
        };
        painter.rect_filled(rect, CornerRadius::same(4), bg);
        painter.rect_stroke(rect, CornerRadius::same(4), border, StrokeKind::Inside);

        let icon_rect = rect.shrink2(vec2(5.0, 4.0));
        draw_icon(painter, icon_rect, icon_color);
    }
    response.on_hover_text(tooltip)
}

/// Draws a crisp speaker cone icon with sound waves (unmuted) or an X slash (muted).
fn paint_speaker_icon(painter: &Painter, rect: Rect, color: Color32, muted: bool) {
    let l = rect.left();
    let t = rect.top();
    let w = rect.width();
    let h = rect.height();
    let cy = rect.center().y;

    // Speaker base box (rect) + strictly convex trapezoid cone.
    painter.rect_filled(
        Rect::from_min_max(
            pos2(l + w * 0.04, cy - h * 0.19),
            pos2(l + w * 0.30, cy + h * 0.19),
        ),
        CornerRadius::same(1),
        color,
    );
    let cone = vec![
        pos2(l + w * 0.26, cy - h * 0.19),
        pos2(l + w * 0.54, t + h * 0.08),
        pos2(l + w * 0.54, t + h * 0.92),
        pos2(l + w * 0.26, cy + h * 0.19),
    ];
    painter.add(egui::Shape::convex_polygon(cone, color, Stroke::NONE));

    let stroke = Stroke::new(1.4, color);
    if muted {
        let x0 = l + w * 0.66;
        let x1 = l + w * 0.96;
        let y0 = cy - h * 0.26;
        let y1 = cy + h * 0.26;
        painter.line_segment([pos2(x0, y0), pos2(x1, y1)], stroke);
        painter.line_segment([pos2(x0, y1), pos2(x1, y0)], stroke);
    } else {
        // Inner and outer sound wave brackets.
        let x1 = l + w * 0.70;
        let x2 = l + w * 0.88;
        painter.line_segment([pos2(x1, cy - h * 0.20), pos2(x1 + 1.5, cy)], stroke);
        painter.line_segment([pos2(x1 + 1.5, cy), pos2(x1, cy + h * 0.20)], stroke);

        painter.line_segment([pos2(x2, cy - h * 0.36), pos2(x2 + 2.0, cy)], stroke);
        painter.line_segment([pos2(x2 + 2.0, cy), pos2(x2, cy + h * 0.36)], stroke);
    }
}

/// Draws a crisp headphones icon for the Audio Monitoring toggle button.
fn paint_headphones_icon(painter: &Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let rx = rect.width() * 0.40;
    let ry = rect.height() * 0.42;
    let band_stroke = Stroke::new(1.5, color);

    // Top headband semicircle approximated with 8 crisp line segments.
    let segments = 8usize;
    let mut prev: Option<Pos2> = None;
    for i in 0..=segments {
        let angle = std::f32::consts::PI * (1.0 - (i as f32) / (segments as f32));
        let pt = pos2(c.x + angle.cos() * rx, c.y + ry * 0.15 - angle.sin() * ry);
        if let Some(p0) = prev {
            painter.line_segment([p0, pt], band_stroke);
        }
        prev = Some(pt);
    }

    // Left and right earcups.
    let cup_w = (rect.width() * 0.22).max(2.5);
    let cup_h = (rect.height() * 0.44).max(4.0);
    let cup_top = c.y + ry * 0.05;
    let left_cup = Rect::from_min_size(pos2(c.x - rx - cup_w * 0.35, cup_top), vec2(cup_w, cup_h));
    let right_cup = Rect::from_min_size(pos2(c.x + rx - cup_w * 0.65, cup_top), vec2(cup_w, cup_h));
    painter.rect_filled(left_cup, CornerRadius::same(1), color);
    painter.rect_filled(right_cup, CornerRadius::same(1), color);
}

/// Draws a crisp 8-tooth gear icon for the per-source options menu button.
fn paint_gear_icon(painter: &Painter, rect: Rect, color: Color32) {
    let center = rect.center();
    let r_outer = rect.width().min(rect.height()) * 0.46;
    let r_ring = r_outer * 0.68;
    let r_inner = r_outer * 0.32;

    painter.circle_stroke(center, r_ring, Stroke::new(1.6, color));
    painter.circle_filled(center, r_inner, INPUT_BG);

    let tooth_stroke = Stroke::new(1.6, color);
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let dir = vec2(angle.cos(), angle.sin());
        painter.line_segment([center + dir * r_ring, center + dir * r_outer], tooth_stroke);
    }
}

#[cfg(test)]
mod tests {
    use robs_core::types::{SourceCaps, SourceKind};

    use super::*;

    #[test]
    fn db_to_meter_fraction_exact_breakpoints_and_clamping() {
        assert_eq!(db_to_meter_fraction(-60.0), 0.0);
        assert!(
            (db_to_meter_fraction(-20.0) - (2.0 / 3.0)).abs() < 1e-6,
            "expected -20 dB -> 2/3, got {}",
            db_to_meter_fraction(-20.0)
        );
        assert!(
            (db_to_meter_fraction(-9.0) - (51.0 / 60.0)).abs() < 1e-6,
            "expected -9 dB -> 0.85, got {}",
            db_to_meter_fraction(-9.0)
        );
        assert_eq!(db_to_meter_fraction(0.0), 1.0);

        // Non-finite and out-of-range inputs clamp cleanly.
        assert_eq!(db_to_meter_fraction(f32::NEG_INFINITY), 0.0);
        assert_eq!(db_to_meter_fraction(f32::NAN), 0.0);
        assert_eq!(db_to_meter_fraction(-120.0), 0.0);
        assert_eq!(db_to_meter_fraction(6.0), 1.0);
        assert_eq!(db_to_meter_fraction(f32::INFINITY), 1.0);
    }

    #[test]
    fn db_to_meter_fraction_is_strictly_monotonic_in_meter_range() {
        let mut prev = -1.0_f32;
        for step in 0..=120 {
            let db = METER_MIN_DB + (step as f32) * 0.5;
            let frac = db_to_meter_fraction(db);
            assert!(
                frac > prev,
                "meter fraction not strictly increasing at {db} dB: {frac} <= {prev}"
            );
            assert!((0.0..=1.0).contains(&frac));
            prev = frac;
        }
    }

    #[test]
    fn meter_zone_boundaries_match_obs_thresholds() {
        assert_eq!(meter_zone_for_db(-60.0), MeterZone::Nominal);
        assert_eq!(meter_zone_for_db(-20.01), MeterZone::Nominal);
        assert_eq!(meter_zone_for_db(-20.0), MeterZone::Warning);
        assert_eq!(meter_zone_for_db(-9.01), MeterZone::Warning);
        assert_eq!(meter_zone_for_db(-9.0), MeterZone::Error);
        assert_eq!(meter_zone_for_db(0.0), MeterZone::Error);
    }

    #[test]
    fn format_db_readout_handles_unity_silence_and_negative_zero() {
        assert_eq!(format_db_readout(1.0), "0.0 dB");
        assert_eq!(format_db_readout(0.0), "-inf dB");
        assert_eq!(format_db_readout(-0.5), "-inf dB");
        assert_eq!(format_db_readout(f32::NAN), "-inf dB");
        assert_eq!(format_db_readout(db_to_mul(-12.5)), "-12.5 dB");
        assert_eq!(format_db_readout(db_to_mul(-0.01)), "0.0 dB");
    }

    #[test]
    fn logarithmic_fader_slider_roundtrip_invariant() {
        for &db in &[-60.0_f32, -30.0, -20.0, -9.0, -3.0, 0.0] {
            let mul = db_to_mul(db);
            let def = FaderCurve::Logarithmic.mul_to_deflection(mul);
            let round_mul = FaderCurve::Logarithmic.deflection_to_mul(def);
            assert!(
                (mul_to_db(round_mul) - db).abs() < 1e-3,
                "log fader round-trip mismatch at {db} dB"
            );
        }
        assert_eq!(FaderCurve::Logarithmic.deflection_to_mul(0.0), 0.0);
        assert!((FaderCurve::Logarithmic.deflection_to_mul(1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn collect_mixer_entries_filters_audio_hidden_and_orders_pinned_first() {
        let video_only = SourceRecord::new("color_source", "BG", SourceKind::Input, SourceCaps::VIDEO);

        let mut mic = SourceRecord::new("wasapi_input", "Mic", SourceKind::Input, SourceCaps::AUDIO);
        mic.audio.mixers_mask = 0; // Unassigned

        let mut desktop = SourceRecord::new(
            "wasapi_output",
            "Desktop Audio",
            SourceKind::Input,
            SourceCaps::AUDIO,
        );
        desktop.audio.pinned_in_mixer = true;

        let mut hidden_music = SourceRecord::new(
            "ffmpeg_source",
            "BGM",
            SourceKind::Input,
            SourceCaps::VIDEO | SourceCaps::AUDIO,
        );
        hidden_music.audio.hidden_in_mixer = true;

        let mut pinned_hidden = SourceRecord::new(
            "wasapi_input",
            "Alerts",
            SourceKind::Input,
            SourceCaps::AUDIO,
        );
        pinned_hidden.audio.hidden_in_mixer = true;
        pinned_hidden.audio.pinned_in_mixer = true;

        let sources = vec![video_only, mic, desktop, hidden_music, pinned_hidden];

        // Hidden sources excluded by default; pinned appears before unpinned.
        let (visible, hidden_count) = collect_mixer_entries(&sources, false);
        assert_eq!(hidden_count, 2);
        let visible_names: Vec<&str> = visible.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(visible_names, vec!["Desktop Audio", "Mic"]);
        assert!(!visible[0].is_unassigned());
        assert!(visible[1].is_unassigned());

        // Revealing hidden sources keeps both pinned sources first in original order.
        let (all, hidden_count_all) = collect_mixer_entries(&sources, true);
        assert_eq!(hidden_count_all, 2);
        let all_names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(all_names, vec!["Desktop Audio", "Alerts", "Mic", "BGM"]);
    }
}
