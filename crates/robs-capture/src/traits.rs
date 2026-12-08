//! Cross-platform capture traits, target descriptors, frame buffers, and session configs.
//!
//! Backends (such as [`crate::synthetic::SyntheticCaptureBackend`] or native OS backends)
//! implement [`CaptureBackend`], [`CaptureEnumerator`], [`VideoCaptureSession`], and
//! [`AudioCaptureSession`] using the value types defined here.

use std::fmt;

use robs_core::types::{ColorRange, ColorSpace, SpeakerLayout};
use serde::{Deserialize, Serialize};

use crate::error::CaptureResult;

/// Opaque backend-specific identifier for a captureable display, window, camera, or audio device.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CaptureTargetId(pub String);

impl CaptureTargetId {
    /// Creates a new [`CaptureTargetId`] from any string-like value.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the underlying identifier string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for CaptureTargetId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for CaptureTargetId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for CaptureTargetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Category of captureable hardware or software target.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureKind {
    /// Physical or virtual display monitor.
    Display,
    /// Top-level application window.
    Window,
    /// Video capture device (webcam, capture card, virtual camera).
    Camera,
    /// Audio capture endpoint (microphone, line-in).
    AudioInput,
    /// Audio playback endpoint captured via loopback (desktop audio).
    AudioOutput,
    /// Per-process / per-window application audio loopback.
    ProcessAudio,
}

/// Kind-specific descriptive metadata attached to a [`CaptureTarget`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetMetadata {
    /// Display geometry and capability metadata.
    Display {
        /// Display width in physical pixels.
        width: u32,
        /// Display height in physical pixels.
        height: u32,
        /// Virtual desktop X origin in pixels.
        x: i32,
        /// Virtual desktop Y origin in pixels.
        y: i32,
        /// Whether this monitor is the primary desktop display.
        is_primary: bool,
        /// Whether the display supports High Dynamic Range (HDR) output.
        hdr_capable: bool,
    },
    /// Application window identification metadata.
    Window {
        /// Current window title bar text.
        title: String,
        /// Platform window class name (for example, Win32 `WNDCLASS`).
        class_name: String,
        /// Owning executable file name (for example, `"demo.exe"`).
        executable: String,
        /// Operating system process identifier.
        pid: u32,
        /// Whether the window is currently minimized / iconic.
        is_minimized: bool,
    },
    /// Camera device capability metadata.
    Camera {
        /// Supported `(width, height)` capture resolutions in pixels.
        widths_heights: Vec<(u32, u32)>,
        /// Whether the camera exposes an accompanying audio endpoint.
        has_audio: bool,
    },
    /// Audio device endpoint metadata.
    AudioDevice {
        /// Whether this device is the system default endpoint for its direction.
        is_default: bool,
        /// Native or preferred sample rate in Hertz.
        sample_rate: u32,
        /// Number of audio channels supported by the device.
        channels: u16,
        /// Whether capture reads playback output via loopback.
        is_loopback: bool,
    },
}

/// Enumerated capture target returned by [`CaptureEnumerator::list_targets`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTarget {
    /// Stable backend identifier used when opening a capture session.
    pub id: CaptureTargetId,
    /// Human-readable name suitable for presentation in a UI picker.
    pub display_name: String,
    /// Category of capture target.
    pub kind: CaptureKind,
    /// Detailed metadata corresponding to `kind`.
    pub metadata: TargetMetadata,
}

/// Pixel memory layout of a [`CapturedVideoFrame`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapturePixelFormat {
    /// Packed 8-bit per channel red-green-blue-alpha (`[R, G, B, A]`).
    Rgba8,
    /// Packed 8-bit per channel blue-green-red-alpha (`[B, G, R, A]`).
    Bgra8,
    /// 8-bit 4:2:0 semi-planar YUV (full-res `Y` plane followed by interleaved `UV` plane).
    Nv12,
    /// 8-bit 4:2:0 planar YUV (separate `Y`, `U`, and `V` planes).
    I420,
}

/// Position and hotspot metadata for a captured pointer cursor overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorOverlay {
    /// Whether the cursor is currently visible within the captured surface.
    pub visible: bool,
    /// Horizontal cursor coordinate in capture-surface pixels.
    pub x: i32,
    /// Vertical cursor coordinate in capture-surface pixels.
    pub y: i32,
    /// Horizontal cursor hotspot offset in pixels.
    pub hotspot_x: i32,
    /// Vertical cursor hotspot offset in pixels.
    pub hotspot_y: i32,
}

/// A single video frame produced by a [`VideoCaptureSession`].
#[derive(Clone, Debug)]
pub struct CapturedVideoFrame {
    /// Monotonic capture timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Pixel format of `data`.
    pub format: CapturePixelFormat,
    /// Color primaries and transfer characteristics of the frame.
    pub color_space: ColorSpace,
    /// Quantization range (limited vs. full) of the color components.
    pub color_range: ColorRange,
    /// Raw frame buffer laid out according to `format`.
    pub data: Vec<u8>,
    /// Optional cursor overlay state if cursor capture is enabled.
    pub cursor: Option<CursorOverlay>,
}

impl CapturedVideoFrame {
    /// Converts this frame into packed premultiplied `Rgba8` bytes (`width * height * 4`),
    /// moving the underlying buffer with zero copy when already `Rgba8`.
    #[must_use]
    pub fn into_premultiplied_rgba8(self) -> Vec<u8> {
        match self.format {
            CapturePixelFormat::Rgba8 => self.data,
            _ => self.to_premultiplied_rgba8(),
        }
    }

    /// Converts this frame into packed premultiplied `Rgba8` bytes (`width * height * 4`).
    ///
    /// - [`CapturePixelFormat::Rgba8`]: returns a direct clone of [`Self::data`].
    /// - [`CapturePixelFormat::Bgra8`]: swaps blue and red channels and sets alpha to `255`
    ///   (opaque, matching desktop/GDI captures whose alpha byte is undefined).
    /// - [`CapturePixelFormat::Nv12`] and [`CapturePixelFormat::I420`]: converts 4:2:0 YUV
    ///   planes to opaque `Rgba8` using the frame's [`ColorSpace`] and [`ColorRange`].
    #[must_use]
    pub fn to_premultiplied_rgba8(&self) -> Vec<u8> {
        match self.format {
            CapturePixelFormat::Rgba8 => self.data.clone(),
            CapturePixelFormat::Bgra8 => {
                let mut out = Vec::with_capacity(self.data.len());
                for px in self.data.chunks_exact(4) {
                    out.push(px[2]);
                    out.push(px[1]);
                    out.push(px[0]);
                    out.push(255);
                }
                out
            }
            CapturePixelFormat::Nv12 => self.yuv420_to_rgba8(true),
            CapturePixelFormat::I420 => self.yuv420_to_rgba8(false),
        }
    }

    /// Converts planar (`I420`) or semi-planar (`Nv12`) 4:2:0 YUV data into opaque `Rgba8`.
    fn yuv420_to_rgba8(&self, semi_planar: bool) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let pixel_count = w.saturating_mul(h);
        let mut out = vec![0u8; pixel_count.saturating_mul(4)];
        if w == 0 || h == 0 {
            return out;
        }

        let chroma_w = w.div_ceil(2);
        let chroma_h = h.div_ceil(2);
        let y_len = pixel_count;

        let (kr, kb) = match self.color_space {
            ColorSpace::Bt601 => (0.299_f32, 0.114_f32),
            _ => (0.2126_f32, 0.0722_f32),
        };
        let kg = 1.0 - kr - kb;

        let full_range = self.color_range == ColorRange::Full;
        let u_plane_len = chroma_w.saturating_mul(chroma_h);

        for row in 0..h {
            let cy = row / 2;
            for col in 0..w {
                let y_idx = row * w + col;
                let y_raw = self.data.get(y_idx).copied().unwrap_or(0);
                let cx = col / 2;

                let (u_raw, v_raw) = if semi_planar {
                    let uv_idx = y_len + (cy * chroma_w + cx) * 2;
                    (
                        self.data.get(uv_idx).copied().unwrap_or(128),
                        self.data.get(uv_idx + 1).copied().unwrap_or(128),
                    )
                } else {
                    let u_idx = y_len + cy * chroma_w + cx;
                    let v_idx = y_len + u_plane_len + cy * chroma_w + cx;
                    (
                        self.data.get(u_idx).copied().unwrap_or(128),
                        self.data.get(v_idx).copied().unwrap_or(128),
                    )
                };

                let (y_val, cb, cr) = if full_range {
                    (
                        f32::from(y_raw) / 255.0,
                        (f32::from(u_raw) - 128.0) / 255.0,
                        (f32::from(v_raw) - 128.0) / 255.0,
                    )
                } else {
                    (
                        (f32::from(y_raw) - 16.0) / 219.0,
                        (f32::from(u_raw) - 128.0) / 224.0,
                        (f32::from(v_raw) - 128.0) / 224.0,
                    )
                };

                let r = y_val + 2.0 * (1.0 - kr) * cr;
                let b = y_val + 2.0 * (1.0 - kb) * cb;
                let g = y_val
                    - (2.0 * kb * (1.0 - kb) / kg) * cb
                    - (2.0 * kr * (1.0 - kr) / kg) * cr;

                let dst = y_idx * 4;
                out[dst] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
                out[dst + 1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
                out[dst + 2] = (b.clamp(0.0, 1.0) * 255.0).round() as u8;
                out[dst + 3] = 255;
            }
        }

        out
    }
}

/// A planar block of captured floating-point audio samples.
#[derive(Clone, Debug)]
pub struct CapturedAudioChunk {
    /// Monotonic timestamp of the first sample frame in nanoseconds.
    pub timestamp_ns: u64,
    /// Audio sample rate in Hertz.
    pub sample_rate: u32,
    /// Channel speaker layout describing `planes`.
    pub layout: SpeakerLayout,
    /// Number of audio sample frames contained in each channel plane.
    pub frames: usize,
    /// Non-interleaved per-channel sample buffers (`planes.len() == layout.channels()`).
    pub planes: Vec<Vec<f32>>,
    /// Hint indicating all samples in this chunk are silent (`0.0`).
    pub is_silent: bool,
}

/// Priority rule used when matching a persisted window target against live desktop windows.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowMatchPriority {
    /// Prefer matching the window class name (with generic-class fallback to title/executable).
    #[default]
    Class,
    /// Prefer matching the window title text.
    Title,
    /// Prefer matching the owning executable name.
    Executable,
}

/// Configuration for opening a display capture session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayCaptureConfig {
    /// Identifier of the display monitor to capture.
    pub target_id: CaptureTargetId,
    /// Whether to capture and report pointer cursor state.
    pub capture_cursor: bool,
    /// Whether to force SDR tone-mapping when capturing an HDR display.
    pub force_sdr: bool,
}

/// Configuration for opening an application window capture session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowCaptureConfig {
    /// Encoded or platform-specific window target identifier.
    pub target_id: CaptureTargetId,
    /// Window matching strategy when re-acquiring a window across launches or title changes.
    pub priority: WindowMatchPriority,
    /// Whether to capture and report pointer cursor state.
    pub capture_cursor: bool,
    /// Whether to capture only the window's inner client area rather than borders and title bar.
    pub client_area: bool,
}

/// Configuration for opening a camera / video capture device session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraCaptureConfig {
    /// Identifier of the camera device to open.
    pub target_id: CaptureTargetId,
    /// Requested capture width in pixels.
    pub width: u32,
    /// Requested capture height in pixels.
    pub height: u32,
    /// Requested frame rate in frames per second.
    pub fps: u32,
}

/// Target selector for an audio capture session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCaptureTarget {
    /// System default audio input device (microphone).
    DefaultInput,
    /// System default audio output device captured via loopback (desktop audio).
    DefaultOutput,
    /// Explicit audio input or output device identified by [`CaptureTargetId`].
    Device(CaptureTargetId),
    /// Per-process loopback audio targeting the process owning a matched window.
    ProcessWindow {
        /// Encoded window identifier (`title:class:exe`).
        target_id: CaptureTargetId,
        /// Window matching priority used to resolve the owning process.
        priority: WindowMatchPriority,
    },
}

/// Configuration for opening an audio capture session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioCaptureConfig {
    /// Which audio endpoint or process to capture.
    pub target: AudioCaptureTarget,
    /// Whether to derive chunk timestamps directly from the audio device clock.
    pub use_device_timing: bool,
}

/// Current operational lifecycle state of an open capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureStatus {
    /// Session is actively producing frames or audio chunks.
    Active,
    /// Target is not currently present (e.g., closed or minimized window); polling continues.
    WaitingForTarget,
    /// Session lost its device or stream and is attempting automatic recovery.
    Reconnecting,
    /// Capture is blocked by missing operating-system permissions.
    PermissionDenied,
    /// Session encountered an unrecoverable failure with a diagnostic message.
    Failed(String),
}

/// Enumerates available capture targets for a given [`CaptureKind`].
pub trait CaptureEnumerator: Send + Sync {
    /// Lists currently available capture targets matching `kind`.
    fn list_targets(&self, kind: CaptureKind) -> CaptureResult<Vec<CaptureTarget>>;
}

/// An active video capture stream for a display, window, or camera.
pub trait VideoCaptureSession: Send {
    /// Returns the current lifecycle status of this capture session.
    fn status(&self) -> CaptureStatus;

    /// Enables or disables cursor capture on the running session.
    fn set_cursor_visible(&mut self, visible: bool) -> CaptureResult<()>;

    /// Non-blocking poll for the next captured video frame.
    ///
    /// Returns `Ok(None)` if no new frame is ready yet.
    fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>>;

    /// Non-blocking poll for the next captured video frame that reuses `reuse` as the
    /// backing pixel allocation to eliminate per-frame heap/VM allocation overhead at high FPS.
    ///
    /// Taking `&mut Vec<u8>` guarantees that returning `Ok(None)` or `Err(_)` leaves the
    /// caller's recycled allocation intact instead of dropping an 8+ MB buffer back to the OS.
    fn try_next_frame_with_buf(
        &mut self,
        _reuse: &mut Vec<u8>,
    ) -> CaptureResult<Option<CapturedVideoFrame>> {
        self.try_next_frame()
    }

    /// Blocks up to `timeout` waiting for the backend to signal that a new frame is available.
    ///
    /// Event-driven backends (such as Windows Graphics Capture `FrameArrived`) wake immediately
    /// when a frame arrives and return `true`; polling backends sleep for `timeout` and return
    /// `false`.
    fn wait_for_frame(&self, timeout: std::time::Duration) -> bool {
        std::thread::sleep(timeout);
        false
    }
}

/// An active audio capture stream for a microphone, desktop loopback, or process loopback.
pub trait AudioCaptureSession: Send {
    /// Returns the current lifecycle status of this audio capture session.
    fn status(&self) -> CaptureStatus;

    /// Returns the stream sample rate in Hertz.
    fn sample_rate(&self) -> u32;

    /// Returns the speaker channel layout of drained audio chunks.
    fn layout(&self) -> SpeakerLayout;

    /// Drains all currently queued audio chunks into `out` without blocking.
    fn drain_chunks(&mut self, out: &mut Vec<CapturedAudioChunk>) -> CaptureResult<()>;
}

/// Top-level factory trait representing a platform or synthetic capture backend.
pub trait CaptureBackend: Send + Sync {
    /// Returns a short static identifier for this backend (for example, `"synthetic"` or `"windows"`).
    fn name(&self) -> &'static str;

    /// Returns the target enumerator owned by this backend.
    fn enumerator(&self) -> &dyn CaptureEnumerator;

    /// Opens a display monitor capture session.
    fn open_display(&self, cfg: DisplayCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>>;

    /// Opens an application window capture session.
    fn open_window(&self, cfg: WindowCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>>;

    /// Opens a camera capture session.
    fn open_camera(&self, cfg: CameraCaptureConfig) -> CaptureResult<Box<dyn VideoCaptureSession>>;

    /// Opens an audio input, desktop loopback, or process loopback capture session.
    fn open_audio(&self, cfg: AudioCaptureConfig) -> CaptureResult<Box<dyn AudioCaptureSession>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_target_id_conversions_and_display() {
        let a = CaptureTargetId::new("disp:0");
        let b = CaptureTargetId::from("disp:0");
        let c = CaptureTargetId::from(String::from("disp:0"));
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_eq!(a.as_str(), "disp:0");
        assert_eq!(format!("{a}"), "disp:0");
    }

    #[test]
    fn window_match_priority_default_is_class() {
        assert_eq!(WindowMatchPriority::default(), WindowMatchPriority::Class);
    }

    #[test]
    fn rgba8_passes_through_unchanged() {
        let raw = vec![10, 20, 30, 128, 250, 100, 50, 255];
        let frame = CapturedVideoFrame {
            timestamp_ns: 1_000,
            width: 2,
            height: 1,
            format: CapturePixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data: raw.clone(),
            cursor: None,
        };
        assert_eq!(frame.to_premultiplied_rgba8(), raw);
    }

    #[test]
    fn bgra8_swaps_rb_and_forces_opaque_alpha() {
        // Two pixels in BGRA: (B=10, G=20, R=30, A=0), (B=200, G=150, R=100, A=42)
        let frame = CapturedVideoFrame {
            timestamp_ns: 2_000,
            width: 2,
            height: 1,
            format: CapturePixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data: vec![10, 20, 30, 0, 200, 150, 100, 42],
            cursor: Some(CursorOverlay {
                visible: true,
                x: 1,
                y: 0,
                hotspot_x: 0,
                hotspot_y: 0,
            }),
        };
        assert_eq!(
            frame.to_premultiplied_rgba8(),
            vec![30, 20, 10, 255, 100, 150, 200, 255]
        );
    }

    #[test]
    fn nv12_and_i420_white_and_black_convert_cleanly() {
        // 2x2 full-range neutral white: Y=255, U=128, V=128
        let nv12 = CapturedVideoFrame {
            timestamp_ns: 0,
            width: 2,
            height: 2,
            format: CapturePixelFormat::Nv12,
            color_space: ColorSpace::Bt709,
            color_range: ColorRange::Full,
            data: vec![255, 255, 255, 255, 128, 128],
            cursor: None,
        };
        assert_eq!(
            nv12.to_premultiplied_rgba8(),
            vec![
                255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255
            ]
        );

        // 2x2 partial-range black: Y=16, U=128, V=128
        let i420 = CapturedVideoFrame {
            timestamp_ns: 0,
            width: 2,
            height: 2,
            format: CapturePixelFormat::I420,
            color_space: ColorSpace::Bt601,
            color_range: ColorRange::Partial,
            data: vec![16, 16, 16, 16, 128, 128],
            cursor: None,
        };
        assert_eq!(
            i420.to_premultiplied_rgba8(),
            vec![0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]
        );
    }

    #[test]
    fn zero_dimension_yuv_returns_empty_without_panicking() {
        let frame = CapturedVideoFrame {
            timestamp_ns: 0,
            width: 0,
            height: 0,
            format: CapturePixelFormat::Nv12,
            color_space: ColorSpace::Bt709,
            color_range: ColorRange::Partial,
            data: Vec::new(),
            cursor: None,
        };
        assert!(frame.to_premultiplied_rgba8().is_empty());
    }
}
