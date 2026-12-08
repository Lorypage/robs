//! 1:1 migration of legacy OBS Studio global configuration (`global.ini` / `user.ini`),
//! profiles (`basic.ini`), streaming services (`service.json`), encoder settings
//! (`streamEncoder.json` / `recordEncoder.json`), and hotkeys.

use std::fs;
use std::path::Path;

use robs_core::hotkeys::{
    HotkeyAction, HotkeyBinding, HotkeyRegistry, KeyCombination, KeyModifiers,
};
use robs_core::persistence::{
    DockAreaPosition, DockLayoutConfig, DockPlacement, GlobalConfig, OutputMode, ProfileConfig,
};
use robs_core::types::{
    AccessibilityPreset, ColorFormat, ColorRange, ColorSpace, FpsType, HotkeyFocusType, ScaleType,
    SpeakerLayout, SplitFileMode,
};
use serde::Deserialize;

use crate::detect::detect_obs_installation;
use crate::error::{MigrateError, MigrateResult};
use crate::ini::{ObsIni, parse_bool_str};

/// Result of importing a single legacy OBS Studio profile directory.
#[derive(Clone, Debug, Default)]
pub struct ProfileImportResult {
    /// Migrated ROBS [`ProfileConfig`].
    pub profile: ProfileConfig,
    /// Non-fatal diagnostic warnings recorded while importing optional or unrecognized values.
    pub warnings: Vec<String>,
}

/// Imports application-wide ROBS settings from legacy OBS `global.ini` and/or `user.ini`.
///
/// When both files are provided (OBS Studio 31+ layout), values present in `user.ini` take
/// precedence over `global.ini`, falling back to `global.ini` and then [`GlobalConfig::default`].
#[must_use]
pub fn import_global_config(
    global_ini: Option<&ObsIni>,
    user_ini: Option<&ObsIni>,
) -> GlobalConfig {
    let mut cfg = GlobalConfig::default();

    // [Basic]
    if let Some(profile) = lookup_ini(user_ini, global_ini, "Basic", "Profile")
        .filter(|s| !s.is_empty())
    {
        cfg.active_profile = profile.to_owned();
    }
    if let Some(collection) = lookup_ini(user_ini, global_ini, "Basic", "SceneCollection")
        .filter(|s| !s.is_empty())
    {
        cfg.active_collection = collection.to_owned();
    }

    // [BasicWindow]
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "StudioMode")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "PreviewProgramMode"))
    {
        cfg.ui.studio_mode = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "StudioPortraitLayout") {
        cfg.ui.studio_portrait_layout = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "SnappingEnabled") {
        cfg.ui.snap.enabled = v;
    }
    if let Some(v) = lookup_f64(user_ini, global_ini, "BasicWindow", "SnapDistance")
        .filter(|d| *d > 0.0)
    {
        cfg.ui.snap.distance_px = v as f32;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ScreenSnapping") {
        cfg.ui.snap.snap_screen_edges = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "SourceSnapping") {
        cfg.ui.snap.snap_sources = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "CenterSnapping") {
        cfg.ui.snap.snap_center = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "PreviewLocked") {
        cfg.ui.preview_locked = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "DocksLocked")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "LockUI"))
    {
        cfg.ui.docks_locked = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ShowSourceIcons") {
        cfg.ui.show_source_icons = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ShowContextToolbars") {
        cfg.ui.show_context_bar = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ShowStatusBar") {
        cfg.ui.show_status_bar = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "VerticalVolControl") {
        cfg.ui.mixer_vertical = v;
    }
    if let Some(dock_state_b64) = lookup_ini(user_ini, global_ini, "BasicWindow", "DockState") {
        if let Some(layout) = parse_obs_dock_state_base64(dock_state_b64) {
            cfg.ui.dock_layout = layout;
        }
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "GridMode") {
        cfg.ui.scenes_grid_mode = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "DrawSafeAreas") {
        cfg.ui.show_safe_areas = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "DrawSpacingHelpers") {
        cfg.ui.show_spacing_helpers = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "SideDocks") {
        cfg.ui.side_docks = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "RecordWhenStreaming")
        .or_else(|| lookup_bool(user_ini, global_ini, "General", "RecordWhenStreaming"))
    {
        cfg.record_when_streaming = v;
    }
    if let Some(v) = lookup_bool(
        user_ini,
        global_ini,
        "BasicWindow",
        "KeepRecordingWhenStreamStops",
    )
    .or_else(|| {
        lookup_bool(
            user_ini,
            global_ini,
            "General",
            "KeepRecordingWhenStreamStops",
        )
    }) {
        cfg.keep_recording_when_stream_stops = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "StudioModeLabels")
        .or_else(|| lookup_bool(user_ini, global_ini, "General", "StudioModeLabels"))
    {
        cfg.studio_mode_labels = v;
    }

    // [Accessibility] RGB color overrides & preset
    if let Some(v) = lookup_bool(user_ini, global_ini, "Accessibility", "OverrideColors") {
        cfg.accessibility.override_colors = v;
    }
    if let Some(raw_preset) = lookup_ini(user_ini, global_ini, "Accessibility", "ColorPreset") {
        if let Some(preset) = parse_accessibility_preset(raw_preset) {
            cfg.accessibility.preset = preset;
        }
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "SelectRed") {
        cfg.accessibility.select_red = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "SelectGreen") {
        cfg.accessibility.select_green = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "SelectBlue") {
        cfg.accessibility.select_blue = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "MixerGreen") {
        cfg.accessibility.mixer_green = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "MixerYellow") {
        cfg.accessibility.mixer_yellow = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "MixerRed") {
        cfg.accessibility.mixer_red = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "MixerGreenActive") {
        cfg.accessibility.mixer_green_active = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "MixerYellowActive") {
        cfg.accessibility.mixer_yellow_active = rgb;
    }
    if let Some(rgb) = lookup_rgb(user_ini, global_ini, "Accessibility", "MixerRedActive") {
        cfg.accessibility.mixer_red_active = rgb;
    }

    // [General] confirmation prompts (falling back to [BasicWindow] where some OBS versions store them)
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "ConfirmOnExit")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "ConfirmOnExit"))
    {
        cfg.confirm_on_exit = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "WarnBeforeStartingStream")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "WarnBeforeStartingStream"))
    {
        cfg.confirm_stream_start = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "WarnBeforeStoppingStream")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "WarnBeforeStoppingStream"))
    {
        cfg.confirm_stream_stop = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "WarnBeforeStoppingRecord")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "WarnBeforeStoppingRecord"))
    {
        cfg.confirm_record_stop = v;
    }
    if let Some(raw_focus) = lookup_ini(user_ini, global_ini, "General", "HotkeyFocusType")
        .or_else(|| lookup_ini(user_ini, global_ini, "BasicWindow", "HotkeyFocusType"))
    {
        if let Some(ft) = parse_hotkey_focus_type(raw_focus) {
            cfg.hotkey_focus_type = ft;
        }
    }

    cfg
}

/// Qt `QMainWindow::saveState()` header magic (`0x0000_00FF`).
const QT_MAINWINDOW_STATE_MAGIC: u32 = 0x0000_00FF;
/// Qt `QDockAreaLayout::DockWidgetStateMarker` (`0xFD`).
const QT_DOCK_STATE_MARKER: u8 = 0xFD;
/// Qt `QDockAreaLayoutInfo::SequenceMarker` (`0xFC`).
const QT_SEQUENCE_MARKER: u8 = 0xFC;
/// Qt `QDockAreaLayoutInfo::WidgetMarker` (`0xFB`).
const QT_WIDGET_MARKER: u8 = 0xFB;
/// Qt `QDockAreaLayoutInfo::TabMarker` (`0xFA`).
const QT_TAB_MARKER: u8 = 0xFA;
/// Qt `QDockAreaLayout::FloatingDockWidgetTabMarker` (`0xF9`).
const QT_FLOATING_TAB_MARKER: u8 = 0xF9;
/// Qt `QDockAreaLayoutInfo` item visibility flag (bit 0).
const QT_DOCK_FLAG_VISIBLE: u8 = 0x01;
/// Qt `QDockAreaLayoutInfo` item floating flag (bit 1).
const QT_DOCK_FLAG_FLOATING: u8 = 0x02;

/// Minimum/maximum clamped dock area dimensions in logical pixels.
const MIN_SIDE_DOCK_WIDTH: f32 = 180.0;
const MAX_SIDE_DOCK_WIDTH: f32 = 520.0;
const MIN_HORIZ_DOCK_HEIGHT: f32 = 140.0;
const MAX_HORIZ_DOCK_HEIGHT: f32 = 520.0;
const MIN_DOCK_ITEM_SIZE: f32 = 80.0;
const MAX_DOCK_ITEM_SIZE: f32 = 4000.0;

/// Parses a Qt 5/6 `QMainWindow::saveState()` Base64 blob (stored by OBS Studio under
/// `[BasicWindow] DockState=...` in `user.ini` or `global.ini`) into a ROBS [`DockLayoutConfig`].
///
/// Maps OBS Studio's built-in docks (`scenesDock`, `sourcesDock`, `mixerDock`,
/// `transitionsDock`, `controlsDock`, and `statsDock`) to their corresponding
/// [`DockAreaPosition`], visibility, ordering along the area's primary axis, and relative
/// size hints while safely skipping third-party plugin / browser docks.
///
/// Returns `None` if `b64` is not valid Base64, does not start with a valid Qt `QMainWindow`
/// state header (`0x0000_00FF`), or contains no recognized OBS Studio docks.
#[must_use]
pub fn parse_obs_dock_state_base64(b64: &str) -> Option<DockLayoutConfig> {
    let bytes = decode_base64(b64)?;
    parse_obs_dock_state_bytes(&bytes)
}

/// Inspects the platform-standard legacy OBS Studio configuration directory (`user.ini` and
/// `global.ini`) and extracts the persisted `(DockLayoutConfig, mixer_vertical)` UI layout,
/// if available.
///
/// Intended as a lightweight, read-only helper so ROBS installations migrated before dock
/// layout persistence was introduced can automatically inherit the user's real OBS Studio
/// dock placement and audio mixer orientation on launch.
#[must_use]
pub fn load_obs_ui_layout_from_default() -> Option<(DockLayoutConfig, bool)> {
    let install = detect_obs_installation()?;
    load_obs_ui_layout_from_dir(&install.config_root)
}

/// Reads `(DockLayoutConfig, mixer_vertical)` from `user.ini` / `global.ini` inside `obs_root`.
fn load_obs_ui_layout_from_dir(obs_root: &Path) -> Option<(DockLayoutConfig, bool)> {
    let global_ini = ObsIni::from_file(&obs_root.join("global.ini")).ok();
    let user_ini = ObsIni::from_file(&obs_root.join("user.ini")).ok();

    if global_ini.is_none() && user_ini.is_none() {
        return None;
    }

    let dock_layout = lookup_ini(
        user_ini.as_ref(),
        global_ini.as_ref(),
        "BasicWindow",
        "DockState",
    )
    .and_then(parse_obs_dock_state_base64);

    let mixer_vertical = lookup_bool(
        user_ini.as_ref(),
        global_ini.as_ref(),
        "BasicWindow",
        "VerticalVolControl",
    );

    match (dock_layout, mixer_vertical) {
        (Some(layout), mv) => Some((layout, mv.unwrap_or(false))),
        (None, Some(mv)) => Some((DockLayoutConfig::default(), mv)),
        (None, None) => None,
    }
}

/// Intermediate parsed dock widget record prior to per-area sorting and deduplication.
#[derive(Clone, Debug)]
struct ParsedDockEntry {
    kind: &'static str,
    area: DockAreaPosition,
    visible: bool,
    item_pos: i32,
    size_px: f32,
    seq: usize,
}

/// Accumulates parsed dock area dimensions and dock entries from a Qt state stream.
#[derive(Default)]
struct DockStateAccumulator {
    left_width: Option<f32>,
    right_width: Option<f32>,
    top_height: Option<f32>,
    bottom_height: Option<f32>,
    entries: Vec<ParsedDockEntry>,
    seq: usize,
}

impl DockStateAccumulator {
    fn record_area_size(&mut self, area: DockAreaPosition, width: u32, height: u32) {
        match area {
            DockAreaPosition::Left if width > 0 => {
                self.left_width =
                    Some((width as f32).clamp(MIN_SIDE_DOCK_WIDTH, MAX_SIDE_DOCK_WIDTH));
            }
            DockAreaPosition::Right if width > 0 => {
                self.right_width =
                    Some((width as f32).clamp(MIN_SIDE_DOCK_WIDTH, MAX_SIDE_DOCK_WIDTH));
            }
            DockAreaPosition::Top if height > 0 => {
                self.top_height =
                    Some((height as f32).clamp(MIN_HORIZ_DOCK_HEIGHT, MAX_HORIZ_DOCK_HEIGHT));
            }
            DockAreaPosition::Bottom if height > 0 => {
                self.bottom_height =
                    Some((height as f32).clamp(MIN_HORIZ_DOCK_HEIGHT, MAX_HORIZ_DOCK_HEIGHT));
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<DockLayoutConfig> {
        if self.entries.is_empty() {
            return None;
        }

        // Deduplicate by canonical kind, preferring visible docked entries over hidden/duplicate ones.
        let mut deduped: Vec<ParsedDockEntry> = Vec::with_capacity(self.entries.len());
        for entry in self.entries {
            if let Some(existing) = deduped.iter_mut().find(|e| e.kind == entry.kind) {
                let existing_score = (
                    existing.visible,
                    existing.area != DockAreaPosition::Floating,
                );
                let candidate_score = (entry.visible, entry.area != DockAreaPosition::Floating);
                if candidate_score > existing_score {
                    *existing = entry;
                }
            } else {
                deduped.push(entry);
            }
        }

        // Sort by area group, then by Qt `pos` along the area's primary axis, then discovery order.
        deduped.sort_by_key(|e| (dock_area_sort_rank(e.area), e.item_pos, e.seq));

        // Assign 0-based `order` indices independently within each dock area.
        let mut area_counters = [0usize; 5];
        let placements = deduped
            .into_iter()
            .map(|entry| {
                let rank = dock_area_sort_rank(entry.area);
                let order = area_counters[rank];
                area_counters[rank] += 1;
                DockPlacement {
                    kind: entry.kind.to_owned(),
                    area: entry.area,
                    visible: entry.visible,
                    order,
                    size_px: entry.size_px,
                }
            })
            .collect();

        let defaults = DockLayoutConfig::default();
        Some(DockLayoutConfig {
            left_width: self.left_width.unwrap_or(defaults.left_width),
            right_width: self.right_width.unwrap_or(defaults.right_width),
            top_height: self.top_height.unwrap_or(defaults.top_height),
            bottom_height: self.bottom_height.unwrap_or(defaults.bottom_height),
            placements,
        })
    }
}

/// Deterministic sort rank for [`DockAreaPosition`].
fn dock_area_sort_rank(area: DockAreaPosition) -> usize {
    match area {
        DockAreaPosition::Left => 0,
        DockAreaPosition::Right => 1,
        DockAreaPosition::Top => 2,
        DockAreaPosition::Bottom => 3,
        DockAreaPosition::Floating => 4,
    }
}

/// Maps a Qt dock area integer (`0..=3`) to [`DockAreaPosition`].
fn map_qt_dock_area(pos: u32) -> Option<DockAreaPosition> {
    match pos {
        0 => Some(DockAreaPosition::Left),
        1 => Some(DockAreaPosition::Right),
        2 => Some(DockAreaPosition::Top),
        3 => Some(DockAreaPosition::Bottom),
        _ => None,
    }
}

/// Maps an OBS Studio Qt dock object name to a canonical ROBS dock key.
fn map_obs_dock_name(name: &str) -> Option<&'static str> {
    match name {
        "scenesDock" => Some("scenes"),
        "sourcesDock" => Some("sources"),
        "mixerDock" => Some("mixer"),
        "transitionsDock" => Some("transitions"),
        "controlsDock" => Some("controls"),
        "statsDock" => Some("stats"),
        _ => None,
    }
}

/// Big-endian cursor over a Qt `QDataStream` byte slice.
struct BeCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BeCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn peek_u8(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn read_u32(&mut self) -> Option<u32> {
        let slice = self.data.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_i32(&mut self) -> Option<i32> {
        self.read_u32().map(|v| v as i32)
    }

    fn read_qstring(&mut self) -> Option<String> {
        let byte_len = self.read_u32()?;
        if byte_len == 0 || byte_len == 0xFFFF_FFFF {
            return Some(String::new());
        }
        if byte_len % 2 != 0 || byte_len > 65_536 {
            return None;
        }
        let len = byte_len as usize;
        let slice = self.data.get(self.pos..self.pos + len)?;
        self.pos += len;
        let units: Vec<u16> = slice
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units))
    }
}

/// Parses raw Qt `QMainWindow::saveState()` bytes into a [`DockLayoutConfig`].
fn parse_obs_dock_state_bytes(data: &[u8]) -> Option<DockLayoutConfig> {
    if data.len() < 13 {
        return None;
    }

    let mut cur = BeCursor::new(data);
    let magic = cur.read_u32()?;
    if magic != QT_MAINWINDOW_STATE_MAGIC {
        return None;
    }
    let _version = cur.read_u32()?;

    // Primary structured parse of Qt 5/6 `0xFD` dock widget state tree.
    if let Some(cfg) = parse_qt_dock_state_structured(&mut cur) {
        return Some(cfg);
    }

    // Resilient fallback scanner for unfamiliar Qt minor-version layout extensions.
    parse_qt_dock_state_fallback_scan(&data[8..])
}

/// Structured recursive parser for Qt 5/6 `DockWidgetStateMarker` (`0xFD`) sections.
fn parse_qt_dock_state_structured(cur: &mut BeCursor<'_>) -> Option<DockLayoutConfig> {
    if cur.read_u8()? != QT_DOCK_STATE_MARKER {
        return None;
    }

    let area_count = cur.read_u32()?;
    if area_count == 0 || area_count > 16 {
        return None;
    }

    let mut acc = DockStateAccumulator::default();

    for _ in 0..area_count {
        let area_pos = map_qt_dock_area(cur.read_u32()?)?;
        let area_width = cur.read_u32()?;
        let area_height = cur.read_u32()?;

        let before = acc.entries.len();
        parse_qt_layout_info(cur, area_pos, &mut acc, 0)?;

        // Update the area thickness if this area holds at least one visible docked OBS dock.
        let has_visible_docked = acc.entries[before..]
            .iter()
            .any(|entry| entry.visible && entry.area == area_pos);
        if has_visible_docked {
            acc.record_area_size(area_pos, area_width, area_height);
        }
    }

    acc.finish()
}

/// Recursively parses a Qt `QDockAreaLayoutInfo` block (`0xFC` sequence or `0xFA` tabbed group).
fn parse_qt_layout_info(
    cur: &mut BeCursor<'_>,
    area_pos: DockAreaPosition,
    acc: &mut DockStateAccumulator,
    depth: usize,
) -> Option<()> {
    if depth > 32 {
        return None;
    }

    let marker = cur.read_u8()?;
    let item_count = match marker {
        QT_SEQUENCE_MARKER => {
            let _orientation = cur.read_u8()?;
            cur.read_u32()?
        }
        QT_TAB_MARKER => parse_qt_tab_header_item_count(cur)?,
        _ => return None,
    };

    if item_count > 256 {
        return None;
    }

    for _ in 0..item_count {
        let next = cur.peek_u8()?;
        match next {
            QT_WIDGET_MARKER => {
                parse_qt_widget_item(cur, area_pos, acc)?;
            }
            QT_SEQUENCE_MARKER | QT_TAB_MARKER => {
                parse_qt_layout_info(cur, area_pos, acc, depth + 1)?;
            }
            QT_FLOATING_TAB_MARKER => {
                let _ = cur.read_u8()?;
                // Skip floating QRect (x, y, w, h)
                let _ = (cur.read_i32()?, cur.read_i32()?, cur.read_i32()?, cur.read_i32()?);
                parse_qt_layout_info(cur, DockAreaPosition::Floating, acc, depth + 1)?;
            }
            _ => return None,
        }
    }

    Some(())
}

/// Resolves Qt 5/6 `TabMarker` (`0xFA`) header variations (optional orientation byte and/or
/// active tab index) by verifying the immediately following child item marker byte.
fn parse_qt_tab_header_item_count(cur: &mut BeCursor<'_>) -> Option<u32> {
    let start = cur.pos;

    // Candidate layouts after `0xFA`:
    // 1. (orientation: u8, count: u32, current_tab: u32)
    // 2. (orientation: u8, count: u32)
    // 3. (count: u32, current_tab: u32)
    // 4. (count: u32)
    let candidates: [(bool, bool); 4] = [
        (true, true),
        (true, false),
        (false, true),
        (false, false),
    ];

    for (has_orient, has_tab_idx) in candidates {
        cur.pos = start;
        if has_orient {
            let Some(o) = cur.read_u8() else {
                continue;
            };
            if o != 1 && o != 2 {
                continue;
            }
        }
        let Some(cnt) = cur.read_u32() else {
            continue;
        };
        if cnt > 256 {
            continue;
        }
        if has_tab_idx && cur.read_u32().is_none() {
            continue;
        }

        if cnt == 0
            || matches!(
                cur.peek_u8(),
                Some(
                    QT_WIDGET_MARKER
                        | QT_SEQUENCE_MARKER
                        | QT_TAB_MARKER
                        | QT_FLOATING_TAB_MARKER
                )
            )
        {
            return Some(cnt);
        }
    }

    cur.pos = start;
    None
}

/// Parses a single Qt `WidgetMarker` (`0xFB`) dock item.
fn parse_qt_widget_item(
    cur: &mut BeCursor<'_>,
    area_pos: DockAreaPosition,
    acc: &mut DockStateAccumulator,
) -> Option<()> {
    if cur.read_u8()? != QT_WIDGET_MARKER {
        return None;
    }

    let name = cur.read_qstring()?;
    let flags = cur.read_u8()?;
    let f0 = cur.read_i32()?;
    let f1 = cur.read_i32()?;
    let f2 = cur.read_i32()?;
    let _f3 = cur.read_i32()?;

    if let Some(kind) = map_obs_dock_name(&name) {
        let visible = (flags & QT_DOCK_FLAG_VISIBLE) != 0;
        let floating = (flags & QT_DOCK_FLAG_FLOATING) != 0
            || area_pos == DockAreaPosition::Floating;
        let area = if floating {
            DockAreaPosition::Floating
        } else {
            area_pos
        };
        let raw_size = if floating { f2 } else { f1 };
        let size_px = if raw_size > 0 {
            (raw_size as f32).clamp(MIN_DOCK_ITEM_SIZE, MAX_DOCK_ITEM_SIZE)
        } else {
            200.0
        };
        let seq = acc.seq;
        acc.seq += 1;
        acc.entries.push(ParsedDockEntry {
            kind,
            area,
            visible,
            item_pos: f0,
            size_px,
            seq,
        });
    }

    Some(())
}

/// Fallback scanner for Qt `DockState` payloads when an unfamiliar Qt extension prevents strict
/// tree deserialization: tracks area header tuples `(area_id, w, h, 0xFC|0xFA)` and extracts
/// every valid `0xFB` OBS dock entry inside the active area span.
fn parse_qt_dock_state_fallback_scan(slice: &[u8]) -> Option<DockLayoutConfig> {
    let mut acc = DockStateAccumulator::default();
    let mut active_area = DockAreaPosition::Bottom;
    let mut active_dims: (u32, u32) = (0, 0);
    let mut i = 0usize;

    while i < slice.len() {
        // Detect a dock area header: `(area_id: u32 in 0..=3, w: u32, h: u32, 0xFC|0xFA)`.
        if i + 13 <= slice.len() {
            let area_id = u32::from_be_bytes([slice[i], slice[i + 1], slice[i + 2], slice[i + 3]]);
            let w = u32::from_be_bytes([slice[i + 4], slice[i + 5], slice[i + 6], slice[i + 7]]);
            let h = u32::from_be_bytes([slice[i + 8], slice[i + 9], slice[i + 10], slice[i + 11]]);
            let next_tag = slice[i + 12];
            if let Some(area) = map_qt_dock_area(area_id) {
                if (1..=16_384).contains(&w)
                    && (1..=16_384).contains(&h)
                    && (next_tag == QT_SEQUENCE_MARKER || next_tag == QT_TAB_MARKER)
                {
                    active_area = area;
                    active_dims = (w, h);
                    i += 12;
                    continue;
                }
            }
        }

        if slice[i] == QT_WIDGET_MARKER {
            let mut probe = BeCursor {
                data: slice,
                pos: i,
            };
            let before = acc.entries.len();
            if parse_qt_widget_item(&mut probe, active_area, &mut acc).is_some() {
                if acc.entries.len() > before {
                    let last = &acc.entries[acc.entries.len() - 1];
                    if last.visible && last.area == active_area {
                        acc.record_area_size(active_area, active_dims.0, active_dims.1);
                    }
                }
                i = probe.pos;
                continue;
            }
        }

        i += 1;
    }

    acc.finish()
}

/// Decodes a standard (or URL-safe) Base64 string, ignoring ASCII whitespace.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut seen_padding = false;

    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            seen_padding = true;
            buf[count] = 0xFF;
            count += 1;
        } else {
            if seen_padding {
                return None;
            }
            let val = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return None,
            };
            buf[count] = val;
            count += 1;
        }

        if count == 4 {
            if buf[0] == 0xFF || buf[1] == 0xFF {
                return None;
            }
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if buf[2] != 0xFF {
                out.push((buf[1] << 4) | (buf[2] >> 2));
                if buf[3] != 0xFF {
                    out.push((buf[2] << 6) | buf[3]);
                }
            } else if buf[3] != 0xFF {
                return None;
            }
            count = 0;
        }
    }

    match count {
        0 => Some(out),
        1 => None,
        2 => {
            if buf[0] == 0xFF || buf[1] == 0xFF {
                return None;
            }
            out.push((buf[0] << 2) | (buf[1] >> 4));
            Some(out)
        }
        3 => {
            if buf[0] == 0xFF || buf[1] == 0xFF || buf[2] == 0xFF {
                return None;
            }
            out.push((buf[0] << 2) | (buf[1] >> 4));
            out.push((buf[1] << 4) | (buf[2] >> 2));
            Some(out)
        }
        _ => None,
    }
}

/// Imports a legacy OBS Studio profile directory into a ROBS [`ProfileConfig`].
///
/// Reads required `basic.ini` along with optional `service.json`, `streamEncoder.json`, and
/// `recordEncoder.json` files. Non-fatal anomalies (such as unrecognized enum tokens or malformed
/// optional JSON sidecar files) are appended to [`ProfileImportResult::warnings`].
///
/// # Errors
///
/// Returns [`MigrateError::NotFound`] if `profile_dir` or `profile_dir/basic.ini` does not exist,
/// or [`MigrateError::Io`] if reading `basic.ini` fails.
pub fn import_profile_dir(profile_dir: &Path) -> MigrateResult<ProfileImportResult> {
    let basic_ini_path = profile_dir.join("basic.ini");
    if !basic_ini_path.is_file() {
        return Err(MigrateError::NotFound(format!(
            "profile basic.ini not found at {}",
            basic_ini_path.display()
        )));
    }

    let ini = ObsIni::from_file(&basic_ini_path)?;
    let mut profile = ProfileConfig::default();
    let mut warnings = Vec::new();

    // [General]
    let fallback_name = profile_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled".to_owned());
    profile.name = ini
        .get("General", "Name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(fallback_name);

    // [Video]
    import_video_section(&ini, &mut profile, &mut warnings);

    // [Audio]
    import_audio_section(&ini, &mut profile, &mut warnings);

    // [Output]
    import_output_section(&ini, &mut profile, &mut warnings);

    // [SimpleOutput]
    let simple_had_vbitrate = ini.get("SimpleOutput", "VBitrate").is_some();
    let simple_had_preset = ini.get("SimpleOutput", "Preset").is_some()
        || ini.get("SimpleOutput", "NVENCPreset2").is_some()
        || ini.get("SimpleOutput", "NVENCPreset").is_some();
    import_simple_output_section(&ini, &mut profile);

    // [AdvOut]
    import_advanced_output_section(&ini, &mut profile);

    // [Hotkeys]
    if let Some(hotkeys_section) = ini.section("Hotkeys") {
        import_hotkeys_section(hotkeys_section, &mut profile.hotkeys, &mut warnings);
    }

    // Optional service.json
    let service_path = profile_dir.join("service.json");
    if service_path.is_file() {
        import_service_json(&service_path, &mut profile, &mut warnings);
    }

    // Optional streamEncoder.json
    let stream_encoder_path = profile_dir.join("streamEncoder.json");
    if stream_encoder_path.is_file() {
        let is_advanced = profile.output_mode == OutputMode::Advanced;
        import_encoder_json(
            &stream_encoder_path,
            "streamEncoder.json",
            &mut profile,
            !simple_had_vbitrate || is_advanced,
            !simple_had_preset || is_advanced,
            &mut warnings,
        );
    }

    // Optional recordEncoder.json
    let record_encoder_path = profile_dir.join("recordEncoder.json");
    if record_encoder_path.is_file() {
        import_encoder_json(
            &record_encoder_path,
            "recordEncoder.json",
            &mut profile,
            false,
            false,
            &mut warnings,
        );
    }

    Ok(ProfileImportResult { profile, warnings })
}

/// Maps OBS `[Video]` settings into `profile.video`.
fn import_video_section(ini: &ObsIni, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    let base_cx = ini.get("Video", "BaseCX").and_then(|v| v.parse::<u32>().ok());
    let base_cy = ini.get("Video", "BaseCY").and_then(|v| v.parse::<u32>().ok());
    let out_cx = ini.get("Video", "OutputCX").and_then(|v| v.parse::<u32>().ok());
    let out_cy = ini.get("Video", "OutputCY").and_then(|v| v.parse::<u32>().ok());

    if let Some(w) = base_cx {
        if w > 0 {
            profile.video.base_width = w;
            if out_cx.is_none() {
                profile.video.output_width = w;
            }
        } else {
            warnings.push("Video.BaseCX was 0; keeping default base width".to_owned());
        }
    }
    if let Some(h) = base_cy {
        if h > 0 {
            profile.video.base_height = h;
            if out_cy.is_none() {
                profile.video.output_height = h;
            }
        } else {
            warnings.push("Video.BaseCY was 0; keeping default base height".to_owned());
        }
    }
    if let Some(w) = out_cx {
        if w > 0 {
            profile.video.output_width = w;
        } else {
            warnings.push("Video.OutputCX was 0; keeping default output width".to_owned());
        }
    }
    if let Some(h) = out_cy {
        if h > 0 {
            profile.video.output_height = h;
        } else {
            warnings.push("Video.OutputCY was 0; keeping default output height".to_owned());
        }
    }

    // Frame rate
    let fps_type = ini.get_u32("Video", "FPSType", 0);
    match fps_type {
        0 => {
            profile.video.fps_type = FpsType::Common;
            if let Some(common) = ini.get("Video", "FPSCommon") {
                if let Some((num, den)) = parse_common_fps(common) {
                    profile.video.fps_num = num;
                    profile.video.fps_den = den;
                } else {
                    warnings.push(format!(
                        "Unrecognized Video.FPSCommon value '{common}'; keeping default 60/1"
                    ));
                }
            }
        }
        1 => {
            profile.video.fps_type = FpsType::Integer;
            let fps_int = ini.get_u32("Video", "FPSInt", 0);
            if fps_int > 0 {
                profile.video.fps_num = fps_int;
                profile.video.fps_den = 1;
            } else {
                warnings.push(
                    "Video.FPSType=1 (Integer) had missing or zero Video.FPSInt; keeping default"
                        .to_owned(),
                );
            }
        }
        2 => {
            profile.video.fps_type = FpsType::Fractional;
            let num = ini.get_u32("Video", "FPSNum", 0);
            let den = ini.get_u32("Video", "FPSDen", 0);
            if num > 0 && den > 0 {
                profile.video.fps_num = num;
                profile.video.fps_den = den;
            } else {
                warnings.push(format!(
                    "Video.FPSType=2 (Fractional) had invalid {num}/{den}; keeping default"
                ));
            }
        }
        other => {
            warnings.push(format!(
                "Unrecognized Video.FPSType '{other}'; keeping default frame rate"
            ));
        }
    }

    if let Some(raw) = ini.get("Video", "ScaleType") {
        if let Some(scale) = parse_scale_type(raw) {
            profile.video.scale_type = scale;
        } else {
            warnings.push(format!("Unrecognized Video.ScaleType '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "ColorFormat") {
        if let Some(fmt) = parse_color_format(raw) {
            profile.video.color_format = fmt;
        } else {
            warnings.push(format!("Unrecognized Video.ColorFormat '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "ColorSpace") {
        if let Some(cs) = parse_color_space(raw) {
            profile.video.color_space = cs;
        } else {
            warnings.push(format!("Unrecognized Video.ColorSpace '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "ColorRange") {
        if let Some(range) = parse_color_range(raw) {
            profile.video.color_range = range;
        } else {
            warnings.push(format!("Unrecognized Video.ColorRange '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "SdrWhiteLevel") {
        match raw.parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => profile.video.sdr_white_level = v as f32,
            _ => warnings.push(format!("Invalid Video.SdrWhiteLevel '{raw}'; keeping default")),
        }
    }

    if let Some(raw) = ini.get("Video", "HdrNominalPeakLevel") {
        match raw.parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => profile.video.hdr_nominal_peak_level = v as f32,
            _ => warnings.push(format!(
                "Invalid Video.HdrNominalPeakLevel '{raw}'; keeping default"
            )),
        }
    }
}

/// Maps OBS `[Audio]` settings into `profile.audio`.
fn import_audio_section(ini: &ObsIni, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    if let Some(raw_rate) = ini.get("Audio", "SampleRate") {
        match raw_rate.parse::<u32>() {
            Ok(rate) if rate > 0 => profile.audio.sample_rate = rate,
            _ => warnings.push(format!("Invalid Audio.SampleRate '{raw_rate}'; keeping default")),
        }
    }

    if let Some(raw_setup) = ini.get("Audio", "ChannelSetup") {
        if let Some(layout) = parse_speaker_layout(raw_setup) {
            profile.audio.speakers = layout;
        } else {
            warnings.push(format!(
                "Unrecognized Audio.ChannelSetup '{raw_setup}'; keeping default"
            ));
        }
    }
}

/// Maps OBS `[Output]` mode and network settings into `profile.output_mode` and `profile.network`.
fn import_output_section(ini: &ObsIni, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    if let Some(mode) = ini.get("Output", "Mode") {
        if mode.eq_ignore_ascii_case("Simple") {
            profile.output_mode = OutputMode::Simple;
        } else if mode.eq_ignore_ascii_case("Advanced") {
            profile.output_mode = OutputMode::Advanced;
        } else {
            warnings.push(format!("Unrecognized Output.Mode '{mode}'; keeping default"));
        }
    }

    if ini.get("Output", "DelayEnable").is_some() {
        profile.network.stream_delay_enabled =
            ini.get_bool("Output", "DelayEnable", profile.network.stream_delay_enabled);
    }
    if ini.get("Output", "DelaySec").is_some() {
        profile.network.stream_delay_secs =
            ini.get_u32("Output", "DelaySec", profile.network.stream_delay_secs);
    }
    if ini.get("Output", "DelayPreserve").is_some() {
        profile.network.stream_delay_preserve = ini.get_bool(
            "Output",
            "DelayPreserve",
            profile.network.stream_delay_preserve,
        );
    }
    if ini.get("Output", "Reconnect").is_some() {
        profile.network.auto_reconnect =
            ini.get_bool("Output", "Reconnect", profile.network.auto_reconnect);
    }
    if ini.get("Output", "RetryDelay").is_some() {
        profile.network.reconnect_retry_delay_secs = ini.get_u32(
            "Output",
            "RetryDelay",
            profile.network.reconnect_retry_delay_secs,
        );
    }
    if ini.get("Output", "MaxRetries").is_some() {
        profile.network.reconnect_max_retries =
            ini.get_u32("Output", "MaxRetries", profile.network.reconnect_max_retries);
    }
    if ini.get("Output", "LowLatencyEnable").is_some() {
        profile.network.low_latency_mode =
            ini.get_bool("Output", "LowLatencyEnable", profile.network.low_latency_mode);
    }
    if ini.get("Output", "DynamicBitrate").is_some() {
        profile.network.dynamic_bitrate =
            ini.get_bool("Output", "DynamicBitrate", profile.network.dynamic_bitrate);
    }
    if let Some(bind_ip) = ini.get("Output", "BindIP").filter(|s| !s.is_empty()) {
        profile.network.bind_ip = bind_ip.to_owned();
    }
    if ini.get("Output", "NewSocketLoopEnable").is_some() {
        profile.network.new_socket_loop_enabled = ini.get_bool(
            "Output",
            "NewSocketLoopEnable",
            profile.network.new_socket_loop_enabled,
        );
    }
    if let Some(fmt) = ini
        .get("Output", "FilenameFormatting")
        .filter(|s| !s.is_empty())
    {
        profile.advanced_output.filename_formatting = fmt.to_owned();
    }
    if ini.get("Output", "AutoRemux").is_some() {
        profile.advanced_output.auto_remux_mp4 =
            ini.get_bool("Output", "AutoRemux", profile.advanced_output.auto_remux_mp4);
    } else if ini.get("Video", "AutoRemux").is_some() {
        profile.advanced_output.auto_remux_mp4 =
            ini.get_bool("Video", "AutoRemux", profile.advanced_output.auto_remux_mp4);
    }
    if ini.get("Output", "IgnoreServiceLimits").is_some() {
        profile.stream.ignore_service_recommendations = ini.get_bool(
            "Output",
            "IgnoreServiceLimits",
            profile.stream.ignore_service_recommendations,
        );
    }
}

/// Maps OBS `[SimpleOutput]` settings into `profile.simple_output`.
fn import_simple_output_section(ini: &ObsIni, profile: &mut ProfileConfig) {
    let simple = &mut profile.simple_output;

    if ini.get("SimpleOutput", "VBitrate").is_some() {
        simple.video_bitrate_kbps =
            ini.get_u32("SimpleOutput", "VBitrate", simple.video_bitrate_kbps);
    }
    if ini.get("SimpleOutput", "ABitrate").is_some() {
        simple.audio_bitrate_kbps =
            ini.get_u32("SimpleOutput", "ABitrate", simple.audio_bitrate_kbps);
    }

    if let Some(enc) = ini
        .get("SimpleOutput", "StreamEncoder")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ini.get("SimpleOutput", "RecEncoder")
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        })
    {
        simple.video_encoder = enc.to_owned();
    }

    if let Some(aenc) = ini
        .get("SimpleOutput", "StreamAudioEncoder")
        .filter(|s| !s.is_empty())
    {
        simple.audio_encoder = aenc.to_owned();
    }

    if let Some(preset) = ini
        .get("SimpleOutput", "Preset")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ini.get("SimpleOutput", "NVENCPreset2")
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            ini.get("SimpleOutput", "NVENCPreset")
                .filter(|s| !s.is_empty())
        })
    {
        simple.encoder_preset = preset.to_owned();
    }

    if let Some(path) = ini.get("SimpleOutput", "FilePath").filter(|s| !s.is_empty()) {
        simple.recording_path = path.to_owned();
    }

    if let Some(fmt) = ini
        .get("SimpleOutput", "RecFormat2")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ini.get("SimpleOutput", "RecFormat")
                .filter(|s| !s.is_empty())
        })
    {
        simple.recording_format = fmt.to_owned();
    }

    if let Some(quality) = ini
        .get("SimpleOutput", "RecQuality")
        .filter(|s| !s.is_empty())
    {
        simple.recording_quality = quality.to_owned();
    }

    if ini.get("SimpleOutput", "RecRB").is_some() {
        simple.replay_buffer_enabled =
            ini.get_bool("SimpleOutput", "RecRB", simple.replay_buffer_enabled);
    }
    if ini.get("SimpleOutput", "RecRBTime").is_some() {
        simple.replay_buffer_secs =
            ini.get_u32("SimpleOutput", "RecRBTime", simple.replay_buffer_secs);
    }
    if ini.get("SimpleOutput", "RecRBSize").is_some() {
        simple.replay_buffer_max_mb =
            ini.get_u32("SimpleOutput", "RecRBSize", simple.replay_buffer_max_mb);
    }

    if let Some(apply_limits) = ini
        .get("SimpleOutput", "EnforceBitrate")
        .and_then(parse_bool_str)
    {
        if !apply_limits {
            profile.stream.ignore_service_recommendations = true;
        }
    }
}

/// Maps OBS `[AdvOut]` settings into `profile.advanced_output`.
///
/// Note: OBS stores `RecSplitFileTime` in minutes; this function converts it to seconds for
/// `AdvancedOutputConfig::split_time_secs`.
fn import_advanced_output_section(ini: &ObsIni, profile: &mut ProfileConfig) {
    let adv = &mut profile.advanced_output;

    if let Some(idx) = ini
        .get("AdvOut", "TrackIndex")
        .and_then(|v| v.parse::<u32>().ok())
    {
        if (1..=6).contains(&idx) {
            adv.stream_track = idx as u8;
        }
    }

    if let Some(mask) = ini
        .get("AdvOut", "RecTracks")
        .and_then(|v| v.parse::<u32>().ok())
    {
        adv.record_tracks_mask = (mask & 0x3F) as u8;
    }

    for track in 0..6usize {
        let num = track + 1;
        let bitrate_key = format!("Track{num}Bitrate");
        if let Some(br) = ini
            .get("AdvOut", &bitrate_key)
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
        {
            adv.track_bitrates[track] = br;
        }

        let name_key = format!("Track{num}Name");
        if let Some(name) = ini.get("AdvOut", &name_key).filter(|s| !s.is_empty()) {
            adv.track_names[track] = name.to_owned();
        }
    }

    if let Some(path) = ini.get("AdvOut", "RecFilePath").filter(|s| !s.is_empty()) {
        adv.record_path = path.to_owned();
    }

    if let Some(fmt) = ini
        .get("AdvOut", "RecFormat2")
        .filter(|s| !s.is_empty())
        .or_else(|| ini.get("AdvOut", "RecFormat").filter(|s| !s.is_empty()))
    {
        adv.record_format = fmt.to_owned();
    }

    let split_enabled_explicit = ini.get("AdvOut", "RecSplitFile").and_then(parse_bool_str);
    if let Some(enabled) = split_enabled_explicit {
        adv.split_enabled = enabled;
    }
    let split_enabled = split_enabled_explicit.unwrap_or(true);
    let split_type = ini.get("AdvOut", "RecSplitFileType");
    if let Some(raw_type) = split_type {
        if raw_type.eq_ignore_ascii_case("Time") {
            adv.split_mode = SplitFileMode::Time;
        } else if raw_type.eq_ignore_ascii_case("Size") {
            adv.split_mode = SplitFileMode::Size;
        } else if raw_type.eq_ignore_ascii_case("Manual") {
            adv.split_mode = SplitFileMode::Manual;
        }
    }

    if let Some(fmt) = ini
        .get("AdvOut", "FilenameFormatting")
        .filter(|s| !s.is_empty())
    {
        adv.filename_formatting = fmt.to_owned();
    }
    if ini.get("AdvOut", "AutoRemux").is_some() {
        adv.auto_remux_mp4 = ini.get_bool("AdvOut", "AutoRemux", adv.auto_remux_mp4);
    }

    if split_enabled {
        let allow_time = split_type
            .map(|t| t.eq_ignore_ascii_case("Time"))
            .unwrap_or(true);
        let allow_size = split_type
            .map(|t| t.eq_ignore_ascii_case("Size"))
            .unwrap_or(true);

        if allow_time {
            if let Some(mins) = ini
                .get("AdvOut", "RecSplitFileTime")
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|v| *v > 0)
            {
                adv.split_time_secs = Some(mins.saturating_mul(60));
            }
        }
        if allow_size {
            if let Some(mb) = ini
                .get("AdvOut", "RecSplitFileSize")
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
            {
                adv.split_size_mb = Some(mb);
            }
        }
    }

    if let Some(apply_service) = ini
        .get("AdvOut", "ApplyServiceSettings")
        .and_then(parse_bool_str)
    {
        if !apply_service {
            profile.stream.ignore_service_recommendations = true;
        }
    }
}

/// Raw OBS hotkey binding entry in JSON (`{"key":"OBS_KEY_F9","control":true,...}`).
#[derive(Debug, Deserialize)]
struct ObsHotkeyEntry {
    key: Option<String>,
    #[serde(default)]
    shift: bool,
    #[serde(default)]
    control: bool,
    #[serde(default)]
    ctrl: bool,
    #[serde(default)]
    alt: bool,
    #[serde(default)]
    command: bool,
    #[serde(default)]
    meta: bool,
}

/// Wrapper object used in OBS `basic.ini` `[Hotkeys]` (`{"bindings":[...]}`).
#[derive(Debug, Deserialize)]
struct ObsHotkeyObject {
    #[serde(default)]
    bindings: Vec<ObsHotkeyEntry>,
}

/// Parses OBS `[Hotkeys]` JSON binding definitions into a [`HotkeyRegistry`].
fn import_hotkeys_section(
    section: &std::collections::BTreeMap<String, String>,
    registry: &mut HotkeyRegistry,
    warnings: &mut Vec<String>,
) {
    for (obs_id, raw_json) in section {
        let entries = match serde_json::from_str::<ObsHotkeyObject>(raw_json) {
            Ok(obj) => obj.bindings,
            Err(_) => match serde_json::from_str::<Vec<ObsHotkeyEntry>>(raw_json) {
                Ok(vec) => vec,
                Err(err) => {
                    warnings.push(format!(
                        "Failed to parse hotkey JSON for '{obs_id}': {err}"
                    ));
                    continue;
                }
            },
        };

        let combos: Vec<KeyCombination> = entries
            .into_iter()
            .filter_map(|entry| {
                let raw_key = entry.key?.trim().to_owned();
                if raw_key.is_empty() {
                    return None;
                }
                let key = normalize_obs_key(&raw_key);
                let modifiers = KeyModifiers {
                    shift: entry.shift,
                    ctrl: entry.control || entry.ctrl,
                    alt: entry.alt,
                    meta: entry.command || entry.meta,
                };
                Some(KeyCombination::new(key, modifiers))
            })
            .collect();

        if combos.is_empty() {
            continue;
        }

        let (id, label, action) = map_obs_hotkey_action(obs_id);
        if registry.get(&id).is_none() {
            registry.register(HotkeyBinding::new(&id, label, action));
        }
        for combo in combos {
            registry.bind(&id, combo);
        }
    }
}

/// Maps a known OBS hotkey identifier to a canonical ROBS `(id, label, HotkeyAction)` tuple.
fn map_obs_hotkey_action(obs_id: &str) -> (String, String, HotkeyAction) {
    match obs_id {
        "OBSBasic.StartStreaming" => (
            "studio.start_streaming".to_owned(),
            "Start Streaming".to_owned(),
            HotkeyAction::StartStreaming,
        ),
        "OBSBasic.StopStreaming" => (
            "studio.stop_streaming".to_owned(),
            "Stop Streaming".to_owned(),
            HotkeyAction::StopStreaming,
        ),
        "OBSBasic.StartRecording" => (
            "studio.start_recording".to_owned(),
            "Start Recording".to_owned(),
            HotkeyAction::StartRecording,
        ),
        "OBSBasic.StopRecording" => (
            "studio.stop_recording".to_owned(),
            "Stop Recording".to_owned(),
            HotkeyAction::StopRecording,
        ),
        "OBSBasic.PauseRecording" => (
            "studio.pause_recording".to_owned(),
            "Pause Recording".to_owned(),
            HotkeyAction::PauseRecording,
        ),
        "OBSBasic.UnpauseRecording" => (
            "studio.unpause_recording".to_owned(),
            "Unpause Recording".to_owned(),
            HotkeyAction::UnpauseRecording,
        ),
        "OBSBasic.StartReplayBuffer" => (
            "studio.start_replay_buffer".to_owned(),
            "Start Replay Buffer".to_owned(),
            HotkeyAction::Custom("studio.start_replay_buffer".to_owned()),
        ),
        "OBSBasic.StopReplayBuffer" => (
            "studio.stop_replay_buffer".to_owned(),
            "Stop Replay Buffer".to_owned(),
            HotkeyAction::Custom("studio.stop_replay_buffer".to_owned()),
        ),
        "ReplayBuffer.Save" | "OBSBasic.SaveReplayBuffer" => (
            "studio.save_replay_buffer".to_owned(),
            "Save Replay Buffer".to_owned(),
            HotkeyAction::SaveReplayBuffer,
        ),
        "OBSBasic.StartVirtualCam" => (
            "studio.start_virtual_cam".to_owned(),
            "Start Virtual Camera".to_owned(),
            HotkeyAction::Custom("studio.start_virtual_cam".to_owned()),
        ),
        "OBSBasic.StopVirtualCam" => (
            "studio.stop_virtual_cam".to_owned(),
            "Stop Virtual Camera".to_owned(),
            HotkeyAction::Custom("studio.stop_virtual_cam".to_owned()),
        ),
        "OBSBasic.EnableStudioMode"
        | "OBSBasic.DisableStudioMode"
        | "OBSBasic.ToggleStudioMode" => (
            "studio.toggle_studio_mode".to_owned(),
            "Toggle Studio Mode".to_owned(),
            HotkeyAction::ToggleStudioMode,
        ),
        "OBSBasic.Transition" => (
            "studio.trigger_transition".to_owned(),
            "Transition".to_owned(),
            HotkeyAction::TriggerTransition,
        ),
        other => (
            other.to_owned(),
            other.to_owned(),
            HotkeyAction::Custom(other.to_owned()),
        ),
    }
}

/// Normalizes an `OBS_KEY_*` identifier to a ROBS key name (e.g. `OBS_KEY_F9` -> `"F9"`,
/// `OBS_KEY_NUMPLUS` -> `"NumpadAdd"`).
fn normalize_obs_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("OBS_KEY_")
        .or_else(|| trimmed.strip_prefix("obs_key_"))
        .unwrap_or(trimmed);
    match stripped.to_ascii_uppercase().as_str() {
        "RETURN" | "ENTER" | "NUMENTER" => "Enter".to_owned(),
        "ESCAPE" | "ESC" => "Escape".to_owned(),
        "SPACE" => "Space".to_owned(),
        "TAB" => "Tab".to_owned(),
        "BACKSPACE" => "Backspace".to_owned(),
        "DELETE" => "Delete".to_owned(),
        "INSERT" => "Insert".to_owned(),
        "HOME" => "Home".to_owned(),
        "END" => "End".to_owned(),
        "PAGEUP" => "PageUp".to_owned(),
        "PAGEDOWN" => "PageDown".to_owned(),
        "UP" => "Up".to_owned(),
        "DOWN" => "Down".to_owned(),
        "LEFT" => "Left".to_owned(),
        "RIGHT" => "Right".to_owned(),
        "NUMPLUS" => "NumpadAdd".to_owned(),
        "NUMMINUS" => "NumpadSubtract".to_owned(),
        "NUMASTERISK" => "NumpadMultiply".to_owned(),
        "NUMSLASH" => "NumpadDivide".to_owned(),
        "NUMPERIOD" | "NUMCOMMA" => "NumpadDecimal".to_owned(),
        "PLUS" => "Plus".to_owned(),
        "MINUS" => "Minus".to_owned(),
        "ASTERISK" => "Asterisk".to_owned(),
        "SLASH" => "Slash".to_owned(),
        "BACKSLASH" => "Backslash".to_owned(),
        "PERIOD" => "Period".to_owned(),
        "COMMA" => "Comma".to_owned(),
        "SEMICOLON" => "Semicolon".to_owned(),
        "APOSTROPHE" => "Quote".to_owned(),
        "EQUAL" => "Equals".to_owned(),
        "BRACKETLEFT" => "OpenBracket".to_owned(),
        "BRACKETRIGHT" => "CloseBracket".to_owned(),
        "ASCIITILDE" | "QUOTELEFT" | "BACKQUOTE" => "Backtick".to_owned(),
        "PAUSE" => "Pause".to_owned(),
        "PRINT" | "PRINTSCREEN" => "PrintScreen".to_owned(),
        "SCROLLLOCK" => "ScrollLock".to_owned(),
        "CAPSLOCK" => "CapsLock".to_owned(),
        "NUMLOCK" => "NumLock".to_owned(),
        "CLEAR" => "Clear".to_owned(),
        "MENU" => "Menu".to_owned(),
        s if s.starts_with("NUM") && s.len() == 4 && s.as_bytes()[3].is_ascii_digit() => {
            format!("Numpad{}", &s[3..])
        }
        other => other.to_owned(),
    }
}

/// Deserialized structure of legacy OBS `service.json`.
#[derive(Debug, Deserialize)]
struct ObsServiceFile {
    #[serde(rename = "type", default)]
    service_type: String,
    #[serde(default)]
    settings: ObsServiceSettings,
}

/// Settings object nested inside legacy OBS `service.json`.
#[derive(Debug, Default, Deserialize)]
struct ObsServiceSettings {
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    bearer_token: Option<String>,
    #[serde(default)]
    bwtest: Option<bool>,
}

/// Reads and applies a legacy OBS `service.json` file to `profile.stream`.
fn import_service_json(path: &Path, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            warnings.push(format!("Could not read service.json: {err}"));
            return;
        }
    };
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: ObsServiceFile = match serde_json::from_str(text) {
        Ok(p) => p,
        Err(err) => {
            warnings.push(format!("Could not parse service.json: {err}"));
            return;
        }
    };

    let stype = parsed.service_type.as_str();
    match stype {
        "rtmp_common" => {
            if let Some(svc) = parsed.settings.service.filter(|s| !s.is_empty()) {
                profile.stream.service = svc;
            }
        }
        "rtmp_custom" => {
            profile.stream.service = parsed
                .settings
                .service
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Custom".to_owned());
        }
        "whip_custom" => {
            profile.stream.service = parsed
                .settings
                .service
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "WHIP".to_owned());
        }
        other if !other.is_empty() => {
            profile.stream.service = parsed
                .settings
                .service
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| other.to_owned());
            warnings.push(format!("Unrecognized service.json type '{other}'"));
        }
        _ => {
            if let Some(svc) = parsed.settings.service.filter(|s| !s.is_empty()) {
                profile.stream.service = svc;
            }
        }
    }

    if let Some(server) = parsed.settings.server {
        profile.stream.server = server;
    }

    if let Some(key) = parsed.settings.key.or(parsed.settings.bearer_token) {
        profile.stream.stream_key = key;
    }

    profile.stream.protocol =
        infer_stream_protocol(stype, &profile.stream.service, &profile.stream.server);

    if parsed.settings.bwtest == Some(true) {
        profile.stream.bandwidth_test = true;
        warnings.push(
            "OBS bandwidth test mode (bwtest=true) was enabled in service.json".to_owned(),
        );
    }
}

/// Reads an optional OBS encoder JSON sidecar (`streamEncoder.json` / `recordEncoder.json`).
fn import_encoder_json(
    path: &Path,
    label: &str,
    profile: &mut ProfileConfig,
    apply_bitrate: bool,
    apply_preset: bool,
    warnings: &mut Vec<String>,
) {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            warnings.push(format!("Could not read {label}: {err}"));
            return;
        }
    };
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("Could not parse {label}: {err}"));
            return;
        }
    };

    if apply_bitrate {
        if let Some(br) = value.get("bitrate").and_then(serde_json::Value::as_u64) {
            if br > 0 && br <= u64::from(u32::MAX) {
                profile.simple_output.video_bitrate_kbps = br as u32;
                profile.advanced_output.bitrate_kbps = br as u32;
            }
        }
    }

    if apply_preset {
        if let Some(preset) = value
            .get("preset2")
            .or_else(|| value.get("preset"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.simple_output.encoder_preset = preset.to_owned();
            profile.advanced_output.preset = preset.to_owned();
        }
    }

    // Populate Advanced Recording encoder settings when reading `recordEncoder.json`
    // (or Advanced Streaming fields when reading `streamEncoder.json`).
    if label == "recordEncoder.json" {
        if let Some(rc) = value
            .get("rate_control")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.advanced_output.rec_rate_control = rc.to_owned();
        }
        if let Some(cq) = value
            .get("cqp")
            .or_else(|| value.get("crf"))
            .and_then(serde_json::Value::as_u64)
        {
            if cq > 0 && cq <= 51 {
                profile.advanced_output.rec_cq_level = cq as u32;
            }
        }
        if let Some(br) = value.get("bitrate").and_then(serde_json::Value::as_u64) {
            if br > 0 && br <= u64::from(u32::MAX) {
                profile.advanced_output.rec_bitrate_kbps = br as u32;
            }
        }
        if let Some(preset) = value
            .get("preset2")
            .or_else(|| value.get("preset"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.advanced_output.rec_preset = preset.to_owned();
        }
        if let Some(prof) = value
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.advanced_output.rec_profile = prof.to_owned();
        }
        if let Some(keyint) = value.get("keyint_sec").and_then(serde_json::Value::as_u64) {
            if keyint <= 60 {
                profile.advanced_output.rec_keyint_sec = keyint as u32;
            }
        }
    } else if label == "streamEncoder.json" {
        if let Some(rc) = value
            .get("rate_control")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.advanced_output.rate_control = rc.to_owned();
        }
        if let Some(prof) = value
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.advanced_output.profile = prof.to_owned();
        }
    }
}

/// Infers the ROBS stream transport protocol from OBS `service.json` metadata.
fn infer_stream_protocol(service_type: &str, service_name: &str, server: &str) -> String {
    let server_lower = server.to_ascii_lowercase();
    let name_upper = service_name.to_ascii_uppercase();

    if service_type.eq_ignore_ascii_case("whip_custom") || name_upper.contains("WHIP") {
        "WHIP".to_owned()
    } else if server_lower.starts_with("rtmps://") || name_upper.contains("RTMPS") {
        "RTMPS".to_owned()
    } else if server_lower.starts_with("srt://") {
        "SRT".to_owned()
    } else if server_lower.starts_with("rist://") {
        "RIST".to_owned()
    } else {
        "RTMP".to_owned()
    }
}

/// Parses OBS `[Video] FPSCommon` strings into `(fps_num, fps_den)`.
fn parse_common_fps(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    match trimmed {
        "10" => Some((10, 1)),
        "20" => Some((20, 1)),
        "24 NTSC" => Some((24_000, 1001)),
        "25 PAL" | "25" => Some((25, 1)),
        "29.97" => Some((30_000, 1001)),
        "30" => Some((30, 1)),
        "48" => Some((48, 1)),
        "50 PAL" | "50" => Some((50, 1)),
        "59.94" => Some((60_000, 1001)),
        "60" => Some((60, 1)),
        "120" => Some((120, 1)),
        other => other
            .parse::<u32>()
            .ok()
            .filter(|&v| v > 0)
            .map(|v| (v, 1)),
    }
}

/// Parses OBS `[Video] ScaleType`.
fn parse_scale_type(raw: &str) -> Option<ScaleType> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "disable" => Some(ScaleType::Disable),
        "point" => Some(ScaleType::Point),
        "bilinear" => Some(ScaleType::Bilinear),
        "bicubic" => Some(ScaleType::Bicubic),
        "lanczos" => Some(ScaleType::Lanczos),
        "area" => Some(ScaleType::Area),
        _ => None,
    }
}

/// Parses OBS `[Video] ColorFormat`.
fn parse_color_format(raw: &str) -> Option<ColorFormat> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NV12" => Some(ColorFormat::Nv12),
        "I420" => Some(ColorFormat::I420),
        "I444" => Some(ColorFormat::I444),
        "RGBA" => Some(ColorFormat::Rgba),
        "BGRA" => Some(ColorFormat::Bgra),
        "P010" => Some(ColorFormat::P010),
        "I010" => Some(ColorFormat::I010),
        "P216" => Some(ColorFormat::P216),
        "P416" => Some(ColorFormat::P416),
        _ => None,
    }
}

/// Parses OBS `[Video] ColorSpace`.
fn parse_color_space(raw: &str) -> Option<ColorSpace> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "601" | "BT601" | "BT.601" => Some(ColorSpace::Bt601),
        "709" | "BT709" | "BT.709" => Some(ColorSpace::Bt709),
        "709EXTENDED" | "BT709EXTENDED" => Some(ColorSpace::Bt709Extended),
        "SRGB" => Some(ColorSpace::Srgb),
        "SCRGB" => Some(ColorSpace::ScRgb),
        "2100PQ" | "BT2100PQ" | "BT.2100PQ" => Some(ColorSpace::Bt2100Pq),
        "2100HLG" | "BT2100HLG" | "BT.2100HLG" => Some(ColorSpace::Bt2100Hlg),
        _ => None,
    }
}

/// Parses OBS `[Video] ColorRange`.
fn parse_color_range(raw: &str) -> Option<ColorRange> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "partial" | "limited" => Some(ColorRange::Partial),
        "full" => Some(ColorRange::Full),
        _ => None,
    }
}

/// Parses OBS `[Audio] ChannelSetup`.
fn parse_speaker_layout(raw: &str) -> Option<SpeakerLayout> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mono" => Some(SpeakerLayout::Mono),
        "stereo" => Some(SpeakerLayout::Stereo),
        "2.1" => Some(SpeakerLayout::Surround2_1),
        "4.0" => Some(SpeakerLayout::Surround4_0),
        "4.1" => Some(SpeakerLayout::Surround4_1),
        "5.1" => Some(SpeakerLayout::Surround5_1),
        "7.1" => Some(SpeakerLayout::Surround7_1),
        _ => None,
    }
}

/// Looks up a raw string value across `primary` (`user.ini`) then `fallback` (`global.ini`).
fn lookup_ini<'a>(
    primary: Option<&'a ObsIni>,
    fallback: Option<&'a ObsIni>,
    section: &str,
    key: &str,
) -> Option<&'a str> {
    primary
        .and_then(|ini| ini.get(section, key))
        .or_else(|| fallback.and_then(|ini| ini.get(section, key)))
}

/// Looks up a boolean across `primary` then `fallback`.
fn lookup_bool(
    primary: Option<&ObsIni>,
    fallback: Option<&ObsIni>,
    section: &str,
    key: &str,
) -> Option<bool> {
    lookup_ini(primary, fallback, section, key).and_then(parse_bool_str)
}

/// Looks up a finite `f64` across `primary` then `fallback`.
fn lookup_f64(
    primary: Option<&ObsIni>,
    fallback: Option<&ObsIni>,
    section: &str,
    key: &str,
) -> Option<f64> {
    lookup_ini(primary, fallback, section, key)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// Looks up an OBS RGB color value across `primary` then `fallback`.
fn lookup_rgb(
    primary: Option<&ObsIni>,
    fallback: Option<&ObsIni>,
    section: &str,
    key: &str,
) -> Option<[u8; 3]> {
    lookup_ini(primary, fallback, section, key).and_then(parse_obs_rgb_color)
}

/// Parses an OBS Studio `[Accessibility]` color token into `[r, g, b]`.
///
/// Supports `#RRGGBB`, `#AARRGGBB`, `0xRRGGBB`, `0xAARRGGBB`, and decimal `u32`
/// (`QRgb` `0xFFRRGGBB` or `0x00RRGGBB` as written by OBS Studio's Qt settings dialog).
fn parse_obs_rgb_color(raw: &str) -> Option<[u8; 3]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(hex) = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("0x"))
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.len() == 6 || hex.len() == 8 {
            let val = u32::from_str_radix(hex, 16).ok()?;
            return Some([
                ((val >> 16) & 0xFF) as u8,
                ((val >> 8) & 0xFF) as u8,
                (val & 0xFF) as u8,
            ]);
        }
        return None;
    }

    let val = trimmed.parse::<u32>().ok()?;
    Some([
        ((val >> 16) & 0xFF) as u8,
        ((val >> 8) & 0xFF) as u8,
        (val & 0xFF) as u8,
    ])
}

/// Parses an OBS `[Accessibility] ColorPreset` value into [`AccessibilityPreset`].
fn parse_accessibility_preset(raw: &str) -> Option<AccessibilityPreset> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "default" => Some(AccessibilityPreset::Default),
        "1" | "colorblind" | "color_blind" | "color-blind" => {
            Some(AccessibilityPreset::ColorBlind)
        }
        "2" | "custom" => Some(AccessibilityPreset::Custom),
        _ => None,
    }
}

/// Parses an OBS `[General] HotkeyFocusType` token into [`HotkeyFocusType`].
fn parse_hotkey_focus_type(raw: &str) -> Option<HotkeyFocusType> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NEVER_DISABLE" | "0" => Some(HotkeyFocusType::NeverDisable),
        "DISABLE_HOTKEYS_IN_FOCUS" | "1" => Some(HotkeyFocusType::DisableInFocus),
        "DISABLE_HOTKEYS_OUT_OF_FOCUS" | "2" => Some(HotkeyFocusType::DisableOutOfFocus),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use uuid::Uuid;

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("robs_migrate_profile_{label}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn import_global_config_merges_global_and_user_ini() {
        let global = ObsIni::parse_str(
            "\u{feff}[Basic]\n\
             Profile=LegacyProfile\n\
             SceneCollection=LegacyScenes\n\
             [BasicWindow]\n\
             StudioMode=true\n\
             StudioPortraitLayout=true\n\
             SnappingEnabled=true\n\
             SnapDistance=15.0\n\
             ScreenSnapping=false\n\
             SourceSnapping=true\n\
             CenterSnapping=false\n\
             PreviewLocked=true\n\
             LockUI=true\n\
             ShowSourceIcons=false\n\
             ShowContextToolbars=false\n\
             ShowStatusBar=false\n\
             [General]\n\
             ConfirmOnExit=false\n\
             WarnBeforeStartingStream=true\n\
             WarnBeforeStoppingStream=true\n\
             WarnBeforeStoppingRecord=true\n",
        );

        let user = ObsIni::parse_str(
            "[Basic]\n\
             Profile=Twitch 1440p\n\
             [BasicWindow]\n\
             SnapDistance=8.5\n\
             ShowStatusBar=true\n",
        );

        // User INI overrides overlapping keys while preserving global.ini values.
        let cfg = import_global_config(Some(&global), Some(&user));
        assert_eq!(cfg.active_profile, "Twitch 1440p");
        assert_eq!(cfg.active_collection, "LegacyScenes");
        assert!(cfg.ui.studio_mode);
        assert!(cfg.ui.studio_portrait_layout);
        assert!(cfg.ui.snap.enabled);
        assert!((cfg.ui.snap.distance_px - 8.5).abs() < 1e-6);
        assert!(!cfg.ui.snap.snap_screen_edges);
        assert!(cfg.ui.snap.snap_sources);
        assert!(!cfg.ui.snap.snap_center);
        assert!(cfg.ui.preview_locked);
        assert!(cfg.ui.docks_locked);
        assert!(!cfg.ui.show_source_icons);
        assert!(!cfg.ui.show_context_bar);
        assert!(cfg.ui.show_status_bar);
        assert!(!cfg.confirm_on_exit);
        assert!(cfg.confirm_stream_start);
        assert!(cfg.confirm_stream_stop);
        assert!(cfg.confirm_record_stop);

        // Passing None/None returns default GlobalConfig.
        assert_eq!(import_global_config(None, None), GlobalConfig::default());
    }

    #[test]
    fn import_profile_simple_mode_service_and_hotkeys() {
        let dir = unique_temp_dir("simple");

        let basic_ini = "\u{feff}[General]\r\n\
            Name=Twitch Main\r\n\
            [Video]\r\n\
            BaseCX=2560\r\n\
            BaseCY=1440\r\n\
            OutputCX=1920\r\n\
            OutputCY=1080\r\n\
            FPSType=0\r\n\
            FPSCommon=59.94\r\n\
            ScaleType=lanczos\r\n\
            ColorFormat=P010\r\n\
            ColorSpace=2100PQ\r\n\
            ColorRange=Full\r\n\
            SdrWhiteLevel=250\r\n\
            HdrNominalPeakLevel=1500\r\n\
            [Audio]\r\n\
            SampleRate=44100\r\n\
            ChannelSetup=5.1\r\n\
            [Output]\r\n\
            Mode=Simple\r\n\
            DelayEnable=true\r\n\
            DelaySec=45\r\n\
            Reconnect=true\r\n\
            RetryDelay=5\r\n\
            MaxRetries=10\r\n\
            LowLatencyEnable=true\r\n\
            [SimpleOutput]\r\n\
            VBitrate=8000\r\n\
            ABitrate=320\r\n\
            StreamEncoder=nvenc_h264\r\n\
            Preset=p5\r\n\
            FilePath=D:/Videos/OBS\r\n\
            RecFormat=mkv\r\n\
            RecFormat2=hybrid_mp4\r\n\
            RecQuality=HQ\r\n\
            RecRB=true\r\n\
            RecRBTime=60\r\n\
            RecRBSize=1024\r\n\
            [Hotkeys]\r\n\
            OBSBasic.StartStreaming={\"bindings\":[{\"key\":\"OBS_KEY_F9\",\"control\":true}]}\r\n\
            OBSBasic.StopStreaming={\"bindings\":[{\"key\":\"OBS_KEY_F9\",\"control\":true,\"shift\":true}]}\r\n\
            ReplayBuffer.Save={\"bindings\":[{\"key\":\"OBS_KEY_NUM0\",\"alt\":true}]}\r\n\
            OBSBasic.Transition={\"bindings\":[{\"key\":\"OBS_KEY_SPACE\"}]}\r\n\
            OBSBasic.Screenshot={\"bindings\":[{\"key\":\"OBS_KEY_F12\",\"command\":true}]}\r\n\
            OBSBasic.Unbound={\"bindings\":[]}\r\n";

        let service_json = r#"{
            "type": "rtmp_common",
            "settings": {
                "service": "Twitch",
                "server": "rtmp://live.twitch.tv/app",
                "key": "live_12345_secret=key",
                "bwtest": false
            }
        }"#;

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        fs::write(dir.join("service.json"), service_json).unwrap();

        let imported = import_profile_dir(&dir).expect("import profile");
        assert!(
            imported.warnings.is_empty(),
            "unexpected warnings: {:?}",
            imported.warnings
        );

        let p = &imported.profile;
        assert_eq!(p.name, "Twitch Main");

        assert_eq!(p.video.base_width, 2560);
        assert_eq!(p.video.base_height, 1440);
        assert_eq!(p.video.output_width, 1920);
        assert_eq!(p.video.output_height, 1080);
        assert_eq!(p.video.fps_num, 60_000);
        assert_eq!(p.video.fps_den, 1001);
        assert_eq!(p.video.scale_type, ScaleType::Lanczos);
        assert_eq!(p.video.color_format, ColorFormat::P010);
        assert_eq!(p.video.color_space, ColorSpace::Bt2100Pq);
        assert_eq!(p.video.color_range, ColorRange::Full);
        assert!((p.video.sdr_white_level - 250.0).abs() < 1e-6);
        assert!((p.video.hdr_nominal_peak_level - 1500.0).abs() < 1e-6);
        assert!(p.video.validate().is_ok());

        assert_eq!(p.audio.sample_rate, 44_100);
        assert_eq!(p.audio.speakers, SpeakerLayout::Surround5_1);

        assert_eq!(p.output_mode, OutputMode::Simple);
        assert!(p.network.stream_delay_enabled);
        assert_eq!(p.network.stream_delay_secs, 45);
        assert!(p.network.auto_reconnect);
        assert_eq!(p.network.reconnect_retry_delay_secs, 5);
        assert_eq!(p.network.reconnect_max_retries, 10);
        assert!(p.network.low_latency_mode);

        assert_eq!(p.simple_output.video_bitrate_kbps, 8000);
        assert_eq!(p.simple_output.audio_bitrate_kbps, 320);
        assert_eq!(p.simple_output.video_encoder, "nvenc_h264");
        assert_eq!(p.simple_output.encoder_preset, "p5");
        assert_eq!(p.simple_output.recording_path, "D:/Videos/OBS");
        assert_eq!(p.simple_output.recording_format, "hybrid_mp4");
        assert_eq!(p.simple_output.recording_quality, "HQ");
        assert!(p.simple_output.replay_buffer_enabled);
        assert_eq!(p.simple_output.replay_buffer_secs, 60);
        assert_eq!(p.simple_output.replay_buffer_max_mb, 1024);

        assert_eq!(p.stream.service, "Twitch");
        assert_eq!(p.stream.server, "rtmp://live.twitch.tv/app");
        assert_eq!(p.stream.stream_key, "live_12345_secret=key");
        assert_eq!(p.stream.protocol, "RTMP");

        // Hotkeys
        let start_stream = KeyCombination::new(
            "F9",
            KeyModifiers {
                ctrl: true,
                ..KeyModifiers::NONE
            },
        );
        assert_eq!(
            p.hotkeys.match_combo(&start_stream),
            vec![&HotkeyAction::StartStreaming]
        );

        let save_replay = KeyCombination::new(
            "Numpad0",
            KeyModifiers {
                alt: true,
                ..KeyModifiers::NONE
            },
        );
        assert_eq!(
            p.hotkeys.match_combo(&save_replay),
            vec![&HotkeyAction::SaveReplayBuffer]
        );

        let transition = KeyCombination::key_only("Space");
        assert_eq!(
            p.hotkeys.match_combo(&transition),
            vec![&HotkeyAction::TriggerTransition]
        );

        let screenshot = KeyCombination::new(
            "F12",
            KeyModifiers {
                meta: true,
                ..KeyModifiers::NONE
            },
        );
        assert_eq!(
            p.hotkeys.match_combo(&screenshot),
            vec![&HotkeyAction::Custom("OBSBasic.Screenshot".to_owned())]
        );
        assert!(p.hotkeys.get("OBSBasic.Unbound").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_profile_advanced_mode_tracks_encoders_and_whip_service() {
        let dir = unique_temp_dir("advanced");

        let basic_ini = "[General]\n\
            Name=Studio Advanced\n\
            [Video]\n\
            BaseCX=1920\n\
            BaseCY=1080\n\
            FPSType=2\n\
            FPSNum=120000\n\
            FPSDen=1001\n\
            ScaleType=area\n\
            ColorFormat=I444\n\
            ColorSpace=sRGB\n\
            ColorRange=Partial\n\
            [Audio]\n\
            SampleRate=48000\n\
            ChannelSetup=7.1\n\
            [Output]\n\
            Mode=Advanced\n\
            [AdvOut]\n\
            TrackIndex=2\n\
            RecTracks=15\n\
            Track1Bitrate=320\n\
            Track2Bitrate=256\n\
            Track3Bitrate=192\n\
            Track4Bitrate=160\n\
            Track5Bitrate=128\n\
            Track6Bitrate=96\n\
            Track1Name=Stream Mix\n\
            Track2Name=Microphone\n\
            Track3Name=Game Audio\n\
            Track4Name=Discord\n\
            Track5Name=Music\n\
            Track6Name=Alerts\n\
            RecFilePath=E:/Recordings\n\
            RecFormat2=mkv\n\
            RecSplitFileTime=30\n\
            RecSplitFileSize=4096\n\
            ApplyServiceSettings=false\n";

        let service_json = r#"{
            "type": "whip_custom",
            "settings": {
                "server": "https://ingest.example.com/whip",
                "bearer_token": "whip_tok_987",
                "bwtest": true
            }
        }"#;

        let stream_encoder_json = r#"{
            "bitrate": 9500,
            "preset2": "p6",
            "rate_control": "CBR"
        }"#;

        let record_encoder_json = r#"{
            "cqp": 18,
            "preset": "p7"
        }"#;

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        fs::write(dir.join("service.json"), service_json).unwrap();
        fs::write(dir.join("streamEncoder.json"), stream_encoder_json).unwrap();
        fs::write(dir.join("recordEncoder.json"), record_encoder_json).unwrap();

        let imported = import_profile_dir(&dir).expect("import advanced profile");
        assert_eq!(imported.warnings.len(), 1);
        assert!(imported.warnings[0].contains("bwtest"));

        let p = &imported.profile;
        assert_eq!(p.output_mode, OutputMode::Advanced);
        assert_eq!(p.video.output_width, 1920);
        assert_eq!(p.video.output_height, 1080);
        assert_eq!(p.video.fps_num, 120_000);
        assert_eq!(p.video.fps_den, 1001);
        assert_eq!(p.video.scale_type, ScaleType::Area);
        assert_eq!(p.video.color_format, ColorFormat::I444);
        assert_eq!(p.video.color_space, ColorSpace::Srgb);
        assert_eq!(p.audio.speakers, SpeakerLayout::Surround7_1);

        assert_eq!(p.advanced_output.stream_track, 2);
        assert_eq!(p.advanced_output.record_tracks_mask, 0b0000_1111);
        assert_eq!(p.advanced_output.track_bitrates, [320, 256, 192, 160, 128, 96]);
        assert_eq!(p.advanced_output.track_names[0], "Stream Mix");
        assert_eq!(p.advanced_output.track_names[1], "Microphone");
        assert_eq!(p.advanced_output.track_names[5], "Alerts");
        assert_eq!(p.advanced_output.record_path, "E:/Recordings");
        assert_eq!(p.advanced_output.record_format, "mkv");
        assert_eq!(p.advanced_output.split_time_secs, Some(1800));
        assert_eq!(p.advanced_output.split_size_mb, Some(4096));

        // Encoder sidecar applied in Advanced mode
        assert_eq!(p.simple_output.video_bitrate_kbps, 9500);
        assert_eq!(p.simple_output.encoder_preset, "p6");

        // WHIP service + ApplyServiceSettings=false
        assert_eq!(p.stream.service, "WHIP");
        assert_eq!(p.stream.server, "https://ingest.example.com/whip");
        assert_eq!(p.stream.stream_key, "whip_tok_987");
        assert_eq!(p.stream.protocol, "WHIP");
        assert!(p.stream.ignore_service_recommendations);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fps_common_and_integer_and_enum_parsers_cover_all_variants() {
        assert_eq!(parse_common_fps("29.97"), Some((30_000, 1001)));
        assert_eq!(parse_common_fps("59.94"), Some((60_000, 1001)));
        assert_eq!(parse_common_fps("24 NTSC"), Some((24_000, 1001)));
        assert_eq!(parse_common_fps("30"), Some((30, 1)));
        assert_eq!(parse_common_fps("60"), Some((60, 1)));
        assert_eq!(parse_common_fps("120"), Some((120, 1)));
        assert_eq!(parse_common_fps("invalid"), None);

        assert_eq!(parse_scale_type("bilinear"), Some(ScaleType::Bilinear));
        assert_eq!(parse_scale_type("bicubic"), Some(ScaleType::Bicubic));
        assert_eq!(parse_scale_type("lanczos"), Some(ScaleType::Lanczos));
        assert_eq!(parse_scale_type("area"), Some(ScaleType::Area));

        assert_eq!(parse_color_format("NV12"), Some(ColorFormat::Nv12));
        assert_eq!(parse_color_format("I420"), Some(ColorFormat::I420));
        assert_eq!(parse_color_format("I444"), Some(ColorFormat::I444));
        assert_eq!(parse_color_format("RGBA"), Some(ColorFormat::Rgba));
        assert_eq!(parse_color_format("BGRA"), Some(ColorFormat::Bgra));
        assert_eq!(parse_color_format("P010"), Some(ColorFormat::P010));
        assert_eq!(parse_color_format("I010"), Some(ColorFormat::I010));
        assert_eq!(parse_color_format("P216"), Some(ColorFormat::P216));
        assert_eq!(parse_color_format("P416"), Some(ColorFormat::P416));

        assert_eq!(parse_color_space("601"), Some(ColorSpace::Bt601));
        assert_eq!(parse_color_space("709"), Some(ColorSpace::Bt709));
        assert_eq!(parse_color_space("sRGB"), Some(ColorSpace::Srgb));
        assert_eq!(parse_color_space("2100PQ"), Some(ColorSpace::Bt2100Pq));
        assert_eq!(parse_color_space("2100HLG"), Some(ColorSpace::Bt2100Hlg));

        assert_eq!(parse_color_range("Partial"), Some(ColorRange::Partial));
        assert_eq!(parse_color_range("Full"), Some(ColorRange::Full));

        assert_eq!(parse_speaker_layout("Mono"), Some(SpeakerLayout::Mono));
        assert_eq!(parse_speaker_layout("Stereo"), Some(SpeakerLayout::Stereo));
        assert_eq!(parse_speaker_layout("2.1"), Some(SpeakerLayout::Surround2_1));
        assert_eq!(parse_speaker_layout("4.0"), Some(SpeakerLayout::Surround4_0));
        assert_eq!(parse_speaker_layout("4.1"), Some(SpeakerLayout::Surround4_1));
        assert_eq!(parse_speaker_layout("5.1"), Some(SpeakerLayout::Surround5_1));
        assert_eq!(parse_speaker_layout("7.1"), Some(SpeakerLayout::Surround7_1));
    }

    #[test]
    fn warns_gracefully_on_unknown_values_and_corrupt_sidecars() {
        let dir = unique_temp_dir("warnings");
        let basic_ini = "[Video]\n\
            FPSType=1\n\
            FPSInt=144\n\
            ScaleType=magic_upscale\n\
            ColorFormat=UNKNOWN\n\
            ColorSpace=999\n\
            ColorRange=Wide\n\
            [Audio]\n\
            ChannelSetup=9.2\n\
            [Hotkeys]\n\
            OBSBasic.StartRecording={not valid json\n";

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        fs::write(dir.join("service.json"), "{corrupt").unwrap();
        fs::write(dir.join("streamEncoder.json"), "{corrupt").unwrap();

        let imported = import_profile_dir(&dir).expect("non-fatal warnings");
        assert_eq!(imported.profile.video.fps_num, 144);
        assert_eq!(imported.profile.video.fps_den, 1);
        assert!(imported.warnings.len() >= 7);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_when_basic_ini_is_missing() {
        let dir = unique_temp_dir("missing_ini");
        let res = import_profile_dir(&dir);
        assert!(matches!(res, Err(MigrateError::NotFound(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Real Qt 6 `QMainWindow::saveState()` Base64 payload exported by OBS Studio
    /// (Left: `sourcesDock` + hidden third-party docks; Right: hidden third-party docks;
    /// Bottom: floating hidden `statsDock`, `scenesDock`, hidden third-party dock, `mixerDock`,
    /// `transitionsDock`, `controlsDock`).
    const SAMPLE_OBS_DOCK_STATE_B64: &str = "AAAA/wAAAAD9AAAAAwAAAAAAAAFYAAAClfwCAAAAA/sAAAAWAHMAbwB1AHIAYwBlAHMARABvAGMAawEAAAAbAAAClQAAAIwA////+wAAAAwAeQB0AEMAaABhAHQAAAAAHQAAATsAAAAAAAAAAPsAAABIAHMAdAByAGUAYQBtAGUAbABlAG0AZQBuAHQAcwBfAG8AYgBzAGwAaQB2AGUAXwBhAGMAdABpAHYAaQB0AHkAXwBmAGUAZQBkAAAAAB0AAAIPAAAAAAAAAAAAAAABAAABkAAAAg/8AgAAAAP7AAAARABzAHQAcgBlAGEAbQBlAGwAZQBtAGUAbgB0AHMAXwBvAGIAcwBsAGkAdgBlAF8AYwBoAGEAdABfAHQAdwBpAHQAYwBoAAAAAB0AAAIPAAAAAAAAAAD7AAAALgB5AG8AdQB0AHUAYgBlAEwAaQB2AGUAQwBvAG4AdAByAG8AbABQAGEAbgBlAGwAAAAAGAAAAdoAAAEsAP////sAAABIAHMAdAByAGUAYQBtAGUAbABlAG0AZQBuAHQAcwBfAG8AYgBzAGwAaQB2AGUAXwBtAGUAZABpAGEAXwByAGUAcQB1AGUAcwB0AAAAAjYAAAA6AAAAAAAAAAAAAAADAAAHgAAAARv8AQAAAAb7AAAAEgBzAHQAYQB0AHMARABvAGMAawIAAAHjAAADMQAAAzMAAADt+wAAABQAcwBjAGUAbgBlAHMARABvAGMAawEAAAAAAAAA5QAAAJgA////+wAAAFoAcwB0AHIAZQBhAG0AZQBsAGUAbQBlAG4AdABzAF8AbwBiAHMAbABpAHYAZQBfAHcAaQBkAGcAZQB0AHMAXwBjAG8AbgB0AHIAbwBsAF8AYwBlAG4AdABlAHIAAAABMQAAAV4AAAAAAAAAAPsAAAASAG0AaQB4AGUAcgBEAG8AYwBrAQAAAOkAAAFBAAAAtgD////7AAAAHgB0AHIAYQBuAHMAaQB0AGkAbwBuAHMARABvAGMAawEAAAIuAAADZAAAAIIA////+wAAABgAYwBvAG4AdAByAG8AbABzAEQAbwBjAGsBAAAFlgAAAeoAAAE4AP///wAABiQAAAKVAAAABAAAAAQAAAAIAAAACPwAAAAA";

    /// Helper to encode bytes into standard RFC 4648 Base64 for synthetic Qt DockState tests.
    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    /// Helper to append a Qt `QString` (u32 byte length + UTF-16BE) to a synthetic binary stream.
    fn push_qstring(buf: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        buf.extend_from_slice(&((units.len() * 2) as u32).to_be_bytes());
        for u in units {
            buf.extend_from_slice(&u.to_be_bytes());
        }
    }

    #[test]
    fn parse_real_obs_qt6_dock_state_layout() {
        let layout = parse_obs_dock_state_base64(SAMPLE_OBS_DOCK_STATE_B64)
            .expect("parse real OBS DockState");

        assert!((layout.left_width - 344.0).abs() < 1e-3);
        assert!((layout.right_width - 280.0).abs() < 1e-3);
        assert!((layout.top_height - 200.0).abs() < 1e-3);
        assert!((layout.bottom_height - 283.0).abs() < 1e-3);

        // Sources docked on Left
        let left: Vec<&DockPlacement> = layout
            .placements
            .iter()
            .filter(|p| p.area == DockAreaPosition::Left)
            .collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].kind, "sources");
        assert!(left[0].visible);
        assert_eq!(left[0].order, 0);
        assert!((left[0].size_px - 661.0).abs() < 1e-3);

        // Bottom row: scenes, mixer, transitions, controls in exact left-to-right order
        let bottom: Vec<&DockPlacement> = layout
            .placements
            .iter()
            .filter(|p| p.area == DockAreaPosition::Bottom)
            .collect();
        assert_eq!(bottom.len(), 4);
        assert_eq!(
            bottom.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>(),
            vec!["scenes", "mixer", "transitions", "controls"]
        );
        assert_eq!(
            bottom.iter().map(|p| p.order).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(bottom.iter().all(|p| p.visible));
        assert!((bottom[0].size_px - 229.0).abs() < 1e-3);
        assert!((bottom[1].size_px - 321.0).abs() < 1e-3);
        assert!((bottom[2].size_px - 868.0).abs() < 1e-3);
        assert!((bottom[3].size_px - 490.0).abs() < 1e-3);

        // Stats floating and hidden
        let floating: Vec<&DockPlacement> = layout
            .placements
            .iter()
            .filter(|p| p.area == DockAreaPosition::Floating)
            .collect();
        assert_eq!(floating.len(), 1);
        assert_eq!(floating[0].kind, "stats");
        assert!(!floating[0].visible);
        assert_eq!(floating[0].order, 0);
    }

    #[test]
    fn parse_synthetic_nested_and_tabbed_dock_state_sorts_by_position_and_clamps_sizes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&QT_MAINWINDOW_STATE_MAGIC.to_be_bytes());
        raw.extend_from_slice(&0u32.to_be_bytes()); // version
        raw.push(QT_DOCK_STATE_MARKER);
        raw.extend_from_slice(&2u32.to_be_bytes()); // 2 areas: Top + Right

        // Area 1: Top (pos=2), huge height=900 (should clamp to 520.0)
        raw.extend_from_slice(&2u32.to_be_bytes());
        raw.extend_from_slice(&1920u32.to_be_bytes());
        raw.extend_from_slice(&900u32.to_be_bytes());
        raw.push(QT_SEQUENCE_MARKER);
        raw.push(1u8); // Horizontal
        raw.extend_from_slice(&2u32.to_be_bytes());
        // Place controlsDock at pos=500 BEFORE scenesDock at pos=10 to verify sorting by `pos`
        raw.push(QT_WIDGET_MARKER);
        push_qstring(&mut raw, "controlsDock");
        raw.push(QT_DOCK_FLAG_VISIBLE);
        raw.extend_from_slice(&500i32.to_be_bytes());
        raw.extend_from_slice(&300i32.to_be_bytes());
        raw.extend_from_slice(&100i32.to_be_bytes());
        raw.extend_from_slice(&0x00FF_FFFFi32.to_be_bytes());

        raw.push(QT_WIDGET_MARKER);
        push_qstring(&mut raw, "scenesDock");
        raw.push(QT_DOCK_FLAG_VISIBLE);
        raw.extend_from_slice(&10i32.to_be_bytes());
        raw.extend_from_slice(&240i32.to_be_bytes());
        raw.extend_from_slice(&100i32.to_be_bytes());
        raw.extend_from_slice(&0x00FF_FFFFi32.to_be_bytes());

        // Area 2: Right (pos=1), tiny width=50 (should clamp to 180.0), tabbed group
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.extend_from_slice(&50u32.to_be_bytes());
        raw.extend_from_slice(&700u32.to_be_bytes());
        raw.push(QT_TAB_MARKER);
        raw.push(2u8); // Vertical
        raw.extend_from_slice(&2u32.to_be_bytes()); // 2 items
        raw.extend_from_slice(&0u32.to_be_bytes()); // active tab index
        raw.push(QT_WIDGET_MARKER);
        push_qstring(&mut raw, "mixerDock");
        raw.push(QT_DOCK_FLAG_VISIBLE);
        raw.extend_from_slice(&0i32.to_be_bytes());
        raw.extend_from_slice(&400i32.to_be_bytes());
        raw.extend_from_slice(&100i32.to_be_bytes());
        raw.extend_from_slice(&0x00FF_FFFFi32.to_be_bytes());

        raw.push(QT_WIDGET_MARKER);
        push_qstring(&mut raw, "customBrowserDock");
        raw.push(QT_DOCK_FLAG_VISIBLE);
        raw.extend_from_slice(&0i32.to_be_bytes());
        raw.extend_from_slice(&400i32.to_be_bytes());
        raw.extend_from_slice(&100i32.to_be_bytes());
        raw.extend_from_slice(&0x00FF_FFFFi32.to_be_bytes());

        let b64 = encode_base64(&raw);
        let layout = parse_obs_dock_state_base64(&b64).expect("parse synthetic layout");

        assert!((layout.top_height - 520.0).abs() < 1e-3);
        assert!((layout.right_width - 180.0).abs() < 1e-3);

        let top: Vec<&DockPlacement> = layout
            .placements
            .iter()
            .filter(|p| p.area == DockAreaPosition::Top)
            .collect();
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].kind, "scenes");
        assert_eq!(top[0].order, 0);
        assert_eq!(top[1].kind, "controls");
        assert_eq!(top[1].order, 1);

        let right: Vec<&DockPlacement> = layout
            .placements
            .iter()
            .filter(|p| p.area == DockAreaPosition::Right)
            .collect();
        assert_eq!(right.len(), 1);
        assert_eq!(right[0].kind, "mixer");
        assert_eq!(right[0].order, 0);
    }

    #[test]
    fn parse_obs_dock_state_rejects_invalid_inputs() {
        assert!(parse_obs_dock_state_base64("").is_none());
        assert!(parse_obs_dock_state_base64("!!!not-base64!!!").is_none());
        // Valid base64 but wrong magic header
        assert!(parse_obs_dock_state_base64("AAAAAAAAAAAAAAAAAAAAAA==").is_none());
    }

    #[test]
    fn import_global_config_parses_dock_state_and_vertical_mixer() {
        let user_ini_text = format!(
            "[BasicWindow]\n\
             VerticalVolControl=true\n\
             DocksLocked=true\n\
             DockState={SAMPLE_OBS_DOCK_STATE_B64}\n"
        );
        let user = ObsIni::parse_str(&user_ini_text);
        let cfg = import_global_config(None, Some(&user));

        assert!(cfg.ui.mixer_vertical);
        assert!(cfg.ui.docks_locked);
        assert_eq!(cfg.ui.dock_layout.placements.len(), 6);
        assert!((cfg.ui.dock_layout.left_width - 344.0).abs() < 1e-3);

        // Absent VerticalVolControl defaults to horizontal (false).
        let minimal = ObsIni::parse_str("[BasicWindow]\nShowStatusBar=true\n");
        let min_cfg = import_global_config(Some(&minimal), None);
        assert!(!min_cfg.ui.mixer_vertical);
        assert!(min_cfg.ui.dock_layout.placements.is_empty());

        // Helper `load_obs_ui_layout_from_dir` reads both DockState and VerticalVolControl.
        let dir = unique_temp_dir("ui_layout_dir");
        fs::write(dir.join("user.ini"), &user_ini_text).unwrap();
        let (loaded_layout, loaded_vertical) =
            load_obs_ui_layout_from_dir(&dir).expect("load ui layout from dir");
        assert!(loaded_vertical);
        assert_eq!(loaded_layout, cfg.ui.dock_layout);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_obs32_accessibility_global_and_profile_fields() {
        let user_ini = ObsIni::parse_str(
            "[BasicWindow]\n\
             SideDocks=true\n\
             RecordWhenStreaming=true\n\
             KeepRecordingWhenStreamStops=true\n\
             StudioModeLabels=false\n\
             [Accessibility]\n\
             OverrideColors=true\n\
             ColorPreset=2\n\
             MixerGreen=#112233\n\
             MixerYellow=#FF445566\n\
             MixerRed=0x778899\n\
             MixerGreenActive=4281848391\n\
             MixerYellowActive=15052580\n\
             MixerRedActive=#E33B57\n",
        );

        let global = import_global_config(None, Some(&user_ini));
        assert!(global.ui.side_docks);
        assert!(global.record_when_streaming);
        assert!(global.keep_recording_when_stream_stops);
        assert!(!global.studio_mode_labels);
        assert!(global.accessibility.override_colors);
        assert_eq!(global.accessibility.preset, AccessibilityPreset::Custom);
        assert_eq!(global.accessibility.mixer_green, [0x11, 0x22, 0x33]);
        assert_eq!(global.accessibility.mixer_yellow, [0x44, 0x55, 0x66]);
        assert_eq!(global.accessibility.mixer_red, [0x77, 0x88, 0x99]);
        // 4281848391 == 0xFF37D247
        assert_eq!(global.accessibility.mixer_green_active, [0x37, 0xD2, 0x47]);
        // 15052580 == 0x00E5AF24
        assert_eq!(global.accessibility.mixer_yellow_active, [0xE5, 0xAF, 0x24]);
        assert_eq!(global.accessibility.mixer_red_active, [0xE3, 0x3B, 0x57]);

        let dir = unique_temp_dir("obs32_profile_fields");
        let basic_ini = "[General]\n\
            Name=OBS 32 Full\n\
            [Video]\n\
            FPSType=1\n\
            FPSInt=60\n\
            ColorFormat=P416\n\
            [Output]\n\
            FilenameFormatting=%CCYY-%MM-%DD_%hh-%mm-%ss\n\
            AutoRemux=true\n\
            BindIP=10.0.0.5\n\
            NewSocketLoopEnable=true\n\
            DelayPreserve=false\n";
        fs::write(dir.join("basic.ini"), basic_ini).unwrap();

        let imported = import_profile_dir(&dir).expect("import obs32 profile");
        assert!(imported.warnings.is_empty());
        let p = &imported.profile;
        assert_eq!(p.video.fps_type, FpsType::Integer);
        assert_eq!(p.video.color_format, ColorFormat::P416);
        assert_eq!(
            p.advanced_output.filename_formatting,
            "%CCYY-%MM-%DD_%hh-%mm-%ss"
        );
        assert!(p.advanced_output.auto_remux_mp4);
        assert_eq!(p.network.bind_ip, "10.0.0.5");
        assert!(p.network.new_socket_loop_enabled);
        assert!(!p.network.stream_delay_preserve);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_obs_recording_pause_numpad_and_all_basic_hotkeys() {
        let dir = unique_temp_dir("obs_hotkeys_complete");
        let basic_ini = "[General]\n\
            Name=Gaming Profile\n\
            [Hotkeys]\n\
            OBSBasic.StartRecording={\"bindings\":[{\"key\":\"OBS_KEY_NUMPLUS\"}]}\n\
            OBSBasic.StopRecording={\"bindings\":[{\"key\":\"OBS_KEY_NUMPLUS\"}]}\n\
            OBSBasic.PauseRecording={\"bindings\":[{\"key\":\"OBS_KEY_NUMMINUS\"}]}\n\
            OBSBasic.UnpauseRecording={\"bindings\":[{\"key\":\"OBS_KEY_NUMMINUS\"}]}\n\
            OBSBasic.StartReplayBuffer={\"bindings\":[{\"key\":\"OBS_KEY_NUMASTERISK\"}]}\n\
            OBSBasic.StopReplayBuffer={\"bindings\":[{\"key\":\"OBS_KEY_NUMSLASH\"}]}\n\
            OBSBasic.SaveReplayBuffer={\"bindings\":[{\"key\":\"OBS_KEY_NUMPERIOD\"}]}\n\
            OBSBasic.StartVirtualCam={\"bindings\":[{\"key\":\"OBS_KEY_F13\",\"ctrl\":true}]}\n\
            OBSBasic.StopVirtualCam={\"bindings\":[{\"key\":\"OBS_KEY_F24\",\"alt\":true}]}\n\
            OBSBasic.EnableStudioMode={\"bindings\":[{\"key\":\"OBS_KEY_PLUS\"}]}\n\
            OBSBasic.DisableStudioMode={\"bindings\":[{\"key\":\"OBS_KEY_MINUS\"}]}\n";

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        let imported = import_profile_dir(&dir).expect("import hotkey profile");
        assert!(
            imported.warnings.is_empty(),
            "unexpected warnings: {:?}",
            imported.warnings
        );

        let reg = &imported.profile.hotkeys;

        // Recording start/stop both bound to NumpadAdd (OBS_KEY_NUMPLUS).
        let num_add = KeyCombination::key_only("NumpadAdd");
        let rec_start = reg
            .get("studio.start_recording")
            .expect("start_recording binding");
        assert_eq!(rec_start.action, HotkeyAction::StartRecording);
        assert_eq!(rec_start.combos, vec![num_add.clone()]);

        let rec_stop = reg
            .get("studio.stop_recording")
            .expect("stop_recording binding");
        assert_eq!(rec_stop.action, HotkeyAction::StopRecording);
        assert_eq!(rec_stop.combos, vec![num_add.clone()]);

        let add_matches = reg.match_combo(&num_add);
        assert_eq!(add_matches.len(), 2);
        assert!(add_matches.contains(&&HotkeyAction::StartRecording));
        assert!(add_matches.contains(&&HotkeyAction::StopRecording));

        // Recording pause/unpause separately registered & both bound to NumpadSubtract (OBS_KEY_NUMMINUS).
        let num_sub = KeyCombination::key_only("NumpadSubtract");
        let rec_pause = reg
            .get("studio.pause_recording")
            .expect("pause_recording binding");
        assert_eq!(rec_pause.action, HotkeyAction::PauseRecording);
        assert_eq!(rec_pause.combos, vec![num_sub.clone()]);

        let rec_unpause = reg
            .get("studio.unpause_recording")
            .expect("unpause_recording binding");
        assert_eq!(rec_unpause.action, HotkeyAction::UnpauseRecording);
        assert_eq!(rec_unpause.combos, vec![num_sub.clone()]);

        let sub_matches = reg.match_combo(&num_sub);
        assert_eq!(sub_matches.len(), 2);
        assert!(sub_matches.contains(&&HotkeyAction::PauseRecording));
        assert!(sub_matches.contains(&&HotkeyAction::UnpauseRecording));

        // Replay buffer + Virtual cam + Studio mode + OEM Plus/Minus + Numpad operators.
        assert_eq!(
            reg.get("studio.start_replay_buffer")
                .expect("start replay")
                .combos,
            vec![KeyCombination::key_only("NumpadMultiply")]
        );
        assert_eq!(
            reg.get("studio.stop_replay_buffer")
                .expect("stop replay")
                .combos,
            vec![KeyCombination::key_only("NumpadDivide")]
        );
        assert_eq!(
            reg.get("studio.save_replay_buffer")
                .expect("save replay")
                .combos,
            vec![KeyCombination::key_only("NumpadDecimal")]
        );
        assert_eq!(
            reg.get("studio.start_virtual_cam")
                .expect("start vcam")
                .combos,
            vec![KeyCombination::new(
                "F13",
                KeyModifiers {
                    ctrl: true,
                    ..KeyModifiers::NONE
                }
            )]
        );
        assert_eq!(
            reg.get("studio.stop_virtual_cam")
                .expect("stop vcam")
                .combos,
            vec![KeyCombination::new(
                "F24",
                KeyModifiers {
                    alt: true,
                    ..KeyModifiers::NONE
                }
            )]
        );
        let studio_mode = reg
            .get("studio.toggle_studio_mode")
            .expect("toggle_studio_mode binding");
        assert_eq!(studio_mode.action, HotkeyAction::ToggleStudioMode);
        assert_eq!(studio_mode.combos.len(), 2);
        assert!(studio_mode.combos.contains(&KeyCombination::key_only("Plus")));
        assert!(studio_mode.combos.contains(&KeyCombination::key_only("Minus")));

        // Verify all numpad digits & key normalization helpers directly.
        for d in 0..=9 {
            assert_eq!(
                normalize_obs_key(&format!("OBS_KEY_NUM{d}")),
                format!("Numpad{d}")
            );
        }
        assert_eq!(normalize_obs_key("OBS_KEY_NUMPLUS"), "NumpadAdd");
        assert_eq!(normalize_obs_key("OBS_KEY_NUMMINUS"), "NumpadSubtract");
        assert_eq!(normalize_obs_key("OBS_KEY_NUMASTERISK"), "NumpadMultiply");
        assert_eq!(normalize_obs_key("OBS_KEY_NUMSLASH"), "NumpadDivide");
        assert_eq!(normalize_obs_key("OBS_KEY_NUMPERIOD"), "NumpadDecimal");
        assert_eq!(normalize_obs_key("OBS_KEY_PLUS"), "Plus");
        assert_eq!(normalize_obs_key("OBS_KEY_MINUS"), "Minus");
        assert_eq!(normalize_obs_key("OBS_KEY_F1"), "F1");
        assert_eq!(normalize_obs_key("OBS_KEY_F24"), "F24");

        // Verify HotkeyFocusType migration in global config.
        let focus_ini = ObsIni::parse_str("[General]\nHotkeyFocusType=DISABLE_HOTKEYS_IN_FOCUS\n");
        let global_cfg = import_global_config(Some(&focus_ini), None);
        assert_eq!(
            global_cfg.hotkey_focus_type,
            HotkeyFocusType::DisableInFocus
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
