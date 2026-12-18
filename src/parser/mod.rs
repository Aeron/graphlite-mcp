mod go;
mod python;
mod rust;

use std::path::Path;

use tree_sitter::Node;

use crate::db::{Language, NodeKind, ParseResult, ParsedNode};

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
pub(super) fn field_text<'a>(node: Node<'_>, field: &str, src: &'a [u8]) -> &'a str {
    node.child_by_field_name(field)
        .and_then(|n| n.utf8_text(src).ok())
        .unwrap_or("")
}

/// Returns the UTF-8 text slice for a node.
pub(super) fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

/// Visits named nodes in source order, including nested scopes.
fn walk_named<'tree>(root: Node<'tree>, mut visit: impl FnMut(Node<'tree>)) {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_named() {
            visit(node);
        }
        if !cursor.goto_first_child() {
            // Climbing out of completed branches without growing the Rust stack
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return;
                }
            }
        }
    }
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
        }],
        ..ParseResult::default()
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

#[cfg(test)]
mod tests {
    use super::{field_text, parse_tree};

    #[test]
    fn field_text_borrows_source_independently_of_tree() {
        let source = "fn run() {}";
        let name: &str = {
            let tree = parse_tree(source, tree_sitter_rust::LANGUAGE.into()).unwrap();
            let node = tree.root_node().named_child(0).unwrap();
            assert_eq!(field_text(node, "missing", source.as_bytes()), "");
            field_text(node, "name", source.as_bytes())
        };
        assert_eq!(name, "run");
        assert_eq!(name.as_ptr(), source[3..].as_ptr());
    }
}
