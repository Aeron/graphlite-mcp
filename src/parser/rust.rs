use tree_sitter::Node;

use crate::db::{Confidence, EdgeKind, NodeKind, ParseResult, ParsedEdge, ParsedNode};

/// Parses a Rust source file and extracts code symbols and structural edges.
///
/// Extracts: functions, methods (from impl blocks), structs, enums, traits,
/// type aliases, constants, modules, and use declarations (as import edges).
pub fn parse_rust(source: &str, rel_path: &str) -> ParseResult {
    let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return ParseResult::default();
    }

    let Some(tree) = parser.parse(source.as_bytes(), None) else {
        return ParseResult::default();
    };

    let mut result = ParseResult::default();

    // Adding a synthetic file node as the root for contains/imports edges
    result.nodes.push(ParsedNode {
        kind: NodeKind::File,
        name: file_stem(rel_path),
        fqn: rel_path.to_owned(),
        line: 0,
        col: 0,
        confidence: Confidence::Extracted,
    });

    let src = source.as_bytes();
    let root = tree.root_node();
    walk_top_level(src, root, rel_path, &mut result);
    result
}

/// Walks top-level items in a source_file or mod_item body.
fn walk_top_level(src: &[u8], parent: Node<'_>, file: &str, result: &mut ParseResult) {
    let container_fqn = file.to_owned();
    walk_block(src, parent, file, &container_fqn, result);
}

fn walk_block(
    src: &[u8],
    parent: Node<'_>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
) {
    for i in 0..parent.child_count() {
        let Some(child) = parent.child(i) else { continue };
        match child.kind() {
            "function_item" => {
                handle_fn(src, child, file, container_fqn, NodeKind::Fn, result);
            }
            "struct_item" => {
                handle_named_item(src, child, file, container_fqn, NodeKind::Struct, result);
            }
            "enum_item" => {
                handle_named_item(src, child, file, container_fqn, NodeKind::Enum, result);
            }
            "trait_item" => {
                handle_named_item(src, child, file, container_fqn, NodeKind::Trait, result);
            }
            "type_alias" => {
                handle_named_item(src, child, file, container_fqn, NodeKind::Type, result);
            }
            "const_item" => {
                handle_named_item(src, child, file, container_fqn, NodeKind::Const, result);
            }
            "static_item" => {
                handle_named_item(src, child, file, container_fqn, NodeKind::Var, result);
            }
            "mod_item" => {
                handle_mod(src, child, file, container_fqn, result);
            }
            "impl_item" => {
                handle_impl(src, child, file, container_fqn, result);
            }
            "use_declaration" => {
                handle_use(src, child, file, container_fqn, result);
            }
            _ => {}
        }
    }
}

fn handle_named_item(
    src: &[u8],
    node: Node<'_>,
    _file: &str,
    container_fqn: &str,
    kind: NodeKind,
    result: &mut ParseResult,
) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    let fqn = make_fqn(container_fqn, &name);
    let line = node.start_position().row as u32 + 1;
    result.nodes.push(ParsedNode {
        kind,
        name,
        fqn: fqn.clone(),
        line,
        col: 0,
        confidence: Confidence::Extracted,
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
        confidence: Confidence::Extracted,
    });
}

fn handle_fn(
    src: &[u8],
    node: Node<'_>,
    _file: &str,
    container_fqn: &str,
    kind: NodeKind,
    result: &mut ParseResult,
) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    let fqn = make_fqn(container_fqn, &name);
    let line = node.start_position().row as u32 + 1;
    result.nodes.push(ParsedNode {
        kind,
        name,
        fqn: fqn.clone(),
        line,
        col: 0,
        confidence: Confidence::Extracted,
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
        confidence: Confidence::Extracted,
    });
}

fn handle_mod(
    src: &[u8],
    node: Node<'_>,
    file: &str,  // passing through to walk_block and handle_impl
    container_fqn: &str,
    result: &mut ParseResult,
) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    let fqn = make_fqn(container_fqn, &name);
    let line = node.start_position().row as u32 + 1;
    result.nodes.push(ParsedNode {
        kind: NodeKind::Mod,
        name: name.clone(),
        fqn: fqn.clone(),
        line,
        col: 0,
        confidence: Confidence::Extracted,
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn.clone(),
        kind: EdgeKind::Contains,
        confidence: Confidence::Extracted,
    });

    // Walking the module body if it's an inline mod
    if let Some(body) = node.child_by_field_name("body") {
        walk_block(src, body, file, &fqn, result);
    }
}

fn handle_impl(
    src: &[u8],
    node: Node<'_>,
    file: &str,
    _container_fqn: &str,
    result: &mut ParseResult,
) {
    // Extracting the type name being implemented
    let type_name = field_text(node, "type", src);
    if type_name.is_empty() {
        return;
    }
    // The impl type becomes the container for method FQNs
    let impl_fqn = make_fqn(file, &type_name);

    // Walking the impl body for method declarations
    if let Some(body) = node.child_by_field_name("body") {
        for i in 0..body.child_count() {
            let Some(child) = body.child(i) else { continue };
            if child.kind() == "function_item" {
                handle_fn(src, child, file, &impl_fqn, NodeKind::Method, result);
            }
        }
    }
}

fn handle_use(
    src: &[u8],
    node: Node<'_>,
    file: &str,
    _container_fqn: &str,
    result: &mut ParseResult,
) {
    // Capturing the full use path text for the import edge target
    let raw = node_text(node, src);
    // Stripping "use " prefix, trailing ";", whitespace, and optional "{...}" wildcards
    let path = raw
        .trim_start_matches("use ")
        .trim_end_matches(';')
        .trim()
        .to_owned();
    if path.is_empty() {
        return;
    }
    result.edges.push(ParsedEdge {
        from_fqn: file.to_owned(),
        to_fqn: path,
        kind: EdgeKind::Imports,
        confidence: Confidence::Extracted,
    });
}

// --- Helpers ---

fn field_text<'a>(node: Node<'_>, field: &str, src: &'a [u8]) -> String {
    node.child_by_field_name(field)
        .and_then(|n| n.utf8_text(src).ok())
        .unwrap_or("")
        .to_owned()
}

fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

/// Builds a FQN by appending `name` to `parent` with "::" separator.
fn make_fqn(parent: &str, name: &str) -> String {
    format!("{parent}::{name}")
}

/// Returns the file stem (name without extension) for the synthetic file node label.
fn file_stem(rel_path: &str) -> String {
    std::path::Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel_path)
        .to_owned()
}
