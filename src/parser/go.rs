use tree_sitter::Node;

use crate::db::{Confidence, EdgeKind, NodeKind, ParseResult, ParsedEdge, ParsedNode};

/// Parses a Go source file and extracts code symbols and structural edges.
///
/// Extracts: functions, methods (with receiver type), type declarations
/// (struct, interface, alias), constants, variables, and import paths.
pub fn parse_go(source: &str, rel_path: &str) -> ParseResult {
    let language: tree_sitter::Language = tree_sitter_go::LANGUAGE.into();
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return ParseResult::default();
    }

    let Some(tree) = parser.parse(source.as_bytes(), None) else {
        return ParseResult::default();
    };

    let mut result = ParseResult::default();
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

    for i in 0..root.child_count() {
        let Some(child) = root.child(i) else { continue };
        match child.kind() {
            "function_declaration" => {
                handle_function(src, child, rel_path, &mut result);
            }
            "method_declaration" => {
                handle_method(src, child, rel_path, &mut result);
            }
            "type_declaration" => {
                handle_type_decl(src, child, rel_path, &mut result);
            }
            "const_declaration" => {
                handle_value_decl(src, child, rel_path, NodeKind::Const, &mut result);
            }
            "var_declaration" => {
                handle_value_decl(src, child, rel_path, NodeKind::Var, &mut result);
            }
            "import_declaration" => {
                handle_import(src, child, rel_path, &mut result);
            }
            _ => {}
        }
    }

    result
}

fn handle_function(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    let fqn = format!("{file}::{name}");
    let line = node.start_position().row as u32 + 1;
    result.nodes.push(ParsedNode {
        kind: NodeKind::Fn,
        name,
        fqn: fqn.clone(),
        line,
        col: 0,
        confidence: Confidence::Extracted,
    });
    result.edges.push(ParsedEdge {
        from_fqn: file.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
        confidence: Confidence::Extracted,
    });
}

fn handle_method(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    // Extracting the receiver type name for method containment
    let receiver_type = receiver_type_name(src, node);
    let (container_fqn, _parent_fqn) = if receiver_type.is_empty() {
        (file.to_owned(), file.to_owned())
    } else {
        (format!("{file}::{receiver_type}"), file.to_owned())
    };
    let fqn = format!("{container_fqn}::{name}");
    let line = node.start_position().row as u32 + 1;
    result.nodes.push(ParsedNode {
        kind: NodeKind::Method,
        name,
        fqn: fqn.clone(),
        line,
        col: 0,
        confidence: Confidence::Extracted,
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn,
        to_fqn: fqn,
        kind: EdgeKind::Contains,
        confidence: Confidence::Extracted,
    });
}

fn handle_type_decl(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // type_declaration can contain multiple type_spec children
    for i in 0..node.child_count() {
        let Some(spec) = node.child(i) else { continue };
        if spec.kind() != "type_spec" {
            continue;
        }
        let name = field_text(spec, "name", src);
        if name.is_empty() {
            continue;
        }
        // Determining kind from the type body
        let kind = if let Some(body) = spec.child_by_field_name("type") {
            match body.kind() {
                "struct_type" => NodeKind::Struct,
                "interface_type" => NodeKind::Interface,
                _ => NodeKind::Type,
            }
        } else {
            NodeKind::Type
        };
        let fqn = format!("{file}::{name}");
        let line = spec.start_position().row as u32 + 1;
        result.nodes.push(ParsedNode {
            kind,
            name,
            fqn: fqn.clone(),
            line,
            col: 0,
            confidence: Confidence::Extracted,
        });
        result.edges.push(ParsedEdge {
            from_fqn: file.to_owned(),
            to_fqn: fqn,
            kind: EdgeKind::Contains,
            confidence: Confidence::Extracted,
        });
    }
}

fn handle_value_decl(
    src: &[u8],
    node: Node<'_>,
    file: &str,
    kind: NodeKind,
    result: &mut ParseResult,
) {
    // const/var blocks can have multiple spec children
    for i in 0..node.child_count() {
        let Some(spec) = node.child(i) else { continue };
        if !matches!(spec.kind(), "const_spec" | "var_spec") {
            continue;
        }
        // Each spec has one or more names in a comma-separated list
        if let Some(name_node) = spec.child_by_field_name("name") {
            let name = node_text(name_node, src).to_owned();
            if name.is_empty() {
                continue;
            }
            let fqn = format!("{file}::{name}");
            let line = spec.start_position().row as u32 + 1;
            result.nodes.push(ParsedNode {
                kind,
                name,
                fqn: fqn.clone(),
                line,
                col: 0,
                confidence: Confidence::Extracted,
            });
            result.edges.push(ParsedEdge {
                from_fqn: file.to_owned(),
                to_fqn: fqn,
                kind: EdgeKind::Contains,
                confidence: Confidence::Extracted,
            });
        }
    }
}

fn handle_import(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // Collecting import paths from import_spec children
    for i in 0..node.child_count() {
        let Some(child) = node.child(i) else { continue };
        if child.kind() == "import_spec_list" {
            for j in 0..child.child_count() {
                let Some(spec) = child.child(j) else { continue };
                if spec.kind() == "import_spec" {
                    push_import(src, spec, file, result);
                }
            }
        } else if child.kind() == "import_spec" {
            push_import(src, child, file, result);
        }
    }
}

fn push_import(src: &[u8], spec: Node<'_>, file: &str, result: &mut ParseResult) {
    // "path" field is an interpreted_string_literal; strip surrounding quotes
    if let Some(path_node) = spec.child_by_field_name("path") {
        let raw = node_text(path_node, src);
        let path = raw.trim_matches('"').trim_matches('`');
        if !path.is_empty() {
            result.edges.push(ParsedEdge {
                from_fqn: file.to_owned(),
                to_fqn: path.to_owned(),
                kind: EdgeKind::Imports,
                confidence: Confidence::Extracted,
            });
        }
    }
}

/// Extracts the bare type name from a method receiver parameter list.
fn receiver_type_name(src: &[u8], method_node: Node<'_>) -> String {
    // receiver field = parameter_list containing a single parameter_declaration
    let Some(receiver) = method_node.child_by_field_name("receiver") else {
        return String::new();
    };
    for i in 0..receiver.child_count() {
        let Some(child) = receiver.child(i) else { continue };
        if child.kind() == "parameter_declaration" {
            if let Some(type_node) = child.child_by_field_name("type") {
                let raw = node_text(type_node, src);
                // Strip pointer prefix: *TypeName -> TypeName
                return raw.trim_start_matches('*').to_owned();
            }
        }
    }
    String::new()
}

fn field_text(node: Node<'_>, field: &str, src: &[u8]) -> String {
    node.child_by_field_name(field)
        .and_then(|n| n.utf8_text(src).ok())
        .unwrap_or("")
        .to_owned()
}

fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn file_stem(rel_path: &str) -> String {
    std::path::Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel_path)
        .to_owned()
}
