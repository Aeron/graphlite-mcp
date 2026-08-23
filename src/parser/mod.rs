mod go;
mod python;
mod rust;

use std::path::Path;

use tree_sitter::Node;

use crate::db::{Language, NodeKind, ParseResult, ParsedNode};

const MAX_LEADING_COMMENT_CHARS: usize = 500;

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

/// Builds a syntax tree for source text.
pub(super) fn parse_tree(
    source: &str,
    language: tree_sitter::Language,
) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    parser.parse(source.as_bytes(), None)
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

/// Prepends contiguous leading comments to symbol source for semantic embedding.
pub(super) fn node_text_with_leading_comments(
    node: Node<'_>,
    comment_anchors: &[Node<'_>],
    src: &[u8],
) -> String {
    let mut comments = Vec::new();

    // Collecting adjacent comment nodes while stopping at blank lines or code
    for anchor in comment_anchors {
        let mut anchor_comments = Vec::new();
        let mut next_start_row = anchor.start_position().row;
        let mut previous = anchor.prev_named_sibling();
        while let Some(sibling) = previous {
            if !matches!(sibling.kind(), "comment" | "line_comment" | "block_comment")
                || next_start_row.saturating_sub(sibling.end_position().row) > 1
            {
                break;
            }
            anchor_comments.push(node_text(sibling, src).trim_end_matches(['\r', '\n']));
            next_start_row = sibling.start_position().row;
            previous = sibling.prev_named_sibling();
        }
        anchor_comments.reverse();
        comments.extend(anchor_comments);
    }

    if comments.is_empty() {
        return node_text(node, src).to_owned();
    }

    // Keeping opening prose because documentation summaries usually lead
    let leading: String = comments
        .join("\n")
        .chars()
        .take(MAX_LEADING_COMMENT_CHARS)
        .collect();
    format!("{leading}\n{}", node_text(node, src))
}

/// Returns the file stem (base name without extension) from a relative path.
pub(super) fn file_stem(rel_path: &str) -> String {
    Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel_path)
        .to_owned()
}

/// Creates a parse result containing only the synthetic file root.
pub(super) fn synthetic_file_result(rel_path: &str) -> ParseResult {
    ParseResult {
        nodes: vec![ParsedNode {
            kind: NodeKind::File,
            name: file_stem(rel_path),
            fqn: rel_path.to_owned(),
            line: 0,
            col: 0,
            content: String::new(),
        }],
        ..ParseResult::default()
    }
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
        Language::Rust => rust::extract_call_sites(source, rel_path),
        Language::Go => go::extract_call_sites(source, rel_path),
        Language::Python => python::extract_call_sites(source, rel_path),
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
