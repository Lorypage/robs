//! Cross-platform display, window, camera, and audio capture abstractions for ROBS.
//!
//! `robs-capture` defines a backend-agnostic capture interface ([`CaptureBackend`],
//! [`CaptureEnumerator`], [`VideoCaptureSession`], [`AudioCaptureSession`]) alongside:
//!
//! - [`window_match`]: OBS-compatible `title:class:exe` window ID encoding/decoding and
//!   priority-based window matching with generic-class fallback.
//! - [`synthetic::SyntheticCaptureBackend`]: a deterministic, hardware-free capture backend
//!   for unit tests, CI pipelines, and headless rendering.
//! - `windows_backend::WindowsCaptureBackend` (on Windows): native Win32 GDI display and
//!   window capture plus `cpal` (WASAPI) audio input and desktop loopback capture.
//!
//! Call [`default_platform_backend`] to obtain the recommended backend for the current OS.

#![warn(missing_docs)]

pub mod error;
pub mod synthetic;
pub mod traits;
pub mod window_match;
#[cfg(target_os = "windows")]
pub mod windows_backend;

pub use crate::error::{CaptureError, CaptureResult};
pub use crate::synthetic::{
    SYNTH_CAMERA_ID, SYNTH_DESKTOP_ID, SYNTH_DISPLAY_ID, SYNTH_MIC_ID, SYNTH_WINDOW_ID,
    SyntheticCaptureBackend,
};
pub use crate::traits::{
    AudioCaptureConfig, AudioCaptureSession, AudioCaptureTarget, CameraCaptureConfig,
    CaptureBackend, CaptureEnumerator, CaptureKind, CapturePixelFormat, CaptureStatus,
    CaptureTarget, CaptureTargetId, CapturedAudioChunk, CapturedVideoFrame, CursorOverlay,
    DisplayCaptureConfig, TargetMetadata, VideoCaptureSession, WindowCaptureConfig,
    WindowMatchPriority,
};
pub use crate::window_match::{
    WindowCandidate, decode_window_id, encode_window_id, find_best_window, is_generic_class,
    window_rating,
};
#[cfg(target_os = "windows")]
pub use crate::windows_backend::WindowsCaptureBackend;

/// Constructs the default [`CaptureBackend`] for the current operating system.
///
/// - On Windows, returns a native `WindowsCaptureBackend`.
/// - On other platforms, falls back to [`SyntheticCaptureBackend`].
#[must_use]
pub fn default_platform_backend() -> Box<dyn CaptureBackend> {
    #[cfg(target_os = "windows")]
    {
        Box::new(WindowsCaptureBackend::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Box::new(SyntheticCaptureBackend::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_platform_backend_enumerates_displays_and_windows_without_crashing() {
        let backend = default_platform_backend();

        #[cfg(target_os = "windows")]
        assert_eq!(backend.name(), "windows");
        #[cfg(not(target_os = "windows"))]
        assert_eq!(backend.name(), "synthetic");

        let displays = backend
            .enumerator()
            .list_targets(CaptureKind::Display)
            .expect("display enumeration should succeed");

        #[cfg(not(target_os = "windows"))]
        assert!(!displays.is_empty());

        // On desktop Windows there is at least 1 display; headless CI may have 0,
        // and either case must return valid display descriptors without panicking.
        for disp in &displays {
            assert_eq!(disp.kind, CaptureKind::Display);
            assert!(!disp.display_name.is_empty());
        }

        let _windows = backend
            .enumerator()
            .list_targets(CaptureKind::Window)
            .expect("window enumeration should succeed");
    }
}
