//! OBS Studio Yami dark color palette and `egui` / `egui_dock` theme integration.
//!
//! Defines the exact OBS Studio 28+ Yami color tokens along with [`apply_yami_theme`] for
//! configuring global `egui` visuals, typography, and spacing, and [`yami_dock_style`]
//! for styling `egui_dock` dock panels, tab bars, and splitters to match OBS Studio.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Id, Margin, Stroke,
    Style, TextStyle, Visuals,
};

/// Main window and outer dock background (`#1D1F26`).
pub const BG_WINDOW: Color32 = Color32::from_rgb(0x1D, 0x1F, 0x26);

/// Base panel, list, and dock body surface (`#272A33`).
pub const BG_BASE: Color32 = Color32::from_rgb(0x27, 0x2A, 0x33);

/// Dark preview canvas surround and recessed well (`#13141A`).
pub const BG_PREVIEW: Color32 = Color32::from_rgb(0x13, 0x14, 0x1A);

/// Elevated surface / dock title bar / subtle border grey (`#323540`).
pub const GREY5: Color32 = Color32::from_rgb(0x32, 0x35, 0x40);

/// Subtle resting border stroke for modern OBS Yami buttons and inputs (`#383C4A`).
pub const SUBTLE_BORDER: Color32 = Color32::from_rgb(0x38, 0x3C, 0x4A);

/// Interactive button and text input resting background (`#3C404D`).
pub const INPUT_BG: Color32 = Color32::from_rgb(0x3C, 0x40, 0x4D);

/// Hovered button and interactive control background (`#464B59`).
pub const BUTTON_HOVER: Color32 = Color32::from_rgb(0x46, 0x4B, 0x59);

/// Resting input field and control border stroke (`#5B6273`).
pub const INPUT_BORDER: Color32 = Color32::from_rgb(0x5B, 0x62, 0x73);

/// Primary OBS Yami accent blue (`#284CB8`).
pub const PRIMARY: Color32 = Color32::from_rgb(0x28, 0x4C, 0xB8);

/// Highlighted / hovered primary accent blue (`#476BD7`).
pub const PRIMARY_LIGHT: Color32 = Color32::from_rgb(0x47, 0x6B, 0xD7);

/// Bright primary accent for focus rings and hyperlinks (`#718CDC`).
pub const PRIMARY_LIGHTER: Color32 = Color32::from_rgb(0x71, 0x8C, 0xDC);

/// Primary foreground text color (`#FFFFFF`).
pub const TEXT: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);

/// Muted / secondary foreground text color (`#969696`).
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x96, 0x96, 0x96);

/// Nominal / healthy status and audio meter green (`#37D247`).
pub const GREEN: Color32 = Color32::from_rgb(0x37, 0xD2, 0x47);

/// Dark green background track for audio meters and status badges (`#17641E`).
pub const GREEN_BG: Color32 = Color32::from_rgb(0x17, 0x64, 0x1E);

/// Warning / caution status and audio meter yellow (`#E5AF24`).
pub const YELLOW: Color32 = Color32::from_rgb(0xE5, 0xAF, 0x24);

/// Dark yellow background track for audio meters and warning badges (`#6E520D`).
pub const YELLOW_BG: Color32 = Color32::from_rgb(0x6E, 0x52, 0x0D);

/// Recording / live / clipping alert red (`#E33B57`).
pub const RED: Color32 = Color32::from_rgb(0xE3, 0x3B, 0x57);

/// Dark red background track for audio meters and active recording badges (`#7D1224`).
pub const RED_BG: Color32 = Color32::from_rgb(0x7D, 0x12, 0x24);

/// Secondary teal accent (`#0981B4`).
pub const TEAL: Color32 = Color32::from_rgb(0x09, 0x81, 0xB4);

/// Secondary purple accent (`#5B34BF`).
pub const PURPLE: Color32 = Color32::from_rgb(0x5B, 0x34, 0xBF);

/// Preview bounding-box selection outline red (`#FF0000`).
pub const SELECT_RED: Color32 = Color32::from_rgb(0xFF, 0x00, 0x00);

/// Preview hovered-item highlight blue (`#007FFF`).
pub const HOVER_BLUE: Color32 = Color32::from_rgb(0x00, 0x7F, 0xFF);

/// Preview cropped-edge indicator green (`#00FF00`).
pub const CROP_GREEN: Color32 = Color32::from_rgb(0x00, 0xFF, 0x00);

/// Preview alignment snap-guide cyan (`#00FFFF`).
pub const SNAP_CYAN: Color32 = Color32::from_rgb(0x00, 0xFF, 0xFF);

/// Minimum supported UI font scaling multiplier.
const MIN_FONT_SCALE: f32 = 0.5;

/// Maximum supported UI font scaling multiplier.
const MAX_FONT_SCALE: f32 = 2.5;

/// Internal `egui::FontDefinitions` key for the native OS proportional UI font.
const NATIVE_PROPORTIONAL_FONT: &str = "robs_native_proportional";

/// Internal `egui::FontDefinitions` key for the native OS monospace font.
const NATIVE_MONOSPACE_FONT: &str = "robs_native_monospace";

/// Cached raw font bytes loaded once from the host operating system's font directory.
struct NativeFontBytes {
    proportional: Option<Vec<u8>>,
    monospace: Option<Vec<u8>>,
}

/// Process-wide cache so native font files are read from disk at most once.
static NATIVE_FONT_CACHE: OnceLock<NativeFontBytes> = OnceLock::new();

/// Candidate filesystem paths for the host OS's native proportional UI font.
fn proportional_font_candidates() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &[r"C:\Windows\Fonts\segoeui.ttf", r"C:\Windows\Fonts\arial.ttf"]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
        ]
    }
}

/// Candidate filesystem paths for the host OS's native monospace font.
fn monospace_font_candidates() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &[
            r"C:\Windows\Fonts\consola.ttf",
            r"C:\Windows\Fonts\cascadiamono.ttf",
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &["/System/Library/Fonts/Menlo.ttc"]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        ]
    }
}

/// Reads the first existing, non-empty font file from `candidates`.
fn load_first_existing_font(candidates: &[&str]) -> Option<Vec<u8>> {
    for path_str in candidates {
        let path = Path::new(path_str);
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

/// Loads (and caches once per process) the host OS's native proportional and monospace fonts.
fn native_font_bytes() -> &'static NativeFontBytes {
    NATIVE_FONT_CACHE.get_or_init(|| NativeFontBytes {
        proportional: load_first_existing_font(proportional_font_candidates()),
        monospace: load_first_existing_font(monospace_font_candidates()),
    })
}

/// Builds [`FontDefinitions`] placing any available native OS proportional/monospace fonts
/// at priority index `0` while retaining all of `egui`'s built-in fonts as fallbacks.
fn build_native_font_definitions(
    proportional: Option<&[u8]>,
    monospace: Option<&[u8]>,
) -> Option<FontDefinitions> {
    if proportional.is_none() && monospace.is_none() {
        return None;
    }

    let mut fonts = FontDefinitions::default();

    if let Some(bytes) = proportional {
        fonts.font_data.insert(
            NATIVE_PROPORTIONAL_FONT.to_owned(),
            Arc::new(FontData::from_owned(bytes.to_vec())),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, NATIVE_PROPORTIONAL_FONT.to_owned());
    }

    if let Some(bytes) = monospace {
        fonts.font_data.insert(
            NATIVE_MONOSPACE_FONT.to_owned(),
            Arc::new(FontData::from_owned(bytes.to_vec())),
        );
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, NATIVE_MONOSPACE_FONT.to_owned());
    }

    Some(fonts)
}

/// Installs native operating-system UI and monospace fonts into `ctx` at most once.
///
/// Replaces `egui`'s thin default `Ubuntu-Light` with crisp native fonts (`Segoe UI` +
/// `Consolas` on Windows, `SFNS`/`Helvetica` + `Menlo` on macOS, `DejaVuSans`/`LiberationSans`
/// + `DejaVuSansMono` on Linux) while preserving `egui`'s bundled fonts as fallbacks.
pub fn install_native_fonts(ctx: &egui::Context) {
    let installed_key = Id::unique("robs_native_fonts_installed");
    let should_install = ctx.data_mut(|data| {
        if data.get_temp::<bool>(installed_key).unwrap_or(false) {
            false
        } else {
            data.insert_temp(installed_key, true);
            true
        }
    });

    if !should_install {
        return;
    }

    let cached = native_font_bytes();
    if let Some(fonts) = build_native_font_definitions(
        cached.proportional.as_deref(),
        cached.monospace.as_deref(),
    ) {
        ctx.set_fonts(fonts);
    }
}

/// Applies the OBS Studio Yami dark theme, native OS fonts, spacing, and scaled typography to `ctx`.
///
/// Non-finite `font_scale` values fall back to `1.0`, and finite values are clamped
/// to `[0.5, 2.5]`.
pub fn apply_yami_theme(ctx: &egui::Context, font_scale: f32) {
    install_native_fonts(ctx);

    let scale = if font_scale.is_finite() {
        font_scale.clamp(MIN_FONT_SCALE, MAX_FONT_SCALE)
    } else {
        1.0
    };

    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        configure_yami_style(style, scale);
    });
}

/// Populates an [`egui::Style`] with OBS Studio 28+ Yami dark visuals, spacing, and scaled fonts.
fn configure_yami_style(style: &mut Style, scale: f32) {
    style
        .text_styles
        .insert(TextStyle::Small, FontId::new(11.0 * scale, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(13.0 * scale, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::new(13.0 * scale, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5 * scale, FontFamily::Monospace),
    );
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(16.0 * scale, FontFamily::Proportional),
    );

    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.window_margin = Margin::same(8);
    style.spacing.indent = 14.0;
    style.spacing.interact_size = egui::vec2(36.0, 22.0);
    style.spacing.slider_width = 140.0;
    style.spacing.combo_width = 140.0;

    let mut visuals = Visuals::dark();
    let radius = CornerRadius::same(4);

    visuals.dark_mode = true;
    visuals.override_text_color = None;
    visuals.panel_fill = BG_WINDOW;
    visuals.window_fill = BG_BASE;
    visuals.window_stroke = Stroke::new(1.0, GREY5);
    visuals.window_corner_radius = CornerRadius::same(6);
    visuals.menu_corner_radius = radius;
    visuals.extreme_bg_color = BG_PREVIEW;
    visuals.faint_bg_color = GREY5;
    visuals.hyperlink_color = PRIMARY_LIGHTER;
    visuals.warn_fg_color = YELLOW;
    visuals.error_fg_color = RED;
    visuals.selection.bg_fill = PRIMARY;
    visuals.selection.stroke = Stroke::new(1.0, PRIMARY_LIGHTER);
    visuals.slider_trailing_fill = true;

    visuals.widgets.noninteractive.bg_fill = BG_BASE;
    visuals.widgets.noninteractive.weak_bg_fill = BG_BASE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, GREY5);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.noninteractive.corner_radius = radius;
    visuals.widgets.noninteractive.expansion = 0.0;

    // OBS 28+ Yami uses clean flat `#3C404D` buttons with a subtle `#383C4A` border and 4px radius.
    visuals.widgets.inactive.bg_fill = INPUT_BG;
    visuals.widgets.inactive.weak_bg_fill = INPUT_BG;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, SUBTLE_BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.corner_radius = radius;
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.bg_fill = BUTTON_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BUTTON_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, INPUT_BORDER);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.hovered.corner_radius = radius;
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = PRIMARY;
    visuals.widgets.active.weak_bg_fill = PRIMARY;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, PRIMARY_LIGHTER);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.active.corner_radius = radius;
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = GREY5;
    visuals.widgets.open.weak_bg_fill = GREY5;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, PRIMARY_LIGHT);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.open.corner_radius = radius;
    visuals.widgets.open.expansion = 0.0;

    style.visuals = visuals;
}

/// Builds an [`egui_dock::Style`] styled with the OBS Studio Yami dark palette.
#[must_use]
pub fn yami_dock_style(style: &Style) -> egui_dock::Style {
    let mut dock = egui_dock::Style::from_egui(style);

    let top_rounding = CornerRadius {
        nw: 6,
        ne: 6,
        sw: 0,
        se: 0,
    };
    let bottom_rounding = CornerRadius {
        nw: 0,
        ne: 0,
        sw: 6,
        se: 6,
    };

    dock.main_surface_border_stroke = Stroke::new(1.0, GREY5);
    dock.main_surface_border_rounding = CornerRadius::same(6);

    dock.separator.width = 4.0;
    dock.separator.extra_interact_width = 4.0;
    dock.separator.color_idle = BG_WINDOW;
    dock.separator.color_hovered = PRIMARY_LIGHT;
    dock.separator.color_dragged = PRIMARY_LIGHTER;

    dock.tab_bar.bg_fill = GREY5;
    dock.tab_bar.height = 26.0;
    dock.tab_bar.inner_margin = Margin::ZERO;
    dock.tab_bar.hline_color = BG_WINDOW;
    dock.tab_bar.corner_radius = top_rounding;

    dock.tab.hline_below_active_tab_name = true;
    dock.tab.spacing = 2.0;

    dock.tab.active.bg_fill = BG_BASE;
    dock.tab.active.outline_color = GREY5;
    dock.tab.active.text_color = TEXT;
    dock.tab.active.corner_radius = top_rounding;

    dock.tab.focused.bg_fill = BG_BASE;
    dock.tab.focused.outline_color = PRIMARY_LIGHT;
    dock.tab.focused.text_color = TEXT;
    dock.tab.focused.corner_radius = top_rounding;

    dock.tab.inactive.bg_fill = GREY5;
    dock.tab.inactive.outline_color = BG_WINDOW;
    dock.tab.inactive.text_color = TEXT_MUTED;
    dock.tab.inactive.corner_radius = top_rounding;

    dock.tab.hovered.bg_fill = INPUT_BG;
    dock.tab.hovered.outline_color = INPUT_BORDER;
    dock.tab.hovered.text_color = TEXT;
    dock.tab.hovered.corner_radius = top_rounding;

    dock.tab.active_with_kb_focus = dock.tab.focused.clone();
    dock.tab.focused_with_kb_focus = dock.tab.focused.clone();
    dock.tab.inactive_with_kb_focus = dock.tab.hovered.clone();

    dock.tab.tab_body.bg_fill = BG_BASE;
    dock.tab.tab_body.stroke = Stroke::new(1.0, GREY5);
    dock.tab.tab_body.inner_margin = Margin::same(6);
    dock.tab.tab_body.corner_radius = bottom_rounding;

    dock.buttons.close_tab_color = TEXT_MUTED;
    dock.buttons.close_tab_active_color = TEXT;
    dock.buttons.close_tab_bg_fill = BUTTON_HOVER;
    dock.buttons.add_tab_color = TEXT_MUTED;
    dock.buttons.add_tab_active_color = TEXT;
    dock.buttons.add_tab_bg_fill = BUTTON_HOVER;

    dock.overlay.selection_color =
        Color32::from_rgba_unmultiplied(PRIMARY.r(), PRIMARY.g(), PRIMARY.b(), 110);
    dock.overlay.button_color = TEXT;
    dock.overlay.button_border_stroke = Stroke::new(1.0, PRIMARY_LIGHT);

    dock
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yami_color_constants_match_obs_hex_spec() {
        assert_eq!(BG_WINDOW, Color32::from_rgb(0x1D, 0x1F, 0x26));
        assert_eq!(BG_BASE, Color32::from_rgb(0x27, 0x2A, 0x33));
        assert_eq!(BG_PREVIEW, Color32::from_rgb(0x13, 0x14, 0x1A));
        assert_eq!(GREY5, Color32::from_rgb(0x32, 0x35, 0x40));
        assert_eq!(SUBTLE_BORDER, Color32::from_rgb(0x38, 0x3C, 0x4A));
        assert_eq!(INPUT_BG, Color32::from_rgb(0x3C, 0x40, 0x4D));
        assert_eq!(BUTTON_HOVER, Color32::from_rgb(0x46, 0x4B, 0x59));
        assert_eq!(INPUT_BORDER, Color32::from_rgb(0x5B, 0x62, 0x73));
        assert_eq!(PRIMARY, Color32::from_rgb(0x28, 0x4C, 0xB8));
        assert_eq!(PRIMARY_LIGHT, Color32::from_rgb(0x47, 0x6B, 0xD7));
        assert_eq!(PRIMARY_LIGHTER, Color32::from_rgb(0x71, 0x8C, 0xDC));
        assert_eq!(TEXT, Color32::from_rgb(0xFF, 0xFF, 0xFF));
        assert_eq!(TEXT_MUTED, Color32::from_rgb(0x96, 0x96, 0x96));
        assert_eq!(GREEN, Color32::from_rgb(0x37, 0xD2, 0x47));
        assert_eq!(GREEN_BG, Color32::from_rgb(0x17, 0x64, 0x1E));
        assert_eq!(YELLOW, Color32::from_rgb(0xE5, 0xAF, 0x24));
        assert_eq!(YELLOW_BG, Color32::from_rgb(0x6E, 0x52, 0x0D));
        assert_eq!(RED, Color32::from_rgb(0xE3, 0x3B, 0x57));
        assert_eq!(RED_BG, Color32::from_rgb(0x7D, 0x12, 0x24));
        assert_eq!(TEAL, Color32::from_rgb(0x09, 0x81, 0xB4));
        assert_eq!(PURPLE, Color32::from_rgb(0x5B, 0x34, 0xBF));
        assert_eq!(SELECT_RED, Color32::from_rgb(0xFF, 0x00, 0x00));
        assert_eq!(HOVER_BLUE, Color32::from_rgb(0x00, 0x7F, 0xFF));
        assert_eq!(CROP_GREEN, Color32::from_rgb(0x00, 0xFF, 0x00));
        assert_eq!(SNAP_CYAN, Color32::from_rgb(0x00, 0xFF, 0xFF));
    }

    #[test]
    fn apply_yami_theme_sets_visuals_and_clamps_font_scale() {
        let ctx = egui::Context::default();
        apply_yami_theme(&ctx, 1.5);

        let style = ctx.global_style();
        assert!(style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, BG_WINDOW);
        assert_eq!(style.visuals.window_fill, BG_BASE);
        assert_eq!(style.visuals.extreme_bg_color, BG_PREVIEW);
        assert_eq!(style.visuals.selection.bg_fill, PRIMARY);
        assert_eq!(style.visuals.widgets.inactive.bg_fill, INPUT_BG);
        assert_eq!(
            style.visuals.widgets.inactive.bg_stroke,
            Stroke::new(1.0, SUBTLE_BORDER)
        );
        assert_eq!(
            style.visuals.widgets.inactive.corner_radius,
            CornerRadius::same(4)
        );
        assert_eq!(style.visuals.widgets.hovered.bg_fill, BUTTON_HOVER);
        assert_eq!(style.visuals.widgets.active.bg_fill, PRIMARY);
        assert!((style.text_styles[&TextStyle::Body].size - 19.5).abs() < 1e-4);

        // Non-finite scale sanitizes to 1.0 and extreme scales clamp to [0.5, 2.5].
        apply_yami_theme(&ctx, f32::NAN);
        assert!((ctx.global_style().text_styles[&TextStyle::Body].size - 13.0).abs() < 1e-4);

        apply_yami_theme(&ctx, 10.0);
        assert!(
            (ctx.global_style().text_styles[&TextStyle::Body].size - (13.0 * MAX_FONT_SCALE))
                .abs()
                < 1e-4
        );

        apply_yami_theme(&ctx, 0.1);
        assert!(
            (ctx.global_style().text_styles[&TextStyle::Body].size - (13.0 * MIN_FONT_SCALE))
                .abs()
                < 1e-4
        );
    }

    #[test]
    fn yami_dock_style_uses_yami_palette() {
        let ctx = egui::Context::default();
        apply_yami_theme(&ctx, 1.0);
        let style = ctx.global_style();
        let dock = yami_dock_style(&style);

        assert_eq!(dock.tab_bar.bg_fill, GREY5);
        assert_eq!(dock.tab.tab_body.bg_fill, BG_BASE);
        assert_eq!(dock.tab.active.bg_fill, BG_BASE);
        assert_eq!(dock.tab.active.text_color, TEXT);
        assert_eq!(dock.tab.inactive.text_color, TEXT_MUTED);
        assert_eq!(dock.separator.color_idle, BG_WINDOW);
        assert_eq!(dock.separator.color_hovered, PRIMARY_LIGHT);
    }

    #[test]
    fn native_font_definitions_prepend_native_and_preserve_fallbacks() {
        assert!(build_native_font_definitions(None, None).is_none());

        let defs = build_native_font_definitions(Some(b"fake-prop"), Some(b"fake-mono"))
            .expect("should build definitions when font bytes exist");

        let prop_family = &defs.families[&FontFamily::Proportional];
        assert_eq!(prop_family[0], NATIVE_PROPORTIONAL_FONT);
        assert!(
            prop_family.len() > 1,
            "default egui fallback fonts must remain after native proportional font"
        );

        let mono_family = &defs.families[&FontFamily::Monospace];
        assert_eq!(mono_family[0], NATIVE_MONOSPACE_FONT);
        assert!(
            mono_family.len() > 1,
            "default egui fallback fonts must remain after native monospace font"
        );
    }

    #[test]
    fn install_native_fonts_is_idempotent_per_context() {
        let ctx = egui::Context::default();
        install_native_fonts(&ctx);
        install_native_fonts(&ctx);

        let installed = ctx.data(|d| {
            d.get_temp::<bool>(Id::unique("robs_native_fonts_installed"))
                .unwrap_or(false)
        });
        assert!(installed);
    }
}
