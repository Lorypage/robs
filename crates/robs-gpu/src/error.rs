//! Error types and result alias for GPU operations in `robs-gpu`.

use thiserror::Error;

/// Errors that can occur during GPU initialization, resource allocation,
/// shader/LUT parsing, or texture readback.
#[derive(Debug, Error)]
pub enum GpuError {
    /// No compatible hardware or software fallback GPU adapter was found.
    #[error("no suitable GPU adapter found")]
    AdapterNotFound,

    /// Requesting a logical [`wgpu::Device`] and [`wgpu::Queue`] from an adapter failed.
    #[error("failed to request GPU device: {0}")]
    DeviceRequest(String),

    /// A texture or staging buffer was requested with invalid (e.g. zero or overflowing) dimensions.
    #[error("invalid texture or buffer dimensions: {0}x{1}")]
    InvalidDimensions(u32, u32),

    /// Reading GPU texture data back into CPU memory failed.
    #[error("GPU texture readback failed: {0}")]
    ReadbackFailed(String),

    /// Parsing a color lookup table (LUT) asset failed.
    #[error("failed to parse color LUT: {0}")]
    LutParse(String),

    /// An underlying filesystem or I/O error occurred.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Decoding or encoding an image asset failed.
    #[error("image error: {0}")]
    Image(#[from] image::ImageError),

    /// Any other GPU-related error.
    #[error("{0}")]
    Other(String),
}

/// Convenience result type for fallible operations in `robs-gpu`.
pub type GpuResult<T> = std::result::Result<T, GpuError>;

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;

    use super::*;

    #[test]
    fn display_messages_are_descriptive() {
        assert_eq!(
            GpuError::AdapterNotFound.to_string(),
            "no suitable GPU adapter found"
        );
        assert_eq!(
            GpuError::DeviceRequest("limits exceeded".into()).to_string(),
            "failed to request GPU device: limits exceeded"
        );
        assert_eq!(
            GpuError::InvalidDimensions(0, 1080).to_string(),
            "invalid texture or buffer dimensions: 0x1080"
        );
        assert_eq!(
            GpuError::ReadbackFailed("buffer unmapped".into()).to_string(),
            "GPU texture readback failed: buffer unmapped"
        );
        assert_eq!(
            GpuError::LutParse("unexpected header".into()).to_string(),
            "failed to parse color LUT: unexpected header"
        );
        assert_eq!(
            GpuError::Other("custom failure".into()).to_string(),
            "custom failure"
        );
    }

    #[test]
    fn from_io_error_preserves_source() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "missing shader");
        let err: GpuError = io_err.into();
        assert!(matches!(err, GpuError::Io(_)));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("missing shader"));
    }

    #[test]
    fn from_image_error_preserves_source() {
        let img_err = image::ImageError::IoError(io::Error::new(
            io::ErrorKind::InvalidData,
            "corrupt png",
        ));
        let err: GpuError = img_err.into();
        assert!(matches!(err, GpuError::Image(_)));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("corrupt png"));
    }

    #[test]
    fn gpu_result_alias_works() {
        let ok: GpuResult<u32> = Ok(42);
        let err: GpuResult<u32> = Err(GpuError::AdapterNotFound);
        assert_eq!(ok.unwrap(), 42);
        assert!(err.is_err());
    }
}
