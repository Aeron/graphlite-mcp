mod go;
mod python;
mod rust;

use std::path::Path;

use crate::db::{Language, ParseResult};

pub use go::parse_go;
pub use python::parse_python;
pub use rust::parse_rust;

/// Detects the language of a source file from its extension.
///
/// Returns None for unsupported extensions.
pub fn language_from_path(path: &Path) -> Option<Language> {
    match path.extension()?.to_str()? {
        "rs" => Some(Language::Rust),
        "go" => Some(Language::Go),
        "py" => Some(Language::Python),
        _ => None,
    }
}

/// Parses a source file and returns extracted nodes and edges.
///
/// Dispatches to the language-specific parser based on `language`.
/// Returns an empty ParseResult on parse failure rather than propagating errors,
/// so a single bad file does not abort a full project scan.
pub fn parse_file(source: &str, rel_path: &str, language: Language) -> ParseResult {
    match language {
        Language::Rust => parse_rust(source, rel_path),
        Language::Go => parse_go(source, rel_path),
        Language::Python => parse_python(source, rel_path),
    }
}
