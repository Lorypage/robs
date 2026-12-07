//! Static image and animated GIF source with file modification hot-reload.
//!
//! [`ImageSource`] decodes PNG, JPEG, BMP, TGA, WebP, and animated GIF files into
//! premultiplied RGBA8 frames, monitors the backing file's modification timestamp
//! once per second for automatic hot-reloading, and optionally unloads decoded
//! pixel buffers while hidden.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use robs_core::properties::{PathStyle, PropertySchema};
use robs_core::settings::Settings;
use robs_core::types::SourceCaps;
use tracing::{debug, warn};

use crate::traits::{SourceRuntime, VideoFrameRgba};

/// Interval in seconds between filesystem `mtime` hot-reload polls.
const MTIME_POLL_INTERVAL_SEC: f64 = 1.0;

/// Default delay in milliseconds for GIF frames that specify a zero delay.
const DEFAULT_GIF_FRAME_DELAY_MS: u32 = 100;

/// Minimum delay in milliseconds clamped for non-zero GIF frame delays.
const MIN_GIF_FRAME_DELAY_MS: u32 = 10;

/// File picker filter string matching OBS Image Source supported extensions.
const IMAGE_FILE_FILTER: &str =
    "Image Files (*.bmp *.tga *.png *.jpeg *.jpg *.gif *.webp);;All Files (*.*)";

/// A single decoded frame of a static image or animated GIF.
#[derive(Clone, Debug)]
struct DecodedFrame {
    /// Premultiplied RGBA8 video frame payload.
    frame: VideoFrameRgba,
    /// Display duration in milliseconds (only relevant when more than one frame exists).
    delay_ms: u32,
}

/// Built-in image source supporting static images, animated GIFs, hot-reload,
/// optional linear-space alpha premultiplication, and unload-on-hide behavior.
#[derive(Clone, Debug)]
pub struct ImageSource {
    /// Path to the configured image file (empty if none or loaded in-memory).
    file_path: PathBuf,
    /// Whether decoded frame buffers should be freed when hidden.
    unload: bool,
    /// Whether RGB channels are premultiplied by alpha in linear sRGB space.
    linear_alpha: bool,
    /// Whether this source is currently showing in any active scene/preview.
    showing: bool,
    /// Decoded premultiplied RGBA8 frames (1 entry for static images, N for animated GIFs).
    frames: Vec<DecodedFrame>,
    /// Index of the currently active frame within `frames`.
    current_frame_idx: usize,
    /// Accumulated animation playback time in milliseconds for the current frame.
    frame_elapsed_ms: f64,
    /// Total animation loop duration in milliseconds across all frames.
    total_duration_ms: f64,
    /// Accumulated seconds since the last filesystem `mtime` check.
    mtime_poll_elapsed_sec: f64,
    /// Last observed filesystem modification timestamp of `file_path`.
    last_modified: Option<SystemTime>,
    /// Monotonically increasing frame generation counter for GPU upload invalidation.
    generation: u64,
}

impl ImageSource {
    /// Creates a new [`ImageSource`] with default settings and no loaded image.
    #[must_use]
    pub fn new() -> Self {
        Self {
            file_path: PathBuf::new(),
            unload: false,
            linear_alpha: false,
            showing: true,
            frames: Vec::new(),
            current_frame_idx: 0,
            frame_elapsed_ms: 0.0,
            total_duration_ms: 0.0,
            mtime_poll_elapsed_sec: 0.0,
            last_modified: None,
            generation: 0,
        }
    }

    /// Loads a single static frame directly from straight (non-premultiplied) RGBA8 pixel data.
    ///
    /// The input buffer is converted to premultiplied RGBA8 using the current `linear_alpha`
    /// setting. Any previously configured file path is cleared so subsequent `tick` calls do not
    /// overwrite the in-memory image.
    ///
    /// If `width == 0`, `height == 0`, or `rgba.len() != width * height * 4`, existing frames are
    /// cleared and a warning is logged.
    pub fn load_from_rgba(&mut self, width: u32, height: u32, mut rgba: Vec<u8>) {
        self.file_path.clear();
        self.last_modified = None;
        self.mtime_poll_elapsed_sec = 0.0;

        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4));
        if width == 0 || height == 0 || expected != Some(rgba.len()) {
            warn!(
                width,
                height,
                len = rgba.len(),
                "ImageSource::load_from_rgba received invalid dimensions or buffer length"
            );
            self.clear_frames();
            return;
        }

        premultiply_rgba(&mut rgba, self.linear_alpha);
        self.next_generation();
        self.frames = vec![DecodedFrame {
            frame: VideoFrameRgba {
                width,
                height,
                data: rgba,
                generation: self.generation,
            },
            delay_ms: 0,
        }];
        self.current_frame_idx = 0;
        self.frame_elapsed_ms = 0.0;
        self.total_duration_ms = 0.0;
    }

    /// Returns the number of decoded frames currently held in memory (`0` if unloaded or empty).
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Returns the zero-based index of the currently displayed frame.
    #[must_use]
    pub fn current_frame_index(&self) -> usize {
        self.current_frame_idx
    }

    /// Returns `true` if at least one decoded frame is currently resident in memory.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        !self.frames.is_empty()
    }

    /// Returns `true` if the source is currently marked as showing.
    #[must_use]
    pub fn is_showing(&self) -> bool {
        self.showing
    }

    /// Increments the frame generation counter.
    fn next_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    /// Releases all decoded frames and resets playback state.
    fn clear_frames(&mut self) {
        self.frames.clear();
        self.current_frame_idx = 0;
        self.frame_elapsed_ms = 0.0;
        self.total_duration_ms = 0.0;
    }

    /// Attempts to decode `self.file_path` from disk into `self.frames`.
    fn reload_from_disk(&mut self) {
        if self.file_path.as_os_str().is_empty() {
            self.clear_frames();
            self.last_modified = None;
            return;
        }

        let mtime = std::fs::metadata(&self.file_path)
            .and_then(|meta| meta.modified())
            .ok();

        match decode_image_frames(&self.file_path, self.linear_alpha) {
            Ok(decoded) if !decoded.is_empty() => {
                self.next_generation();
                let mut total_ms = 0.0_f64;
                let mut frames = Vec::with_capacity(decoded.len());
                for (width, height, data, delay_ms) in decoded {
                    total_ms += f64::from(delay_ms);
                    frames.push(DecodedFrame {
                        frame: VideoFrameRgba {
                            width,
                            height,
                            data,
                            generation: self.generation,
                        },
                        delay_ms,
                    });
                }
                self.frames = frames;
                self.current_frame_idx = 0;
                self.frame_elapsed_ms = 0.0;
                self.total_duration_ms = total_ms;
                self.last_modified = mtime;
                debug!(
                    path = %self.file_path.display(),
                    frame_count = self.frames.len(),
                    "ImageSource loaded image from disk"
                );
            }
            Ok(_) => {
                warn!(
                    path = %self.file_path.display(),
                    "ImageSource decoded zero frames"
                );
                self.clear_frames();
                self.last_modified = mtime;
            }
            Err(err) => {
                warn!(
                    path = %self.file_path.display(),
                    error = %err,
                    "ImageSource failed to load image file"
                );
                self.clear_frames();
                self.last_modified = mtime;
            }
        }
    }

    /// Checks whether the backing file's modification timestamp changed and reloads if so.
    fn poll_file_modified(&mut self) {
        if self.file_path.as_os_str().is_empty() {
            return;
        }
        if self.unload && !self.showing {
            return;
        }

        let Ok(mtime) = std::fs::metadata(&self.file_path).and_then(|meta| meta.modified()) else {
            return;
        };

        if self.last_modified != Some(mtime) {
            debug!(
                path = %self.file_path.display(),
                "ImageSource detected file modification; reloading"
            );
            self.reload_from_disk();
        }
    }

    /// Advances animated GIF playback by `dt_sec` seconds.
    fn advance_animation(&mut self, dt_sec: f32) {
        if self.frames.len() <= 1 {
            return;
        }

        let dt_ms = f64::from(dt_sec) * 1000.0;
        self.frame_elapsed_ms += dt_ms;

        if self.total_duration_ms > 0.0 && self.frame_elapsed_ms >= self.total_duration_ms {
            self.frame_elapsed_ms %= self.total_duration_ms;
        }

        let start_idx = self.current_frame_idx;
        let mut guard = 0usize;
        while guard < self.frames.len() {
            let delay_ms = f64::from(self.frames[self.current_frame_idx].delay_ms.max(1));
            if self.frame_elapsed_ms < delay_ms {
                break;
            }
            self.frame_elapsed_ms -= delay_ms;
            self.current_frame_idx = (self.current_frame_idx + 1) % self.frames.len();
            guard += 1;
        }

        if self.current_frame_idx != start_idx {
            self.next_generation();
            self.frames[self.current_frame_idx].frame.generation = self.generation;
        }
    }
}

impl Default for ImageSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRuntime for ImageSource {
    fn type_id(&self) -> &'static str {
        "image_source"
    }

    fn display_name(&self) -> &'static str {
        "Image"
    }

    fn caps(&self) -> SourceCaps {
        SourceCaps::VIDEO | SourceCaps::SRGB
    }

    fn property_schema(&self) -> PropertySchema {
        PropertySchema::builder()
            .path(
                "file",
                "Image File",
                PathStyle::FileOpen,
                IMAGE_FILE_FILTER,
                "",
            )
            .tooltip("Path to the image file to display (PNG, JPEG, BMP, TGA, WebP, or GIF).")
            .bool("unload", "Unload image when not showing")
            .tooltip(
                "Free decoded image memory while this source is hidden and reload it when shown.",
            )
            .bool("linear_alpha", "Apply alpha in linear space")
            .tooltip("Premultiply RGB channels with alpha in linear light space instead of sRGB.")
            .build()
    }

    fn default_settings(&self) -> Settings {
        let mut settings = Settings::new();
        settings.set_default_str("file", "");
        settings.set_default_bool("unload", false);
        settings.set_default_bool("linear_alpha", false);
        settings
    }

    fn apply_settings(&mut self, settings: &Settings) {
        let new_file = PathBuf::from(settings.get_str("file"));
        let new_unload = settings.get_bool("unload");
        let new_linear_alpha = settings.get_bool("linear_alpha");

        let file_changed = new_file != self.file_path;
        let linear_changed = new_linear_alpha != self.linear_alpha;

        self.file_path = new_file;
        self.unload = new_unload;
        self.linear_alpha = new_linear_alpha;

        if self.unload && !self.showing {
            self.clear_frames();
            return;
        }

        if file_changed {
            self.last_modified = None;
            self.mtime_poll_elapsed_sec = 0.0;
            if self.file_path.as_os_str().is_empty() {
                self.clear_frames();
            } else {
                self.reload_from_disk();
            }
        } else if linear_changed && !self.file_path.as_os_str().is_empty() {
            self.reload_from_disk();
        } else if self.frames.is_empty() && !self.file_path.as_os_str().is_empty() {
            self.reload_from_disk();
        }
    }

    fn tick(&mut self, dt_sec: f32) {
        if !dt_sec.is_finite() || dt_sec <= 0.0 {
            return;
        }

        self.mtime_poll_elapsed_sec += f64::from(dt_sec);
        if self.mtime_poll_elapsed_sec >= MTIME_POLL_INTERVAL_SEC {
            self.mtime_poll_elapsed_sec %= MTIME_POLL_INTERVAL_SEC;
            self.poll_file_modified();
        }

        self.advance_animation(dt_sec);
    }

    fn video_frame(&self) -> Option<&VideoFrameRgba> {
        self.frames.get(self.current_frame_idx).map(|f| &f.frame)
    }

    fn set_showing(&mut self, showing: bool) {
        if self.showing == showing {
            return;
        }
        self.showing = showing;

        if !showing {
            if self.unload {
                self.clear_frames();
            }
        } else if self.frames.is_empty() && !self.file_path.as_os_str().is_empty() {
            self.reload_from_disk();
        }
    }
}

/// Converts a single normalized sRGB channel value (`[0.0, 1.0]`) to linear light.
#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Converts a single normalized linear-light channel value (`[0.0, 1.0]`) back to sRGB.
#[inline]
fn linear_to_srgb(c: f32) -> f32 {
    let clamped = c.clamp(0.0, 1.0);
    if clamped <= 0.003_130_8 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    }
}

/// Converts straight RGBA8 pixel data in-place into premultiplied RGBA8.
///
/// When `linear_alpha` is `true`, RGB channels are linearized from sRGB before multiplying by
/// normalized alpha and re-encoded to sRGB. When `false`, standard 8-bit integer premultiplication
/// with round-to-nearest is performed.
pub(crate) fn premultiply_rgba(rgba: &mut [u8], linear_alpha: bool) {
    if linear_alpha {
        for px in rgba.chunks_exact_mut(4) {
            let a = px[3];
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                let af = f32::from(a) / 255.0;
                for ch in &mut px[0..3] {
                    let lin = srgb_to_linear(f32::from(*ch) / 255.0) * af;
                    *ch = (linear_to_srgb(lin) * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    } else {
        for px in rgba.chunks_exact_mut(4) {
            let a = px[3];
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                let a16 = u16::from(a);
                px[0] = ((u16::from(px[0]) * a16 + 127) / 255) as u8;
                px[1] = ((u16::from(px[1]) * a16 + 127) / 255) as u8;
                px[2] = ((u16::from(px[2]) * a16 + 127) / 255) as u8;
            }
        }
    }
}

/// Checks whether the file at `path` starts with a GIF magic header (`GIF87a` or `GIF89a`).
fn is_gif_file(path: &Path) -> bool {
    use std::io::Read;
    if let Ok(mut file) = File::open(path) {
        let mut magic = [0u8; 6];
        if file.read_exact(&mut magic).is_ok() {
            return &magic == b"GIF87a" || &magic == b"GIF89a";
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
}

/// Decodes all frames of an image file into premultiplied `(width, height, rgba, delay_ms)` tuples.
///
/// GIF files are decoded with `gif::DecodeOptions` (`ColorOutput::RGBA`) and full disposal-method
/// canvas compositing. All other supported formats (PNG, JPEG, BMP, TGA, WebP) are decoded via the
/// `image` crate into a single frame.
pub(crate) fn decode_image_frames(
    path: &Path,
    linear_alpha: bool,
) -> Result<Vec<(u32, u32, Vec<u8>, u32)>, String> {
    if is_gif_file(path) {
        return decode_gif_frames(path, linear_alpha);
    }

    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("failed to open '{}': {e}", path.display()))?;
    let reader = match reader.with_guessed_format() {
        Ok(guessed) if guessed.format().is_some() => guessed,
        _ => image::ImageReader::open(path)
            .map_err(|e| format!("failed to reopen '{}': {e}", path.display()))?,
    };

    let dynamic = reader
        .decode()
        .map_err(|e| format!("failed to decode '{}': {e}", path.display()))?;
    let rgba_img = dynamic.to_rgba8();
    let width = rgba_img.width();
    let height = rgba_img.height();
    if width == 0 || height == 0 {
        return Err(format!("image '{}' has zero dimensions", path.display()));
    }
    let mut raw = rgba_img.into_raw();
    premultiply_rgba(&mut raw, linear_alpha);
    Ok(vec![(width, height, raw, 0)])
}

/// Decodes a static or animated GIF file using `gif::DecodeOptions` with `ColorOutput::RGBA`.
fn decode_gif_frames(
    path: &Path,
    linear_alpha: bool,
) -> Result<Vec<(u32, u32, Vec<u8>, u32)>, String> {
    let file = File::open(path).map_err(|e| format!("failed to open GIF '{}': {e}", path.display()))?;
    let reader = BufReader::new(file);

    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);

    let mut decoder = options
        .read_info(reader)
        .map_err(|e| format!("failed to read GIF header '{}': {e}", path.display()))?;

    let canvas_w = u32::from(decoder.width());
    let canvas_h = u32::from(decoder.height());
    if canvas_w == 0 || canvas_h == 0 {
        return Err(format!("GIF '{}' has zero canvas dimensions", path.display()));
    }

    let canvas_len = (canvas_w as usize)
        .checked_mul(canvas_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("GIF '{}' canvas dimensions overflow", path.display()))?;

    let mut canvas = vec![0u8; canvas_len];
    let mut frames = Vec::new();

    while let Some(frame) = decoder
        .read_next_frame()
        .map_err(|e| format!("failed to decode GIF frame '{}': {e}", path.display()))?
    {
        let dispose = frame.dispose;
        let saved_canvas = if dispose == gif::DisposalMethod::Previous {
            Some(canvas.clone())
        } else {
            None
        };

        let left = u32::from(frame.left);
        let top = u32::from(frame.top);
        let fw = u32::from(frame.width);
        let fh = u32::from(frame.height);
        let buf = &frame.buffer;

        for y in 0..fh {
            let dst_y = top + y;
            if dst_y >= canvas_h {
                continue;
            }
            for x in 0..fw {
                let dst_x = left + x;
                if dst_x >= canvas_w {
                    continue;
                }
                let src_idx = ((y as usize) * (fw as usize) + (x as usize)) * 4;
                if src_idx + 3 >= buf.len() {
                    continue;
                }
                let a = buf[src_idx + 3];
                if a != 0 {
                    let dst_idx = ((dst_y as usize) * (canvas_w as usize) + (dst_x as usize)) * 4;
                    canvas[dst_idx..dst_idx + 4].copy_from_slice(&buf[src_idx..src_idx + 4]);
                }
            }
        }

        let mut frame_rgba = canvas.clone();
        premultiply_rgba(&mut frame_rgba, linear_alpha);

        let delay_ms = if frame.delay == 0 {
            DEFAULT_GIF_FRAME_DELAY_MS
        } else {
            (u32::from(frame.delay) * 10).max(MIN_GIF_FRAME_DELAY_MS)
        };

        frames.push((canvas_w, canvas_h, frame_rgba, delay_ms));

        match dispose {
            gif::DisposalMethod::Background => {
                for y in 0..fh {
                    let dst_y = top + y;
                    if dst_y >= canvas_h {
                        continue;
                    }
                    for x in 0..fw {
                        let dst_x = left + x;
                        if dst_x >= canvas_w {
                            continue;
                        }
                        let dst_idx =
                            ((dst_y as usize) * (canvas_w as usize) + (dst_x as usize)) * 4;
                        canvas[dst_idx..dst_idx + 4].fill(0);
                    }
                }
            }
            gif::DisposalMethod::Previous => {
                if let Some(prev) = saved_canvas {
                    canvas = prev;
                }
            }
            gif::DisposalMethod::Any | gif::DisposalMethod::Keep => {}
        }
    }

    Ok(frames)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;

    fn unique_temp_path(prefix: &str, ext: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        std::env::temp_dir().join(format!("robs_image_source_{prefix}_{pid}_{id}.{ext}"))
    }

    fn write_solid_png(path: &Path, width: u32, height: u32, rgba: [u8; 4]) {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            data.extend_from_slice(&rgba);
        }
        let img = image::RgbaImage::from_raw(width, height, data).expect("valid RgbaImage");
        img.save(path).expect("save PNG");
    }

    fn write_animated_gif(path: &Path, width: u16, height: u16, frame_delays_cs: &[u16]) {
        // Palette: 0 = red, 1 = green, 2 = blue, 3 = white.
        let palette: &[u8] = &[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let mut file = File::create(path).expect("create GIF");
        let mut encoder =
            gif::Encoder::new(&mut file, width, height, palette).expect("GIF encoder");
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .expect("GIF repeat");

        let pixel_count = usize::from(width) * usize::from(height);
        for (idx, &delay) in frame_delays_cs.iter().enumerate() {
            let color_idx = (idx % 4) as u8;
            let pixels = vec![color_idx; pixel_count];
            let mut frame = gif::Frame::default();
            frame.width = width;
            frame.height = height;
            frame.delay = delay;
            frame.buffer = Cow::Owned(pixels);
            encoder.write_frame(&frame).expect("write GIF frame");
        }
    }

    #[test]
    fn metadata_schema_and_defaults_match_contract() {
        let src = ImageSource::new();
        assert_eq!(src.type_id(), "image_source");
        assert_eq!(src.display_name(), "Image");
        assert_eq!(src.caps(), SourceCaps::VIDEO | SourceCaps::SRGB);
        assert!(src.video_frame().is_none());

        let schema = src.property_schema();
        assert!(schema.find("file").is_some());
        assert!(schema.find("unload").is_some());
        assert!(schema.find("linear_alpha").is_some());

        let defaults = src.default_settings();
        assert_eq!(defaults.get_str("file"), "");
        assert!(!defaults.get_bool("unload"));
        assert!(!defaults.get_bool("linear_alpha"));
    }

    #[test]
    fn premultiply_standard_and_linear_alpha_behavior() {
        // Standard premultiplication: (255, 100, 0, 128)
        let mut standard = vec![255, 100, 0, 128, 200, 150, 50, 0, 10, 20, 30, 255];
        premultiply_rgba(&mut standard, false);
        assert_eq!(&standard[0..4], &[128, 50, 0, 128]);
        assert_eq!(&standard[4..8], &[0, 0, 0, 0]);
        assert_eq!(&standard[8..12], &[10, 20, 30, 255]);

        // Linear premultiplication: bright semi-transparent pixel is brighter in sRGB than standard.
        let mut linear = vec![255, 255, 255, 128, 200, 150, 50, 0, 10, 20, 30, 255];
        premultiply_rgba(&mut linear, true);
        assert!(
            linear[0] > 180 && linear[0] < 195,
            "expected linear premul of white @ 50% alpha around 188, got {}",
            linear[0]
        );
        assert_eq!(linear[3], 128);
        assert_eq!(&linear[4..8], &[0, 0, 0, 0]);
        assert_eq!(&linear[8..12], &[10, 20, 30, 255]);
    }

    #[test]
    fn load_from_rgba_applies_premultiplication_and_validates_bounds() {
        let mut src = ImageSource::new();
        src.load_from_rgba(2, 1, vec![255, 0, 0, 128, 0, 255, 0, 255]);

        let frame = src.video_frame().expect("loaded frame");
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.generation, 1);
        assert_eq!(&frame.data[0..4], &[128, 0, 0, 128]);
        assert_eq!(&frame.data[4..8], &[0, 255, 0, 255]);

        // Invalid length clears frames without panicking.
        src.load_from_rgba(2, 2, vec![0; 4]);
        assert!(src.video_frame().is_none());
    }

    #[test]
    fn loads_real_png_and_hot_reloads_on_mtime_update() {
        let path = unique_temp_path("hotreload", "png");
        write_solid_png(&path, 4, 4, [255, 0, 0, 255]);

        let mut src = ImageSource::new();
        let mut settings = src.default_settings();
        settings.set_str("file", path.to_string_lossy().as_ref());
        src.apply_settings(&settings);

        let initial_gen = {
            let frame = src.video_frame().expect("initial PNG loaded");
            assert_eq!(frame.width, 4);
            assert_eq!(frame.height, 4);
            assert_eq!(&frame.data[0..4], &[255, 0, 0, 255]);
            frame.generation
        };

        // Overwrite PNG with blue pixels and bump mtime explicitly so NTFS/FAT granularity never flakes.
        let old_mtime = std::fs::metadata(&path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        write_solid_png(&path, 4, 4, [0, 0, 255, 255]);
        let file = OpenOptions::new().write(true).open(&path).expect("reopen");
        file.set_modified(old_mtime + Duration::from_secs(5))
            .expect("set_modified");
        drop(file);

        // Before 1.0s has elapsed, polling should not reload yet.
        src.tick(0.5);
        assert_eq!(src.video_frame().expect("frame").generation, initial_gen);
        assert_eq!(&src.video_frame().expect("frame").data[0..4], &[255, 0, 0, 255]);

        // Crossing 1.0s triggers the mtime check and hot-reloads the blue PNG.
        src.tick(0.6);
        let reloaded = src.video_frame().expect("reloaded frame");
        assert!(reloaded.generation > initial_gen);
        assert_eq!(&reloaded.data[0..4], &[0, 0, 255, 255]);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn animated_gif_advances_frames_smoothly_in_tick() {
        let path = unique_temp_path("anim", "gif");
        // 3 frames: red (100ms), green (200ms), blue (100ms).
        write_animated_gif(&path, 2, 2, &[10, 20, 10]);

        let mut src = ImageSource::new();
        let mut settings = src.default_settings();
        settings.set_str("file", path.to_string_lossy().as_ref());
        src.apply_settings(&settings);

        assert_eq!(src.frame_count(), 3);
        assert_eq!(src.current_frame_index(), 0);
        let gen0 = src.video_frame().expect("frame 0").generation;
        assert_eq!(&src.video_frame().expect("frame 0").data[0..4], &[255, 0, 0, 255]);

        // 50ms -> still on frame 0 (delay 100ms).
        src.tick(0.05);
        assert_eq!(src.current_frame_index(), 0);
        assert_eq!(src.video_frame().expect("frame 0").generation, gen0);

        // +60ms (total 110ms) -> advances to frame 1 (green, 10ms elapsed into 200ms delay).
        src.tick(0.06);
        assert_eq!(src.current_frame_index(), 1);
        let gen1 = src.video_frame().expect("frame 1").generation;
        assert!(gen1 > gen0);
        assert_eq!(&src.video_frame().expect("frame 1").data[0..4], &[0, 255, 0, 255]);

        // +200ms -> advances to frame 2 (blue).
        src.tick(0.20);
        assert_eq!(src.current_frame_index(), 2);
        assert_eq!(&src.video_frame().expect("frame 2").data[0..4], &[0, 0, 255, 255]);

        // +100ms -> wraps back to frame 0 (red).
        src.tick(0.10);
        assert_eq!(src.current_frame_index(), 0);
        assert_eq!(&src.video_frame().expect("frame 0").data[0..4], &[255, 0, 0, 255]);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unload_frees_frames_on_hide_and_reloads_on_show() {
        let path = unique_temp_path("unload", "png");
        write_solid_png(&path, 2, 2, [0, 255, 0, 255]);

        let mut src = ImageSource::new();
        let mut settings = src.default_settings();
        settings.set_str("file", path.to_string_lossy().as_ref());
        settings.set_bool("unload", true);
        src.apply_settings(&settings);

        assert!(src.is_loaded());
        let gen_before = src.video_frame().expect("loaded").generation;

        // Hide -> frames unloaded.
        src.set_showing(false);
        assert!(!src.is_loaded());
        assert!(src.video_frame().is_none());

        // Show -> frames reloaded automatically.
        src.set_showing(true);
        assert!(src.is_loaded());
        let reloaded = src.video_frame().expect("reloaded on show");
        assert!(reloaded.generation > gen_before);
        assert_eq!(&reloaded.data[0..4], &[0, 255, 0, 255]);

        let _ = std::fs::remove_file(&path);
    }
}
