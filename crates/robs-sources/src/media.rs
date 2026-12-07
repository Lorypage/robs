//! Controllable media playback source (`media_source`).
//!
//! [`MediaSource`] implements a complete controllable media state machine
//! supporting play, pause, restart, stop, seeking, variable playback speed
//! (`1%..=200%`), looping, activate-to-restart, and close-when-inactive
//! semantics. When no external decoded frame has been supplied, it synthesizes
//! a live RGBA8 playback preview frame complete with a transport status emblem
//! and progress bar.

use robs_core::properties::{PathStyle, PropertySchema};
use robs_core::settings::Settings;
use robs_core::types::{MediaState, SourceCaps};

use crate::traits::{SourceDescriptor, SourceRuntime, VideoFrameRgba};

/// Stable source type identifier for [`MediaSource`].
pub const MEDIA_SOURCE_TYPE_ID: &str = "media_source";

/// Default human-readable display name for [`MediaSource`].
pub const MEDIA_SOURCE_DISPLAY_NAME: &str = "Media Source";

/// Default playback speed percentage (`100%` = real-time).
pub const DEFAULT_SPEED_PERCENT: u32 = 100;

/// Minimum allowed playback speed percentage.
pub const MIN_SPEED_PERCENT: u32 = 1;

/// Maximum allowed playback speed percentage.
pub const MAX_SPEED_PERCENT: u32 = 200;

/// Default preview frame width when a local file is configured without explicit dimensions.
pub const DEFAULT_PREVIEW_WIDTH: u32 = 1280;

/// Default preview frame height when a local file is configured without explicit dimensions.
pub const DEFAULT_PREVIEW_HEIGHT: u32 = 720;

/// Minimum allowed synthetic timeline dimension in pixels.
pub const MIN_DIMENSION: u32 = 1;

/// Maximum allowed synthetic timeline dimension in pixels.
pub const MAX_DIMENSION: u32 = 4096;

/// Controllable local media playback source with deterministic synthetic timeline support.
#[derive(Clone, Debug)]
pub struct MediaSource {
    local_file: String,
    looping: bool,
    speed_percent: u32,
    restart_on_activate: bool,
    close_when_inactive: bool,

    state: MediaState,
    has_media: bool,
    showing: bool,
    closed_by_inactivity: bool,

    duration_ms: u64,
    cursor_ms: u64,
    cursor_frac_ms: f64,

    width: u32,
    height: u32,
    generation: u64,
    last_preview_key: Option<(u32, u32, MediaState, usize)>,
    external_frame: Option<VideoFrameRgba>,
    preview_frame: Option<VideoFrameRgba>,
}

impl MediaSource {
    /// Creates a new idle [`MediaSource`] with default settings and [`MediaState::None`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            local_file: String::new(),
            looping: false,
            speed_percent: DEFAULT_SPEED_PERCENT,
            restart_on_activate: true,
            close_when_inactive: false,
            state: MediaState::None,
            has_media: false,
            showing: true,
            closed_by_inactivity: false,
            duration_ms: 0,
            cursor_ms: 0,
            cursor_frac_ms: 0.0,
            width: DEFAULT_PREVIEW_WIDTH,
            height: DEFAULT_PREVIEW_HEIGHT,
            generation: 0,
            last_preview_key: None,
            external_frame: None,
            preview_frame: None,
        }
    }

    /// Creates a new [`MediaSource`] and immediately applies `settings`.
    #[must_use]
    pub fn with_settings(settings: &Settings) -> Self {
        let mut src = Self::new();
        src.apply_settings(settings);
        src
    }

    /// Returns the static [`SourceDescriptor`] advertising this source type.
    #[must_use]
    pub const fn descriptor() -> SourceDescriptor {
        SourceDescriptor {
            type_id: MEDIA_SOURCE_TYPE_ID,
            display_name: MEDIA_SOURCE_DISPLAY_NAME,
            caps: SourceCaps::VIDEO
                .union(SourceCaps::AUDIO)
                .union(SourceCaps::CONTROLLABLE_MEDIA),
            description: "Controllable local media playback source with transport state machine.",
        }
    }

    /// Returns the current [`MediaState`] of the playback state machine.
    #[must_use]
    pub const fn state(&self) -> MediaState {
        self.state
    }

    /// Returns the total media timeline duration in milliseconds (`0` if unknown/unloaded).
    #[must_use]
    pub const fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Returns the current playback cursor position in milliseconds.
    #[must_use]
    pub const fn cursor_ms(&self) -> u64 {
        self.cursor_ms
    }

    /// Returns the configured local file path string.
    #[must_use]
    pub fn local_file(&self) -> &str {
        &self.local_file
    }

    /// Returns whether playback wraps back to the beginning upon reaching the end.
    #[must_use]
    pub const fn looping(&self) -> bool {
        self.looping
    }

    /// Returns the configured playback speed percentage in `1..=200`.
    #[must_use]
    pub const fn speed_percent(&self) -> u32 {
        self.speed_percent
    }

    /// Returns whether playback restarts from `0 ms` when the source becomes visible.
    #[must_use]
    pub const fn restart_on_activate(&self) -> bool {
        self.restart_on_activate
    }

    /// Returns whether resources and playback close when the source becomes hidden.
    #[must_use]
    pub const fn close_when_inactive(&self) -> bool {
        self.close_when_inactive
    }

    /// Loads a deterministic synthetic timeline of `duration_ms` milliseconds and
    /// `(width, height)` pixel resolution for testing or offline preview playback.
    ///
    /// Transitions immediately to [`MediaState::Playing`] when `duration_ms > 0`
    /// (or [`MediaState::Ended`] when `duration_ms == 0`) and renders the initial
    /// live playback preview frame.
    pub fn load_synthetic_timeline(&mut self, duration_ms: u64, width: u32, height: u32) {
        self.width = width.clamp(MIN_DIMENSION, MAX_DIMENSION);
        self.height = height.clamp(MIN_DIMENSION, MAX_DIMENSION);
        self.duration_ms = duration_ms;
        self.cursor_ms = 0;
        self.cursor_frac_ms = 0.0;
        self.has_media = true;
        self.closed_by_inactivity = false;
        self.external_frame = None;
        self.state = if duration_ms > 0 {
            MediaState::Playing
        } else {
            MediaState::Ended
        };
        self.render_preview_frame();
    }

    /// Supplies an externally decoded RGBA8 frame to display instead of the synthesized preview.
    pub fn set_external_frame(&mut self, mut frame: VideoFrameRgba) {
        self.generation = self.generation.saturating_add(1);
        frame.generation = self.generation;
        self.width = frame.width.max(1);
        self.height = frame.height.max(1);
        self.external_frame = Some(frame);
    }

    /// Clears any externally decoded frame, reverting to the live synthesized preview frame.
    pub fn clear_external_frame(&mut self) {
        self.external_frame = None;
        if self.has_media && !self.closed_by_inactivity {
            self.render_preview_frame();
        }
    }

    /// Starts or resumes playback.
    ///
    /// If the media is currently [`MediaState::Ended`], the cursor is rewound to
    /// `0 ms` before entering [`MediaState::Playing`].
    pub fn play(&mut self) {
        if !self.has_media {
            return;
        }
        self.closed_by_inactivity = false;
        if self.state == MediaState::Ended {
            self.cursor_ms = 0;
            self.cursor_frac_ms = 0.0;
        }
        if self.duration_ms == 0 && self.local_file.is_empty() {
            self.state = MediaState::Ended;
        } else {
            self.state = MediaState::Playing;
        }
        if self.external_frame.is_none() {
            self.render_preview_frame();
        }
    }

    /// Pauses playback at the current cursor position if currently playing, opening, or buffering.
    pub fn pause(&mut self) {
        if matches!(
            self.state,
            MediaState::Playing | MediaState::Opening | MediaState::Buffering
        ) {
            self.state = MediaState::Paused;
            if self.external_frame.is_none() {
                self.render_preview_frame();
            }
        }
    }

    /// Rewinds the playback cursor to `0 ms` and starts playback.
    pub fn restart(&mut self) {
        if !self.has_media {
            return;
        }
        self.closed_by_inactivity = false;
        self.cursor_ms = 0;
        self.cursor_frac_ms = 0.0;
        self.state = if self.duration_ms == 0 && self.local_file.is_empty() {
            MediaState::Ended
        } else {
            MediaState::Playing
        };
        if self.external_frame.is_none() {
            self.render_preview_frame();
        }
    }

    /// Stops playback and resets the cursor to `0 ms`.
    pub fn stop(&mut self) {
        if !self.has_media {
            return;
        }
        self.cursor_ms = 0;
        self.cursor_frac_ms = 0.0;
        self.state = MediaState::Stopped;
        if self.external_frame.is_none() && !self.closed_by_inactivity {
            self.render_preview_frame();
        }
    }

    /// Seeks the playback cursor to `position_ms`, clamped to `0..=duration_ms`.
    ///
    /// Seeking strictly before the end while in [`MediaState::Ended`] transitions
    /// to [`MediaState::Paused`] so playback can be resumed from the target position.
    pub fn seek_ms(&mut self, position_ms: u64) {
        if !self.has_media {
            return;
        }
        let clamped = if self.duration_ms > 0 {
            position_ms.min(self.duration_ms)
        } else {
            0
        };
        self.cursor_ms = clamped;
        self.cursor_frac_ms = clamped as f64;
        if self.state == MediaState::Ended && clamped < self.duration_ms {
            self.state = MediaState::Paused;
        }
        if self.external_frame.is_none() && !self.closed_by_inactivity {
            self.render_preview_frame();
        }
    }

    fn render_preview_frame(&mut self) {
        let progress = if self.duration_ms > 0 {
            (self.cursor_frac_ms / self.duration_ms as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let w = self.width as usize;
        let margin_x = (w / 16).min(w / 4);
        let bar_w = w.saturating_sub(margin_x).saturating_sub(margin_x);
        let filled_w = ((progress * bar_w as f64).round() as usize).min(bar_w);
        let key = (self.width, self.height, self.state, filled_w);
        if self.preview_frame.is_some() && self.last_preview_key == Some(key) {
            return;
        }
        self.last_preview_key = Some(key);
        self.generation = self.generation.saturating_add(1);
        let data = render_media_preview(self.width, self.height, self.state, progress);
        self.preview_frame = Some(VideoFrameRgba {
            width: self.width,
            height: self.height,
            data,
            generation: self.generation,
        });
    }
}

impl Default for MediaSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRuntime for MediaSource {
    fn type_id(&self) -> &'static str {
        MEDIA_SOURCE_TYPE_ID
    }

    fn display_name(&self) -> &'static str {
        MEDIA_SOURCE_DISPLAY_NAME
    }

    fn caps(&self) -> SourceCaps {
        SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::CONTROLLABLE_MEDIA
    }

    fn property_schema(&self) -> PropertySchema {
        PropertySchema::builder()
            .path(
                "local_file",
                "Local File",
                PathStyle::FileOpen,
                "Media Files (*.mp4 *.mkv *.mov *.webm *.flv *.ts *.mp3 *.wav *.ogg *.flac);;All Files (*.*)",
                "",
            )
            .tooltip("Path to a local audio or video media file.")
            .bool("looping", "Loop")
            .tooltip("Automatically restart playback from the beginning upon reaching the end.")
            .int_slider(
                "speed_percent",
                "Speed",
                i64::from(MIN_SPEED_PERCENT),
                i64::from(MAX_SPEED_PERCENT),
                1,
            )
            .suffix("%")
            .tooltip("Playback speed as a percentage of real-time (1%–200%).")
            .bool(
                "restart_on_activate",
                "Restart playback when source becomes active",
            )
            .tooltip("Rewind and start playback whenever this source becomes visible.")
            .bool("close_when_inactive", "Close file when inactive")
            .tooltip("Stop playback and release frame buffers while this source is hidden.")
            .build()
    }

    fn default_settings(&self) -> Settings {
        let mut settings = Settings::new();
        settings.set_default_str("local_file", "");
        settings.set_default_bool("looping", false);
        settings.set_default_i64("speed_percent", i64::from(DEFAULT_SPEED_PERCENT));
        settings.set_default_bool("restart_on_activate", true);
        settings.set_default_bool("close_when_inactive", false);
        settings
    }

    fn apply_settings(&mut self, settings: &Settings) {
        let local_file = if settings.contains_key("local_file") {
            settings.get_string("local_file")
        } else {
            String::new()
        };
        let looping = if settings.contains_key("looping") {
            settings.get_bool("looping")
        } else {
            false
        };
        let speed_percent = if settings.contains_key("speed_percent") {
            settings
                .get_i64("speed_percent")
                .clamp(i64::from(MIN_SPEED_PERCENT), i64::from(MAX_SPEED_PERCENT)) as u32
        } else {
            DEFAULT_SPEED_PERCENT
        };
        let restart_on_activate = if settings.contains_key("restart_on_activate") {
            settings.get_bool("restart_on_activate")
        } else {
            true
        };
        let close_when_inactive = if settings.contains_key("close_when_inactive") {
            settings.get_bool("close_when_inactive")
        } else {
            false
        };

        let file_changed = local_file != self.local_file;
        self.local_file = local_file;
        self.looping = looping;
        self.speed_percent = speed_percent;
        self.restart_on_activate = restart_on_activate;
        self.close_when_inactive = close_when_inactive;

        if file_changed {
            self.external_frame = None;
            self.cursor_ms = 0;
            self.cursor_frac_ms = 0.0;
            if self.local_file.is_empty() {
                self.has_media = false;
                self.duration_ms = 0;
                self.state = MediaState::None;
                self.closed_by_inactivity = false;
                self.preview_frame = None;
            } else {
                self.has_media = true;
                self.closed_by_inactivity = !self.showing && self.close_when_inactive;
                if self.closed_by_inactivity {
                    self.state = MediaState::Stopped;
                    self.preview_frame = None;
                } else {
                    self.state = MediaState::Playing;
                    self.render_preview_frame();
                }
            }
        }
    }

    fn tick(&mut self, dt_sec: f32) {
        if !dt_sec.is_finite() || dt_sec <= 0.0 {
            return;
        }
        if !self.has_media || self.closed_by_inactivity || self.state != MediaState::Playing {
            return;
        }

        let delta_ms = f64::from(dt_sec) * 1000.0 * (f64::from(self.speed_percent) / 100.0);
        self.cursor_frac_ms += delta_ms;

        if self.duration_ms > 0 {
            let dur = self.duration_ms as f64;
            if self.cursor_frac_ms >= dur {
                if self.looping {
                    self.cursor_frac_ms = self.cursor_frac_ms.rem_euclid(dur);
                    self.cursor_ms = (self.cursor_frac_ms.floor() as u64)
                        .min(self.duration_ms.saturating_sub(1));
                } else {
                    self.cursor_frac_ms = dur;
                    self.cursor_ms = self.duration_ms;
                    self.state = MediaState::Ended;
                }
            } else {
                self.cursor_ms = self.cursor_frac_ms.floor() as u64;
            }
        } else {
            self.cursor_ms = self.cursor_frac_ms.floor() as u64;
        }

        if self.external_frame.is_none() {
            self.render_preview_frame();
        }
    }

    fn video_frame(&self) -> Option<&VideoFrameRgba> {
        if self.closed_by_inactivity {
            return None;
        }
        self.external_frame
            .as_ref()
            .or(self.preview_frame.as_ref())
    }

    fn set_showing(&mut self, showing: bool) {
        let was_showing = self.showing;
        self.showing = showing;
        if was_showing == showing || !self.has_media {
            return;
        }

        if showing {
            let was_closed = self.closed_by_inactivity;
            self.closed_by_inactivity = false;
            if self.restart_on_activate {
                self.restart();
            } else if was_closed {
                self.play();
            }
        } else if self.close_when_inactive {
            self.closed_by_inactivity = true;
            self.state = MediaState::Stopped;
            self.cursor_ms = 0;
            self.cursor_frac_ms = 0.0;
            self.preview_frame = None;
            self.last_preview_key = None;
            self.external_frame = None;
        }
    }
}

/// Renders a live studio preview frame depicting the playback state emblem and progress bar.
fn render_media_preview(width: u32, height: u32, state: MediaState, progress: f64) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut data = vec![0u8; w * h * 4];

    // 1. Subtle vertical dark slate gradient backdrop.
    for y in 0..h {
        let t = if h > 1 {
            (y as f32) / ((h - 1) as f32)
        } else {
            0.0
        };
        let r = (24.0 - 10.0 * t) as u8;
        let g = (29.0 - 12.0 * t) as u8;
        let b = (40.0 - 16.0 * t) as u8;
        let row_start = y * w * 4;
        for x in 0..w {
            let idx = row_start + x * 4;
            data[idx] = r;
            data[idx + 1] = g;
            data[idx + 2] = b;
            data[idx + 3] = 255;
        }
    }

    // 2. Centered transport state emblem when dimensions are large enough.
    if w >= 12 && h >= 12 {
        draw_state_emblem(&mut data, w, h, state);
    }

    // 3. Bottom progress bar track, filled progress segment, and playhead knob.
    let margin_x = (w / 16).min(w / 4);
    let bar_x0 = margin_x;
    let bar_x1 = w.saturating_sub(margin_x);
    let bar_w = bar_x1.saturating_sub(bar_x0);

    if bar_w > 0 {
        let bar_h = (h / 18).max(1).min(h);
        let bar_y1 = h.saturating_sub((h / 14).min(h.saturating_sub(bar_h)));
        let bar_y0 = bar_y1.saturating_sub(bar_h);

        let fill_color = match state {
            MediaState::Playing => [56, 160, 255, 255],
            MediaState::Paused => [242, 184, 48, 255],
            MediaState::Stopped => [140, 148, 164, 255],
            MediaState::Ended => [76, 198, 148, 255],
            MediaState::Error => [230, 72, 72, 255],
            _ => [110, 120, 140, 255],
        };
        let track_color = [52, 58, 74, 255];
        let filled_w = ((progress.clamp(0.0, 1.0) * bar_w as f64).round() as usize).min(bar_w);

        for y in bar_y0..bar_y1 {
            for dx in 0..bar_w {
                let color = if dx < filled_w {
                    fill_color
                } else {
                    track_color
                };
                set_pixel(&mut data, w, bar_x0 + dx, y, color);
            }
        }

        // Crisp white playhead indicator at the progress edge.
        let head_x = (bar_x0 + filled_w).min(bar_x1.saturating_sub(1));
        let head_half = (bar_h / 3).max(1);
        let hx0 = head_x.saturating_sub(head_half).max(bar_x0);
        let hx1 = (head_x + head_half + 1).min(bar_x1);
        for y in bar_y0..bar_y1 {
            for x in hx0..hx1 {
                set_pixel(&mut data, w, x, y, [255, 255, 255, 255]);
            }
        }
    }

    data
}

fn draw_state_emblem(data: &mut [u8], w: usize, h: usize, state: MediaState) {
    let size = (w.min(h) / 5).max(6);
    let cx = w / 2;
    let cy = (h * 45) / 100;
    let half = size / 2;
    let x0 = cx.saturating_sub(half);
    let y0 = cy.saturating_sub(half);

    match state {
        MediaState::Playing => {
            // Right-pointing play triangle.
            let color = [96, 214, 134, 255];
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                let dist_from_mid = dy.abs_diff(half);
                let span = size.saturating_sub(dist_from_mid * 2);
                for dx in 0..span {
                    let x = x0 + dx;
                    if x < w {
                        set_pixel(data, w, x, y, color);
                    }
                }
            }
        }
        MediaState::Paused => {
            // Two vertical pause bars.
            let color = [242, 184, 48, 255];
            let bar_w = (size / 3).max(2);
            let right_x0 = x0 + size.saturating_sub(bar_w);
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                for dx in 0..bar_w {
                    if x0 + dx < w {
                        set_pixel(data, w, x0 + dx, y, color);
                    }
                    if right_x0 + dx < w {
                        set_pixel(data, w, right_x0 + dx, y, color);
                    }
                }
            }
        }
        MediaState::Stopped => {
            // Solid stop square.
            let color = [196, 92, 92, 255];
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                for dx in 0..size {
                    let x = x0 + dx;
                    if x < w {
                        set_pixel(data, w, x, y, color);
                    }
                }
            }
        }
        _ => {
            // Hollow outline square for Ended / Opening / Buffering / Error.
            let color = [132, 174, 224, 255];
            let border = (size / 6).max(1);
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                for dx in 0..size {
                    let x = x0 + dx;
                    if x < w
                        && (dx < border
                            || dy < border
                            || dx >= size - border
                            || dy >= size - border)
                    {
                        set_pixel(data, w, x, y, color);
                    }
                }
            }
        }
    }
}

#[inline]
fn set_pixel(data: &mut [u8], width: usize, x: usize, y: usize, rgba: [u8; 4]) {
    let idx = (y * width + x) * 4;
    data[idx..idx + 4].copy_from_slice(&rgba);
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::properties::{NumberStyle, PropertyKind};

    #[test]
    fn defaults_caps_and_property_schema() {
        let src = MediaSource::new();
        assert_eq!(src.type_id(), "media_source");
        assert_eq!(src.display_name(), "Media Source");
        assert_eq!(
            src.caps(),
            SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::CONTROLLABLE_MEDIA
        );
        assert_eq!(MediaSource::descriptor().caps, src.caps());
        assert_eq!(src.state(), MediaState::None);
        assert_eq!(src.duration_ms(), 0);
        assert_eq!(src.cursor_ms(), 0);
        assert_eq!(src.local_file(), "");
        assert!(!src.looping());
        assert_eq!(src.speed_percent(), 100);
        assert!(src.restart_on_activate());
        assert!(!src.close_when_inactive());
        assert!(src.video_frame().is_none());

        let defaults = src.default_settings();
        assert_eq!(defaults.get_str("local_file"), "");
        assert!(!defaults.get_bool("looping"));
        assert_eq!(defaults.get_i64("speed_percent"), 100);
        assert!(defaults.get_bool("restart_on_activate"));
        assert!(!defaults.get_bool("close_when_inactive"));

        let schema = src.property_schema();
        assert!(matches!(
            schema.find("local_file").expect("local_file").kind,
            PropertyKind::Path {
                style: PathStyle::FileOpen,
                ..
            }
        ));
        assert_eq!(
            schema.find("speed_percent").expect("speed_percent").kind,
            PropertyKind::Int {
                min: 1,
                max: 200,
                step: 1,
                style: NumberStyle::Slider,
                suffix: Some("%".into()),
            }
        );
        assert!(schema.find("looping").is_some());
        assert!(schema.find("restart_on_activate").is_some());
        assert!(schema.find("close_when_inactive").is_some());
    }

    #[test]
    fn synthetic_timeline_playback_speed_looping_and_controls() {
        let mut src = MediaSource::new();
        src.load_synthetic_timeline(10_000, 160, 90);
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.duration_ms(), 10_000);
        assert_eq!(src.cursor_ms(), 0);

        let frame_start = src.video_frame().expect("preview frame").clone();
        assert!(frame_start.is_valid());
        assert_eq!(frame_start.width, 160);
        assert_eq!(frame_start.height, 90);

        // Advance 2.5 seconds at 100% speed -> 2500 ms.
        src.tick(2.5);
        assert_eq!(src.cursor_ms(), 2_500);
        assert_eq!(src.state(), MediaState::Playing);
        let frame_mid = src.video_frame().expect("preview frame").clone();
        assert!(frame_mid.generation > frame_start.generation);
        assert_ne!(
            frame_start.data, frame_mid.data,
            "progress bar visual should advance with cursor"
        );

        // Pause freezes cursor even across ticks.
        src.pause();
        assert_eq!(src.state(), MediaState::Paused);
        src.tick(5.0);
        assert_eq!(src.cursor_ms(), 2_500);

        // Increase speed to 200% and resume.
        let mut settings = src.default_settings();
        settings.set_i64("speed_percent", 200);
        src.apply_settings(&settings);
        assert_eq!(src.speed_percent(), 200);

        src.play();
        assert_eq!(src.state(), MediaState::Playing);
        src.tick(2.0); // 2s * 200% = 4000 ms -> 6500 ms.
        assert_eq!(src.cursor_ms(), 6_500);

        // Non-looping reaches Ended at duration_ms.
        src.tick(5.0);
        assert_eq!(src.cursor_ms(), 10_000);
        assert_eq!(src.state(), MediaState::Ended);

        // Play from Ended rewinds to 0 and resumes Playing.
        src.play();
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 0);

        // Enable looping and wrap past end.
        settings.set_bool("looping", true);
        settings.set_i64("speed_percent", 100);
        src.apply_settings(&settings);
        src.tick(12.5); // 12500 ms % 10000 ms = 2500 ms.
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 2_500);

        // Seek clamps to duration_ms and stop resets cursor to 0.
        src.seek_ms(99_999);
        assert_eq!(src.cursor_ms(), 10_000);
        src.stop();
        assert_eq!(src.state(), MediaState::Stopped);
        assert_eq!(src.cursor_ms(), 0);

        // Restart transitions Stopped -> Playing from 0.
        src.restart();
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 0);
    }

    #[test]
    fn seek_from_ended_transitions_to_paused() {
        let mut src = MediaSource::new();
        src.load_synthetic_timeline(4_000, 80, 45);
        src.tick(5.0);
        assert_eq!(src.state(), MediaState::Ended);
        assert_eq!(src.cursor_ms(), 4_000);

        src.seek_ms(1_500);
        assert_eq!(src.cursor_ms(), 1_500);
        assert_eq!(src.state(), MediaState::Paused);
    }

    #[test]
    fn showing_transitions_respect_restart_and_close_when_inactive() {
        let mut src = MediaSource::new();
        let mut settings = src.default_settings();
        settings.set_bool("restart_on_activate", true);
        settings.set_bool("close_when_inactive", true);
        src.apply_settings(&settings);

        src.load_synthetic_timeline(10_000, 64, 36);
        src.tick(3.0);
        assert_eq!(src.cursor_ms(), 3_000);
        assert!(src.video_frame().is_some());

        // Hiding with close_when_inactive stops and releases the preview frame.
        src.set_showing(false);
        assert_eq!(src.state(), MediaState::Stopped);
        assert_eq!(src.cursor_ms(), 0);
        assert!(src.video_frame().is_none());

        // Re-showing restarts playback and restores the preview frame.
        src.set_showing(true);
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 0);
        assert!(src.video_frame().is_some());
    }

    #[test]
    fn external_frame_overrides_preview_until_cleared() {
        let mut src = MediaSource::new();
        src.load_synthetic_timeline(5_000, 64, 36);

        let mut ext = VideoFrameRgba::new_zeroed(4, 4, 0);
        ext.data[0..4].copy_from_slice(&[11, 22, 33, 255]);
        src.set_external_frame(ext);

        let current = src.video_frame().expect("external frame");
        assert_eq!(current.width, 4);
        assert_eq!(current.pixel(0, 0), Some([11, 22, 33, 255]));

        src.clear_external_frame();
        let restored = src.video_frame().expect("restored preview frame");
        assert_eq!(restored.width, 4);
        assert_eq!(restored.height, 4);
    }

    #[test]
    fn local_file_setting_and_speed_clamping() {
        let mut src = MediaSource::new();
        let mut settings = Settings::new();
        settings.set_str("local_file", "/videos/demo.mp4");
        settings.set_i64("speed_percent", 500);
        src.apply_settings(&settings);

        assert_eq!(src.local_file(), "/videos/demo.mp4");
        assert_eq!(src.speed_percent(), MAX_SPEED_PERCENT);
        assert_eq!(src.state(), MediaState::Playing);
        assert!(src.video_frame().is_some());

        // Clearing local_file resets back to MediaState::None.
        settings.set_str("local_file", "");
        settings.set_i64("speed_percent", 0);
        src.apply_settings(&settings);
        assert_eq!(src.speed_percent(), MIN_SPEED_PERCENT);
        assert_eq!(src.state(), MediaState::None);
        assert!(src.video_frame().is_none());
    }
}
