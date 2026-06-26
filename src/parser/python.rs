use tree_sitter::Node;

use super::{field_text, file_stem, node_text};
use crate::db::{Confidence, EdgeKind, NodeKind, ParseResult, ParsedEdge, ParsedNode};

/// Parses a Python source file and extracts code symbols and structural edges.
///
/// Extracts: functions (def), classes, and import statements.
/// Methods inside classes are extracted with the class as their container.
pub fn parse_python(source: &str, rel_path: &str) -> ParseResult {
    let language: tree_sitter::Language = tree_sitter_python::LANGUAGE.into();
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
    walk_module(src, root, rel_path, rel_path, &mut result);
    result
}

fn walk_module(
    src: &[u8],
    parent: Node<'_>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
) {
    for i in 0..parent.child_count() {
        let Some(child) = parent.child(i) else {
            continue;
        };
        match child.kind() {
            "function_definition" => {
                handle_function(src, child, file, container_fqn, NodeKind::Fn, result);
            }
            "class_definition" => {
                handle_class(src, child, file, container_fqn, result);
            }
            "decorated_definition" => {
                // Peeling off decorators to reach the actual definition
                handle_decorated(src, child, file, container_fqn, result);
            }
            "import_statement" => {
                handle_import(src, child, file, result);
            }
            "import_from_statement" => {
                handle_import_from(src, child, file, result);
            }
            _ => {}
        }
    }
}

fn handle_function(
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
    let fqn = format!("{container_fqn}::{name}");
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

fn handle_class(
    src: &[u8],
    node: Node<'_>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    let fqn = format!("{container_fqn}::{name}");
    let line = node.start_position().row as u32 + 1;
    result.nodes.push(ParsedNode {
        kind: NodeKind::Class,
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

    // Walking the class body for method definitions
    if let Some(body) = node.child_by_field_name("body") {
        for i in 0..body.child_count() {
            let Some(child) = body.child(i) else { continue };
            match child.kind() {
                "function_definition" => {
                    handle_function(src, child, file, &fqn, NodeKind::Method, result);
                }
                "decorated_definition" => {
                    handle_decorated(src, child, file, &fqn, result);
                }
                _ => {}
            }
        }
    }
}

fn handle_decorated(
    src: &[u8],
    node: Node<'_>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
) {
    // decorated_definition has field "definition" pointing to the inner fn/class
    if let Some(inner) = node.child_by_field_name("definition") {
        match inner.kind() {
            "function_definition" => {
                // Using Method if inside a class container, Fn otherwise
                let is_in_class = container_fqn != file
                    && result
                        .nodes
                        .iter()
                        .any(|n| n.fqn == container_fqn && n.kind == NodeKind::Class);
                let kind = if is_in_class {
                    NodeKind::Method
                } else {
                    NodeKind::Fn
                };
                handle_function(src, inner, file, container_fqn, kind, result);
            }
            "class_definition" => {
                handle_class(src, inner, file, container_fqn, result);
            }
            _ => {}
        }
    }
}

fn handle_import(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // import_statement: one or more dotted_name children
    for i in 0..node.child_count() {
        let Some(child) = node.child(i) else { continue };
        if matches!(child.kind(), "dotted_name" | "aliased_import") {
            // Taking the first dotted_name inside aliased_import if present
            let target = if child.kind() == "aliased_import" {
                child.child(0)
            } else {
                Some(child)
            };
            if let Some(name_node) = target {
                let path = node_text(name_node, src).to_owned();
                if !path.is_empty() {
                    result.edges.push(ParsedEdge {
                        from_fqn: file.to_owned(),
                        to_fqn: path,
                        kind: EdgeKind::Imports,
                        confidence: Confidence::Extracted,
                    });
                }
            }
        }
    }
}

fn handle_import_from(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // import_from_statement: "from <module_name> import <names>"
    if let Some(module_node) = node.child_by_field_name("module_name") {
        let path = node_text(module_node, src).to_owned();
        if !path.is_empty() {
            result.edges.push(ParsedEdge {
                from_fqn: file.to_owned(),
                to_fqn: path,
                kind: EdgeKind::Imports,
                confidence: Confidence::Extracted,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_python;
    use crate::db::{EdgeKind, NodeKind};

    fn find_node<'a>(
        r: &'a crate::db::ParseResult,
        name: &str,
    ) -> Option<&'a crate::db::ParsedNode> {
        r.nodes.iter().find(|n| n.name == name)
    }

    fn has_import(r: &crate::db::ParseResult, path: &str) -> bool {
        r.edges
            .iter()
            .any(|e| e.kind == EdgeKind::Imports && e.to_fqn == path)
    }

    #[test]
    fn file_node_always_present() {
        let r = parse_python("", "src/foo.py");
        assert!(
            r.nodes
                .iter()
                .any(|n| n.kind == NodeKind::File && n.fqn == "src/foo.py")
        );
    }

    #[test]
    fn empty_source_yields_only_file_node() {
        let r = parse_python("", "src/foo.py");
        assert_eq!(r.nodes.len(), 1);
        assert!(r.edges.is_empty());
    }

    #[test]
    fn top_level_function() {
        let src = "def hello():\n    pass";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "hello").unwrap();
        assert_eq!(node.kind, NodeKind::Fn);
        assert_eq!(node.fqn, "src/foo.py::hello");
        assert_eq!(node.line, 1);
    }

    #[test]
    fn class_with_method() {
        let src = "class MyClass:\n    def method(self):\n        pass";
        let r = parse_python(src, "src/foo.py");
        let cls = find_node(&r, "MyClass").unwrap();
        assert_eq!(cls.kind, NodeKind::Class);
        assert_eq!(cls.fqn, "src/foo.py::MyClass");
        let method = find_node(&r, "method").unwrap();
        assert_eq!(method.kind, NodeKind::Method);
        assert_eq!(method.fqn, "src/foo.py::MyClass::method");
    }

    #[test]
    fn class_contains_edge() {
        let src = "class Cls:\n    def go(self):\n        pass";
        let r = parse_python(src, "src/foo.py");
        assert!(r.edges.iter().any(|e| {
            e.from_fqn == "src/foo.py::Cls"
                && e.to_fqn == "src/foo.py::Cls::go"
                && e.kind == EdgeKind::Contains
        }));
    }

    #[test]
    fn import_statement() {
        let r = parse_python("import os", "src/foo.py");
        assert!(has_import(&r, "os"));
    }

    #[test]
    fn import_aliased() {
        let r = parse_python("import numpy as np", "src/foo.py");
        assert!(has_import(&r, "numpy"));
    }

    #[test]
    fn from_import_statement() {
        let r = parse_python("from os.path import join", "src/foo.py");
        assert!(has_import(&r, "os.path"));
    }

    #[test]
    fn decorated_function() {
        let src = "@decorator\ndef func():\n    pass";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "func").unwrap();
        assert_eq!(node.kind, NodeKind::Fn);
        assert_eq!(node.fqn, "src/foo.py::func");
    }

    #[test]
    fn decorated_method_in_class() {
        let src = "class Cls:\n    @staticmethod\n    def method():\n        pass";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "method").unwrap();
        assert_eq!(node.kind, NodeKind::Method);
        assert_eq!(node.fqn, "src/foo.py::Cls::method");
    }

    #[test]
    fn decorated_class() {
        let src = "@dataclass\nclass Point:\n    x: int";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "Point").unwrap();
        assert_eq!(node.kind, NodeKind::Class);
    }
}
