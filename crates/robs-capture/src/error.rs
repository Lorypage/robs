//! Error and result types for the `robs-capture` crate.
//!
//! All platform backends and capture sessions surface failures through
//! [`CaptureError`] and [`CaptureResult`].

use thiserror::Error;

/// Error returned by capture enumeration, session initialization, or frame/audio polling.
#[derive(Debug, Error)]
pub enum CaptureError {
    /// The requested display, window, camera, or audio device could not be found.
    #[error("capture target not found: {0}")]
    TargetNotFound(String),

    /// The requested capture feature or configuration is unsupported on this backend or platform.
    #[error("unsupported capture operation: {0}")]
    Unsupported(String),

    /// The operating system denied permission to capture the requested target.
    #[error("capture permission denied: {0}")]
    PermissionDenied(String),

    /// The underlying GPU, display, camera, or audio device was lost or disconnected.
    #[error("capture device lost: {0}")]
    DeviceLost(String),

    /// An operating-system or platform-API error occurred during capture.
    #[error("platform capture error: {0}")]
    Platform(String),

    /// The caller supplied an invalid capture configuration (for example, zero dimensions or FPS).
    #[error("invalid capture configuration: {0}")]
    InvalidConfig(String),
}

/// Convenience result alias using [`CaptureError`].
pub type CaptureResult<T> = std::result::Result<T, CaptureError>;

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn display_messages_include_context() {
        let cases = [
            (
                CaptureError::TargetNotFound("display:99".into()),
                "capture target not found: display:99",
            ),
            (
                CaptureError::Unsupported("hdr".into()),
                "unsupported capture operation: hdr",
            ),
            (
                CaptureError::PermissionDenied("screen recording".into()),
                "capture permission denied: screen recording",
            ),
            (
                CaptureError::DeviceLost("DXGI_ERROR_DEVICE_REMOVED".into()),
                "capture device lost: DXGI_ERROR_DEVICE_REMOVED",
            ),
            (
                CaptureError::Platform("HRESULT 0x80070005".into()),
                "platform capture error: HRESULT 0x80070005",
            ),
            (
                CaptureError::InvalidConfig("width must be > 0".into()),
                "invalid capture configuration: width must be > 0",
            ),
        ];

        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
            assert!(err.source().is_none());
            assert!(!format!("{err:?}").is_empty());
        }
    }

    #[test]
    fn capture_result_ergonomics() {
        fn check(ok: bool) -> CaptureResult<u32> {
            if ok {
                Ok(42)
            } else {
                Err(CaptureError::TargetNotFound("missing".into()))
            }
        }

        assert_eq!(check(true).ok(), Some(42));
        assert!(matches!(check(false), Err(CaptureError::TargetNotFound(ref s)) if s == "missing"));
    }
}
