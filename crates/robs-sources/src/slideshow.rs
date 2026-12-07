//! Multi-image slideshow source with automatic/manual advance, playback modes,
//! directory scanning, and crossfade/cut transitions.
//!
//! [`SlideshowSource`] models OBS Studio's Image Slide Show v2 source. It loads
//! individual image files and non-recursively scans configured directories for
//! supported image extensions, supports loop, play-once (with optional hide to
//! transparent), and randomized playback, and blends outgoing/incoming slides in
//! premultiplied RGBA8 during fade transitions.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use robs_core::properties::{EditableListStyle, ListOption, ListStyle, PropertySchema};
use robs_core::settings::Settings;
use robs_core::types::SourceCaps;
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::image_source::{decode_image_frames, premultiply_rgba};
use crate::traits::{SourceRuntime, VideoFrameRgba};

/// Default time each slide remains visible before advancing, in milliseconds.
const DEFAULT_SLIDE_TIME_MS: i64 = 2000;

/// Default transition duration between slides, in milliseconds.
const DEFAULT_TRANSITION_SPEED_MS: i64 = 700;

/// File filter string for the editable image list property.
const SLIDESHOW_FILE_FILTER: &str =
    "Image Files (*.bmp *.tga *.png *.jpeg *.jpg *.gif *.webp);;All Files (*.*)";

/// Supported image file extensions for non-recursive directory scanning.
const SUPPORTED_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "bmp", "tga", "gif", "webp"];

/// Playback ordering and end-of-list behavior for [`SlideshowSource`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SlidePlaybackMode {
    /// Loop continuously from the last slide back to the first.
    Loop,
    /// Play through the slide list once and stop at the end (optionally hiding to transparent).
    Once,
    /// Present slides in a shuffled random order without immediate repeats.
    Random,
}

/// Visual transition effect applied when switching between slides.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SlideTransitionKind {
    /// Instantaneous switch with no blending.
    Cut,
    /// Linear crossfade blending outgoing and incoming premultiplied RGBA8 frames.
    Fade,
}

/// Slide advancement mode (automatic timer vs manual control).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SlideAdvanceMode {
    /// Automatically advance after `slide_time_ms`.
    Auto,
    /// Only advance when explicitly driven via `next_slide` / `prev_slide` / `restart`.
    Manual,
}

/// A decoded premultiplied RGBA8 slide stored in memory.
#[derive(Clone, Debug)]
struct SlideFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// Active fade transition interpolating between an outgoing and incoming slide.
#[derive(Clone, Debug)]
struct ActiveTransition {
    /// Outgoing slide index, or `None` when fading in from transparent.
    from_index: Option<usize>,
    /// Incoming slide index, or `None` when fading out to transparent (`Once` + `hide`).
    to_index: Option<usize>,
    /// Elapsed transition time in milliseconds.
    elapsed_ms: f64,
    /// Total transition duration in milliseconds (always `> 0.0`).
    duration_ms: f64,
}

/// Built-in image slideshow source supporting automatic/manual advance,
/// loop/once/random playback, directory scanning, and cut/fade transitions.
#[derive(Clone, Debug)]
pub struct SlideshowSource {
    /// Automatic vs manual advancement mode.
    advance_mode: SlideAdvanceMode,
    /// Transition kind between slides (`Cut` or `Fade`).
    transition: SlideTransitionKind,
    /// Duration each slide stays on screen before advancing, in milliseconds.
    slide_time_ms: u64,
    /// Duration of `Fade` transitions, in milliseconds.
    transition_speed_ms: u64,
    /// Playback order / repeat mode.
    playback_mode: SlidePlaybackMode,
    /// When `true` in [`SlidePlaybackMode::Once`], fades/hides to transparent after the last slide.
    hide_when_done: bool,
    /// Raw configured file/directory entries from the last `apply_settings` call.
    configured_entries: Vec<String>,
    /// Decoded slides in premultiplied RGBA8.
    slides: Vec<SlideFrame>,
    /// Index of the current slide within `slides`.
    current_index: usize,
    /// Shuffled index order used in [`SlidePlaybackMode::Random`].
    random_order: Vec<usize>,
    /// Current cursor inside `random_order`.
    random_cursor: usize,
    /// Internal xorshift64* PRNG state for shuffle ordering.
    rng_state: u64,
    /// Elapsed time on the current slide in milliseconds.
    slide_elapsed_ms: f64,
    /// Active crossfade transition, if one is currently in progress.
    active_transition: Option<ActiveTransition>,
    /// Whether `Once` playback has reached the end of the slideshow.
    finished: bool,
    /// Whether automatic playback is currently paused or stopped.
    paused: bool,
    /// Whether the slideshow is currently hidden to transparent.
    hidden: bool,
    /// Current composited output frame returned by [`SourceRuntime::video_frame`].
    output_frame: Option<VideoFrameRgba>,
    /// Monotonically increasing frame generation counter.
    generation: u64,
}

impl SlideshowSource {
    /// Creates a new [`SlideshowSource`] with OBS Slideshow v2 default settings and no slides.
    #[must_use]
    pub fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;

        Self {
            advance_mode: SlideAdvanceMode::Auto,
            transition: SlideTransitionKind::Fade,
            slide_time_ms: DEFAULT_SLIDE_TIME_MS as u64,
            transition_speed_ms: DEFAULT_TRANSITION_SPEED_MS as u64,
            playback_mode: SlidePlaybackMode::Loop,
            hide_when_done: false,
            configured_entries: Vec::new(),
            slides: Vec::new(),
            current_index: 0,
            random_order: Vec::new(),
            random_cursor: 0,
            rng_state: seed,
            slide_elapsed_ms: 0.0,
            active_transition: None,
            finished: false,
            paused: false,
            hidden: false,
            output_frame: None,
            generation: 0,
        }
    }

    /// Returns the total number of loaded slides.
    #[must_use]
    pub fn slide_count(&self) -> usize {
        self.slides.len()
    }

    /// Returns the zero-based index of the current slide.
    #[must_use]
    pub fn current_index(&self) -> usize {
        self.current_index
    }

    /// Returns the configured [`SlidePlaybackMode`].
    #[must_use]
    pub fn playback_mode(&self) -> SlidePlaybackMode {
        self.playback_mode
    }

    /// Returns the configured [`SlideTransitionKind`].
    #[must_use]
    pub fn transition_kind(&self) -> SlideTransitionKind {
        self.transition
    }

    /// Returns `true` if the slideshow is currently hidden to a transparent frame.
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// Returns `true` if playback finished in [`SlidePlaybackMode::Once`].
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Returns `true` if a fade transition is currently in progress.
    #[must_use]
    pub fn is_transitioning(&self) -> bool {
        self.active_transition.is_some()
    }

    /// Returns `true` if slideshow playback is currently paused or stopped.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns `true` if the slideshow has loaded slides and is actively playing.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        !self.slides.is_empty()
            && !self.paused
            && !self.finished
            && self.advance_mode == SlideAdvanceMode::Auto
    }

    /// Starts or resumes automatic slideshow playback.
    ///
    /// If playback had finished in [`SlidePlaybackMode::Once`], this restarts from the first slide.
    pub fn play(&mut self) {
        if self.slides.is_empty() {
            return;
        }
        if self.finished {
            self.restart();
        } else {
            self.paused = false;
        }
    }

    /// Pauses automatic slideshow advancement and any active fade transition.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Stops slideshow playback and resets to the first slide.
    pub fn stop(&mut self) {
        self.paused = true;
        self.finished = false;
        self.hidden = false;
        self.slide_elapsed_ms = 0.0;
        self.active_transition = None;
        if self.slides.is_empty() {
            self.current_index = 0;
            self.output_frame = None;
        } else {
            self.current_index = 0;
            self.align_random_cursor_to_current();
            self.set_output_to_slide(0);
        }
    }

    /// Appends an in-memory slide from straight (non-premultiplied) RGBA8 pixel data.
    ///
    /// Primarily useful for deterministic unit tests and programmatic slide decks. If `width == 0`,
    /// `height == 0`, or `rgba.len() != width * height * 4`, the call is ignored and a warning is
    /// logged.
    pub fn add_in_memory_slide(&mut self, width: u32, height: u32, mut rgba: Vec<u8>) {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4));
        if width == 0 || height == 0 || expected != Some(rgba.len()) {
            warn!(
                width,
                height,
                len = rgba.len(),
                "SlideshowSource::add_in_memory_slide received invalid dimensions or buffer length"
            );
            return;
        }

        premultiply_rgba(&mut rgba, false);
        let was_empty = self.slides.is_empty();
        self.slides.push(SlideFrame {
            width,
            height,
            data: rgba,
        });

        self.rebuild_random_order(None);

        if was_empty {
            self.current_index = 0;
            self.finished = false;
            self.hidden = false;
            self.slide_elapsed_ms = 0.0;
            self.active_transition = None;
            self.set_output_to_slide(0);
        }
        self.align_random_cursor_to_current();
    }

    /// Advances to the next slide according to the active [`SlidePlaybackMode`].
    pub fn next_slide(&mut self) {
        self.advance_one_slide(0.0);
    }

    /// Steps backward to the previous slide according to the active [`SlidePlaybackMode`].
    pub fn prev_slide(&mut self) {
        if self.slides.is_empty() {
            return;
        }

        let from = if self.hidden {
            None
        } else {
            Some(self.current_index)
        };

        let target = match self.playback_mode {
            SlidePlaybackMode::Loop => {
                if self.current_index == 0 {
                    self.slides.len() - 1
                } else {
                    self.current_index - 1
                }
            }
            SlidePlaybackMode::Once => self.current_index.saturating_sub(1),
            SlidePlaybackMode::Random => {
                if self.random_order.len() != self.slides.len() {
                    self.rebuild_random_order(None);
                    self.align_random_cursor_to_current();
                }
                if self.random_cursor == 0 {
                    self.random_cursor = self.random_order.len() - 1;
                } else {
                    self.random_cursor -= 1;
                }
                self.random_order[self.random_cursor]
            }
        };

        self.finished = false;
        self.hidden = false;
        self.slide_elapsed_ms = 0.0;
        self.current_index = target;
        self.begin_transition(from, Some(target), 0.0);
    }

    /// Restarts the slideshow from the beginning, clearing any finished/hidden/paused state.
    pub fn restart(&mut self) {
        self.finished = false;
        self.paused = false;
        self.hidden = false;
        self.slide_elapsed_ms = 0.0;
        self.active_transition = None;

        if self.slides.is_empty() {
            self.current_index = 0;
            self.output_frame = None;
            return;
        }

        if self.playback_mode == SlidePlaybackMode::Random {
            self.rebuild_random_order(None);
            self.random_cursor = 0;
            self.current_index = self.random_order[0];
        } else {
            self.current_index = 0;
        }

        self.set_output_to_slide(self.current_index);
    }

    /// Increments the output frame generation counter.
    fn next_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    /// Advances the internal xorshift64* PRNG and returns a pseudo-random `u64`.
    fn next_rng(&mut self) -> u64 {
        let mut x = self.rng_state;
        if x == 0 {
            x = 0x9E37_79B9_7F4A_7C15;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Rebuilds the shuffled slide index permutation, optionally avoiding `avoid_first` at index 0.
    fn rebuild_random_order(&mut self, avoid_first: Option<usize>) {
        let n = self.slides.len();
        self.random_order = (0..n).collect();
        if n <= 1 {
            self.random_cursor = 0;
            return;
        }

        // Fisher-Yates shuffle.
        for i in (1..n).rev() {
            let j = (self.next_rng() as usize) % (i + 1);
            self.random_order.swap(i, j);
        }

        if let Some(avoid) = avoid_first
            && self.random_order[0] == avoid
        {
            self.random_order.swap(0, n - 1);
        }

        self.random_cursor = 0;
    }

    /// Moves `self.current_index` to slot 0 of `self.random_order` and resets `random_cursor` to `0`
    /// so the next random advance is guaranteed to pick a different slide when `slides.len() > 1`.
    fn align_random_cursor_to_current(&mut self) {
        if let Some(pos) = self
            .random_order
            .iter()
            .position(|&idx| idx == self.current_index)
        {
            self.random_order.swap(0, pos);
        }
        self.random_cursor = 0;
    }

    /// Sets `output_frame` directly to a copy of slide `index`.
    fn set_output_to_slide(&mut self, index: usize) {
        if let Some((width, height, data)) = self
            .slides
            .get(index)
            .map(|slide| (slide.width, slide.height, slide.data.clone()))
        {
            self.next_generation();
            self.output_frame = Some(VideoFrameRgba {
                width,
                height,
                data,
                generation: self.generation,
            });
        }
    }

    /// Sets `output_frame` to a fully transparent RGBA8 buffer matching `width x height`.
    fn set_output_transparent(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            self.output_frame = None;
            return;
        }
        self.next_generation();
        self.output_frame = Some(VideoFrameRgba {
            width,
            height,
            data: vec![0u8; (width as usize) * (height as usize) * 4],
            generation: self.generation,
        });
    }

    /// Advances forward by one slide step, carrying over `carry_ms` into any transition.
    fn advance_one_slide(&mut self, carry_ms: f64) {
        if self.slides.is_empty() {
            return;
        }

        let len = self.slides.len();
        let from = if self.hidden {
            None
        } else {
            Some(self.current_index)
        };

        match self.playback_mode {
            SlidePlaybackMode::Loop => {
                if len == 1 {
                    self.slide_elapsed_ms = carry_ms;
                    return;
                }
                let next = (self.current_index + 1) % len;
                self.current_index = next;
                self.finished = false;
                self.hidden = false;
                self.slide_elapsed_ms = 0.0;
                self.begin_transition(from, Some(next), carry_ms);
            }
            SlidePlaybackMode::Once => {
                if self.finished {
                    return;
                }
                if self.current_index + 1 < len {
                    let next = self.current_index + 1;
                    self.current_index = next;
                    self.slide_elapsed_ms = 0.0;
                    self.begin_transition(from, Some(next), carry_ms);
                } else {
                    self.finished = true;
                    self.slide_elapsed_ms = 0.0;
                    if self.hide_when_done {
                        self.hidden = true;
                        self.begin_transition(from, None, carry_ms);
                    }
                }
            }
            SlidePlaybackMode::Random => {
                if len == 1 {
                    self.slide_elapsed_ms = carry_ms;
                    return;
                }
                if self.random_order.len() != len {
                    self.rebuild_random_order(Some(self.current_index));
                } else if self.random_cursor + 1 < len {
                    self.random_cursor += 1;
                } else {
                    self.rebuild_random_order(Some(self.current_index));
                }
                let next = self.random_order[self.random_cursor];
                self.current_index = next;
                self.finished = false;
                self.hidden = false;
                self.slide_elapsed_ms = 0.0;
                self.begin_transition(from, Some(next), carry_ms);
            }
        }
    }

    /// Starts either an instantaneous cut or a crossfade transition from `from` to `to`.
    fn begin_transition(&mut self, from: Option<usize>, to: Option<usize>, carry_ms: f64) {
        if self.transition == SlideTransitionKind::Cut || self.transition_speed_ms == 0 {
            self.active_transition = None;
            self.apply_transition_endpoint(from, to);
            if !self.finished {
                self.slide_elapsed_ms = carry_ms;
            }
            return;
        }

        let duration_ms = self.transition_speed_ms as f64;
        if carry_ms >= duration_ms {
            self.active_transition = None;
            self.apply_transition_endpoint(from, to);
            if !self.finished {
                self.slide_elapsed_ms = carry_ms - duration_ms;
            }
            return;
        }

        self.active_transition = Some(ActiveTransition {
            from_index: from,
            to_index: to,
            elapsed_ms: carry_ms.max(0.0),
            duration_ms,
        });
        self.render_active_transition();
    }

    /// Finalizes `output_frame` at the destination of a transition.
    fn apply_transition_endpoint(&mut self, from: Option<usize>, to: Option<usize>) {
        match to {
            Some(idx) => self.set_output_to_slide(idx),
            None => {
                let (w, h) = from
                    .and_then(|idx| self.slides.get(idx))
                    .map(|s| (s.width, s.height))
                    .or_else(|| self.output_frame.as_ref().map(|f| (f.width, f.height)))
                    .unwrap_or((0, 0));
                self.set_output_transparent(w, h);
            }
        }
    }

    /// Renders the currently active fade transition frame into `self.output_frame`.
    fn render_active_transition(&mut self) {
        let Some(tr) = &self.active_transition else {
            return;
        };

        let t = (tr.elapsed_ms / tr.duration_ms).clamp(0.0, 1.0) as f32;
        let from_slide = tr.from_index.and_then(|idx| self.slides.get(idx));
        let to_slide = tr.to_index.and_then(|idx| self.slides.get(idx));

        let Some((width, height, data)) = blend_slides(from_slide, to_slide, t) else {
            self.output_frame = None;
            return;
        };

        self.next_generation();
        self.output_frame = Some(VideoFrameRgba {
            width,
            height,
            data,
            generation: self.generation,
        });
    }

    /// Reloads all slides from the configured path/directory entries.
    fn reload_slides_from_entries(&mut self) {
        let mut resolved_paths = Vec::new();
        for entry in &self.configured_entries {
            let path = Path::new(entry);
            if path.is_dir() {
                resolved_paths.extend(scan_directory_images(path));
            } else if path.is_file() {
                resolved_paths.push(path.to_path_buf());
            } else if !entry.is_empty() {
                warn!(path = %entry, "SlideshowSource path does not exist");
            }
        }

        let mut loaded = Vec::new();
        for path in resolved_paths {
            match decode_image_frames(&path, false) {
                Ok(mut frames) if !frames.is_empty() => {
                    let (width, height, data, _) = frames.swap_remove(0);
                    loaded.push(SlideFrame {
                        width,
                        height,
                        data,
                    });
                }
                Ok(_) => {
                    warn!(path = %path.display(), "SlideshowSource skipped empty image");
                }
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "SlideshowSource failed to load image");
                }
            }
        }

        debug!(count = loaded.len(), "SlideshowSource loaded slides");
        self.slides = loaded;
        self.finished = false;
        self.hidden = false;
        self.slide_elapsed_ms = 0.0;
        self.active_transition = None;

        if self.slides.is_empty() {
            self.current_index = 0;
            self.random_order.clear();
            self.random_cursor = 0;
            self.output_frame = None;
        } else {
            self.rebuild_random_order(None);
            self.current_index = if self.playback_mode == SlidePlaybackMode::Random {
                self.random_order[0]
            } else {
                0
            };
            self.set_output_to_slide(self.current_index);
        }
    }
}

impl Default for SlideshowSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRuntime for SlideshowSource {
    fn type_id(&self) -> &'static str {
        "slideshow"
    }

    fn display_name(&self) -> &'static str {
        "Image Slide Show"
    }

    fn caps(&self) -> SourceCaps {
        SourceCaps::VIDEO | SourceCaps::CONTROLLABLE_MEDIA
    }

    fn property_schema(&self) -> PropertySchema {
        PropertySchema::builder()
            .list(
                "slide_mode",
                "Slide Mode",
                ListStyle::Dropdown,
                vec![
                    ListOption::new("Automatic", json!("mode_auto")),
                    ListOption::new(
                        "Manual (Use hotkeys to control slideshow)",
                        json!("mode_manual"),
                    ),
                ],
            )
            .tooltip("Choose whether slides advance automatically or only on manual commands.")
            .list(
                "transition",
                "Transition",
                ListStyle::Dropdown,
                vec![
                    ListOption::new("Fade", json!("fade")),
                    ListOption::new("Cut", json!("cut")),
                ],
            )
            .tooltip("Visual transition effect used when changing slides.")
            .int(
                "slide_time",
                "Time Between Slides (milliseconds)",
                50,
                3_600_000,
                50,
            )
            .suffix("ms")
            .tooltip("How long each slide stays visible in automatic mode.")
            .int(
                "transition_speed",
                "Transition Speed (milliseconds)",
                0,
                60_000,
                50,
            )
            .suffix("ms")
            .tooltip("Duration of the fade transition between slides.")
            .list(
                "playback_mode",
                "Playback Mode",
                ListStyle::Dropdown,
                vec![
                    ListOption::new("Loop", json!("loop")),
                    ListOption::new("Play Once", json!("once")),
                    ListOption::new("Random", json!("random")),
                ],
            )
            .tooltip("Controls slide ordering and whether playback repeats at the end.")
            .bool("hide", "Hide when slideshow is done")
            .tooltip("Fade or hide to transparent after the final slide in Play Once mode.")
            .editable_list(
                "files",
                "Image Files",
                EditableListStyle::Files,
                SLIDESHOW_FILE_FILTER,
            )
            .tooltip(
                "Ordered list of image files or directories (scanned non-recursively) to display.",
            )
            .build()
    }

    fn default_settings(&self) -> Settings {
        let mut settings = Settings::new();
        settings.set_default_str("slide_mode", "mode_auto");
        settings.set_default_str("transition", "fade");
        settings.set_default_i64("slide_time", DEFAULT_SLIDE_TIME_MS);
        settings.set_default_i64("transition_speed", DEFAULT_TRANSITION_SPEED_MS);
        settings.set_default_str("playback_mode", "loop");
        settings.set_default_bool("hide", false);
        settings.set_default_value("files", json!([]));
        settings
    }

    fn apply_settings(&mut self, settings: &Settings) {
        self.advance_mode = match settings.get_str("slide_mode") {
            "mode_manual" => SlideAdvanceMode::Manual,
            _ => SlideAdvanceMode::Auto,
        };

        self.transition = match settings.get_str("transition") {
            "cut" => SlideTransitionKind::Cut,
            _ => SlideTransitionKind::Fade,
        };

        if settings.contains_key("slide_time") {
            self.slide_time_ms = settings.get_i64("slide_time").max(1) as u64;
        }
        if settings.contains_key("transition_speed") {
            self.transition_speed_ms = settings.get_i64("transition_speed").max(0) as u64;
        }

        let new_playback = match settings.get_str("playback_mode") {
            "once" => SlidePlaybackMode::Once,
            "random" => SlidePlaybackMode::Random,
            _ => SlidePlaybackMode::Loop,
        };
        if new_playback != self.playback_mode {
            self.playback_mode = new_playback;
            if self.playback_mode == SlidePlaybackMode::Random && !self.slides.is_empty() {
                self.rebuild_random_order(None);
                self.align_random_cursor_to_current();
            }
            if self.playback_mode != SlidePlaybackMode::Once {
                self.finished = false;
                if self.hidden && !self.slides.is_empty() {
                    self.hidden = false;
                    self.set_output_to_slide(self.current_index);
                }
            }
        }

        self.hide_when_done = settings.get_bool("hide");

        let parsed_entries = parse_file_entries(settings.get_value("files"));
        if parsed_entries != self.configured_entries {
            self.configured_entries = parsed_entries;
            self.reload_slides_from_entries();
        }
    }

    fn tick(&mut self, dt_sec: f32) {
        if !dt_sec.is_finite() || dt_sec <= 0.0 || self.slides.is_empty() || self.paused {
            return;
        }

        let mut remaining_ms = f64::from(dt_sec) * 1000.0;

        // First advance any in-progress fade transition.
        if let Some(tr) = &mut self.active_transition {
            tr.elapsed_ms += remaining_ms;
            if tr.elapsed_ms >= tr.duration_ms {
                let overflow_ms = tr.elapsed_ms - tr.duration_ms;
                let from = tr.from_index;
                let to = tr.to_index;
                self.active_transition = None;
                self.apply_transition_endpoint(from, to);
                remaining_ms = overflow_ms;
            } else {
                self.render_active_transition();
                return;
            }
        }

        // In manual mode or once finished, do not auto-advance the slide timer.
        if self.advance_mode == SlideAdvanceMode::Manual || self.finished {
            return;
        }

        if remaining_ms <= 0.0 {
            return;
        }

        self.slide_elapsed_ms += remaining_ms;
        let slide_time_ms = (self.slide_time_ms.max(1)) as f64;
        if self.slide_elapsed_ms >= slide_time_ms {
            let carry_ms = self.slide_elapsed_ms - slide_time_ms;
            self.slide_elapsed_ms = 0.0;
            self.advance_one_slide(carry_ms);
        }
    }

    fn video_frame(&self) -> Option<&VideoFrameRgba> {
        self.output_frame.as_ref()
    }

    fn media_play(&mut self) {
        self.play();
    }

    fn media_pause(&mut self) {
        self.pause();
    }

    fn media_restart(&mut self) {
        self.restart();
    }

    fn media_stop(&mut self) {
        self.stop();
    }

    fn media_next(&mut self) {
        self.next_slide();
    }

    fn media_previous(&mut self) {
        self.prev_slide();
    }

    fn media_is_playing(&self) -> bool {
        self.is_playing()
    }

    fn media_slide_status(&self) -> Option<(usize, usize)> {
        (!self.slides.is_empty()).then_some((self.current_index, self.slides.len()))
    }
}

/// Extracts file/directory path strings from a JSON `files` setting value.
///
/// Accepts plain string array entries (`["/a.png", "/dir"]`) as well as OBS-style entry objects
/// (`[{"value": "/a.png"}]`).
fn parse_file_entries(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(s) = item.as_str() {
            if !s.is_empty() {
                out.push(s.to_owned());
            }
        } else if let Some(obj) = item.as_object()
            && let Some(s) = obj.get("value").and_then(Value::as_str)
            && !s.is_empty()
        {
            out.push(s.to_owned());
        }
    }
    out
}

/// Scans `dir` non-recursively for files with supported image extensions, sorted lexicographically.
fn scan_directory_images(dir: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        warn!(path = %dir.display(), "SlideshowSource failed to read directory");
        return Vec::new();
    };

    let mut files = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_supported = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                SUPPORTED_EXTENSIONS
                    .iter()
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
            });
        if is_supported {
            files.push(path);
        }
    }

    files.sort();
    files
}

/// Linearly blends two optional premultiplied RGBA8 slide frames at factor `t` (`0.0` = `from`,
/// `1.0` = `to`).
///
/// When both slides have matching dimensions, blending runs directly pixel-by-pixel. When
/// dimensions differ, each slide is centered within `(max_w, max_h)` with transparent padding.
fn blend_slides(
    from: Option<&SlideFrame>,
    to: Option<&SlideFrame>,
    t: f32,
) -> Option<(u32, u32, Vec<u8>)> {
    let t = t.clamp(0.0, 1.0);
    let inv_t = 1.0 - t;

    match (from, to) {
        (None, None) => None,
        (Some(a), Some(b)) if a.width == b.width && a.height == b.height => {
            let mut out = vec![0u8; a.data.len()];
            for ((dst, &pa), &pb) in out.iter_mut().zip(a.data.iter()).zip(b.data.iter()) {
                let blended = f32::from(pa) * inv_t + f32::from(pb) * t;
                *dst = blended.round().clamp(0.0, 255.0) as u8;
            }
            Some((a.width, a.height, out))
        }
        (Some(a), None) => {
            let mut out = vec![0u8; a.data.len()];
            for (dst, &pa) in out.iter_mut().zip(a.data.iter()) {
                let blended = f32::from(pa) * inv_t;
                *dst = blended.round().clamp(0.0, 255.0) as u8;
            }
            Some((a.width, a.height, out))
        }
        (None, Some(b)) => {
            let mut out = vec![0u8; b.data.len()];
            for (dst, &pb) in out.iter_mut().zip(b.data.iter()) {
                let blended = f32::from(pb) * t;
                *dst = blended.round().clamp(0.0, 255.0) as u8;
            }
            Some((b.width, b.height, out))
        }
        (Some(a), Some(b)) => {
            let out_w = a.width.max(b.width);
            let out_h = a.height.max(b.height);
            let ax_off = (out_w - a.width) / 2;
            let ay_off = (out_h - a.height) / 2;
            let bx_off = (out_w - b.width) / 2;
            let by_off = (out_h - b.height) / 2;

            let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
            for y in 0..out_h {
                for x in 0..out_w {
                    let pa = sample_centered(a, x, y, ax_off, ay_off);
                    let pb = sample_centered(b, x, y, bx_off, by_off);
                    let dst_idx = ((y as usize) * (out_w as usize) + (x as usize)) * 4;
                    for c in 0..4 {
                        let blended = f32::from(pa[c]) * inv_t + f32::from(pb[c]) * t;
                        out[dst_idx + c] = blended.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            Some((out_w, out_h, out))
        }
    }
}

/// Samples a pixel from `slide` placed at `(off_x, off_y)`, returning transparent outside bounds.
#[inline]
fn sample_centered(slide: &SlideFrame, x: u32, y: u32, off_x: u32, off_y: u32) -> [u8; 4] {
    if x < off_x || y < off_y {
        return [0, 0, 0, 0];
    }
    let sx = x - off_x;
    let sy = y - off_y;
    if sx >= slide.width || sy >= slide.height {
        return [0, 0, 0, 0];
    }
    let idx = ((sy as usize) * (slide.width as usize) + (sx as usize)) * 4;
    [
        slide.data[idx],
        slide.data[idx + 1],
        slide.data[idx + 2],
        slide.data[idx + 3],
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn solid_rgba(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            out.extend_from_slice(&rgba);
        }
        out
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("robs_slideshow_{prefix}_{pid}_{id}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn save_png(path: &Path, width: u32, height: u32, rgba: [u8; 4]) {
        let img = image::RgbaImage::from_raw(width, height, solid_rgba(width, height, rgba))
            .expect("valid RgbaImage");
        img.save(path).expect("save PNG");
    }

    #[test]
    fn metadata_schema_and_defaults_match_contract() {
        let ss = SlideshowSource::new();
        assert_eq!(ss.type_id(), "slideshow");
        assert_eq!(ss.display_name(), "Image Slide Show");
        assert_eq!(
            ss.caps(),
            SourceCaps::VIDEO | SourceCaps::CONTROLLABLE_MEDIA
        );
        assert_eq!(ss.slide_count(), 0);
        assert!(ss.video_frame().is_none());

        let schema = ss.property_schema();
        for key in [
            "slide_mode",
            "transition",
            "slide_time",
            "transition_speed",
            "playback_mode",
            "hide",
            "files",
        ] {
            assert!(schema.find(key).is_some(), "missing property '{key}'");
        }

        let defaults = ss.default_settings();
        assert_eq!(defaults.get_str("slide_mode"), "mode_auto");
        assert_eq!(defaults.get_str("transition"), "fade");
        assert_eq!(defaults.get_i64("slide_time"), 2000);
        assert_eq!(defaults.get_i64("transition_speed"), 700);
        assert_eq!(defaults.get_str("playback_mode"), "loop");
        assert!(!defaults.get_bool("hide"));
        assert_eq!(defaults.get_value("files"), Some(&json!([])));
    }

    #[test]
    fn auto_advance_fade_blend_interpolates_smoothly() {
        let mut ss = SlideshowSource::new();
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [200, 0, 0, 255]));
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [0, 200, 0, 255]));

        let mut settings = ss.default_settings();
        settings.set_str("slide_mode", "mode_auto");
        settings.set_str("transition", "fade");
        settings.set_i64("slide_time", 1000);
        settings.set_i64("transition_speed", 1000);
        settings.set_str("playback_mode", "loop");
        ss.apply_settings(&settings);

        assert_eq!(ss.slide_count(), 2);
        assert_eq!(ss.current_index(), 0);
        assert_eq!(&ss.video_frame().expect("slide 0").data[0..4], &[200, 0, 0, 255]);

        // Advance 1.5s: 1.0s finishes slide 0, 0.5s puts fade at exactly 50% between red and green.
        ss.tick(1.5);
        assert_eq!(ss.current_index(), 1);
        assert!(ss.is_transitioning());
        let mid = ss.video_frame().expect("mid-fade frame");
        assert_eq!(&mid.data[0..4], &[100, 100, 0, 255]);

        // Advance another 0.5s: fade completes on slide 1 (green).
        ss.tick(0.5);
        assert!(!ss.is_transitioning());
        let end = ss.video_frame().expect("slide 1 frame");
        assert_eq!(&end.data[0..4], &[0, 200, 0, 255]);
    }

    #[test]
    fn once_mode_with_hide_fades_to_transparent_and_restart_recovers() {
        let mut ss = SlideshowSource::new();
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [255, 0, 0, 255]));
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [0, 0, 255, 255]));

        let mut settings = ss.default_settings();
        settings.set_str("slide_mode", "mode_auto");
        settings.set_str("transition", "fade");
        settings.set_i64("slide_time", 1000);
        settings.set_i64("transition_speed", 500);
        settings.set_str("playback_mode", "once");
        settings.set_bool("hide", true);
        ss.apply_settings(&settings);

        // Slide 0 (1.0s) + fade (0.5s) -> now settled on slide 1.
        ss.tick(1.0);
        ss.tick(0.5);
        assert_eq!(ss.current_index(), 1);
        assert!(!ss.is_finished());
        assert!(!ss.is_hidden());
        assert_eq!(&ss.video_frame().expect("slide 1").data[0..4], &[0, 0, 255, 255]);

        // Slide 1 finishes (1.0s) + half of fade-out (0.25s) -> 50% alpha blue.
        ss.tick(1.25);
        assert!(ss.is_finished());
        assert!(ss.is_hidden());
        let fading_out = ss.video_frame().expect("fading out");
        assert_eq!(&fading_out.data[0..4], &[0, 0, 128, 128]);

        // Finish fade-out -> completely transparent RGBA8.
        ss.tick(0.25);
        assert!(!ss.is_transitioning());
        let hidden_frame = ss.video_frame().expect("transparent hidden frame");
        assert!(hidden_frame.data.iter().all(|&b| b == 0));

        // Restart brings slide 0 back cleanly.
        ss.restart();
        assert!(!ss.is_finished());
        assert!(!ss.is_hidden());
        assert_eq!(ss.current_index(), 0);
        assert_eq!(&ss.video_frame().expect("restarted").data[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn manual_mode_cut_navigation_next_prev_restart() {
        let mut ss = SlideshowSource::new();
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [255, 0, 0, 255]));
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [0, 255, 0, 255]));
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [0, 0, 255, 255]));

        let mut settings = ss.default_settings();
        settings.set_str("slide_mode", "mode_manual");
        settings.set_str("transition", "cut");
        settings.set_i64("slide_time", 500);
        settings.set_str("playback_mode", "loop");
        ss.apply_settings(&settings);

        // Ticking does not auto-advance in manual mode.
        ss.tick(10.0);
        assert_eq!(ss.current_index(), 0);

        ss.next_slide();
        assert_eq!(ss.current_index(), 1);
        assert_eq!(&ss.video_frame().expect("slide 1").data[0..4], &[0, 255, 0, 255]);

        ss.next_slide();
        assert_eq!(ss.current_index(), 2);

        // Wraps back to 0 in loop mode.
        ss.next_slide();
        assert_eq!(ss.current_index(), 0);

        // prev_slide wraps backward to last slide.
        ss.prev_slide();
        assert_eq!(ss.current_index(), 2);
        assert_eq!(&ss.video_frame().expect("slide 2").data[0..4], &[0, 0, 255, 255]);

        ss.restart();
        assert_eq!(ss.current_index(), 0);
        assert_eq!(&ss.video_frame().expect("slide 0").data[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn random_mode_avoids_immediate_repeats() {
        let mut ss = SlideshowSource::new();
        for i in 0..4u8 {
            ss.add_in_memory_slide(1, 1, vec![i * 60, 0, 0, 255]);
        }

        let mut settings = ss.default_settings();
        settings.set_str("slide_mode", "mode_manual");
        settings.set_str("transition", "cut");
        settings.set_str("playback_mode", "random");
        ss.apply_settings(&settings);

        let mut prev = ss.current_index();
        for _ in 0..20 {
            ss.next_slide();
            let curr = ss.current_index();
            assert_ne!(curr, prev, "random mode should not repeat the same slide consecutively");
            prev = curr;
        }
    }

    #[test]
    fn directory_scan_loads_supported_images_non_recursively() {
        let dir = unique_temp_dir("dirscan");
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).expect("create nested dir");

        save_png(&dir.join("01_red.png"), 2, 2, [255, 0, 0, 255]);
        save_png(&dir.join("02_green.png"), 2, 2, [0, 255, 0, 255]);
        std::fs::write(dir.join("notes.txt"), b"ignore me").expect("write txt");
        // Nested directory image should NOT be scanned (non-recursive).
        save_png(&sub.join("03_blue.png"), 2, 2, [0, 0, 255, 255]);

        let mut ss = SlideshowSource::new();
        let mut settings = ss.default_settings();
        settings.set_str("transition", "cut");
        settings.set_value("files", json!([dir.to_string_lossy()]));
        ss.apply_settings(&settings);

        assert_eq!(ss.slide_count(), 2);
        assert_eq!(&ss.video_frame().expect("01_red").data[0..4], &[255, 0, 0, 255]);
        ss.next_slide();
        assert_eq!(&ss.video_frame().expect("02_green").data[0..4], &[0, 255, 0, 255]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fade_blends_mismatched_slide_dimensions_centered() {
        let mut ss = SlideshowSource::new();
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [200, 0, 0, 255]));
        ss.add_in_memory_slide(4, 4, solid_rgba(4, 4, [0, 200, 0, 255]));

        let mut settings = ss.default_settings();
        settings.set_str("slide_mode", "mode_auto");
        settings.set_str("transition", "fade");
        settings.set_i64("slide_time", 1000);
        settings.set_i64("transition_speed", 1000);
        ss.apply_settings(&settings);

        ss.tick(1.5);
        let mid = ss.video_frame().expect("mismatched mid-fade");
        assert_eq!(mid.width, 4);
        assert_eq!(mid.height, 4);

        // Corner (0, 0) only has incoming slide 1 (green) @ 50%: [0, 100, 0, 128].
        assert_eq!(&mid.data[0..4], &[0, 100, 0, 128]);
        // Center pixel (1, 1) has both red & green @ 50%: [100, 100, 0, 255].
        let center_idx = (1 * 4 + 1) * 4;
        assert_eq!(&mid.data[center_idx..center_idx + 4], &[100, 100, 0, 255]);
    }

    #[test]
    fn source_runtime_transport_controls_drive_slideshow() {
        let mut ss = SlideshowSource::new();
        let rt: &mut dyn SourceRuntime = &mut ss;
        assert!(!rt.media_is_playing());
        assert_eq!(rt.media_slide_status(), None);

        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [255, 0, 0, 255]));
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [0, 255, 0, 255]));
        ss.add_in_memory_slide(2, 2, solid_rgba(2, 2, [0, 0, 255, 255]));

        let mut settings = ss.default_settings();
        settings.set_str("slide_mode", "mode_auto");
        settings.set_str("transition", "cut");
        settings.set_i64("slide_time", 1000);
        ss.apply_settings(&settings);

        let rt: &mut dyn SourceRuntime = &mut ss;
        assert!(rt.media_is_playing());
        assert_eq!(rt.media_slide_status(), Some((0, 3)));

        // Pause freezes auto-advance.
        rt.media_pause();
        assert!(!rt.media_is_playing());
        rt.tick(5.0);
        assert_eq!(rt.media_slide_status(), Some((0, 3)));

        // Next / previous navigate slides through trait object.
        rt.media_next();
        assert_eq!(rt.media_slide_status(), Some((1, 3)));
        rt.media_next();
        assert_eq!(rt.media_slide_status(), Some((2, 3)));
        rt.media_previous();
        assert_eq!(rt.media_slide_status(), Some((1, 3)));

        // Play resumes auto-advance.
        rt.media_play();
        assert!(rt.media_is_playing());
        rt.tick(1.0);
        assert_eq!(rt.media_slide_status(), Some((2, 3)));

        // Stop pauses and rewinds to slide 0.
        rt.media_stop();
        assert!(!rt.media_is_playing());
        assert_eq!(rt.media_slide_status(), Some((0, 3)));

        // Restart rewinds and resumes playing.
        rt.media_next();
        assert_eq!(rt.media_slide_status(), Some((1, 3)));
        rt.media_restart();
        assert!(rt.media_is_playing());
        assert_eq!(rt.media_slide_status(), Some((0, 3)));
    }
}
