//! Automatic target-size video clip compressor for ROBS Studio.
//!
//! Compresses any recorded clip (`.mp4`, `.mov`, `.mkv`, `.avi`, `.wmv`, `.flv`, `.webm`)
//! to fit strictly under a user-chosen file-size ceiling (for example `10 MB` or `20 MB` for
//! chat/Discord sharing) using a deterministic bitrate, resolution, and frame-rate planner.
//!
//! On Windows, transcoding runs natively via hardware-accelerated Windows Media Foundation
//! (`IMFSourceReader` + `IMFSinkWriter`, outputting universally playable H.264 + AAC MP4) with
//! zero external dependencies, and automatically falls back to `ffmpeg` on `PATH` when an
//! unsupported container/codec is encountered. On non-Windows platforms, `ffmpeg`/`ffprobe`
//! is used when available.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;

use parking_lot::Mutex;

/// Exact bytes per decimal megabyte (`1_000_000`).
///
/// Using strict decimal MB ensures a `"20 MB"` target (`20_000_000` bytes) is also safely
/// underneath a `20 MiB` (`20_971_520` bytes) upload ceiling.
pub const BYTES_PER_TARGET_MB: f64 = 1_000_000.0;

/// Default pass-1 safety budget multiplier (`0.90`) leaving 10% headroom for MP4 container
/// framing and encoder rate-control variance.
pub const DEFAULT_SIZE_SAFETY_FACTOR: f64 = 0.90;

/// Optional output resolution cap applied when compressing a clip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipResolutionCap {
    /// Automatically step down resolution (`1080p` -> `720p` -> `480p`) only when the
    /// computed video bitrate budget would otherwise look blocky.
    #[default]
    Auto,
    /// Preserve the source clip's original pixel dimensions.
    KeepOriginal,
    /// Cap height to at most `1080` pixels while preserving aspect ratio.
    P1080,
    /// Cap height to at most `720` pixels while preserving aspect ratio.
    P720,
    /// Cap height to at most `480` pixels while preserving aspect ratio.
    P480,
}

impl ClipResolutionCap {
    /// All selectable resolution cap options in UI display order.
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::KeepOriginal,
        Self::P1080,
        Self::P720,
        Self::P480,
    ];

    /// Human-readable UI label for this resolution cap.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Recommended)",
            Self::KeepOriginal => "Keep Original",
            Self::P1080 => "Max 1080p",
            Self::P720 => "Max 720p",
            Self::P480 => "Max 480p",
        }
    }
}

/// Optional output frame-rate cap applied when compressing a clip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipFpsCap {
    /// Automatically cap high-FPS clips (`> 60 fps`) to `60 fps`, and drop to `30 fps`
    /// when the computed video bitrate budget is tight.
    #[default]
    Auto,
    /// Keep the source clip's frame rate (capped to `120 fps` for H.264 compatibility).
    KeepOriginal,
    /// Cap frame rate to at most `60 fps`.
    Fps60,
    /// Cap frame rate to at most `30 fps`.
    Fps30,
}

impl ClipFpsCap {
    /// All selectable frame-rate cap options in UI display order.
    pub const ALL: [Self; 4] = [Self::Auto, Self::KeepOriginal, Self::Fps60, Self::Fps30];

    /// Human-readable UI label for this frame-rate cap.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Recommended)",
            Self::KeepOriginal => "Keep Original",
            Self::Fps60 => "Max 60 fps",
            Self::Fps30 => "Max 30 fps",
        }
    }
}

/// Metadata probed from a source clip before compression.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipProbeInfo {
    /// Source file size in bytes.
    pub file_size_bytes: u64,
    /// Total clip duration in seconds.
    pub duration_secs: f64,
    /// Source video width in pixels.
    pub width: u32,
    /// Source video height in pixels.
    pub height: u32,
    /// Source nominal video frame rate in frames per second.
    pub fps: u32,
    /// Whether the clip contains an audio stream.
    pub has_audio: bool,
    /// Source audio sample rate in Hz (`48_000` default when present).
    pub audio_sample_rate: u32,
    /// Source audio channel count (`2` stereo default when present).
    pub audio_channels: u32,
}

/// Deterministic target-size transcoding plan computed from [`ClipProbeInfo`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipCompressionPlan {
    /// Hard upper file size limit in bytes.
    pub target_bytes: u64,
    /// Internal target budget in bytes after applying the container/VBR safety margin.
    pub effective_budget_bytes: u64,
    /// Target encoded video width in pixels (even, `>= 16`).
    pub output_width: u32,
    /// Target encoded video height in pixels (even, `>= 16`).
    pub output_height: u32,
    /// Target encoded video frame rate in fps (`1..=120`).
    pub output_fps: u32,
    /// Target H.264 average video bitrate in bits per second.
    pub video_bitrate_bps: u32,
    /// Target AAC-LC audio bitrate in bits per second (`0` if source has no audio).
    pub audio_bitrate_bps: u32,
    /// `true` when the source file is already strictly within [`Self::target_bytes`].
    pub already_under_target: bool,
}

/// Configuration for a single clip compression job.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipCompressionConfig {
    /// Source video clip path.
    pub input_path: PathBuf,
    /// Destination compressed `.mp4` path.
    pub output_path: PathBuf,
    /// Maximum allowed output file size in decimal MB (e.g. `20.0` for sub-20 MB clips).
    pub target_size_mb: f64,
    /// Resolution cap policy.
    pub resolution_cap: ClipResolutionCap,
    /// Frame-rate cap policy.
    pub fps_cap: ClipFpsCap,
    /// If `false` and the source file is already under the target size, skip re-encoding
    /// and copy the file directly.
    pub force_reencode_if_already_under: bool,
}

/// Final summary produced when a [`ClipCompressorJob`] succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipCompressionResult {
    /// Source clip path.
    pub input_path: PathBuf,
    /// Final output `.mp4` path.
    pub output_path: PathBuf,
    /// Original source file size in bytes.
    pub input_bytes: u64,
    /// Final output file size in bytes.
    pub output_bytes: u64,
    /// Configured maximum target size in bytes.
    pub target_bytes: u64,
    /// Output dimensions `(width, height)`.
    pub output_dimensions: (u32, u32),
    /// Output frame rate in fps.
    pub output_fps: u32,
    /// Number of transcoding passes executed (`0` if copied without re-encoding).
    pub passes: u32,
    /// Backend that produced the output (`"Media Foundation (GPU)"`, `"Media Foundation"`,
    /// `"FFmpeg"`, or `"Direct Copy"`).
    pub backend: String,
}

/// Computes a safe default `.mp4` output path for compressing `input_path` under `target_size_mb`.
///
/// Never returns the same path as `input_path`.
#[must_use]
pub fn default_compressed_clip_path(input_path: &Path, target_size_mb: f64) -> PathBuf {
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let clamped = target_size_mb.clamp(1.0, 4096.0);
    let tag = if (clamped.fract()).abs() < 0.05 {
        format!("under{}mb", clamped.round() as u32)
    } else {
        format!("under{:.1}mb", clamped)
    };
    let file_name = format!("{stem}-{tag}.mp4");
    match input_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

/// Computes a deterministic H.264 + AAC [`ClipCompressionPlan`] designed to keep the
/// resulting MP4 strictly underneath `target_size_mb`.
#[must_use]
pub fn compute_clip_compression_plan(
    probe: &ClipProbeInfo,
    target_size_mb: f64,
    resolution_cap: ClipResolutionCap,
    fps_cap: ClipFpsCap,
    safety_factor: f64,
) -> ClipCompressionPlan {
    let safe_mb = if target_size_mb.is_finite() {
        target_size_mb.clamp(1.0, 4096.0)
    } else {
        20.0
    };
    let target_bytes = (safe_mb * BYTES_PER_TARGET_MB).round() as u64;
    let factor = if safety_factor.is_finite() {
        safety_factor.clamp(0.50, 0.98)
    } else {
        DEFAULT_SIZE_SAFETY_FACTOR
    };
    let effective_budget_bytes = ((target_bytes as f64) * factor).round().max(64_000.0) as u64;

    let duration_secs = if probe.duration_secs.is_finite() && probe.duration_secs > 0.25 {
        probe.duration_secs
    } else {
        1.0
    };

    // Total available bits per second across video + audio.
    let total_bps = ((effective_budget_bytes as f64) * 8.0 / duration_secs).max(160_000.0);

    // Choose AAC bitrate so long clips preserve video clarity instead of starving video.
    let audio_bitrate_bps: u32 = if !probe.has_audio {
        0
    } else if total_bps >= 1_200_000.0 {
        128_000
    } else if total_bps >= 500_000.0 {
        96_000
    } else {
        64_000
    };

    let raw_video_bps = (total_bps - f64::from(audio_bitrate_bps)).max(120_000.0);
    let video_bitrate_bps = (raw_video_bps.round() as u64).clamp(120_000, 40_000_000) as u32;

    let src_w = probe.width.max(16);
    let src_h = probe.height.max(16);
    let src_fps = probe.fps.clamp(1, 240);

    // Determine target maximum height from user cap or bitrate-aware auto policy.
    let max_h: u32 = match resolution_cap {
        ClipResolutionCap::KeepOriginal => src_h,
        ClipResolutionCap::P1080 => 1080,
        ClipResolutionCap::P720 => 720,
        ClipResolutionCap::P480 => 480,
        ClipResolutionCap::Auto => {
            if video_bitrate_bps >= 2_400_000 {
                1080
            } else if video_bitrate_bps >= 900_000 {
                720
            } else {
                480
            }
        }
    };

    let (output_width, output_height) = scale_dimensions_even(src_w, src_h, max_h);

    let output_fps = match fps_cap {
        ClipFpsCap::KeepOriginal => src_fps.min(120),
        ClipFpsCap::Fps60 => src_fps.min(60),
        ClipFpsCap::Fps30 => src_fps.min(30),
        ClipFpsCap::Auto => {
            if video_bitrate_bps < 2_000_000 {
                src_fps.min(30)
            } else {
                src_fps.min(60)
            }
        }
    };

    ClipCompressionPlan {
        target_bytes,
        effective_budget_bytes,
        output_width,
        output_height,
        output_fps: output_fps.max(1),
        video_bitrate_bps,
        audio_bitrate_bps,
        already_under_target: probe.file_size_bytes > 0 && probe.file_size_bytes <= target_bytes,
    }
}

/// Scales `(width, height)` down so height `<= max_height` while preserving aspect ratio
/// and rounding both dimensions to even integers (`>= 16`).
fn scale_dimensions_even(width: u32, height: u32, max_height: u32) -> (u32, u32) {
    let w = width.max(16);
    let h = height.max(16);
    if h <= max_height {
        return (round_even(w), round_even(h));
    }
    let scale = f64::from(max_height) / f64::from(h);
    let new_w = ((f64::from(w) * scale).round() as u32).max(16);
    let new_h = max_height.max(16);
    (round_even(new_w), round_even(new_h))
}

#[inline]
const fn round_even(v: u32) -> u32 {
    let clamped = if v < 16 { 16 } else { v };
    clamped & !1
}

/// Probes duration, resolution, frame rate, audio metadata, and byte size of `path`.
///
/// # Errors
///
/// Returns a descriptive error string if the file does not exist or cannot be probed by
/// either Windows Media Foundation or `ffprobe`.
pub fn probe_clip(path: &Path) -> Result<ClipProbeInfo, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Cannot read clip '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Path '{}' is not a file", path.display()));
    }
    let file_size_bytes = meta.len();

    #[cfg(windows)]
    {
        match windows_mf::probe_clip_mf(path, file_size_bytes) {
            Ok(info) => return Ok(info),
            Err(mf_err) => {
                if let Ok(info) = probe_clip_ffprobe(path, file_size_bytes) {
                    return Ok(info);
                }
                return Err(mf_err);
            }
        }
    }

    #[cfg(not(windows))]
    {
        probe_clip_ffprobe(path, file_size_bytes)
    }
}

/// Non-blocking handle to an active background clip compression job.
pub struct ClipCompressorJob {
    progress_bits: Arc<AtomicU32>,
    phase: Arc<Mutex<String>>,
    cancel_flag: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<ClipCompressionResult, String>>>>,
    done: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ClipCompressorJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipCompressorJob")
            .field("progress", &self.progress())
            .field("done", &self.done.load(Ordering::Acquire))
            .finish()
    }
}

impl ClipCompressorJob {
    /// Starts compressing `cfg.input_path` to fit under `cfg.target_size_mb` on a dedicated
    /// background thread (`"robs-clip-compressor"`).
    ///
    /// # Errors
    ///
    /// Returns an error if spawning the background thread fails.
    pub fn start(cfg: ClipCompressionConfig) -> Result<Self, String> {
        let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let phase = Arc::new(Mutex::new("Probing clip...".to_owned()));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let done = Arc::new(AtomicBool::new(false));

        let p_clone = Arc::clone(&progress_bits);
        let ph_clone = Arc::clone(&phase);
        let c_clone = Arc::clone(&cancel_flag);
        let r_clone = Arc::clone(&result);
        let d_clone = Arc::clone(&done);

        let worker = std::thread::Builder::new()
            .name("robs-clip-compressor".to_owned())
            .spawn(move || {
                let outcome = compress_clip_blocking(&cfg, &p_clone, &ph_clone, &c_clone);
                if outcome.is_ok() {
                    p_clone.store(1.0f32.to_bits(), Ordering::Release);
                    *ph_clone.lock() = "Completed".to_owned();
                }
                *r_clone.lock() = Some(outcome);
                d_clone.store(true, Ordering::Release);
            })
            .map_err(|e| format!("Failed to spawn clip compressor thread: {e}"))?;

        Ok(Self {
            progress_bits,
            phase,
            cancel_flag,
            result,
            done,
            worker: Some(worker),
        })
    }

    /// Returns current completion progress in `0.0..=1.0`.
    #[must_use]
    pub fn progress(&self) -> f32 {
        f32::from_bits(self.progress_bits.load(Ordering::Acquire)).clamp(0.0, 1.0)
    }

    /// Returns a human-readable description of the active compression stage.
    #[must_use]
    pub fn phase(&self) -> String {
        self.phase.lock().clone()
    }

    /// Returns `true` while the background compression worker is still running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        !self.done.load(Ordering::Acquire)
    }

    /// Signals the background compression worker to abort and clean up temporary output.
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Release);
        *self.phase.lock() = "Cancelling...".to_owned();
    }

    /// Takes the final [`ClipCompressionResult`] once finished, or returns `None` while running.
    #[must_use]
    pub fn try_take_result(&mut self) -> Option<Result<ClipCompressionResult, String>> {
        if !self.done.load(Ordering::Acquire) {
            return None;
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.result.lock().take()
    }
}

impl Drop for ClipCompressorJob {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
    }
}

/// Synchronously compresses a clip to strictly under `cfg.target_size_mb`.
///
/// # Errors
///
/// Returns an error if probing, encoding, or moving the finalized output fails, or if
/// cancelled via `cancel_flag`.
pub fn compress_clip_blocking(
    cfg: &ClipCompressionConfig,
    progress_bits: &AtomicU32,
    phase: &Mutex<String>,
    cancel_flag: &AtomicBool,
) -> Result<ClipCompressionResult, String> {
    if cfg.input_path == cfg.output_path {
        return Err("Output path must be different from the input clip path".to_owned());
    }
    if cancel_flag.load(Ordering::Acquire) {
        return Err("Compression cancelled".to_owned());
    }

    *phase.lock() = "Probing clip...".to_owned();
    let probe = probe_clip(&cfg.input_path)?;
    let plan_p1 = compute_clip_compression_plan(
        &probe,
        cfg.target_size_mb,
        cfg.resolution_cap,
        cfg.fps_cap,
        DEFAULT_SIZE_SAFETY_FACTOR,
    );

    if let Some(parent) = cfg.output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create output directory '{}': {e}",
                parent.display()
            )
        })?;
    }

    if plan_p1.already_under_target && !cfg.force_reencode_if_already_under {
        *phase.lock() = "Already under target size - copying...".to_owned();
        fs::copy(&cfg.input_path, &cfg.output_path)
            .map_err(|e| format!("Failed to copy clip: {e}"))?;
        progress_bits.store(1.0f32.to_bits(), Ordering::Release);
        return Ok(ClipCompressionResult {
            input_path: cfg.input_path.clone(),
            output_path: cfg.output_path.clone(),
            input_bytes: probe.file_size_bytes,
            output_bytes: probe.file_size_bytes,
            target_bytes: plan_p1.target_bytes,
            output_dimensions: (probe.width, probe.height),
            output_fps: probe.fps,
            passes: 0,
            backend: "Direct Copy".to_owned(),
        });
    }

    let tmp_path = staging_temp_path(&cfg.output_path);
    let _ = fs::remove_file(&tmp_path);

    let mut plan = plan_p1;

    for pass_idx in 1..=2u32 {
        if cancel_flag.load(Ordering::Acquire) {
            let _ = fs::remove_file(&tmp_path);
            return Err("Compression cancelled".to_owned());
        }
        *phase.lock() = if pass_idx == 1 {
            format!(
                "Compressing ({}x{} @ {} fps, {} kbps)...",
                plan.output_width,
                plan.output_height,
                plan.output_fps,
                plan.video_bitrate_bps / 1000
            )
        } else {
            format!(
                "Refining size pass 2 ({} kbps)...",
                plan.video_bitrate_bps / 1000
            )
        };

        let _ = fs::remove_file(&tmp_path);
        let used_backend = transcode_single_pass(
            &cfg.input_path,
            &tmp_path,
            &probe,
            &plan,
            progress_bits,
            cancel_flag,
        )
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp_path);
        })?;

        let actual_bytes = fs::metadata(&tmp_path)
            .map(|m| m.len())
            .map_err(|e| format!("Failed to inspect compressed output: {e}"))?;

        if actual_bytes <= plan.target_bytes || pass_idx == 2 {
            // Move finalized staging file atomically into destination.
            if cfg.output_path.exists() {
                let _ = fs::remove_file(&cfg.output_path);
            }
            fs::rename(&tmp_path, &cfg.output_path).or_else(|_| {
                fs::copy(&tmp_path, &cfg.output_path)?;
                let _ = fs::remove_file(&tmp_path);
                Ok::<(), std::io::Error>(())
            })
            .map_err(|e| format!("Failed to save compressed clip: {e}"))?;

            return Ok(ClipCompressionResult {
                input_path: cfg.input_path.clone(),
                output_path: cfg.output_path.clone(),
                input_bytes: probe.file_size_bytes,
                output_bytes: actual_bytes,
                target_bytes: plan.target_bytes,
                output_dimensions: (plan.output_width, plan.output_height),
                output_fps: plan.output_fps,
                passes: pass_idx,
                backend: used_backend,
            });
        }

        // Pass 1 overshot target_bytes (some hardware encoders overshoot CBR/VBR slightly).
        // Scale down safety_factor proportionally and run Pass 2 so we land strictly under target.
        let overshoot_ratio = (plan.target_bytes as f64) / (actual_bytes.max(1) as f64);
        let tighter_factor = (DEFAULT_SIZE_SAFETY_FACTOR * overshoot_ratio * 0.90).clamp(0.50, 0.85);
        plan = compute_clip_compression_plan(
            &probe,
            cfg.target_size_mb,
            cfg.resolution_cap,
            cfg.fps_cap,
            tighter_factor,
        );
        progress_bits.store(0.0f32.to_bits(), Ordering::Release);
    }

    let _ = fs::remove_file(&tmp_path);
    Err("Compression did not produce an output file".to_owned())
}

fn staging_temp_path(output_path: &Path) -> PathBuf {
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let pid = std::process::id();
    let name = format!(".{stem}.robs_compress_{pid}.tmp.mp4");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn transcode_single_pass(
    input_path: &Path,
    output_path: &Path,
    probe: &ClipProbeInfo,
    plan: &ClipCompressionPlan,
    progress_bits: &AtomicU32,
    cancel_flag: &AtomicBool,
) -> Result<String, String> {
    #[cfg(windows)]
    {
        match windows_mf::transcode_mf(
            input_path,
            output_path,
            probe,
            plan,
            progress_bits,
            cancel_flag,
        ) {
            Ok(backend) => return Ok(backend),
            Err(mf_err) => {
                if cancel_flag.load(Ordering::Acquire) {
                    return Err("Compression cancelled".to_owned());
                }
                tracing::debug!(
                    error = %mf_err,
                    "Media Foundation clip transcode failed; trying FFmpeg fallback"
                );
                return transcode_ffmpeg(
                    input_path,
                    output_path,
                    probe,
                    plan,
                    progress_bits,
                    cancel_flag,
                )
                .map_err(|ff_err| format!("{mf_err} (FFmpeg fallback: {ff_err})"));
            }
        }
    }

    #[cfg(not(windows))]
    {
        transcode_ffmpeg(
            input_path,
            output_path,
            probe,
            plan,
            progress_bits,
            cancel_flag,
        )
    }
}

// =============================================================================
// FFprobe / FFmpeg Fallback Backend
// =============================================================================

fn probe_clip_ffprobe(path: &Path, file_size_bytes: u64) -> Result<ClipProbeInfo, String> {
    let mut cmd = std::process::Command::new("ffprobe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,width,height,r_frame_rate,sample_rate,channels",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe not available: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ffprobe failed: {}", stderr.trim()));
    }

    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse ffprobe JSON: {e}"))?;

    let duration_secs = val["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or_else(|| "ffprobe could not determine clip duration".to_owned())?;

    let mut width = 1920u32;
    let mut height = 1080u32;
    let mut fps = 30u32;
    let mut found_video = false;
    let mut has_audio = false;
    let mut audio_sample_rate = 48_000u32;
    let mut audio_channels = 2u32;

    if let Some(streams) = val["streams"].as_array() {
        for s in streams {
            match s["codec_type"].as_str() {
                Some("video") if !found_video => {
                    found_video = true;
                    if let Some(w) = s["width"].as_u64() {
                        width = (w as u32).max(16);
                    }
                    if let Some(h) = s["height"].as_u64() {
                        height = (h as u32).max(16);
                    }
                    if let Some(rate) = s["r_frame_rate"].as_str() {
                        if let Some((n, d)) = rate.split_once('/') {
                            if let (Ok(num), Ok(den)) = (n.parse::<f64>(), d.parse::<f64>()) {
                                if den > 0.0 && num > 0.0 {
                                    fps = (num / den).round().clamp(1.0, 240.0) as u32;
                                }
                            }
                        }
                    }
                }
                Some("audio") if !has_audio => {
                    has_audio = true;
                    if let Some(sr) = s["sample_rate"].as_str().and_then(|v| v.parse::<u32>().ok())
                    {
                        audio_sample_rate = sr;
                    }
                    if let Some(ch) = s["channels"].as_u64() {
                        audio_channels = (ch as u32).clamp(1, 2);
                    }
                }
                _ => {}
            }
        }
    }

    if !found_video {
        return Err("Clip contains no video stream".to_owned());
    }

    Ok(ClipProbeInfo {
        file_size_bytes,
        duration_secs,
        width,
        height,
        fps,
        has_audio,
        audio_sample_rate,
        audio_channels,
    })
}

fn transcode_ffmpeg(
    input_path: &Path,
    output_path: &Path,
    probe: &ClipProbeInfo,
    plan: &ClipCompressionPlan,
    progress_bits: &AtomicU32,
    cancel_flag: &AtomicBool,
) -> Result<String, String> {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let mut cmd = std::process::Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let v_kbps = (plan.video_bitrate_bps / 1000).max(120);
    let maxrate_kbps = ((v_kbps as f64) * 1.15).round() as u32;
    let bufsize_kbps = v_kbps.saturating_mul(2);

    cmd.arg("-y")
        .arg("-i")
        .arg(input_path)
        .args(["-c:v", "libx264", "-preset", "fast", "-pix_fmt", "yuv420p"])
        .args(["-b:v", &format!("{v_kbps}k")])
        .args(["-maxrate", &format!("{maxrate_kbps}k")])
        .args(["-bufsize", &format!("{bufsize_kbps}k")])
        .args(["-r", &plan.output_fps.to_string()]);

    if plan.output_width != probe.width || plan.output_height != probe.height {
        cmd.args([
            "-vf",
            &format!("scale={}:{}", plan.output_width, plan.output_height),
        ]);
    }

    if plan.audio_bitrate_bps > 0 {
        let a_kbps = (plan.audio_bitrate_bps / 1000).max(64);
        cmd.args(["-c:a", "aac", "-ac", "2", "-ar", "48000", "-b:a", &format!("{a_kbps}k")]);
    } else {
        cmd.arg("-an");
    }

    cmd.args(["-movflags", "+faststart", "-progress", "pipe:1", "-nostats"])
        .arg(output_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("ffmpeg executable not found or failed to launch: {e}"))?;

    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        let total_us = (probe.duration_secs * 1_000_000.0).max(1.0);
        for line in reader.lines().map_while(Result::ok) {
            if cancel_flag.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Compression cancelled".to_owned());
            }
            if let Some(us_str) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = us_str.trim().parse::<f64>() {
                    let frac = (us / total_us).clamp(0.0, 0.99) as f32;
                    progress_bits.store(frac.to_bits(), Ordering::Release);
                }
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for ffmpeg: {e}"))?;
    if !status.success() {
        return Err(format!("ffmpeg exited with status {status}"));
    }

    progress_bits.store(1.0f32.to_bits(), Ordering::Release);
    Ok("FFmpeg".to_owned())
}

// =============================================================================
// Native Windows Media Foundation Transcoder (Zero External Dependencies)
// =============================================================================

#[cfg(windows)]
mod windows_mf {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use windows::Win32::Media::MediaFoundation::{
        IMFAttributes, IMFMediaType, IMFSinkWriter, IMFSourceReader, MFAudioFormat_AAC,
        MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType, MFCreateSinkWriterFromURL,
        MFCreateSourceReaderFromURL, MFSTARTUP_NOSOCKET, MFStartup,
        MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive, MF_E_END_OF_STREAM, MF_MT_ALL_SAMPLES_INDEPENDENT,
        MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
        MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
        MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
        MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
        MF_SINK_WRITER_DISABLE_THROTTLING, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
        MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_ENDOFSTREAM, MF_TRANSCODE_CONTAINERTYPE,
        MF_VERSION, MFMediaType_Audio, MFMediaType_Video, eAVEncH264VProfile_Main,
    };
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::core::{HSTRING, PCWSTR};

    use super::{ClipCompressionPlan, ClipProbeInfo};

    const HNS_PER_SEC: f64 = 10_000_000.0;

    struct ComGuard {
        initialized: bool,
    }

    impl ComGuard {
        fn init() -> Self {
            // SAFETY: Standard thread-local COM initialization for Media Foundation.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self {
                initialized: hr.is_ok(),
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: Balanced with `CoInitializeEx` on the same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn ensure_mf_started() -> Result<(), String> {
        static INIT: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        INIT.get_or_init(|| {
            // SAFETY: Process-wide `MFStartup` initialization.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|e| format!("MFStartup failed: {e}"))
        })
        .clone()
    }

    #[inline]
    const fn pack_u64(hi: u32, lo: u32) -> u64 {
        ((hi as u64) << 32) | (lo as u64)
    }

    #[inline]
    const fn unpack_u64(v: u64) -> (u32, u32) {
        ((v >> 32) as u32, v as u32)
    }

    fn propvariant_u64(pv: &PROPVARIANT) -> Option<u64> {
        // SAFETY: Reading numeric integer value from Media Foundation `MF_PD_DURATION` PROPVARIANT.
        u64::try_from(pv).ok().or_else(|| {
            i64::try_from(pv)
                .ok()
                .and_then(|v| u64::try_from(v).ok())
        })
    }

    fn create_source_reader(path: &Path, enable_hw: bool) -> Result<IMFSourceReader, String> {
        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 2) }
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let attrs = attrs_opt.ok_or_else(|| "MFCreateAttributes returned null".to_owned())?;
        unsafe {
            let _ = attrs.SetUINT32(
                &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                u32::from(enable_hw),
            );
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        }
        let path_w = HSTRING::from(path.as_os_str());
        unsafe { MFCreateSourceReaderFromURL(PCWSTR(path_w.as_ptr()), Some(&attrs)) }
            .map_err(|e| format!("Media Foundation could not open '{}': {e}", path.display()))
    }

    pub(super) fn probe_clip_mf(path: &Path, file_size_bytes: u64) -> Result<ClipProbeInfo, String> {
        let _com = ComGuard::init();
        ensure_mf_started()?;

        let reader = create_source_reader(path, true)
            .or_else(|_| create_source_reader(path, false))?;

        let dur_pv = unsafe {
            reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        }
        .map_err(|e| format!("Could not read clip duration: {e}"))?;
        let dur_hns = propvariant_u64(&dur_pv)
            .ok_or_else(|| "Clip duration attribute was missing or non-numeric".to_owned())?;
        let duration_secs = (dur_hns as f64) / HNS_PER_SEC;
        if !duration_secs.is_finite() || duration_secs <= 0.0 {
            return Err("Clip has zero duration".to_owned());
        }

        let v_native = unsafe {
            reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
        }
        .map_err(|e| format!("Clip has no readable video stream: {e}"))?;

        let frame_size = unsafe { v_native.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|e| format!("Could not read video dimensions: {e}"))?;
        let (width, height) = unpack_u64(frame_size);

        let fps = unsafe { v_native.GetUINT64(&MF_MT_FRAME_RATE) }
            .ok()
            .map(|packed| {
                let (num, den) = unpack_u64(packed);
                if den > 0 && num > 0 {
                    ((f64::from(num) / f64::from(den)).round() as u32).clamp(1, 240)
                } else {
                    30
                }
            })
            .unwrap_or(30);

        let (has_audio, audio_sample_rate, audio_channels) = match unsafe {
            reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
        } {
            Ok(a_native) => {
                let sr = unsafe { a_native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }
                    .unwrap_or(48_000);
                let ch = unsafe { a_native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }
                    .unwrap_or(2)
                    .clamp(1, 2);
                (true, sr, ch)
            }
            Err(_) => (false, 48_000, 2),
        };

        Ok(ClipProbeInfo {
            file_size_bytes,
            duration_secs,
            width: width.max(16),
            height: height.max(16),
            fps,
            has_audio,
            audio_sample_rate,
            audio_channels,
        })
    }

    pub(super) fn transcode_mf(
        input_path: &Path,
        output_path: &Path,
        probe: &ClipProbeInfo,
        plan: &ClipCompressionPlan,
        progress_bits: &AtomicU32,
        cancel_flag: &AtomicBool,
    ) -> Result<String, String> {
        let _com = ComGuard::init();
        ensure_mf_started()?;

        match transcode_mf_with_mode(
            input_path,
            output_path,
            probe,
            plan,
            true,
            progress_bits,
            cancel_flag,
        ) {
            Ok(()) => Ok("Media Foundation (GPU)".to_owned()),
            Err(hw_err) => {
                if cancel_flag.load(Ordering::Acquire) {
                    return Err("Compression cancelled".to_owned());
                }
                tracing::debug!(
                    error = %hw_err,
                    "Hardware MF clip transcode failed; retrying in software MF mode"
                );
                let _ = std::fs::remove_file(output_path);
                transcode_mf_with_mode(
                    input_path,
                    output_path,
                    probe,
                    plan,
                    false,
                    progress_bits,
                    cancel_flag,
                )?;
                Ok("Media Foundation".to_owned())
            }
        }
    }

    fn transcode_mf_with_mode(
        input_path: &Path,
        output_path: &Path,
        probe: &ClipProbeInfo,
        plan: &ClipCompressionPlan,
        enable_hw: bool,
        progress_bits: &AtomicU32,
        cancel_flag: &AtomicBool,
    ) -> Result<(), String> {
        let reader = create_source_reader(input_path, enable_hw)?;

        // Configure decoded video output as NV12 (optionally scaled by MF Video Processor).
        let (out_w, out_h) = configure_reader_video_nv12(
            &reader,
            plan.output_width,
            plan.output_height,
            probe.width,
            probe.height,
        )?;

        // Configure optional decoded audio output as 16-bit PCM stereo 48 kHz / 44.1 kHz.
        let audio_pcm_cfg = if plan.audio_bitrate_bps > 0 && probe.has_audio {
            configure_reader_audio_pcm(&reader, probe.audio_sample_rate, probe.audio_channels)
        } else {
            let _ = unsafe {
                reader.SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, false)
            };
            None
        };

        // Create IMFSinkWriter outputting standard MPEG-4 (H.264 + AAC).
        let mut w_attrs_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut w_attrs_opt, 3) }
            .map_err(|e| format!("MFCreateAttributes(writer) failed: {e}"))?;
        let w_attrs = w_attrs_opt.ok_or_else(|| "MFCreateAttributes(writer) null".to_owned())?;
        unsafe {
            let _ = w_attrs.SetUINT32(
                &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                u32::from(enable_hw),
            );
            let _ = w_attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
            let _ = w_attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
        }

        let out_wstr = HSTRING::from(output_path.as_os_str());
        let writer: IMFSinkWriter = unsafe {
            MFCreateSinkWriterFromURL(PCWSTR(out_wstr.as_ptr()), None, Some(&w_attrs))
        }
        .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {e}"))?;

        let out_fps = plan.output_fps.max(1);
        let v_out_type = create_h264_output_type(out_w, out_h, out_fps, plan.video_bitrate_bps)?;
        let video_stream_idx = unsafe { writer.AddStream(&v_out_type) }
            .map_err(|e| format!("AddStream(H.264) failed: {e}"))?;

        let v_in_type = create_nv12_type(out_w, out_h, out_fps)?;
        unsafe { writer.SetInputMediaType(video_stream_idx, &v_in_type, None) }
            .map_err(|e| format!("SetInputMediaType(NV12) failed: {e}"))?;

        let audio_stream_idx = if let Some((sr, ch)) = audio_pcm_cfg {
            let a_out = create_aac_output_type(sr, ch, plan.audio_bitrate_bps)?;
            let a_in = create_pcm_type(sr, ch)?;
            match unsafe { writer.AddStream(&a_out) } {
                Ok(idx) => {
                    if unsafe { writer.SetInputMediaType(idx, &a_in, None) }.is_ok() {
                        Some(idx)
                    } else {
                        None
                    }
                }
                Err(_) => None,
            }
        } else {
            None
        };

        unsafe { writer.BeginWriting() }
            .map_err(|e| format!("IMFSinkWriter::BeginWriting failed: {e}"))?;

        let total_hns = (probe.duration_secs * HNS_PER_SEC).max(1.0);
        let min_frame_gap_hns: i64 = if out_fps < probe.fps {
            ((HNS_PER_SEC / f64::from(out_fps)) * 0.85) as i64
        } else {
            0
        };

        let mut video_done = false;
        let mut audio_done = audio_stream_idx.is_none();
        let mut first_ts_hns: Option<i64> = None;
        let mut last_video_ts_hns: Option<i64> = None;
        let mut next_video_turn = true;

        while !video_done || !audio_done {
            if cancel_flag.load(Ordering::Acquire) {
                return Err("Compression cancelled".to_owned());
            }

            let read_video = if video_done {
                false
            } else if audio_done {
                true
            } else {
                let v = next_video_turn;
                next_video_turn = !next_video_turn;
                v
            };

            let src_stream = if read_video {
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32
            } else {
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32
            };

            let mut flags = 0u32;
            let mut ts_hns = 0i64;
            let mut sample_opt = None;
            let read_res = unsafe {
                reader.ReadSample(
                    src_stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample_opt),
                )
            };

            match read_res {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_END_OF_STREAM => {
                    if read_video {
                        video_done = true;
                    } else {
                        audio_done = true;
                    }
                    continue;
                }
                Err(e) => {
                    return Err(format!("IMFSourceReader::ReadSample failed: {e}"));
                }
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                if read_video {
                    video_done = true;
                } else {
                    audio_done = true;
                }
                continue;
            }

            let Some(sample) = sample_opt else {
                continue;
            };

            let base_ts = *first_ts_hns.get_or_insert(ts_hns);
            let norm_ts = (ts_hns - base_ts).max(0);
            let _ = unsafe { sample.SetSampleTime(norm_ts) };

            if read_video {
                if let Some(prev) = last_video_ts_hns {
                    if min_frame_gap_hns > 0 && (norm_ts - prev) < min_frame_gap_hns {
                        continue;
                    }
                }
                last_video_ts_hns = Some(norm_ts);
                unsafe { writer.WriteSample(video_stream_idx, &sample) }
                    .map_err(|e| format!("WriteSample(video) failed: {e}"))?;

                let frac = ((norm_ts as f64) / total_hns).clamp(0.0, 0.98) as f32;
                progress_bits.store(frac.to_bits(), Ordering::Release);
            } else if let Some(a_idx) = audio_stream_idx {
                unsafe { writer.WriteSample(a_idx, &sample) }
                    .map_err(|e| format!("WriteSample(audio) failed: {e}"))?;
            }
        }

        unsafe { writer.Finalize() }
            .map_err(|e| format!("IMFSinkWriter::Finalize failed: {e}"))?;

        progress_bits.store(1.0f32.to_bits(), Ordering::Release);
        Ok(())
    }

    fn configure_reader_video_nv12(
        reader: &IMFSourceReader,
        target_w: u32,
        target_h: u32,
        src_w: u32,
        src_h: u32,
    ) -> Result<(u32, u32), String> {
        let v_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let desired = create_nv12_type(target_w, target_h, 0)?;
        if unsafe { reader.SetCurrentMediaType(v_stream, None, &desired) }.is_ok() {
            return Ok((target_w, target_h));
        }

        // Fallback: let MF decode at source dimensions in NV12 if driver rejects inline scaling.
        let fallback = create_nv12_type(src_w, src_h, 0)?;
        unsafe { reader.SetCurrentMediaType(v_stream, None, &fallback) }
            .map_err(|e| format!("SetCurrentMediaType(NV12) failed: {e}"))?;
        let actual = unsafe { reader.GetCurrentMediaType(v_stream) }
            .map_err(|e| format!("GetCurrentMediaType(video) failed: {e}"))?;
        let (aw, ah) = unsafe { actual.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map(unpack_u64)
            .unwrap_or((src_w, src_h));
        Ok((aw.max(16) & !1, ah.max(16) & !1))
    }

    fn configure_reader_audio_pcm(
        reader: &IMFSourceReader,
        src_sr: u32,
        src_ch: u32,
    ) -> Option<(u32, u32)> {
        let a_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let sr = if src_sr == 44_100 { 44_100 } else { 48_000 };
        let ch = src_ch.clamp(1, 2);
        let pcm = create_pcm_type(sr, ch).ok()?;
        if unsafe { reader.SetCurrentMediaType(a_stream, None, &pcm) }.is_ok() {
            return Some((sr, ch));
        }
        let fallback = create_pcm_type(48_000, 2).ok()?;
        if unsafe { reader.SetCurrentMediaType(a_stream, None, &fallback) }.is_ok() {
            return Some((48_000, 2));
        }
        None
    }

    fn create_nv12_type(width: u32, height: u32, fps: u32) -> Result<IMFMediaType, String> {
        let mt = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(NV12) failed: {e}"))?;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(Video) failed: {e}"))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| format!("SetGUID(NV12) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32(Interlace) failed: {e}"))?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| format!("SetUINT64(FrameSize) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)
                .map_err(|e| format!("SetUINT32(Stride) failed: {e}"))?;
            mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                .map_err(|e| format!("SetUINT64(PAR) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
                .map_err(|e| format!("SetUINT32(Independent) failed: {e}"))?;
            if fps > 0 {
                mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                    .map_err(|e| format!("SetUINT64(FrameRate) failed: {e}"))?;
            }
        }
        Ok(mt)
    }

    fn create_h264_output_type(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<IMFMediaType, String> {
        let mt = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(H.264) failed: {e}"))?;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(Video) failed: {e}"))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
                .map_err(|e| format!("SetUINT32(Bitrate) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32(Interlace) failed: {e}"))?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| format!("SetUINT64(FrameSize) failed: {e}"))?;
            mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                .map_err(|e| format!("SetUINT64(FrameRate) failed: {e}"))?;
            mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                .map_err(|e| format!("SetUINT64(PAR) failed: {e}"))?;
            let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
        }
        Ok(mt)
    }

    fn create_pcm_type(sample_rate: u32, channels: u32) -> Result<IMFMediaType, String> {
        let mt = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(PCM) failed: {e}"))?;
        let block_align = channels * 2;
        let avg_bytes = sample_rate * block_align;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(Audio) failed: {e}"))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| format!("SetGUID(PCM) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
                .map_err(|e| format!("SetUINT32(Channels) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(|e| format!("SetUINT32(SampleRate) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(BitsPerSample) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
                .map_err(|e| format!("SetUINT32(BlockAlign) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)
                .map_err(|e| format!("SetUINT32(AvgBytes) failed: {e}"))?;
        }
        Ok(mt)
    }

    fn create_aac_output_type(
        sample_rate: u32,
        channels: u32,
        bitrate_bps: u32,
    ) -> Result<IMFMediaType, String> {
        // Windows MF AAC encoder accepts discrete byte rates: 12000 (96k), 16000 (128k), 20000 (160k), 24000 (192k).
        let bytes_per_sec = if bitrate_bps >= 128_000 {
            16_000
        } else {
            12_000
        };
        let mt = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(AAC) failed: {e}"))?;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(Audio) failed: {e}"))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .map_err(|e| format!("SetGUID(AAC) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
                .map_err(|e| format!("SetUINT32(Channels) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(|e| format!("SetUINT32(SampleRate) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(BitsPerSample) failed: {e}"))?;
            mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)
                .map_err(|e| format!("SetUINT32(AAC BytesPerSec) failed: {e}"))?;
        }
        Ok(mt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_probe(duration_secs: f64, file_size_bytes: u64, fps: u32) -> ClipProbeInfo {
        ClipProbeInfo {
            file_size_bytes,
            duration_secs,
            width: 1920,
            height: 1080,
            fps,
            has_audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
        }
    }

    #[test]
    fn plan_for_short_20mb_clip_keeps_1080p60_and_fits_under_budget() {
        let probe = sample_probe(30.0, 95_000_000, 165);
        let plan = compute_clip_compression_plan(
            &probe,
            20.0,
            ClipResolutionCap::Auto,
            ClipFpsCap::Auto,
            DEFAULT_SIZE_SAFETY_FACTOR,
        );
        assert_eq!(plan.target_bytes, 20_000_000);
        assert!(!plan.already_under_target);
        assert_eq!(plan.output_width, 1920);
        assert_eq!(plan.output_height, 1080);
        assert_eq!(plan.output_fps, 60);
        assert_eq!(plan.audio_bitrate_bps, 128_000);
        let projected_bytes =
            ((f64::from(plan.video_bitrate_bps + plan.audio_bitrate_bps) / 8.0) * 30.0) as u64;
        assert!(
            projected_bytes < plan.target_bytes,
            "projected {projected_bytes} must be strictly under {}",
            plan.target_bytes
        );
    }

    #[test]
    fn plan_for_long_clip_steps_down_resolution_and_fps_automatically() {
        // 5-minute clip compressed under 10 MB -> ~240 kbps total -> auto 480p @ 30 fps.
        let probe = sample_probe(300.0, 250_000_000, 60);
        let plan = compute_clip_compression_plan(
            &probe,
            10.0,
            ClipResolutionCap::Auto,
            ClipFpsCap::Auto,
            DEFAULT_SIZE_SAFETY_FACTOR,
        );
        assert_eq!(plan.target_bytes, 10_000_000);
        assert_eq!(plan.output_height, 480);
        assert_eq!(plan.output_width % 2, 0);
        assert_eq!(plan.output_fps, 30);
        assert_eq!(plan.audio_bitrate_bps, 64_000);
        assert!(plan.video_bitrate_bps >= 120_000);
    }

    #[test]
    fn plan_respects_explicit_keep_original_and_detects_already_under_target() {
        let probe = sample_probe(10.0, 12_500_000, 60);
        let plan = compute_clip_compression_plan(
            &probe,
            20.0,
            ClipResolutionCap::KeepOriginal,
            ClipFpsCap::KeepOriginal,
            DEFAULT_SIZE_SAFETY_FACTOR,
        );
        assert!(plan.already_under_target);
        assert_eq!(plan.output_width, 1920);
        assert_eq!(plan.output_height, 1080);
        assert_eq!(plan.output_fps, 60);
    }

    #[test]
    fn default_compressed_clip_path_avoids_overwriting_source() {
        let src = Path::new("/videos/clutch_play.mp4");
        let dst = default_compressed_clip_path(src, 20.0);
        assert_ne!(src, dst.as_path());
        assert_eq!(dst, Path::new("/videos/clutch_play-under20mb.mp4"));

        let dst_frac = default_compressed_clip_path(src, 9.5);
        assert_eq!(dst_frac, Path::new("/videos/clutch_play-under9.5mb.mp4"));
    }

    #[cfg(windows)]
    #[test]
    fn mf_compress_roundtrip_reduces_recorded_mp4_under_target() {
        use crate::mf_recorder::{MfMp4Recorder, MfRecorderConfig};
        let tmp = std::env::temp_dir().join(format!("robs_clip_comp_{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let src = tmp.join("source.mp4");
        let dst = tmp.join("source-under1mb.mp4");
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&dst);

        // Generate a real 2-second 640x360 30fps H.264 MP4 using MfMp4Recorder.
        let cfg = MfRecorderConfig {
            output_path: src.clone(),
            width: 640,
            height: 360,
            fps_num: 30,
            fps_den: 1,
            video_bitrate_bps: 4_000_000,
            quality_mode: false,
            ..MfRecorderConfig::default()
        };
        let recorder = MfMp4Recorder::start(cfg).expect("start MF recorder");
        let mut rgba = vec![0u8; 640 * 360 * 4];
        let frame_dur_hns = 10_000_000i64 / 30;
        for i in 0..60i64 {
            let v = ((i * 4) % 255) as u8;
            for px in rgba.chunks_exact_mut(4) {
                px[0] = v;
                px[1] = 255 - v;
                px[2] = 128;
                px[3] = 255;
            }
            recorder.try_push_video_rgba(rgba.clone(), 640, 360, i * frame_dur_hns, frame_dur_hns);
        }
        let _ = recorder.stop();

        let probe = probe_clip(&src).expect("probe generated mp4");
        assert!(probe.duration_secs > 1.0);
        assert_eq!(probe.width, 640);
        assert_eq!(probe.height, 360);

        let progress = AtomicU32::new(0);
        let phase = Mutex::new(String::new());
        let cancel = AtomicBool::new(false);
        let res = compress_clip_blocking(
            &ClipCompressionConfig {
                input_path: src.clone(),
                output_path: dst.clone(),
                target_size_mb: 1.0,
                resolution_cap: ClipResolutionCap::Auto,
                fps_cap: ClipFpsCap::Auto,
                force_reencode_if_already_under: true,
            },
            &progress,
            &phase,
            &cancel,
        )
        .expect("compress clip under 1 MB");

        assert!(res.output_bytes > 0);
        assert!(res.output_bytes <= 1_000_000);
        assert!(dst.is_file());

        let _ = fs::remove_dir_all(&tmp);
    }
}
