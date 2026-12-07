//! Deterministic pure-Rust synthetic capture backend for testing and headless execution.
//!
//! [`SyntheticCaptureBackend`] implements [`CaptureBackend`] without touching OS graphics,
//! windowing, camera, or audio hardware. It exposes predictable virtual targets:
//!
//! - **Display**: `"synth:display:0"` (`1280x720`, 60 FPS)
//! - **Window**: `"Demo Window:DemoClass:demo.exe"` (`800x600`, 60 FPS)
//! - **Camera**: `"synth:camera:0"` (`640x480`, configurable resolution/FPS)
//! - **AudioInput**: `"synth:mic:0"` (`48 kHz`, Stereo, 440 Hz / 880 Hz)
//! - **AudioOutput**: `"synth:desktop:0"` (`48 kHz`, Stereo, 880 Hz / 440 Hz)
//!
//! Video sessions render crisp SMPTE color bars with a deterministic bouncing box and
//! optional [`CursorOverlay`]. Audio sessions emit phase-continuous 1024-frame stereo
//! sine-wave [`CapturedAudioChunk`]s.

use std::f64::consts::TAU;

use robs_core::types::{ColorRange, ColorSpace, SpeakerLayout};

use crate::error::{CaptureError, CaptureResult};
use crate::traits::{
    AudioCaptureConfig, AudioCaptureSession, AudioCaptureTarget, CameraCaptureConfig,
    CaptureBackend, CaptureEnumerator, CaptureKind, CapturePixelFormat, CaptureStatus,
    CaptureTarget, CaptureTargetId, CapturedAudioChunk, CapturedVideoFrame, CursorOverlay,
    DisplayCaptureConfig, TargetMetadata, VideoCaptureSession, WindowCaptureConfig,
};
use crate::window_match::{WindowCandidate, decode_window_id, find_best_window};

/// Target ID of the synthetic primary display (`1280x720`).
pub const SYNTH_DISPLAY_ID: &str = "synth:display:0";
/// Target ID of the synthetic demo window (`800x600`).
pub const SYNTH_WINDOW_ID: &str = "Demo Window:DemoClass:demo.exe";
/// Target ID of the synthetic camera (`640x480`).
pub const SYNTH_CAMERA_ID: &str = "synth:camera:0";
/// Target ID of the synthetic microphone audio input (`48 kHz` stereo).
pub const SYNTH_MIC_ID: &str = "synth:mic:0";
/// Target ID of the synthetic desktop audio loopback output (`48 kHz` stereo).
pub const SYNTH_DESKTOP_ID: &str = "synth:desktop:0";

/// Default sample rate in Hertz for synthetic audio streams.
const SYNTH_SAMPLE_RATE: u32 = 48_000;
/// Number of sample frames emitted per [`AudioCaptureSession::drain_chunks`] call.
const SYNTH_AUDIO_FRAMES: usize = 1024;
/// Peak linear amplitude of generated sine tones (keeps headroom well below `1.0`).
const SYNTH_AUDIO_AMPLITUDE: f32 = 0.25;

/// Standard 75% SMPTE primary color bars (White, Yellow, Cyan, Green, Magenta, Red, Blue) in RGBA8.
const SMPTE_TOP_BARS: [[u8; 4]; 7] = [
    [191, 191, 191, 255],
    [191, 191, 0, 255],
    [0, 191, 191, 255],
    [0, 191, 0, 255],
    [191, 0, 191, 255],
    [191, 0, 0, 255],
    [0, 0, 191, 255],
];

/// Reverse castellation strip colors below the main SMPTE bars in RGBA8.
const SMPTE_MID_BARS: [[u8; 4]; 7] = [
    [0, 0, 191, 255],
    [19, 19, 19, 255],
    [191, 0, 191, 255],
    [19, 19, 19, 255],
    [0, 191, 191, 255],
    [19, 19, 19, 255],
    [191, 191, 191, 255],
];

/// Bottom PLUGE and calibration swatches in RGBA8.
const SMPTE_BOTTOM_BARS: [[u8; 4]; 6] = [
    [0, 33, 76, 255],
    [255, 255, 255, 255],
    [50, 0, 106, 255],
    [19, 19, 19, 255],
    [9, 9, 9, 255],
    [29, 29, 29, 255],
];

/// Deterministic pure-Rust capture backend requiring no OS capture APIs.
#[derive(Clone, Debug, Default)]
pub struct SyntheticCaptureBackend {
    enumerator: SyntheticEnumerator,
}

impl SyntheticCaptureBackend {
    /// Creates a new [`SyntheticCaptureBackend`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the synthetic window candidate used for OBS window priority matching.
    fn demo_window_candidate() -> WindowCandidate {
        WindowCandidate {
            title: "Demo Window".into(),
            class_name: "DemoClass".into(),
            executable: "demo.exe".into(),
            pid: 1000,
        }
    }

    /// Resolves whether a window target ID matches the synthetic demo window under `priority`.
    fn matches_demo_window(
        target_id: &CaptureTargetId,
        priority: crate::traits::WindowMatchPriority,
    ) -> bool {
        if target_id.as_str() == SYNTH_WINDOW_ID {
            return true;
        }
        if let Some((title, class, exe)) = decode_window_id(target_id.as_str()) {
            let candidates = [Self::demo_window_candidate()];
            return find_best_window(&candidates, &title, &class, &exe, priority).is_some();
        }
        false
    }
}

/// Target enumerator for [`SyntheticCaptureBackend`].
#[derive(Clone, Debug, Default)]
struct SyntheticEnumerator;

impl CaptureEnumerator for SyntheticEnumerator {
    fn list_targets(&self, kind: CaptureKind) -> CaptureResult<Vec<CaptureTarget>> {
        let targets = match kind {
            CaptureKind::Display => vec![CaptureTarget {
                id: CaptureTargetId::new(SYNTH_DISPLAY_ID),
                display_name: "Synthetic Display 1 (1280x720)".into(),
                kind: CaptureKind::Display,
                metadata: TargetMetadata::Display {
                    width: 1280,
                    height: 720,
                    x: 0,
                    y: 0,
                    is_primary: true,
                    hdr_capable: false,
                },
            }],
            CaptureKind::Window | CaptureKind::ProcessAudio => vec![CaptureTarget {
                id: CaptureTargetId::new(SYNTH_WINDOW_ID),
                display_name: "[demo.exe]: Demo Window".into(),
                kind,
                metadata: TargetMetadata::Window {
                    title: "Demo Window".into(),
                    class_name: "DemoClass".into(),
                    executable: "demo.exe".into(),
                    pid: 1000,
                    is_minimized: false,
                },
            }],
            CaptureKind::Camera => vec![CaptureTarget {
                id: CaptureTargetId::new(SYNTH_CAMERA_ID),
                display_name: "Synthetic Camera (640x480)".into(),
                kind: CaptureKind::Camera,
                metadata: TargetMetadata::Camera {
                    widths_heights: vec![(640, 480), (1280, 720)],
                    has_audio: false,
                },
            }],
            CaptureKind::AudioInput => vec![CaptureTarget {
                id: CaptureTargetId::new(SYNTH_MIC_ID),
                display_name: "Synthetic Microphone".into(),
                kind: CaptureKind::AudioInput,
                metadata: TargetMetadata::AudioDevice {
                    is_default: true,
                    sample_rate: SYNTH_SAMPLE_RATE,
                    channels: 2,
                    is_loopback: false,
                },
            }],
            CaptureKind::AudioOutput => vec![CaptureTarget {
                id: CaptureTargetId::new(SYNTH_DESKTOP_ID),
                display_name: "Synthetic Desktop Audio".into(),
                kind: CaptureKind::AudioOutput,
                metadata: TargetMetadata::AudioDevice {
                    is_default: true,
                    sample_rate: SYNTH_SAMPLE_RATE,
                    channels: 2,
                    is_loopback: true,
                },
            }],
        };

        Ok(targets)
    }
}

impl CaptureBackend for SyntheticCaptureBackend {
    fn name(&self) -> &'static str {
        "synthetic"
    }

    fn enumerator(&self) -> &dyn CaptureEnumerator {
        &self.enumerator
    }

    fn open_display(&self, cfg: DisplayCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>> {
        if cfg.target_id.as_str() != SYNTH_DISPLAY_ID {
            return Err(CaptureError::TargetNotFound(cfg.target_id.0));
        }
        Ok(Box::new(SyntheticVideoSession::new(
            1280,
            720,
            60,
            cfg.capture_cursor,
        )))
    }

    fn open_window(&self, cfg: WindowCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>> {
        if !Self::matches_demo_window(&cfg.target_id, cfg.priority) {
            return Err(CaptureError::TargetNotFound(cfg.target_id.0));
        }
        Ok(Box::new(SyntheticVideoSession::new(
            800,
            600,
            60,
            cfg.capture_cursor,
        )))
    }

    fn open_camera(&self, cfg: CameraCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>> {
        if cfg.target_id.as_str() != SYNTH_CAMERA_ID {
            return Err(CaptureError::TargetNotFound(cfg.target_id.0));
        }
        if cfg.width == 0 || cfg.height == 0 || cfg.fps == 0 {
            return Err(CaptureError::InvalidConfig(format!(
                "camera dimensions and fps must be non-zero, got {}x{}@{}fps",
                cfg.width, cfg.height, cfg.fps
            )));
        }
        Ok(Box::new(SyntheticVideoSession::new(
            cfg.width,
            cfg.height,
            cfg.fps,
            false,
        )))
    }

    fn open_audio(&self, cfg: AudioCaptureConfig) -> CaptureResult<Box<dyn AudioCaptureSession>> {
        match cfg.target {
            AudioCaptureTarget::DefaultInput => Ok(Box::new(SyntheticAudioSession::new(
                SYNTH_SAMPLE_RATE,
                440.0,
                880.0,
            ))),
            AudioCaptureTarget::DefaultOutput => Ok(Box::new(SyntheticAudioSession::new(
                SYNTH_SAMPLE_RATE,
                880.0,
                440.0,
            ))),
            AudioCaptureTarget::Device(id) => match id.as_str() {
                SYNTH_MIC_ID => Ok(Box::new(SyntheticAudioSession::new(
                    SYNTH_SAMPLE_RATE,
                    440.0,
                    880.0,
                ))),
                SYNTH_DESKTOP_ID => Ok(Box::new(SyntheticAudioSession::new(
                    SYNTH_SAMPLE_RATE,
                    880.0,
                    440.0,
                ))),
                _ => Err(CaptureError::TargetNotFound(id.0)),
            },
            AudioCaptureTarget::ProcessWindow {
                target_id,
                priority,
            } => {
                if !Self::matches_demo_window(&target_id, priority) {
                    return Err(CaptureError::TargetNotFound(target_id.0));
                }
                Ok(Box::new(SyntheticAudioSession::new(
                    SYNTH_SAMPLE_RATE,
                    440.0,
                    880.0,
                )))
            }
        }
    }
}

/// Deterministic video session rendering SMPTE color bars + bouncing box + optional cursor.
struct SyntheticVideoSession {
    width: u32,
    height: u32,
    frame_interval_ns: u64,
    cursor_visible: bool,
    frame_index: u64,
    /// Pre-baked static SMPTE background buffer so each frame only clones + paints the moving box.
    smpte_backdrop: Vec<u8>,
}

impl SyntheticVideoSession {
    fn new(width: u32, height: u32, fps: u32, cursor_visible: bool) -> Self {
        let frame_interval_ns = 1_000_000_000u64 / u64::from(fps.max(1));
        let smpte_backdrop = build_smpte_backdrop(width, height);
        Self {
            width,
            height,
            frame_interval_ns,
            cursor_visible,
            frame_index: 0,
            smpte_backdrop,
        }
    }
}

/// Builds a full `Rgba8` SMPTE test-pattern backdrop of size `width x height`.
fn build_smpte_backdrop(width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let mut buf = vec![0u8; row_bytes * h];
    if w == 0 || h == 0 {
        return buf;
    }

    let build_row = |palette: &[[u8; 4]]| -> Vec<u8> {
        let mut row = vec![0u8; row_bytes];
        let count = palette.len();
        for x in 0..w {
            let bar = (x * count) / w;
            let color = palette[bar.min(count - 1)];
            let off = x * 4;
            row[off..off + 4].copy_from_slice(&color);
        }
        row
    };

    let top_row = build_row(&SMPTE_TOP_BARS);
    let mid_row = build_row(&SMPTE_MID_BARS);
    let bot_row = build_row(&SMPTE_BOTTOM_BARS);

    let top_end = (h * 67) / 100;
    let mid_end = (h * 75) / 100;

    for y in 0..h {
        let src = if y < top_end {
            &top_row
        } else if y < mid_end {
            &mid_row
        } else {
            &bot_row
        };
        let off = y * row_bytes;
        buf[off..off + row_bytes].copy_from_slice(src);
    }

    buf
}

/// Computes a triangle-wave bounce coordinate in `0..=max_pos` for deterministic motion.
fn bounce_coord(step: u64, max_pos: u32) -> u32 {
    if max_pos == 0 {
        return 0;
    }
    let period = u64::from(max_pos) * 2;
    let phase = (step % period) as u32;
    if phase <= max_pos {
        phase
    } else {
        (period as u32) - phase
    }
}

/// Paints a high-contrast framed bouncing box into an `Rgba8` pixel buffer.
fn draw_bouncing_box(buf: &mut [u8], width: u32, height: u32, frame_index: u64) {
    let box_size = (width.min(height) / 10).clamp(4, 96).min(width).min(height);
    if box_size == 0 {
        return;
    }

    let max_x = width.saturating_sub(box_size);
    let max_y = height.saturating_sub(box_size);
    let bx = bounce_coord(frame_index.saturating_mul(5), max_x);
    let by = bounce_coord(frame_index.saturating_mul(3), max_y);

    let border = 2u32.min(box_size / 2);
    let w = width as usize;

    for dy in 0..box_size {
        let y = (by + dy) as usize;
        let is_y_border = dy < border || dy >= box_size - border;
        for dx in 0..box_size {
            let x = (bx + dx) as usize;
            let is_x_border = dx < border || dx >= box_size - border;
            let color: [u8; 4] = if is_y_border || is_x_border {
                [255, 255, 255, 255]
            } else {
                [255, 128, 0, 255]
            };
            let off = (y * w + x) * 4;
            buf[off..off + 4].copy_from_slice(&color);
        }
    }
}

impl VideoCaptureSession for SyntheticVideoSession {
    fn status(&self) -> CaptureStatus {
        CaptureStatus::Active
    }

    fn set_cursor_visible(&mut self, visible: bool) -> CaptureResult<()> {
        self.cursor_visible = visible;
        Ok(())
    }

    fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
        let idx = self.frame_index;
        self.frame_index = self.frame_index.saturating_add(1);

        let mut data = self.smpte_backdrop.clone();
        draw_bouncing_box(&mut data, self.width, self.height, idx);

        let cursor = if self.cursor_visible {
            let cx = bounce_coord(idx.saturating_mul(7), self.width.saturating_sub(1)) as i32;
            let cy = bounce_coord(idx.saturating_mul(4), self.height.saturating_sub(1)) as i32;
            Some(CursorOverlay {
                visible: true,
                x: cx,
                y: cy,
                hotspot_x: 0,
                hotspot_y: 0,
            })
        } else {
            None
        };

        Ok(Some(CapturedVideoFrame {
            timestamp_ns: idx.saturating_mul(self.frame_interval_ns),
            width: self.width,
            height: self.height,
            format: CapturePixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data,
            cursor,
        }))
    }
}

/// Deterministic phase-continuous stereo sine-wave audio session.
struct SyntheticAudioSession {
    sample_rate: u32,
    left_freq_hz: f64,
    right_freq_hz: f64,
    phase_left: f64,
    phase_right: f64,
    emitted_frames: u64,
}

impl SyntheticAudioSession {
    fn new(sample_rate: u32, left_freq_hz: f64, right_freq_hz: f64) -> Self {
        Self {
            sample_rate,
            left_freq_hz,
            right_freq_hz,
            phase_left: 0.0,
            phase_right: 0.0,
            emitted_frames: 0,
        }
    }
}

impl AudioCaptureSession for SyntheticAudioSession {
    fn status(&self) -> CaptureStatus {
        CaptureStatus::Active
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn layout(&self) -> SpeakerLayout {
        SpeakerLayout::Stereo
    }

    fn drain_chunks(&mut self, out: &mut Vec<CapturedAudioChunk>) -> CaptureResult<()> {
        let sr = f64::from(self.sample_rate);
        let inc_l = TAU * self.left_freq_hz / sr;
        let inc_r = TAU * self.right_freq_hz / sr;

        let mut left = Vec::with_capacity(SYNTH_AUDIO_FRAMES);
        let mut right = Vec::with_capacity(SYNTH_AUDIO_FRAMES);

        for _ in 0..SYNTH_AUDIO_FRAMES {
            left.push((self.phase_left.sin() as f32) * SYNTH_AUDIO_AMPLITUDE);
            right.push((self.phase_right.sin() as f32) * SYNTH_AUDIO_AMPLITUDE);

            self.phase_left = (self.phase_left + inc_l).rem_euclid(TAU);
            self.phase_right = (self.phase_right + inc_r).rem_euclid(TAU);
        }

        let timestamp_ns = ((u128::from(self.emitted_frames) * 1_000_000_000u128)
            / u128::from(self.sample_rate)) as u64;
        self.emitted_frames = self.emitted_frames.saturating_add(SYNTH_AUDIO_FRAMES as u64);

        out.push(CapturedAudioChunk {
            timestamp_ns,
            sample_rate: self.sample_rate,
            layout: SpeakerLayout::Stereo,
            frames: SYNTH_AUDIO_FRAMES,
            planes: vec![left, right],
            is_silent: false,
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::WindowMatchPriority;

    #[test]
    fn enumerates_all_synthetic_targets_with_expected_metadata() {
        let backend = SyntheticCaptureBackend::new();
        assert_eq!(backend.name(), "synthetic");
        let enumerator = backend.enumerator();

        let displays = enumerator.list_targets(CaptureKind::Display).expect("displays");
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].id.as_str(), SYNTH_DISPLAY_ID);
        assert!(matches!(
            displays[0].metadata,
            TargetMetadata::Display {
                width: 1280,
                height: 720,
                is_primary: true,
                ..
            }
        ));

        let windows = enumerator.list_targets(CaptureKind::Window).expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id.as_str(), SYNTH_WINDOW_ID);
        assert!(matches!(
            windows[0].metadata,
            TargetMetadata::Window {
                ref title,
                ref class_name,
                ref executable,
                is_minimized: false,
                ..
            } if title == "Demo Window" && class_name == "DemoClass" && executable == "demo.exe"
        ));

        let cameras = enumerator.list_targets(CaptureKind::Camera).expect("cameras");
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0].id.as_str(), SYNTH_CAMERA_ID);

        let mics = enumerator.list_targets(CaptureKind::AudioInput).expect("mics");
        assert_eq!(mics.len(), 1);
        assert_eq!(mics[0].id.as_str(), SYNTH_MIC_ID);
        assert!(matches!(
            mics[0].metadata,
            TargetMetadata::AudioDevice {
                is_default: true,
                sample_rate: 48_000,
                channels: 2,
                is_loopback: false,
            }
        ));

        let outputs = enumerator.list_targets(CaptureKind::AudioOutput).expect("outputs");
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].id.as_str(), SYNTH_DESKTOP_ID);
        assert!(matches!(
            outputs[0].metadata,
            TargetMetadata::AudioDevice {
                is_default: true,
                sample_rate: 48_000,
                channels: 2,
                is_loopback: true,
            }
        ));
    }

    #[test]
    fn display_session_renders_deterministic_smpte_frames_and_toggles_cursor() {
        let backend = SyntheticCaptureBackend::new();
        let mut session = backend
            .open_display(DisplayCaptureConfig {
                target_id: CaptureTargetId::new(SYNTH_DISPLAY_ID),
                capture_cursor: true,
                force_sdr: false,
            })
            .expect("open display");

        assert_eq!(session.status(), CaptureStatus::Active);

        let f0 = session.try_next_frame().expect("frame 0").expect("some");
        assert_eq!(f0.width, 1280);
        assert_eq!(f0.height, 720);
        assert_eq!(f0.format, CapturePixelFormat::Rgba8);
        assert_eq!(f0.data.len(), 1280 * 720 * 4);
        assert_eq!(f0.timestamp_ns, 0);
        assert!(f0.cursor.as_ref().is_some_and(|c| c.visible));

        // Frame 1 advances timestamp and moves bouncing box so pixel buffers differ.
        let f1 = session.try_next_frame().expect("frame 1").expect("some");
        assert!(f1.timestamp_ns > f0.timestamp_ns);
        assert_ne!(f1.data, f0.data);

        // Disabling cursor suppresses cursor overlay.
        session.set_cursor_visible(false).expect("hide cursor");
        let f2 = session.try_next_frame().expect("frame 2").expect("some");
        assert!(f2.cursor.is_none());

        // Determinism: a second fresh session produces byte-identical frame 0.
        let mut session_b = backend
            .open_display(DisplayCaptureConfig {
                target_id: CaptureTargetId::new(SYNTH_DISPLAY_ID),
                capture_cursor: true,
                force_sdr: false,
            })
            .expect("open display b");
        let b0 = session_b.try_next_frame().expect("frame b0").expect("some");
        assert_eq!(f0.data, b0.data);
        assert_eq!(f0.cursor, b0.cursor);
    }

    #[test]
    fn window_and_camera_sessions_validate_targets_and_dimensions() {
        let backend = SyntheticCaptureBackend::new();

        // Exact window match and priority-based match both succeed.
        let mut win = backend
            .open_window(WindowCaptureConfig {
                target_id: CaptureTargetId::new("Changed Title:DemoClass:demo.exe"),
                priority: WindowMatchPriority::Class,
                capture_cursor: false,
                client_area: true,
            })
            .expect("open window by class");
        let wf = win.try_next_frame().expect("wf").expect("some");
        assert_eq!((wf.width, wf.height), (800, 600));
        assert!(wf.cursor.is_none());

        // Unknown window fails with TargetNotFound.
        let missing_win = backend.open_window(WindowCaptureConfig {
            target_id: CaptureTargetId::new("Nope:NoClass:nope.exe"),
            priority: WindowMatchPriority::Class,
            capture_cursor: false,
            client_area: false,
        });
        assert!(matches!(missing_win, Err(CaptureError::TargetNotFound(_))));

        // Valid camera session produces requested dimensions.
        let mut cam = backend
            .open_camera(CameraCaptureConfig {
                target_id: CaptureTargetId::new(SYNTH_CAMERA_ID),
                width: 640,
                height: 480,
                fps: 30,
            })
            .expect("open camera");
        let cf = cam.try_next_frame().expect("cf").expect("some");
        assert_eq!((cf.width, cf.height), (640, 480));
        assert_eq!(cf.data.len(), 640 * 480 * 4);

        // Zero camera width or fps fails with InvalidConfig.
        let bad_cam = backend.open_camera(CameraCaptureConfig {
            target_id: CaptureTargetId::new(SYNTH_CAMERA_ID),
            width: 0,
            height: 480,
            fps: 30,
        });
        assert!(matches!(bad_cam, Err(CaptureError::InvalidConfig(_))));
    }

    #[test]
    fn audio_sessions_produce_phase_continuous_stereo_440_880_chunks() {
        let backend = SyntheticCaptureBackend::new();
        let mut mic = backend
            .open_audio(AudioCaptureConfig {
                target: AudioCaptureTarget::DefaultInput,
                use_device_timing: true,
            })
            .expect("open mic");

        assert_eq!(mic.status(), CaptureStatus::Active);
        assert_eq!(mic.sample_rate(), 48_000);
        assert_eq!(mic.layout(), SpeakerLayout::Stereo);

        let mut chunks = Vec::new();
        mic.drain_chunks(&mut chunks).expect("drain 1");
        mic.drain_chunks(&mut chunks).expect("drain 2");
        assert_eq!(chunks.len(), 2);

        for chunk in &chunks {
            assert_eq!(chunk.sample_rate, 48_000);
            assert_eq!(chunk.layout, SpeakerLayout::Stereo);
            assert_eq!(chunk.frames, 1024);
            assert_eq!(chunk.planes.len(), 2);
            assert_eq!(chunk.planes[0].len(), 1024);
            assert_eq!(chunk.planes[1].len(), 1024);
            assert!(!chunk.is_silent);
            for plane in &chunk.planes {
                for &sample in plane {
                    assert!(sample.is_finite() && sample.abs() <= SYNTH_AUDIO_AMPLITUDE + 1e-6);
                }
            }
        }

        // Verify timestamp progression matches 1024 frames @ 48 kHz (21_333_333 ns).
        assert_eq!(chunks[0].timestamp_ns, 0);
        assert_eq!(chunks[1].timestamp_ns, 21_333_333);

        // Verify phase continuity across chunk boundary against an analytic sine wave.
        let sr = 48_000.0_f64;
        let expected_l_1024 = ((TAU * 440.0 * 1024.0 / sr).sin() as f32) * SYNTH_AUDIO_AMPLITUDE;
        let expected_r_1024 = ((TAU * 880.0 * 1024.0 / sr).sin() as f32) * SYNTH_AUDIO_AMPLITUDE;
        assert!((chunks[1].planes[0][0] - expected_l_1024).abs() < 1e-5);
        assert!((chunks[1].planes[1][0] - expected_r_1024).abs() < 1e-5);

        // Verify Device, DefaultOutput, and ProcessWindow audio targets open cleanly.
        assert!(
            backend
                .open_audio(AudioCaptureConfig {
                    target: AudioCaptureTarget::DefaultOutput,
                    use_device_timing: false,
                })
                .is_ok()
        );
        assert!(
            backend
                .open_audio(AudioCaptureConfig {
                    target: AudioCaptureTarget::Device(CaptureTargetId::new(SYNTH_MIC_ID)),
                    use_device_timing: false,
                })
                .is_ok()
        );
        assert!(
            backend
                .open_audio(AudioCaptureConfig {
                    target: AudioCaptureTarget::ProcessWindow {
                        target_id: CaptureTargetId::new(SYNTH_WINDOW_ID),
                        priority: WindowMatchPriority::Class,
                    },
                    use_device_timing: false,
                })
                .is_ok()
        );
        assert!(matches!(
            backend.open_audio(AudioCaptureConfig {
                target: AudioCaptureTarget::Device(CaptureTargetId::new("synth:missing")),
                use_device_timing: false,
            }),
            Err(CaptureError::TargetNotFound(_))
        ));
    }

    #[test]
    fn bounce_coord_stays_within_bounds() {
        assert_eq!(bounce_coord(42, 0), 0);
        for step in 0..50 {
            let pos = bounce_coord(step, 10);
            assert!(pos <= 10);
        }
        assert_eq!(bounce_coord(0, 10), 0);
        assert_eq!(bounce_coord(10, 10), 10);
        assert_eq!(bounce_coord(15, 10), 5);
        assert_eq!(bounce_coord(20, 10), 0);
    }
}
