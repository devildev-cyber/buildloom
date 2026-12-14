//! Loading `buildloom.toml`: parse (serde) → expand rules → validate.

pub mod desugar;
pub mod model;
pub mod raw;
pub mod validate;

pub use model::{
    Action, ActionId, Alias, InputRole, MANIFEST_FILE_NAME, Manifest, STATE_DIR_NAME, Target,
    UnknownTarget,
};
pub use validate::{Diagnostic, DiagnosticKind};

/// Why a manifest could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// TOML syntax, a type mismatch, a missing key or an unknown key.
    Parse(String),
    /// The manifest parsed but broke one or more rules.
    Invalid(Vec<Diagnostic>),
}

/// Parses and validates manifest text.
pub fn parse(text: &str) -> Result<Manifest, ManifestError> {
    let raw: raw::RawManifest =
        toml::from_str(text).map_err(|e| ManifestError::Parse(e.to_string()))?;
    validate::validate(raw).map_err(ManifestError::Invalid)
}
