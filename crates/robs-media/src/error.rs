//! Error and result types for the `robs-media` crate.
//!
//! All packet parsing, interleaving, muxing, encoding, streaming protocol, and
//! output lifecycle operations return [`MediaResult`] with a structured
//! [`MediaError`].

use thiserror::Error;

/// Unified error type returned by all `robs-media` subsystems.
#[derive(Debug, Error)]
pub enum MediaError {
    /// An underlying operating system or I/O failure occurred.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// An incoming or outgoing media packet was malformed or violated stream invariants.
    #[error("invalid packet: {0}")]
    InvalidPacket(String),

    /// A container muxer (MP4, MOV, FLV, etc.) encountered a structural or state error.
    #[error("muxer error: {0}")]
    Muxer(String),

    /// A video or audio encoder failed during configuration, encoding, or flushing.
    #[error("encoder error: {0}")]
    Encoder(String),

    /// A streaming transport protocol (RTMP, RTMPS, SRT, WHIP, etc.) reported an error.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// The remote peer or output sink disconnected unexpectedly.
    #[error("disconnected: {0}")]
    Disconnected(String),

    /// A caller supplied an invalid encoder, muxer, output, or service configuration.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
}

/// Convenience result alias using [`MediaError`].
pub type MediaResult<T> = std::result::Result<T, MediaError>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn error_display_messages_include_context() {
        let cases: &[(MediaError, &str)] = &[
            (MediaError::InvalidPacket("truncated NAL".into()), "invalid packet: truncated NAL"),
            (MediaError::Muxer("moov write failed".into()), "muxer error: moov write failed"),
            (MediaError::Encoder("bad stride".into()), "encoder error: bad stride"),
            (MediaError::Protocol("bad handshake".into()), "protocol error: bad handshake"),
            (MediaError::Disconnected("peer reset".into()), "disconnected: peer reset"),
            (MediaError::InvalidConfig("zero width".into()), "invalid configuration: zero width"),
        ];

        for (err, expected) in cases {
            assert_eq!(err.to_string(), *expected);
        }
    }

    #[test]
    fn io_error_converts_via_from() {
        let io_err = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe closed");
        let media_err: MediaError = io_err.into();
        assert!(matches!(media_err, MediaError::Io(_)));
        assert!(media_err.to_string().contains("pipe closed"));
        assert!(media_err.source().is_some());
    }

    #[test]
    fn media_result_alias_works() {
        let ok: MediaResult<u32> = Ok(42);
        let err: MediaResult<u32> = Err(MediaError::InvalidConfig("bad fps".into()));
        assert_eq!(ok.unwrap(), 42);
        assert!(err.is_err());
    }
}
