//! Error types and result alias for `robs-migrate`.

use thiserror::Error;

/// Top-level error enum returned by fallible OBS Studio migration operations.
#[derive(Debug, Error)]
pub enum MigrateError {
    /// Underlying filesystem or I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON parsing or serialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Error propagated from `robs-core` persistence or validation routines.
    #[error("core error: {0}")]
    Core(#[from] robs_core::error::RobsError),

    /// Expected legacy OBS Studio directory, profile, collection, or file was not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// Legacy OBS Studio configuration data could not be parsed.
    #[error("parse error: {0}")]
    Parse(String),
}

/// Convenience result alias using [`MigrateError`] as the error type.
pub type MigrateResult<T> = std::result::Result<T, MigrateError>;

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;

    use robs_core::error::RobsError;

    use super::*;

    #[test]
    fn display_messages_for_string_variants() {
        let not_found = MigrateError::NotFound("basic.ini".into());
        assert_eq!(not_found.to_string(), "not found: basic.ini");
        assert!(not_found.source().is_none());

        let parse = MigrateError::Parse("invalid hotkey JSON".into());
        assert_eq!(parse.to_string(), "parse error: invalid hotkey JSON");
        assert!(parse.source().is_none());
    }

    #[test]
    fn from_io_error() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "missing file");
        let err: MigrateError = io_err.into();
        assert!(matches!(err, MigrateError::Io(_)));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("missing file"));
    }

    #[test]
    fn from_json_error() {
        let json_err = serde_json::from_str::<serde_json::Value>("{bad").unwrap_err();
        let err: MigrateError = json_err.into();
        assert!(matches!(err, MigrateError::Json(_)));
        assert!(err.source().is_some());
    }

    #[test]
    fn from_core_error() {
        let core_err = RobsError::InvalidArgument("fps_den == 0".into());
        let err: MigrateError = core_err.into();
        assert!(matches!(err, MigrateError::Core(_)));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("fps_den == 0"));
    }

    #[test]
    fn migrate_result_alias_works() {
        let ok: MigrateResult<u32> = Ok(42);
        assert_eq!(ok.unwrap(), 42);

        let err: MigrateResult<u32> = Err(MigrateError::NotFound("obs-studio".into()));
        assert!(err.is_err());
    }
}
