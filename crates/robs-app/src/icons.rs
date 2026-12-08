//! Pure `egui::Painter` anti-aliased vector icon library for ROBS Studio.
//!
//! Draws crisp, resolution-independent vector icons directly with [`egui::Painter`]
//! primitives so the UI never depends on missing system symbol/emoji font glyphs (`□`).
//!
//! Provides:
//! - [`Icon`]: complete catalog of toolbar, source-row, mixer, transport, dock header,
//!   and source-type icons.
//! - [`icon_for_source_type`]: maps built-in ROBS and legacy OBS source `type_id`s to [`Icon`].
//! - [`paint_icon`]: paints an anti-aliased vector [`Icon`] centered inside any [`egui::Rect`].
//! - [`icon_button`]: renders a compact Yami-styled toolbar button containing a vector [`Icon`].
//! - [`flat_icon_button`]: renders a borderless OBS Yami flat toolbar button with subtle hover fill.
//! - [`inline_icon_button`]: renders a borderless inline toggle icon button for list rows and mixer strips.

use std::f32::consts::{PI, TAU};

use egui::{Color32, CornerRadius, Pos2, Rect, Response, Sense, Shape, Stroke, StrokeKind, Vec2};

use crate::theme::{BUTTON_HOVER, INPUT_BG, INPUT_BORDER, PRIMARY, PRIMARY_LIGHT, PRIMARY_LIGHTER};

/// Catalog of pure-vector icons rendered across the ROBS Studio UI.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    /// Plus (`+`) add action icon.
    Plus,
    /// Minus (`-`) remove action icon.
    Minus,
    /// Upward arrow icon for moving items up in layer/list order.
    ArrowUp,
    /// Downward arrow icon for moving items down in layer/list order.
    ArrowDown,
    /// Right-pointing disclosure chevron (collapsed group).
    ChevronRight,
    /// Down-pointing disclosure chevron (expanded group).
    ChevronDown,
    /// Open eye icon (source visible).
    EyeOpen,
    /// Slashed eye icon (source hidden).
    EyeClosed,
    /// Closed padlock icon (transform locked).
    LockClosed,
    /// Open padlock icon (transform unlocked).
    LockOpen,
    /// Mechanical cogwheel icon (properties and settings).
    Gear,
    /// Filter funnel icon (audio/video effect filters).
    Filters,
    /// 2×2 grid layout icon (Scenes grid mode / generic pattern).
    Grid,
    /// Horizontal list layout icon (Scenes list mode).
    List,
    /// Unmuted speaker with acoustic wave arcs.
    SpeakerOn,
    /// Muted speaker with cross (`×`) indicator.
    SpeakerMuted,
    /// Speaker with warning exclamation (`!`) indicator.
    SpeakerWarn,
    /// Studio headphones icon (audio monitoring).
    Headphones,
    /// Framed color swatch icon (`color_source`).
    ColorSource,
    /// Picture frame with mountain and sun icon (`image_source`).
    ImageSource,
    /// Capital serif `T` typography icon (`text_source`).
    TextSource,
    /// Layered slides icon (`slideshow`).
    Slideshow,
    /// Media frame with play triangle icon (`media_source`).
    MediaSource,
    /// Desktop monitor with stand icon (`display_capture`).
    DisplayCapture,
    /// Application window with titlebar icon (`window_capture`).
    WindowCapture,
    /// Studio condenser microphone icon (audio capture sources).
    AudioSource,
    /// Folder icon (source group).
    GroupFolder,
    /// Broadcast signal antenna with radio waves (streaming).
    Broadcast,
    /// Concentric recording dot inside ring (recording).
    Record,
    /// Dual vertical pause bars (pause recording).
    Pause,
    /// Circular replay arrow (replay buffer).
    Replay,
    /// Camcorder silhouette (virtual camera / video capture).
    Camera,
    /// Dual side-by-side viewport frames (Studio Mode).
    StudioMode,
    /// Tray with downward arrow (import settings / scene collection).
    Import,
    /// Classic OBS trash can delete icon with lid and vertical ribs.
    Trash,
    /// Three stacked vertical menu dots (`⋮`) for mixer and transition context menus.
    MoreVert,
    /// Classic OBS overlapping double-square undock/float icon for dock headers.
    Undock,
    /// Game controller silhouette icon (`game_capture`).
    Gamepad,
    /// Meridian/latitude globe icon (`browser_source`).
    Globe,
    /// Window frame with speaker/audio waves icon (`process_audio_capture`).
    WindowAudio,
    /// Artist palette icon (Settings -> Appearance).
    Appearance,
    /// Horizontal fader sliders icon (Settings -> Output).
    Sliders,
    /// Keyboard with keycaps icon (Settings -> Hotkeys).
    Keyboard,
    /// Universal accessibility figure icon (Settings -> Accessibility).
    Accessibility,
    /// Angled wrench icon (Settings -> Advanced).
    Wrench,
}

/// Maps a ROBS or legacy OBS Studio source `type_id` to its corresponding vector [`Icon`].
#[must_use]
pub fn icon_for_source_type(type_id: &str) -> Icon {
    match type_id {
        "color_source" | "color_source_v3" => Icon::ColorSource,
        "image_source" => Icon::ImageSource,
        "text_source" | "text_gdiplus" | "text_gdiplus_v2" | "text_gdiplus_v3"
        | "text_ft2_source" | "text_ft2_source_v2" | "text_pango_source" => Icon::TextSource,
        "slideshow" | "slideshow_v2" => Icon::Slideshow,
        "media_source" | "ffmpeg_source" | "vlc_source" => Icon::MediaSource,
        "display_capture"
        | "monitor_capture"
        | "xshm_input"
        | "pipewire-desktop-capture-source"
        | "screen_capture" => Icon::DisplayCapture,
        "window_capture" | "xcomposite_input" | "pipewire-window-capture-source" => {
            Icon::WindowCapture
        }
        "game_capture" => Icon::Gamepad,
        "browser_source" => Icon::Globe,
        "audio_input_capture"
        | "wasapi_input_capture"
        | "pulse_input_capture"
        | "coreaudio_input_capture"
        | "alsa_input_capture" => Icon::AudioSource,
        "audio_output_capture"
        | "wasapi_output_capture"
        | "pulse_output_capture"
        | "coreaudio_output_capture" => Icon::SpeakerOn,
        "process_audio_capture" | "wasapi_process_output_capture" => Icon::WindowAudio,
        "dshow_input" | "v4l2_input" | "av_capture_input" | "av_capture_input_v2"
        | "video_capture" | "camera_capture" => Icon::Camera,
        "group" => Icon::GroupFolder,
        "scene" => Icon::StudioMode,
        "test_pattern" => Icon::Grid,
        _ => Icon::Grid,
    }
}

/// Computes a centered square bounding box inside `rect` preserving a 1:1 icon aspect ratio.
#[must_use]
fn centered_square(rect: Rect) -> (Pos2, f32) {
    let side = rect.width().min(rect.height()).max(1.0);
    let origin = rect.center() - Vec2::splat(side * 0.5);
    (origin, side)
}

/// Samples `steps + 1` points along an elliptical arc in normalized `[0, 1]` icon coordinates.
fn sample_arc(
    origin: Pos2,
    side: f32,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    start_rad: f32,
    end_rad: f32,
    steps: usize,
) -> Vec<Pos2> {
    let n = steps.max(2);
    let mut pts = Vec::with_capacity(n + 1);
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let angle = start_rad + (end_rad - start_rad) * t;
        let x = cx + rx * angle.cos();
        let y = cy + ry * angle.sin();
        pts.push(Pos2::new(origin.x + x * side, origin.y + y * side));
    }
    pts
}

/// Paints a crisp anti-aliased vector [`Icon`] centered inside `rect`.
///
/// The icon is uniformly scaled into the largest centered square that fits inside `rect`
/// so strokes and proportions stay balanced even inside non-square buttons.
pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    if !rect.width().is_finite()
        || !rect.height().is_finite()
        || rect.width() <= 0.0
        || rect.height() <= 0.0
    {
        return;
    }

    let (origin, s) = centered_square(rect);
    let pt = |x: f32, y: f32| Pos2::new(origin.x + x * s, origin.y + y * s);
    let rc = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(pt(x0, y0), pt(x1, y1));

    let sw = (s * 0.115).clamp(1.2, 2.5);
    let thin = (s * 0.09).clamp(1.0, 2.0);
    let thick = (s * 0.145).clamp(1.5, 3.0);
    let stroke = Stroke::new(sw, color);
    let thin_stroke = Stroke::new(thin, color);
    let thick_stroke = Stroke::new(thick, color);
    let r_sm = CornerRadius::same((s * 0.10).round().clamp(1.0, 3.0) as u8);
    let r_xs = CornerRadius::same((s * 0.07).round().clamp(1.0, 2.0) as u8);

    match icon {
        Icon::Plus => {
            painter.line_segment([pt(0.18, 0.50), pt(0.82, 0.50)], thick_stroke);
            painter.line_segment([pt(0.50, 0.18), pt(0.50, 0.82)], thick_stroke);
        }

        Icon::Minus => {
            painter.line_segment([pt(0.18, 0.50), pt(0.82, 0.50)], thick_stroke);
        }

        Icon::ArrowUp => {
            painter.line_segment([pt(0.50, 0.22), pt(0.50, 0.82)], stroke);
            painter.add(Shape::line(
                vec![pt(0.22, 0.48), pt(0.50, 0.20), pt(0.78, 0.48)],
                stroke,
            ));
        }

        Icon::ArrowDown => {
            painter.line_segment([pt(0.50, 0.18), pt(0.50, 0.78)], stroke);
            painter.add(Shape::line(
                vec![pt(0.22, 0.52), pt(0.50, 0.80), pt(0.78, 0.52)],
                stroke,
            ));
        }

        Icon::ChevronRight => {
            painter.add(Shape::line(
                vec![pt(0.34, 0.20), pt(0.68, 0.50), pt(0.34, 0.80)],
                thick_stroke,
            ));
        }

        Icon::ChevronDown => {
            painter.add(Shape::line(
                vec![pt(0.20, 0.34), pt(0.50, 0.68), pt(0.80, 0.34)],
                thick_stroke,
            ));
        }

        Icon::EyeOpen => {
            let upper = vec![
                pt(0.10, 0.50),
                pt(0.28, 0.30),
                pt(0.50, 0.24),
                pt(0.72, 0.30),
                pt(0.90, 0.50),
            ];
            let lower = vec![
                pt(0.10, 0.50),
                pt(0.28, 0.70),
                pt(0.50, 0.76),
                pt(0.72, 0.70),
                pt(0.90, 0.50),
            ];
            painter.add(Shape::line(upper, stroke));
            painter.add(Shape::line(lower, stroke));
            painter.circle_filled(pt(0.50, 0.50), (s * 0.15).max(1.5), color);
        }

        Icon::EyeClosed => {
            let dim = scale_alpha(color, 0.65);
            let dim_stroke = Stroke::new(thin, dim);
            let upper = vec![
                pt(0.12, 0.50),
                pt(0.30, 0.32),
                pt(0.50, 0.27),
                pt(0.70, 0.32),
                pt(0.88, 0.50),
            ];
            let lower = vec![
                pt(0.12, 0.50),
                pt(0.30, 0.68),
                pt(0.50, 0.73),
                pt(0.70, 0.68),
                pt(0.88, 0.50),
            ];
            painter.add(Shape::line(upper, dim_stroke));
            painter.add(Shape::line(lower, dim_stroke));
            painter.line_segment([pt(0.16, 0.84), pt(0.84, 0.16)], stroke);
        }

        Icon::LockClosed => {
            let mut shackle = vec![pt(0.32, 0.48)];
            shackle.extend(sample_arc(origin, s, 0.50, 0.34, 0.18, 0.18, PI, TAU, 10));
            shackle.push(pt(0.68, 0.48));
            painter.add(Shape::line(shackle, stroke));
            painter.rect_filled(rc(0.20, 0.46, 0.80, 0.88), r_sm, color);
        }

        Icon::LockOpen => {
            let mut shackle = vec![pt(0.32, 0.48)];
            shackle.extend(sample_arc(
                origin,
                s,
                0.50,
                0.32,
                0.18,
                0.18,
                PI,
                TAU - 0.55,
                10,
            ));
            painter.add(Shape::line(shackle, stroke));
            painter.rect_stroke(rc(0.20, 0.46, 0.80, 0.88), r_sm, stroke, StrokeKind::Inside);
            painter.circle_filled(pt(0.50, 0.67), (s * 0.065).max(1.0), color);
        }

        Icon::Gear => {
            let center = pt(0.50, 0.50);
            painter.circle_stroke(center, s * 0.25, stroke);
            let inner_r = s * 0.26;
            let outer_r = s * 0.42;
            for idx in 0..8 {
                let angle = idx as f32 * (TAU / 8.0);
                let (sin_a, cos_a) = angle.sin_cos();
                let p0 = Pos2::new(center.x + cos_a * inner_r, center.y + sin_a * inner_r);
                let p1 = Pos2::new(center.x + cos_a * outer_r, center.y + sin_a * outer_r);
                painter.line_segment([p0, p1], thick_stroke);
            }
        }

        Icon::Filters => {
            let funnel = vec![
                pt(0.14, 0.18),
                pt(0.86, 0.18),
                pt(0.58, 0.52),
                pt(0.58, 0.84),
                pt(0.42, 0.74),
                pt(0.42, 0.52),
            ];
            painter.add(Shape::closed_line(funnel, stroke));
        }

        Icon::Grid => {
            painter.rect_filled(rc(0.14, 0.14, 0.44, 0.44), r_xs, color);
            painter.rect_filled(rc(0.56, 0.14, 0.86, 0.44), r_xs, color);
            painter.rect_filled(rc(0.14, 0.56, 0.44, 0.86), r_xs, color);
            painter.rect_filled(rc(0.56, 0.56, 0.86, 0.86), r_xs, color);
        }

        Icon::List => {
            for y in [0.24_f32, 0.50, 0.76] {
                painter.circle_filled(pt(0.20, y), (s * 0.07).max(1.2), color);
                painter.line_segment([pt(0.36, y), pt(0.86, y)], stroke);
            }
        }

        Icon::SpeakerOn => {
            paint_speaker_body(painter, origin, s, color);
            let wave1 = sample_arc(origin, s, 0.52, 0.50, 0.16, 0.16, -0.75, 0.75, 8);
            let wave2 = sample_arc(origin, s, 0.52, 0.50, 0.30, 0.30, -0.82, 0.82, 10);
            painter.add(Shape::line(wave1, thin_stroke));
            painter.add(Shape::line(wave2, thin_stroke));
        }

        Icon::SpeakerMuted => {
            paint_speaker_body(painter, origin, s, color);
            painter.line_segment([pt(0.62, 0.36), pt(0.88, 0.64)], stroke);
            painter.line_segment([pt(0.88, 0.36), pt(0.62, 0.64)], stroke);
        }

        Icon::SpeakerWarn => {
            paint_speaker_body(painter, origin, s, color);
            painter.line_segment([pt(0.76, 0.24), pt(0.76, 0.58)], thick_stroke);
            painter.circle_filled(pt(0.76, 0.74), (s * 0.07).max(1.2), color);
        }

        Icon::Headphones => {
            let band = sample_arc(origin, s, 0.50, 0.56, 0.34, 0.36, PI, TAU, 14);
            painter.add(Shape::line(band, stroke));
            painter.rect_filled(rc(0.12, 0.52, 0.28, 0.84), r_sm, color);
            painter.rect_filled(rc(0.72, 0.52, 0.88, 0.84), r_sm, color);
        }

        Icon::ColorSource => {
            painter.rect_stroke(rc(0.14, 0.14, 0.86, 0.86), r_sm, stroke, StrokeKind::Inside);
            painter.rect_filled(rc(0.28, 0.28, 0.72, 0.72), r_xs, color);
        }

        Icon::ImageSource => {
            painter.rect_stroke(rc(0.12, 0.18, 0.88, 0.82), r_sm, stroke, StrokeKind::Inside);
            painter.circle_filled(pt(0.32, 0.36), (s * 0.08).max(1.2), color);
            painter.add(Shape::line(
                vec![
                    pt(0.18, 0.74),
                    pt(0.42, 0.48),
                    pt(0.58, 0.64),
                    pt(0.70, 0.52),
                    pt(0.84, 0.74),
                ],
                thin_stroke,
            ));
        }

        Icon::TextSource => {
            painter.line_segment([pt(0.20, 0.22), pt(0.80, 0.22)], thick_stroke);
            painter.line_segment([pt(0.20, 0.22), pt(0.20, 0.32)], thin_stroke);
            painter.line_segment([pt(0.80, 0.22), pt(0.80, 0.32)], thin_stroke);
            painter.line_segment([pt(0.50, 0.22), pt(0.50, 0.82)], thick_stroke);
            painter.line_segment([pt(0.36, 0.82), pt(0.64, 0.82)], stroke);
        }

        Icon::Slideshow => {
            painter.add(Shape::line(
                vec![
                    pt(0.26, 0.22),
                    pt(0.26, 0.14),
                    pt(0.88, 0.14),
                    pt(0.88, 0.68),
                    pt(0.80, 0.68),
                ],
                thin_stroke,
            ));
            painter.rect_stroke(rc(0.12, 0.26, 0.76, 0.84), r_sm, stroke, StrokeKind::Inside);
            painter.add(Shape::convex_polygon(
                vec![pt(0.36, 0.42), pt(0.58, 0.55), pt(0.36, 0.68)],
                color,
                Stroke::NONE,
            ));
        }

        Icon::MediaSource => {
            painter.rect_stroke(rc(0.12, 0.18, 0.88, 0.82), r_sm, stroke, StrokeKind::Inside);
            painter.add(Shape::convex_polygon(
                vec![pt(0.38, 0.32), pt(0.68, 0.50), pt(0.38, 0.68)],
                color,
                Stroke::NONE,
            ));
        }

        Icon::DisplayCapture => {
            painter.rect_stroke(rc(0.10, 0.16, 0.90, 0.68), r_sm, stroke, StrokeKind::Inside);
            painter.line_segment([pt(0.50, 0.68), pt(0.50, 0.84)], stroke);
            painter.line_segment([pt(0.30, 0.84), pt(0.70, 0.84)], stroke);
        }

        Icon::WindowCapture => {
            painter.rect_stroke(rc(0.12, 0.16, 0.88, 0.84), r_sm, stroke, StrokeKind::Inside);
            painter.line_segment([pt(0.14, 0.34), pt(0.86, 0.34)], thin_stroke);
            painter.circle_filled(pt(0.24, 0.25), (s * 0.045).max(1.0), color);
            painter.circle_filled(pt(0.36, 0.25), (s * 0.045).max(1.0), color);
        }

        Icon::AudioSource => {
            let cap_r = CornerRadius::same((s * 0.14).round().clamp(2.0, 8.0) as u8);
            painter.rect_filled(rc(0.38, 0.14, 0.62, 0.54), cap_r, color);
            let cradle = sample_arc(origin, s, 0.50, 0.46, 0.22, 0.22, 0.0, PI, 12);
            painter.add(Shape::line(cradle, stroke));
            painter.line_segment([pt(0.50, 0.68), pt(0.50, 0.86)], stroke);
            painter.line_segment([pt(0.34, 0.86), pt(0.66, 0.86)], stroke);
        }

        Icon::GroupFolder => {
            let folder = vec![
                pt(0.12, 0.22),
                pt(0.42, 0.22),
                pt(0.50, 0.32),
                pt(0.88, 0.32),
                pt(0.88, 0.82),
                pt(0.12, 0.82),
            ];
            painter.add(Shape::closed_line(folder, stroke));
        }

        Icon::Broadcast => {
            painter.circle_filled(pt(0.50, 0.50), (s * 0.095).max(1.5), color);
            painter.line_segment([pt(0.50, 0.58), pt(0.50, 0.86)], stroke);
            let r_in = sample_arc(origin, s, 0.50, 0.50, 0.22, 0.22, -0.78, 0.78, 8);
            let r_out = sample_arc(origin, s, 0.50, 0.50, 0.37, 0.37, -0.82, 0.82, 10);
            let l_in = sample_arc(origin, s, 0.50, 0.50, 0.22, 0.22, PI - 0.78, PI + 0.78, 8);
            let l_out = sample_arc(origin, s, 0.50, 0.50, 0.37, 0.37, PI - 0.82, PI + 0.82, 10);
            painter.add(Shape::line(r_in, thin_stroke));
            painter.add(Shape::line(r_out, thin_stroke));
            painter.add(Shape::line(l_in, thin_stroke));
            painter.add(Shape::line(l_out, thin_stroke));
        }

        Icon::Record => {
            painter.circle_stroke(pt(0.50, 0.50), s * 0.36, stroke);
            painter.circle_filled(pt(0.50, 0.50), s * 0.20, color);
        }

        Icon::Pause => {
            painter.rect_filled(rc(0.24, 0.20, 0.42, 0.80), r_xs, color);
            painter.rect_filled(rc(0.58, 0.20, 0.76, 0.80), r_xs, color);
        }

        Icon::Replay => {
            let arc = sample_arc(
                origin,
                s,
                0.50,
                0.52,
                0.30,
                0.30,
                -PI * 0.55,
                PI * 1.15,
                16,
            );
            painter.add(Shape::line(arc, stroke));
            painter.add(Shape::convex_polygon(
                vec![pt(0.36, 0.14), pt(0.56, 0.22), pt(0.38, 0.36)],
                color,
                Stroke::NONE,
            ));
        }

        Icon::Camera => {
            painter.rect_stroke(rc(0.12, 0.28, 0.64, 0.72), r_sm, stroke, StrokeKind::Inside);
            painter.add(Shape::closed_line(
                vec![
                    pt(0.64, 0.42),
                    pt(0.88, 0.28),
                    pt(0.88, 0.72),
                    pt(0.64, 0.58),
                ],
                stroke,
            ));
        }

        Icon::StudioMode => {
            painter.rect_stroke(rc(0.10, 0.20, 0.45, 0.80), r_xs, stroke, StrokeKind::Inside);
            painter.rect_stroke(rc(0.55, 0.20, 0.90, 0.80), r_xs, stroke, StrokeKind::Inside);
            painter.rect_filled(rc(0.64, 0.34, 0.81, 0.66), r_xs, color);
        }

        Icon::Import => {
            painter.add(Shape::line(
                vec![
                    pt(0.16, 0.58),
                    pt(0.16, 0.84),
                    pt(0.84, 0.84),
                    pt(0.84, 0.58),
                ],
                stroke,
            ));
            painter.line_segment([pt(0.50, 0.16), pt(0.50, 0.64)], stroke);
            painter.add(Shape::line(
                vec![pt(0.30, 0.46), pt(0.50, 0.66), pt(0.70, 0.46)],
                stroke,
            ));
        }

        Icon::Trash => {
            // Lid handle and horizontal rim.
            painter.line_segment([pt(0.38, 0.15), pt(0.62, 0.15)], stroke);
            painter.line_segment([pt(0.16, 0.25), pt(0.84, 0.25)], stroke);
            // Tapered trash bin body.
            let body = vec![
                pt(0.24, 0.26),
                pt(0.29, 0.85),
                pt(0.71, 0.85),
                pt(0.76, 0.26),
            ];
            painter.add(Shape::line(body, stroke));
            // Classic OBS vertical ribs inside the bin.
            painter.line_segment([pt(0.42, 0.39), pt(0.44, 0.73)], thin_stroke);
            painter.line_segment([pt(0.58, 0.39), pt(0.56, 0.73)], thin_stroke);
        }

        Icon::MoreVert => {
            let dot_r = (s * 0.085).max(1.3);
            for y in [0.22_f32, 0.50, 0.78] {
                painter.circle_filled(pt(0.50, y), dot_r, color);
            }
        }

        Icon::Undock => {
            // Back overlapping square (top-right).
            painter.add(Shape::line(
                vec![
                    pt(0.34, 0.28),
                    pt(0.34, 0.16),
                    pt(0.84, 0.16),
                    pt(0.84, 0.66),
                    pt(0.72, 0.66),
                ],
                thin_stroke,
            ));
            // Front overlapping square (bottom-left) with titlebar hairline.
            painter.rect_stroke(rc(0.16, 0.32, 0.68, 0.84), r_xs, stroke, StrokeKind::Inside);
            painter.line_segment([pt(0.18, 0.45), pt(0.66, 0.45)], thin_stroke);
        }

        Icon::Gamepad => {
            // Contoured game controller body with left and right hand grips.
            let body = vec![
                pt(0.24, 0.28),
                pt(0.76, 0.28),
                pt(0.84, 0.36),
                pt(0.90, 0.68),
                pt(0.78, 0.78),
                pt(0.64, 0.62),
                pt(0.36, 0.62),
                pt(0.22, 0.78),
                pt(0.10, 0.68),
                pt(0.16, 0.36),
            ];
            painter.add(Shape::closed_line(body, stroke));
            // Left D-pad crosshair.
            painter.line_segment([pt(0.24, 0.46), pt(0.40, 0.46)], thin_stroke);
            painter.line_segment([pt(0.32, 0.38), pt(0.32, 0.54)], thin_stroke);
            // Right face buttons.
            let btn_r = (s * 0.055).max(1.1);
            painter.circle_filled(pt(0.64, 0.50), btn_r, color);
            painter.circle_filled(pt(0.73, 0.42), btn_r, color);
        }

        Icon::Globe => {
            let center = pt(0.50, 0.50);
            painter.circle_stroke(center, s * 0.38, stroke);
            // Vertical central meridian ellipse.
            let meridian = sample_arc(origin, s, 0.50, 0.50, 0.19, 0.38, 0.0, TAU, 20);
            painter.add(Shape::closed_line(meridian, thin_stroke));
            // Equator and upper/lower latitude lines.
            painter.line_segment([pt(0.12, 0.50), pt(0.88, 0.50)], thin_stroke);
            painter.line_segment([pt(0.18, 0.32), pt(0.82, 0.32)], thin_stroke);
            painter.line_segment([pt(0.18, 0.68), pt(0.82, 0.68)], thin_stroke);
        }

        Icon::WindowAudio => {
            // Application window frame with titlebar and sound wave arcs inside.
            let frame = Rect::from_min_max(pt(0.10, 0.16), pt(0.90, 0.84));
            painter.rect_stroke(frame, CornerRadius::same(2), stroke, StrokeKind::Middle);
            painter.line_segment([pt(0.10, 0.34), pt(0.90, 0.34)], thin_stroke);
            // Compact speaker cone on the left inside the window client area.
            painter.rect_filled(
                Rect::from_min_max(pt(0.22, 0.52), pt(0.32, 0.66)),
                CornerRadius::same(1),
                color,
            );
            painter.add(Shape::convex_polygon(
                vec![pt(0.31, 0.52), pt(0.46, 0.43), pt(0.46, 0.75), pt(0.31, 0.66)],
                color,
                Stroke::NONE,
            ));
            // Two compact acoustic wave arcs to the right of the speaker cone.
            let w1 = sample_arc(origin, s, 0.49, 0.59, 0.11, 0.11, -0.85, 0.85, 10);
            let w2 = sample_arc(origin, s, 0.49, 0.59, 0.21, 0.21, -0.85, 0.85, 12);
            painter.add(Shape::line(w1, thin_stroke));
            painter.add(Shape::line(w2, thin_stroke));
        }

        Icon::Appearance => {
            // Artist palette silhouette with paint swatch dots.
            let ring = sample_arc(origin, s, 0.50, 0.50, 0.38, 0.35, 0.35, TAU - 0.15, 24);
            painter.add(Shape::line(ring, stroke));
            painter.line_segment([pt(0.86, 0.45), pt(0.66, 0.58)], thin_stroke);
            painter.line_segment([pt(0.66, 0.58), pt(0.84, 0.64)], thin_stroke);
            let dot_r = (s * 0.055).max(1.1);
            painter.circle_filled(pt(0.34, 0.36), dot_r, color);
            painter.circle_filled(pt(0.52, 0.28), dot_r, color);
            painter.circle_filled(pt(0.68, 0.36), dot_r, color);
            painter.circle_filled(pt(0.32, 0.58), dot_r, color);
        }

        Icon::Sliders => {
            // Three horizontal mixer/output slider tracks with circular thumb knobs.
            let knob_r = (s * 0.085).max(1.6);
            for (y, kx) in [(0.26, 0.36), (0.50, 0.66), (0.74, 0.44)] {
                painter.line_segment([pt(0.12, y), pt(0.88, y)], thin_stroke);
                painter.circle_filled(pt(kx, y), knob_r, color);
            }
        }

        Icon::Keyboard => {
            // Compact keyboard rectangle with two rows of keycaps and spacebar.
            let body = Rect::from_min_max(pt(0.08, 0.24), pt(0.92, 0.76));
            painter.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Middle);
            for x in [0.20, 0.35, 0.50, 0.65, 0.80] {
                painter.rect_filled(
                    Rect::from_center_size(pt(x, 0.40), Vec2::splat((s * 0.08).max(1.4))),
                    CornerRadius::same(1),
                    color,
                );
            }
            for x in [0.24, 0.41, 0.59, 0.76] {
                painter.rect_filled(
                    Rect::from_center_size(pt(x, 0.53), Vec2::splat((s * 0.08).max(1.4))),
                    CornerRadius::same(1),
                    color,
                );
            }
            painter.line_segment([pt(0.30, 0.66), pt(0.70, 0.66)], stroke);
        }

        Icon::Accessibility => {
            // Universal accessibility figure inside circular ring.
            painter.circle_stroke(pt(0.50, 0.50), s * 0.40, thin_stroke);
            painter.circle_filled(pt(0.50, 0.28), (s * 0.07).max(1.3), color);
            painter.line_segment([pt(0.28, 0.42), pt(0.72, 0.42)], stroke);
            painter.line_segment([pt(0.50, 0.42), pt(0.50, 0.59)], stroke);
            painter.line_segment([pt(0.50, 0.59), pt(0.37, 0.77)], stroke);
            painter.line_segment([pt(0.50, 0.59), pt(0.63, 0.77)], stroke);
        }

        Icon::Wrench => {
            // Diagonal spanner wrench silhouette for Advanced settings.
            painter.line_segment([pt(0.22, 0.78), pt(0.60, 0.40)], Stroke::new((s * 0.14).max(2.0), color));
            let jaw = sample_arc(origin, s, 0.68, 0.32, 0.19, 0.19, 0.25, TAU - 1.05, 16);
            painter.add(Shape::line(jaw, stroke));
            painter.circle_filled(pt(0.22, 0.78), (s * 0.075).max(1.4), color);
        }
    }
}

/// Paints the filled speaker cone silhouette shared by [`Icon::SpeakerOn`],
/// [`Icon::SpeakerMuted`], and [`Icon::SpeakerWarn`].
fn paint_speaker_body(painter: &egui::Painter, origin: Pos2, s: f32, color: Color32) {
    let pt = |x: f32, y: f32| Pos2::new(origin.x + x * s, origin.y + y * s);
    let box_rect = Rect::from_min_max(pt(0.12, 0.37), pt(0.30, 0.63));
    painter.rect_filled(box_rect, CornerRadius::same(1), color);
    painter.add(Shape::convex_polygon(
        vec![
            pt(0.28, 0.37),
            pt(0.52, 0.19),
            pt(0.52, 0.81),
            pt(0.28, 0.63),
        ],
        color,
        Stroke::NONE,
    ));
}

/// Scales the alpha channel of `color` by `factor` in `[0.0, 1.0]`.
#[must_use]
fn scale_alpha(color: Color32, factor: f32) -> Color32 {
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let scaled_a = (f32::from(a) * factor.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(r, g, b, scaled_a)
}

/// Renders a compact square or rectangular OBS toolbar button with a crisp vector [`Icon`].
pub fn icon_button(
    ui: &mut egui::Ui,
    size: Vec2,
    icon: Icon,
    color: Color32,
    tooltip: &str,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());

    if ui.is_rect_visible(rect) {
        let enabled = ui.is_enabled();
        let (fill, border, icon_color) = if !enabled {
            (
                scale_alpha(INPUT_BG, 0.55),
                scale_alpha(INPUT_BORDER, 0.45),
                scale_alpha(color, 0.40),
            )
        } else if response.is_pointer_button_down_on() {
            (PRIMARY, PRIMARY_LIGHTER, color)
        } else if response.hovered() || response.has_focus() {
            (BUTTON_HOVER, PRIMARY_LIGHT, color)
        } else {
            (INPUT_BG, INPUT_BORDER, color)
        };

        let rounding = CornerRadius::same(4);
        ui.painter().rect_filled(rect, rounding, fill);
        ui.painter()
            .rect_stroke(rect, rounding, Stroke::new(1.0, border), StrokeKind::Inside);

        let pad = (rect.width().min(rect.height()) * 0.22).max(3.0);
        let icon_rect = rect.shrink(pad);
        paint_icon(ui.painter(), icon_rect, icon, icon_color);
    }

    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

/// Renders a borderless OBS Yami flat toolbar button with a crisp vector [`Icon`].
///
/// Matches OBS 28+ Yami dock toolbars and header controls: transparent resting background,
/// subtle `#3C404D` ([`INPUT_BG`]) rounded hover fill, `#284CB8` ([`PRIMARY`]) pressed fill,
/// and zero outline stroke.
pub fn flat_icon_button(
    ui: &mut egui::Ui,
    size: Vec2,
    icon: Icon,
    color: Color32,
    tooltip: &str,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());

    if ui.is_rect_visible(rect) {
        let enabled = ui.is_enabled();
        let icon_color = if enabled {
            color
        } else {
            scale_alpha(color, 0.40)
        };

        let rounding = CornerRadius::same(4);
        if enabled && response.is_pointer_button_down_on() {
            ui.painter().rect_filled(rect, rounding, PRIMARY);
        } else if enabled && (response.hovered() || response.has_focus()) {
            ui.painter().rect_filled(rect, rounding, INPUT_BG);
        }

        let pad = (rect.width().min(rect.height()) * 0.20).max(2.5);
        let icon_rect = rect.shrink(pad);
        paint_icon(ui.painter(), icon_rect, icon, icon_color);
    }

    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

/// Renders a borderless/subtle inline toggle icon button (used for Eye, Lock, Expand chevron,
/// and mixer controls inside list rows).
pub fn inline_icon_button(
    ui: &mut egui::Ui,
    size: Vec2,
    icon: Icon,
    color: Color32,
    tooltip: &str,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());

    if ui.is_rect_visible(rect) {
        let enabled = ui.is_enabled();
        let icon_color = if enabled {
            color
        } else {
            scale_alpha(color, 0.40)
        };

        if enabled && response.is_pointer_button_down_on() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(3),
                scale_alpha(PRIMARY, 0.55),
            );
        } else if enabled && (response.hovered() || response.has_focus()) {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(3),
                Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 24),
            );
        }

        let pad = (rect.width().min(rect.height()) * 0.16).max(2.0);
        let icon_rect = rect.shrink(pad);
        paint_icon(ui.painter(), icon_rect, icon, icon_color);
    }

    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ICONS: [Icon; 45] = [
        Icon::Plus,
        Icon::Minus,
        Icon::ArrowUp,
        Icon::ArrowDown,
        Icon::ChevronRight,
        Icon::ChevronDown,
        Icon::EyeOpen,
        Icon::EyeClosed,
        Icon::LockClosed,
        Icon::LockOpen,
        Icon::Gear,
        Icon::Filters,
        Icon::Grid,
        Icon::List,
        Icon::SpeakerOn,
        Icon::SpeakerMuted,
        Icon::SpeakerWarn,
        Icon::Headphones,
        Icon::ColorSource,
        Icon::ImageSource,
        Icon::TextSource,
        Icon::Slideshow,
        Icon::MediaSource,
        Icon::DisplayCapture,
        Icon::WindowCapture,
        Icon::AudioSource,
        Icon::GroupFolder,
        Icon::Broadcast,
        Icon::Record,
        Icon::Pause,
        Icon::Replay,
        Icon::Camera,
        Icon::StudioMode,
        Icon::Import,
        Icon::Trash,
        Icon::MoreVert,
        Icon::Undock,
        Icon::Gamepad,
        Icon::Globe,
        Icon::WindowAudio,
        Icon::Appearance,
        Icon::Sliders,
        Icon::Keyboard,
        Icon::Accessibility,
        Icon::Wrench,
    ];

    #[test]
    fn source_type_mapping_covers_robs_and_obs_aliases() {
        assert_eq!(icon_for_source_type("color_source"), Icon::ColorSource);
        assert_eq!(icon_for_source_type("color_source_v3"), Icon::ColorSource);
        assert_eq!(icon_for_source_type("image_source"), Icon::ImageSource);
        assert_eq!(icon_for_source_type("text_source"), Icon::TextSource);
        assert_eq!(icon_for_source_type("text_gdiplus_v3"), Icon::TextSource);
        assert_eq!(icon_for_source_type("slideshow"), Icon::Slideshow);
        assert_eq!(icon_for_source_type("media_source"), Icon::MediaSource);
        assert_eq!(icon_for_source_type("ffmpeg_source"), Icon::MediaSource);
        assert_eq!(icon_for_source_type("display_capture"), Icon::DisplayCapture);
        assert_eq!(icon_for_source_type("monitor_capture"), Icon::DisplayCapture);
        assert_eq!(icon_for_source_type("window_capture"), Icon::WindowCapture);
        assert_eq!(icon_for_source_type("game_capture"), Icon::Gamepad);
        assert_eq!(icon_for_source_type("browser_source"), Icon::Globe);
        assert_eq!(icon_for_source_type("audio_input_capture"), Icon::AudioSource);
        assert_eq!(icon_for_source_type("audio_output_capture"), Icon::SpeakerOn);
        assert_eq!(icon_for_source_type("process_audio_capture"), Icon::WindowAudio);
        assert_eq!(
            icon_for_source_type("wasapi_process_output_capture"),
            Icon::WindowAudio
        );
        assert_eq!(icon_for_source_type("wasapi_output_capture"), Icon::SpeakerOn);
        assert_eq!(icon_for_source_type("dshow_input"), Icon::Camera);
        assert_eq!(icon_for_source_type("camera_capture"), Icon::Camera);
        assert_eq!(icon_for_source_type("group"), Icon::GroupFolder);
        assert_eq!(icon_for_source_type("scene"), Icon::StudioMode);
        assert_eq!(icon_for_source_type("test_pattern"), Icon::Grid);
        assert_eq!(icon_for_source_type("unknown_custom_source"), Icon::Grid);
    }

    #[test]
    fn centered_square_preserves_aspect_ratio_inside_wide_and_tall_rects() {
        let wide = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(40.0, 20.0));
        let (origin, side) = centered_square(wide);
        assert!((side - 20.0).abs() < 1e-5);
        assert!((origin.x - 20.0).abs() < 1e-5);
        assert!((origin.y - 20.0).abs() < 1e-5);

        let tall = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(12.0, 30.0));
        let (origin_t, side_t) = centered_square(tall);
        assert!((side_t - 12.0).abs() < 1e-5);
        assert!((origin_t.x - 0.0).abs() < 1e-5);
        assert!((origin_t.y - 9.0).abs() < 1e-5);
    }

    #[test]
    fn paint_icon_and_buttons_render_all_variants_without_panicking() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            for &icon in &ALL_ICONS {
                paint_icon(
                    painter,
                    Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(16.0, 16.0)),
                    icon,
                    Color32::WHITE,
                );
                // Degenerate zero/negative rects must be safely ignored.
                paint_icon(
                    painter,
                    Rect::from_min_size(Pos2::ZERO, Vec2::ZERO),
                    icon,
                    Color32::WHITE,
                );
            }

            let btn = icon_button(ui, Vec2::new(24.0, 24.0), Icon::Plus, Color32::WHITE, "Add");
            assert_eq!(btn.rect.size(), Vec2::new(24.0, 24.0));

            let flat = flat_icon_button(
                ui,
                Vec2::new(22.0, 22.0),
                Icon::Trash,
                Color32::WHITE,
                "Delete",
            );
            assert_eq!(flat.rect.size(), Vec2::new(22.0, 22.0));

            let flat_no_tip =
                flat_icon_button(ui, Vec2::new(18.0, 18.0), Icon::Undock, Color32::WHITE, "");
            assert_eq!(flat_no_tip.rect.size(), Vec2::new(18.0, 18.0));

            let inline =
                inline_icon_button(ui, Vec2::new(18.0, 18.0), Icon::EyeOpen, Color32::WHITE, "");
            assert_eq!(inline.rect.size(), Vec2::new(18.0, 18.0));
        });
        out.textures_delta.clear();
    }

    #[test]
    fn scale_alpha_clamps_factor_bounds() {
        let white = Color32::from_rgba_unmultiplied(255, 255, 255, 200);
        assert_eq!(scale_alpha(white, 0.5).a(), 100);
        assert_eq!(scale_alpha(white, -1.0).a(), 0);
        assert_eq!(scale_alpha(white, 2.0).a(), 200);
    }
}
