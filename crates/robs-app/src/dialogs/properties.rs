//! Dynamic Source Properties dialog driven by [`robs_core::PropertySchema`].
//!
//! Automatically renders widgets for every [`PropertyKind`] variant (`Bool`, `Int`,
//! `Float`, `Text`, `Path`, `List`, `Color`, `ColorAlpha`, `Font`, `Button`,
//! `EditableList`, `FrameRate`, and `Group`), builds live capture-target picker
//! schemas for capture sources using [`StudioRuntime::list_capture_targets`], and
//! live-applies edits to [`robs_core::SourceRecord::settings`] and
//! [`StudioRuntime::sync_source_settings`].

use egui::{Color32, RichText, Vec2};
use robs_capture::{CaptureKind, CaptureTarget};
use robs_core::{
    EditableListStyle, FontDesc, GroupStyle, ListOption, ListStyle, NumberStyle, PathStyle,
    Property, PropertyKind, PropertySchema, Settings, SourceId, TextStyle,
};
use robs_sources::SourceRegistry;
use serde_json::{Value, json};

use crate::icons::{Icon, icon_for_source_type, inline_icon_button, paint_icon};
use crate::runtime::StudioRuntime;
use crate::state::UiState;
use crate::theme::{HOVER_BLUE, PRIMARY, RED, TEXT, TEXT_MUTED, YELLOW};

/// Color byte-packing order used by a source's `u32` color settings.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ColorByteOrder {
    /// OBS standard `0xAABBGGRR` packing (used by `color_source` and GPU filters).
    Abgr,
    /// `0xRRGGBBAA` packing (used by `text_source`).
    Rgba,
}

/// Determines the packed `u32` color byte order for a given `source_type_id`.
#[must_use]
pub fn color_byte_order_for_source(source_type_id: &str) -> ColorByteOrder {
    if source_type_id == "text_source" {
        ColorByteOrder::Rgba
    } else {
        ColorByteOrder::Abgr
    }
}

/// Unpacks a packed `u32` color into straight `[r, g, b, a]` bytes according to `order`.
#[must_use]
pub const fn unpack_color(packed: u32, order: ColorByteOrder) -> [u8; 4] {
    match order {
        ColorByteOrder::Abgr => [
            (packed & 0xFF) as u8,
            ((packed >> 8) & 0xFF) as u8,
            ((packed >> 16) & 0xFF) as u8,
            ((packed >> 24) & 0xFF) as u8,
        ],
        ColorByteOrder::Rgba => [
            ((packed >> 24) & 0xFF) as u8,
            ((packed >> 16) & 0xFF) as u8,
            ((packed >> 8) & 0xFF) as u8,
            (packed & 0xFF) as u8,
        ],
    }
}

/// Packs straight `[r, g, b, a]` bytes into a `u32` according to `order`.
#[must_use]
pub const fn pack_color(rgba: [u8; 4], order: ColorByteOrder) -> u32 {
    match order {
        ColorByteOrder::Abgr => {
            (rgba[0] as u32)
                | ((rgba[1] as u32) << 8)
                | ((rgba[2] as u32) << 16)
                | ((rgba[3] as u32) << 24)
        }
        ColorByteOrder::Rgba => {
            ((rgba[0] as u32) << 24)
                | ((rgba[1] as u32) << 16)
                | ((rgba[2] as u32) << 8)
                | (rgba[3] as u32)
        }
    }
}

/// Extracts lowercase file extensions from an OBS-style filter string such as
/// `"Image Files (*.png *.jpg *.gif);;All Files (*.*)"`.
#[must_use]
pub fn parse_filter_extensions(filter: &str) -> Vec<String> {
    let mut exts = Vec::new();
    for part in filter.split(";;") {
        let Some(open) = part.find('(') else {
            continue;
        };
        let Some(close) = part[open..].find(')') else {
            continue;
        };
        let inside = &part[open + 1..open + close];
        for token in inside.split_whitespace() {
            if let Some(ext) = token.strip_prefix("*.") {
                if ext != "*" && !ext.is_empty() {
                    let clean = ext.to_ascii_lowercase();
                    if !exts.contains(&clean) {
                        exts.push(clean);
                    }
                }
            }
        }
    }
    exts
}

/// Builds a dynamic [`PropertySchema`] for capture sources using live enumerated targets.
#[must_use]
pub fn build_capture_schema(type_id: &str, targets: &[CaptureTarget]) -> Option<PropertySchema> {
    match type_id {
        "display_capture" => {
            let mut options: Vec<ListOption> = targets
                .iter()
                .map(|t| ListOption::new(t.display_name.clone(), json!(t.id.as_str())))
                .collect();
            if options.is_empty() {
                options.push(ListOption::new("Primary Display", json!("display:0")));
            }
            Some(
                PropertySchema::builder()
                    .list("target_id", "Display", ListStyle::Dropdown, options)
                    .bool("capture_cursor", "Capture Cursor")
                    .bool("force_sdr", "Force SDR")
                    .build(),
            )
        }
        "window_capture" => {
            let mut options: Vec<ListOption> = targets
                .iter()
                .map(|t| ListOption::new(t.display_name.clone(), json!(t.id.as_str())))
                .collect();
            if options.is_empty() {
                options.push(ListOption::new("(No capturable windows)", json!("")));
            }
            let priorities = vec![
                ListOption::new("Match title, otherwise find window of same type", json!(0)),
                ListOption::new("Window title must match", json!(1)),
                ListOption::new(
                    "Match title, otherwise find window of same executable",
                    json!(2),
                ),
            ];
            Some(
                PropertySchema::builder()
                    .list("target_id", "Window", ListStyle::Dropdown, options)
                    .list("priority", "Window Match Priority", ListStyle::Dropdown, priorities)
                    .bool("capture_cursor", "Capture Cursor")
                    .bool("client_area", "Client Area")
                    .build(),
            )
        }
        "camera_capture" => {
            let mut options: Vec<ListOption> = targets
                .iter()
                .map(|t| ListOption::new(t.display_name.clone(), json!(t.id.as_str())))
                .collect();
            if options.is_empty() {
                options.push(ListOption::new("Default Camera", json!("camera:0")));
            }
            Some(
                PropertySchema::builder()
                    .list("target_id", "Device", ListStyle::Dropdown, options)
                    .int("width", "Width", 160, 3840, 16)
                    .suffix("px")
                    .int("height", "Height", 120, 2160, 16)
                    .suffix("px")
                    .int("fps", "FPS", 1, 120, 1)
                    .build(),
            )
        }
        "audio_input_capture" | "audio_output_capture" => {
            let mut options = vec![ListOption::new("Default", json!("default"))];
            for t in targets {
                options.push(ListOption::new(
                    t.display_name.clone(),
                    json!(t.id.as_str()),
                ));
            }
            Some(
                PropertySchema::builder()
                    .list("device_id", "Device", ListStyle::Dropdown, options)
                    .bool("use_device_timing", "Use Device Timestamps")
                    .build(),
            )
        }
        "process_audio_capture" => {
            let mut options: Vec<ListOption> = targets
                .iter()
                .map(|t| ListOption::new(t.display_name.clone(), json!(t.id.as_str())))
                .collect();
            if options.is_empty() {
                options.push(ListOption::new("(No active audio processes)", json!("")));
            }
            Some(
                PropertySchema::builder()
                    .list("target_id", "Application Window", ListStyle::Dropdown, options)
                    .bool("use_device_timing", "Use Device Timestamps")
                    .build(),
            )
        }
        _ => None,
    }
}

/// Resolves the [`CaptureKind`] associated with a capture source `type_id`, if any.
#[must_use]
pub fn capture_kind_for_source(type_id: &str) -> Option<CaptureKind> {
    match type_id {
        "display_capture" => Some(CaptureKind::Display),
        "window_capture" => Some(CaptureKind::Window),
        "camera_capture" => Some(CaptureKind::Camera),
        "audio_input_capture" => Some(CaptureKind::AudioInput),
        "audio_output_capture" => Some(CaptureKind::AudioOutput),
        "process_audio_capture" => Some(CaptureKind::ProcessAudio),
        _ => None,
    }
}

/// Builds a fallback [`PropertySchema`] for unknown/third-party plugin sources so their
/// existing JSON settings remain inspectable and editable.
#[must_use]
fn build_fallback_schema(type_id: &str, settings: &Settings) -> PropertySchema {
    let mut builder = PropertySchema::builder().text(
        "__plugin_info",
        format!("Third-party / plugin source (`{type_id}`)"),
        TextStyle::InfoNormal,
    );
    if let Value::Object(map) = settings.to_json_with_defaults() {
        for (key, val) in map {
            builder = match val {
                Value::Bool(_) => builder.bool(key.clone(), key),
                Value::Number(n) if n.is_i64() => {
                    builder.int(key.clone(), key, i64::MIN / 2, i64::MAX / 2, 1)
                }
                Value::Number(_) => builder.float(key.clone(), key, -1e6, 1e6, 0.1),
                Value::String(_) => builder.text(key.clone(), key, TextStyle::Default),
                _ => builder,
            };
        }
    }
    builder.build()
}

/// Renders the dynamic Source Properties dialog for `ui_state.properties_source`.
pub fn render_properties_dialog(
    ctx: &egui::Context,
    runtime: &mut StudioRuntime,
    ui_state: &mut UiState,
) {
    let Some(source_id) = ui_state.properties_source else {
        return;
    };

    let snapshot = {
        let engine = runtime.engine.read();
        engine
            .get_source(source_id)
            .map(|s| (s.name.clone(), s.type_id.clone(), s.settings.clone()))
    };

    let Some((source_name, type_id, mut settings)) = snapshot else {
        ui_state.properties_source = None;
        return;
    };

    // Merge defaults from SourceRegistry so unset keys display sensible initial values.
    if let Some(defaults) = SourceRegistry::default_settings_for(&type_id) {
        let mut merged = defaults;
        merged.merge_from(&settings);
        settings = merged;
    }

    let schema = if let Some(builtin) = SourceRegistry::schema_for(&type_id) {
        builtin
    } else if let Some(kind) = capture_kind_for_source(&type_id) {
        let targets = runtime.list_capture_targets(kind);
        build_capture_schema(&type_id, &targets)
            .unwrap_or_else(|| build_fallback_schema(&type_id, &settings))
    } else {
        build_fallback_schema(&type_id, &settings)
    };

    let color_order = color_byte_order_for_source(&type_id);
    let mut open = true;
    let mut changed = false;
    let mut restore_defaults = false;
    let mut close_clicked = false;

    egui::Window::new(format!("Properties for '{source_name}'"))
        .id(egui::Id::unique(("robs_properties_window", source_id)))
        .open(&mut open)
        .resizable(true)
        .collapsible(false)
        .constrain(true)
        .default_size(Vec2::new(560.0, 520.0))
        .min_size(Vec2::new(420.0, 320.0))
        .show(ctx, |ui| {
            // Footer with Restore Defaults and Close.
            egui::Panel::bottom(("robs_props_footer", source_id))
                .exact_size(36.0)
                .resizable(false)
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    ui.separator();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("Restore Defaults").clicked() {
                            restore_defaults = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let ok = egui::Button::new(RichText::new("OK").strong()).fill(PRIMARY);
                            if ui.add(ok).clicked() || ui.button("Close").clicked() {
                                close_clicked = true;
                            }
                        });
                    });
                });

            // Scrollable schema property list.
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (icon_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                        paint_icon(
                            ui.painter(),
                            icon_rect,
                            icon_for_source_type(&type_id),
                            TEXT_MUTED,
                        );
                        ui.label(
                            RichText::new(format!("Type: {type_id}"))
                                .small()
                                .color(TEXT_MUTED),
                        );
                    });
                    ui.separator();

                    egui::ScrollArea::vertical()
                        .id_salt(("robs_props_scroll", source_id))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for prop in &schema.properties {
                                if render_property(
                                    ctx,
                                    ui,
                                    source_id,
                                    prop,
                                    &mut settings,
                                    color_order,
                                ) {
                                    changed = true;
                                }
                                ui.add_space(4.0);
                            }
                        });
                });
        });

    if restore_defaults {
        let fresh = SourceRegistry::default_settings_for(&type_id).unwrap_or_default();
        {
            let mut engine = runtime.engine.write();
            if let Some(src) = engine.get_source_mut(source_id) {
                src.settings = fresh;
            }
        }
        runtime.sync_source_settings(source_id);
    } else if changed {
        {
            let mut engine = runtime.engine.write();
            if let Some(src) = engine.get_source_mut(source_id) {
                src.settings = settings;
            }
        }
        runtime.sync_source_settings(source_id);
    }

    if !open || close_clicked {
        ui_state.properties_source = None;
    }
}

/// Recursively renders a single [`Property`] widget, returning `true` if `settings` changed.
fn render_property(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    source_id: SourceId,
    prop: &Property,
    settings: &mut Settings,
    color_order: ColorByteOrder,
) -> bool {
    if !prop.visible {
        return false;
    }

    let mut changed = false;

    ui.add_enabled_ui(prop.enabled, |ui| {
        match &prop.kind {
            PropertyKind::Bool => {
                let mut val = settings.get_bool(&prop.name);
                let resp = ui.checkbox(&mut val, &prop.label);
                if let Some(tip) = &prop.tooltip {
                    resp.on_hover_text(tip);
                }
                if val != settings.get_bool(&prop.name) {
                    settings.set_bool(&prop.name, val);
                    changed = true;
                }
            }

            PropertyKind::Int {
                min,
                max,
                step,
                style,
                suffix,
            } => {
                let mut val = settings.get_i64(&prop.name).clamp(*min, *max);
                let old = val;
                ui.horizontal(|ui| {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    match style {
                        NumberStyle::Slider => {
                            let mut slider = egui::Slider::new(&mut val, *min..=*max)
                                .step_by((*step).max(1) as f64);
                            if let Some(suf) = suffix {
                                slider = slider.suffix(format!(" {suf}"));
                            }
                            ui.add(slider);
                        }
                        NumberStyle::Scroller => {
                            let mut dv = egui::DragValue::new(&mut val)
                                .speed((*step).max(1) as f64)
                                .range(*min..=*max);
                            if let Some(suf) = suffix {
                                dv = dv.suffix(format!(" {suf}"));
                            }
                            ui.add(dv);
                        }
                    }
                });
                if val != old {
                    settings.set_i64(&prop.name, val);
                    changed = true;
                }
            }

            PropertyKind::Float {
                min,
                max,
                step,
                style,
                suffix,
            } => {
                let mut val = settings.get_f64(&prop.name).clamp(*min, *max);
                let old = val;
                ui.horizontal(|ui| {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    let spd = if *step > 0.0 && step.is_finite() {
                        *step
                    } else {
                        0.05
                    };
                    match style {
                        NumberStyle::Slider => {
                            let mut slider = egui::Slider::new(&mut val, *min..=*max);
                            if let Some(suf) = suffix {
                                slider = slider.suffix(format!(" {suf}"));
                            }
                            ui.add(slider);
                        }
                        NumberStyle::Scroller => {
                            let mut dv = egui::DragValue::new(&mut val)
                                .speed(spd)
                                .range(*min..=*max);
                            if let Some(suf) = suffix {
                                dv = dv.suffix(format!(" {suf}"));
                            }
                            ui.add(dv);
                        }
                    }
                });
                if (val - old).abs() > f64::EPSILON {
                    settings.set_f64(&prop.name, val);
                    changed = true;
                }
            }

            PropertyKind::Text { style, monospace } => match style {
                TextStyle::InfoNormal => {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.label(RichText::new(&prop.label).color(HOVER_BLUE));
                    });
                }
                TextStyle::InfoWarning => {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.label(RichText::new(&prop.label).color(YELLOW));
                    });
                }
                TextStyle::InfoError => {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.label(RichText::new(&prop.label).color(RED));
                    });
                }
                TextStyle::Multiline => {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    let mut val = settings.get_string(&prop.name);
                    let mut edit = egui::TextEdit::multiline(&mut val)
                        .desired_rows(4)
                        .desired_width(f32::INFINITY);
                    if *monospace {
                        edit = edit.code_editor();
                    }
                    if ui.add(edit).changed() {
                        settings.set_str(&prop.name, val);
                        changed = true;
                    }
                }
                TextStyle::Default | TextStyle::Password => {
                    ui.horizontal(|ui| {
                        let lbl = ui.label(format!("{}:", prop.label));
                        if let Some(tip) = &prop.tooltip {
                            lbl.on_hover_text(tip);
                        }
                        let mut val = settings.get_string(&prop.name);
                        let mut edit = egui::TextEdit::singleline(&mut val)
                            .password(*style == TextStyle::Password)
                            .desired_width(280.0);
                        if *monospace {
                            edit = edit.code_editor();
                        }
                        if ui.add(edit).changed() {
                            settings.set_str(&prop.name, val);
                            changed = true;
                        }
                    });
                }
            },

            PropertyKind::Path {
                style,
                filter,
                default_path,
            } => {
                ui.horizontal(|ui| {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    let mut val = settings.get_string(&prop.name);
                    if ui
                        .add(egui::TextEdit::singleline(&mut val).desired_width(260.0))
                        .changed()
                    {
                        settings.set_str(&prop.name, val.clone());
                        changed = true;
                    }
                    if ui.button("Browse...").clicked() {
                        let mut dialog = rfd::FileDialog::new();
                        if !default_path.is_empty() {
                            dialog = dialog.set_directory(default_path);
                        }
                        let exts = parse_filter_extensions(filter);
                        if !exts.is_empty() && *style != PathStyle::Directory {
                            let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
                            dialog = dialog.add_filter("Supported Files", &ext_refs);
                        }
                        let picked = match style {
                            PathStyle::FileOpen => dialog.pick_file(),
                            PathStyle::FileSave => dialog.save_file(),
                            PathStyle::Directory => dialog.pick_folder(),
                        };
                        if let Some(path) = picked {
                            settings.set_str(&prop.name, path.display().to_string());
                            changed = true;
                        }
                    }
                });
            }

            PropertyKind::List { style, options } => {
                let current_val = settings.get_value(&prop.name).cloned();
                let current_label = options
                    .iter()
                    .find(|opt| Some(&opt.value) == current_val.as_ref())
                    .map(|opt| opt.label.clone())
                    .unwrap_or_else(|| {
                        current_val
                            .as_ref()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .or_else(|| current_val.as_ref().map(ToString::to_string))
                            .unwrap_or_else(|| "(Select...)".to_owned())
                    });

                match style {
                    ListStyle::Dropdown => {
                        ui.horizontal(|ui| {
                            let lbl = ui.label(format!("{}:", prop.label));
                            if let Some(tip) = &prop.tooltip {
                                lbl.on_hover_text(tip);
                            }
                            egui::ComboBox::from_id_salt(("prop_list", source_id, &prop.name))
                                .selected_text(current_label)
                                .width(280.0)
                                .show_ui(ui, |ui| {
                                    for opt in options {
                                        let selected = Some(&opt.value) == current_val.as_ref();
                                        let resp = ui.add_enabled(
                                            !opt.disabled,
                                            egui::Button::selectable(selected, &opt.label),
                                        );
                                        if resp.clicked() {
                                            settings.set_value(&prop.name, opt.value.clone());
                                            changed = true;
                                        }
                                    }
                                });
                        });
                    }
                    ListStyle::Editable => {
                        ui.horizontal(|ui| {
                            let lbl = ui.label(format!("{}:", prop.label));
                            if let Some(tip) = &prop.tooltip {
                                lbl.on_hover_text(tip);
                            }
                            let mut txt = settings.get_string(&prop.name);
                            if ui
                                .add(egui::TextEdit::singleline(&mut txt).desired_width(180.0))
                                .changed()
                            {
                                settings.set_str(&prop.name, txt);
                                changed = true;
                            }
                            egui::ComboBox::from_id_salt(("prop_edit_list", source_id, &prop.name))
                                .selected_text("Presets")
                                .width(120.0)
                                .show_ui(ui, |ui| {
                                    for opt in options {
                                        if ui
                                            .add_enabled(
                                                !opt.disabled,
                                                egui::Button::selectable(false, &opt.label),
                                            )
                                            .clicked()
                                        {
                                            settings.set_value(&prop.name, opt.value.clone());
                                            changed = true;
                                        }
                                    }
                                });
                        });
                    }
                    ListStyle::Radio => {
                        ui.label(format!("{}:", prop.label));
                        ui.horizontal_wrapped(|ui| {
                            for opt in options {
                                let selected = Some(&opt.value) == current_val.as_ref();
                                if ui
                                    .add_enabled(
                                        !opt.disabled,
                                        egui::RadioButton::new(selected, &opt.label),
                                    )
                                    .clicked()
                                {
                                    settings.set_value(&prop.name, opt.value.clone());
                                    changed = true;
                                }
                            }
                        });
                    }
                }
            }

            PropertyKind::Color => {
                let raw = settings.get_color(&prop.name);
                let [r, g, b, a] = unpack_color(raw, color_order);
                let mut rgb = [r, g, b];
                ui.horizontal(|ui| {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    if egui::color_picker::color_edit_button_srgb(ui, &mut rgb).changed() {
                        let new_alpha = if a == 0 { 255 } else { a };
                        settings.set_color(
                            &prop.name,
                            pack_color([rgb[0], rgb[1], rgb[2], new_alpha], color_order),
                        );
                        changed = true;
                    }
                    ui.label(
                        RichText::new(format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]))
                            .monospace()
                            .small()
                            .color(TEXT_MUTED),
                    );
                });
            }

            PropertyKind::ColorAlpha => {
                let raw = settings.get_color(&prop.name);
                let [r, g, b, a] = unpack_color(raw, color_order);
                let mut srgba = Color32::from_rgba_unmultiplied(r, g, b, a);
                ui.horizontal(|ui| {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    if egui::color_picker::color_edit_button_srgba(
                        ui,
                        &mut srgba,
                        egui::color_picker::Alpha::OnlyBlend,
                    )
                    .changed()
                    {
                        let out = [srgba.r(), srgba.g(), srgba.b(), srgba.a()];
                        settings.set_color(&prop.name, pack_color(out, color_order));
                        changed = true;
                    }
                    ui.label(
                        RichText::new(format!(
                            "#{:02X}{:02X}{:02X}{:02X}",
                            srgba.r(),
                            srgba.g(),
                            srgba.b(),
                            srgba.a()
                        ))
                        .monospace()
                        .small()
                        .color(TEXT_MUTED),
                    );
                });
            }

            PropertyKind::Font => {
                let mut font: FontDesc = settings.get_font(&prop.name);
                let original = font.clone();
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.label(RichText::new(&prop.label).strong());
                    ui.horizontal(|ui| {
                        ui.label("Face:");
                        ui.add(egui::TextEdit::singleline(&mut font.face).desired_width(160.0));
                        ui.label("Size:");
                        ui.add(
                            egui::DragValue::new(&mut font.size)
                                .speed(1)
                                .range(6..=512)
                                .suffix(" pt"),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut font.bold, "Bold");
                        ui.checkbox(&mut font.italic, "Italic");
                        ui.checkbox(&mut font.underline, "Underline");
                        ui.checkbox(&mut font.strikeout, "Strikeout");
                    });
                });
                if font != original {
                    settings.set_font(&prop.name, &font);
                    changed = true;
                }
            }

            PropertyKind::Button { url } => {
                let resp = ui.button(&prop.label);
                let clicked = resp.clicked();
                if let Some(tip) = &prop.tooltip {
                    resp.on_hover_text(tip);
                }
                if clicked {
                    if let Some(target_url) = url {
                        ctx.open_url(egui::OpenUrl::new_tab(target_url));
                    }
                }
            }

            PropertyKind::EditableList { style, filter } => {
                let mut entries: Vec<String> = settings
                    .get_value(&prop.name)
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                item.as_str().map(str::to_owned).or_else(|| {
                                    item.get("value").and_then(Value::as_str).map(str::to_owned)
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let draft_id = egui::Id::unique(("prop_editable_list_draft", source_id, &prop.name));
                let mut new_entry: String =
                    ctx.data_mut(|d| d.get_temp_mut_or_default::<String>(draft_id).clone());

                let mut list_changed = false;
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.label(RichText::new(&prop.label).strong());
                    let mut remove_idx = None;
                    let mut swap_pair = None;
                    let len = entries.len();

                    for (idx, item) in entries.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(item);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let btn_size = Vec2::new(20.0, 18.0);
                                    if inline_icon_button(
                                        ui,
                                        btn_size,
                                        Icon::Minus,
                                        RED,
                                        "Remove entry",
                                    )
                                    .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                    if idx + 1 < len
                                        && inline_icon_button(
                                            ui,
                                            btn_size,
                                            Icon::ArrowDown,
                                            TEXT,
                                            "Move entry down",
                                        )
                                        .clicked()
                                    {
                                        swap_pair = Some((idx, idx + 1));
                                    }
                                    if idx > 0
                                        && inline_icon_button(
                                            ui,
                                            btn_size,
                                            Icon::ArrowUp,
                                            TEXT,
                                            "Move entry up",
                                        )
                                        .clicked()
                                    {
                                        swap_pair = Some((idx, idx - 1));
                                    }
                                },
                            );
                        });
                    }

                    if let Some(i) = remove_idx {
                        entries.remove(i);
                        list_changed = true;
                    } else if let Some((a, b)) = swap_pair {
                        entries.swap(a, b);
                        list_changed = true;
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut new_entry)
                                .desired_width(220.0)
                                .hint_text(match style {
                                    EditableListStyle::Strings => "Add text entry...",
                                    EditableListStyle::Files => "File path...",
                                    EditableListStyle::FilesAndUrls => "File path or URL...",
                                }),
                        );
                        if ui.button("Add").clicked() && !new_entry.trim().is_empty() {
                            entries.push(new_entry.trim().to_owned());
                            new_entry.clear();
                            list_changed = true;
                        }
                        if matches!(
                            style,
                            EditableListStyle::Files | EditableListStyle::FilesAndUrls
                        ) && ui.button("Browse File...").clicked()
                        {
                            let mut dlg = rfd::FileDialog::new();
                            let exts = parse_filter_extensions(filter);
                            if !exts.is_empty() {
                                let refs: Vec<&str> = exts.iter().map(String::as_str).collect();
                                dlg = dlg.add_filter("Files", &refs);
                            }
                            if let Some(path) = dlg.pick_file() {
                                entries.push(path.display().to_string());
                                list_changed = true;
                            }
                        }
                    });
                });

                ctx.data_mut(|d| d.insert_temp(draft_id, new_entry));
                if list_changed {
                    let json_arr: Vec<Value> = entries.into_iter().map(Value::String).collect();
                    settings.set_value(&prop.name, Value::Array(json_arr));
                    changed = true;
                }
            }

            PropertyKind::FrameRate { options } => {
                let current_val = settings.get_value(&prop.name);
                let cur_num = current_val
                    .and_then(|v| v.get("numerator").and_then(Value::as_u64))
                    .unwrap_or(60) as u32;
                let cur_den = current_val
                    .and_then(|v| v.get("denominator").and_then(Value::as_u64))
                    .unwrap_or(1) as u32;
                let selected_label = options
                    .iter()
                    .find(|(_, n, d)| *n == cur_num && *d == cur_den)
                    .map(|(l, _, _)| l.clone())
                    .unwrap_or_else(|| format!("{cur_num}/{cur_den} FPS"));

                ui.horizontal(|ui| {
                    let lbl = ui.label(format!("{}:", prop.label));
                    if let Some(tip) = &prop.tooltip {
                        lbl.on_hover_text(tip);
                    }
                    egui::ComboBox::from_id_salt(("prop_fps", source_id, &prop.name))
                        .selected_text(selected_label)
                        .show_ui(ui, |ui| {
                            for (label, num, den) in options {
                                let selected = *num == cur_num && *den == cur_den;
                                if ui.selectable_label(selected, label).clicked() {
                                    settings.set_value(
                                        &prop.name,
                                        json!({ "numerator": num, "denominator": den }),
                                    );
                                    changed = true;
                                }
                            }
                        });
                });
            }

            PropertyKind::Group { style, children } => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let enabled_inner = match style {
                        GroupStyle::Normal => {
                            ui.label(RichText::new(&prop.label).strong());
                            true
                        }
                        GroupStyle::Checkable => {
                            let mut checked = settings.get_bool(&prop.name);
                            if ui
                                .checkbox(&mut checked, RichText::new(&prop.label).strong())
                                .changed()
                            {
                                settings.set_bool(&prop.name, checked);
                                changed = true;
                            }
                            checked
                        }
                    };
                    ui.add_space(4.0);
                    ui.add_enabled_ui(enabled_inner, |ui| {
                        for child in children {
                            if render_property(ctx, ui, source_id, child, settings, color_order) {
                                changed = true;
                            }
                        }
                    });
                });
            }
        }
    });

    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_capture::{CaptureTargetId, TargetMetadata};

    #[test]
    fn color_packing_roundtrip_abgr_and_rgba() {
        let sample = [0x12, 0x34, 0x56, 0xAB];

        let abgr = pack_color(sample, ColorByteOrder::Abgr);
        assert_eq!(abgr, 0xAB56_3412);
        assert_eq!(unpack_color(abgr, ColorByteOrder::Abgr), sample);

        let rgba = pack_color(sample, ColorByteOrder::Rgba);
        assert_eq!(rgba, 0x1234_56AB);
        assert_eq!(unpack_color(rgba, ColorByteOrder::Rgba), sample);

        assert_eq!(color_byte_order_for_source("text_source"), ColorByteOrder::Rgba);
        assert_eq!(color_byte_order_for_source("color_source"), ColorByteOrder::Abgr);
    }

    #[test]
    fn parse_filter_extensions_handles_obs_filters() {
        let exts = parse_filter_extensions(
            "Image Files (*.PNG *.jpg *.webp);;All Files (*.*)",
        );
        assert_eq!(exts, vec!["png", "jpg", "webp"]);
        assert!(parse_filter_extensions("All Files (*.*)").is_empty());
    }

    #[test]
    fn capture_schemas_populate_enumerated_targets() {
        let display = CaptureTarget {
            id: CaptureTargetId::new("disp:0"),
            display_name: "Monitor 1 (1920x1080)".to_owned(),
            kind: CaptureKind::Display,
            metadata: TargetMetadata::Display {
                width: 1920,
                height: 1080,
                x: 0,
                y: 0,
                is_primary: true,
                hdr_capable: false,
            },
        };
        let disp_schema =
            build_capture_schema("display_capture", &[display]).expect("display schema");
        assert!(disp_schema.find("target_id").is_some());
        assert!(disp_schema.find("capture_cursor").is_some());

        let audio_schema =
            build_capture_schema("audio_input_capture", &[]).expect("audio input schema");
        let dev_prop = audio_schema.find("device_id").expect("device_id property");
        if let PropertyKind::List { options, .. } = &dev_prop.kind {
            assert_eq!(options[0].value, json!("default"));
        } else {
            panic!("device_id must be a List property");
        }

        assert_eq!(capture_kind_for_source("window_capture"), Some(CaptureKind::Window));
        assert_eq!(
            capture_kind_for_source("audio_output_capture"),
            Some(CaptureKind::AudioOutput)
        );
        assert_eq!(capture_kind_for_source("color_source"), None);
    }
}
