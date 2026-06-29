mod go;
mod python;
mod rust;

use std::path::Path;

use tree_sitter::Node;

use crate::db::{Language, ParseResult};

pub use go::parse_go;
pub use python::parse_python;
pub use rust::parse_rust;

pub use go::extract_call_sites as extract_go_call_sites;
pub use python::extract_call_sites as extract_python_call_sites;
pub use rust::extract_call_sites as extract_rust_call_sites;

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

/// Extracts the text of a named child field from a tree-sitter node.
pub(super) fn field_text(node: Node<'_>, field: &str, src: &[u8]) -> String {
    node.child_by_field_name(field)
        .and_then(|n| n.utf8_text(src).ok())
        .unwrap_or("")
        .to_owned()
}

/// Returns the UTF-8 text slice for a node.
pub(super) fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

/// Returns the file stem (base name without extension) from a relative path.
pub(super) fn file_stem(rel_path: &str) -> String {
    Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel_path)
        .to_owned()
}

/// Extracts call sites from a source file for later cross-file resolution.
///
/// Returns (caller_fqn, raw_callee_text) pairs for every function call found
/// inside function or method bodies. Dispatches to the language-specific extractor.
pub fn extract_call_sites(
    source: &str,
    rel_path: &str,
    language: Language,
) -> Vec<(String, String)> {
    match language {
        Language::Rust => extract_rust_call_sites(source, rel_path),
        Language::Go => extract_go_call_sites(source, rel_path),
        Language::Python => extract_python_call_sites(source, rel_path),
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
