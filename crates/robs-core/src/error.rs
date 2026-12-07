//! Error types and result alias for `robs-core`.

/// Top-level error enum returned by fallible `robs-core` operations.
#[derive(Debug, thiserror::Error)]
pub enum RobsError {
    /// A requested entity (source, scene, item, property, hotkey, etc.) does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// An entity with the same identifier or unique name already exists.
    #[error("already exists: {0}")]
    AlreadyExists(String),

    /// Caller supplied an invalid parameter or out-of-range configuration value.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Operation is not permitted in the object's current lifecycle state.
    #[error("invalid state: {0}")]
    InvalidState(String),

    /// Underlying filesystem or stream I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// TOML deserialization error.
    #[error("TOML deserialization error: {0}")]
    TomlDe(#[from] toml::de::Error),

    /// TOML serialization error.
    #[error("TOML serialization error: {0}")]
    TomlSer(#[from] toml::ser::Error),
}

/// Convenience result alias using [`RobsError`] as the error type.
pub type Result<T> = std::result::Result<T, RobsError>;

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;

    use super::*;

    #[test]
    fn display_messages_for_string_variants() {
        assert_eq!(
            RobsError::NotFound("scene 'Main'".into()).to_string(),
            "not found: scene 'Main'"
        );
        assert_eq!(
            RobsError::AlreadyExists("source 'Mic'".into()).to_string(),
            "already exists: source 'Mic'"
        );
        assert_eq!(
            RobsError::InvalidArgument("fps_num == 0".into()).to_string(),
            "invalid argument: fps_num == 0"
        );
        assert_eq!(
            RobsError::InvalidState("output already active".into()).to_string(),
            "invalid state: output already active"
        );
    }

    #[test]
    fn from_io_error() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "missing config");
        let err: RobsError = io_err.into();
        assert!(matches!(err, RobsError::Io(_)));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("missing config"));
    }

    #[test]
    fn from_serde_json_error() {
        let json_err = serde_json::from_str::<serde_json::Value>("{invalid").unwrap_err();
        let err: RobsError = json_err.into();
        assert!(matches!(err, RobsError::Json(_)));
        assert!(err.source().is_some());
    }

    #[test]
    fn from_toml_de_error() {
        let toml_err = toml::from_str::<toml::Value>("not = [valid").unwrap_err();
        let err: RobsError = toml_err.into();
        assert!(matches!(err, RobsError::TomlDe(_)));
        assert!(err.source().is_some());
    }

    #[test]
    fn from_toml_ser_error() {
        // Top-level non-table value cannot be serialized as a TOML document.
        let toml_err = toml::to_string(&42u32).unwrap_err();
        let err: RobsError = toml_err.into();
        assert!(matches!(err, RobsError::TomlSer(_)));
        assert!(err.source().is_some());
    }

    #[test]
    fn result_alias_works() {
        let ok: Result<u32> = Ok(7);
        assert_eq!(ok.unwrap(), 7);
        let err: Result<u32> = Err(RobsError::NotFound("x".into()));
        assert!(err.is_err());
    }
}
