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
        content: String::new(),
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
    // Blank identifier is not a symbol; `def _()` is legal and repeatable
    if name.is_empty() || name == "_" {
        return;
    }
    let fqn = format!("{container_fqn}::{name}");
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind,
        name,
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text(node, src).to_owned(),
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
    // Blank identifier is not a symbol; `class _:` is legal and repeatable
    if name.is_empty() || name == "_" {
        return;
    }
    let fqn = format!("{container_fqn}::{name}");
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind: NodeKind::Class,
        name: name.clone(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text(node, src).to_owned(),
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
        let first_new_node = result.nodes.len();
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
        // Restoring decorators on the owning definition chunk
        if let Some(definition) = result.nodes.get_mut(first_new_node) {
            definition.content = node_text(node, src).to_owned();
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

/// Extracts call sites from a Python source file.
///
/// Returns (caller_fqn, raw_callee_text) pairs for every function call found
/// inside function or method bodies.
pub fn extract_call_sites(source: &str, rel_path: &str) -> Vec<(String, String)> {
    let language: tree_sitter::Language = tree_sitter_python::LANGUAGE.into();
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return vec![];
    }
    let Some(tree) = parser.parse(source.as_bytes(), None) else {
        return vec![];
    };
    let mut sites = Vec::new();
    let src = source.as_bytes();
    walk_py_for_calls(src, tree.root_node(), rel_path, rel_path, &mut sites);
    sites
}

/// Walks declaration-level nodes to locate function/method bodies.
fn walk_py_for_calls(
    src: &[u8],
    parent: Node<'_>,
    _file: &str,
    container_fqn: &str,
    sites: &mut Vec<(String, String)>,
) {
    for i in 0..parent.child_count() {
        let Some(child) = parent.child(i) else {
            continue;
        };
        match child.kind() {
            "function_definition" => {
                py_handle_fn(src, child, container_fqn, sites);
            }
            "class_definition" => {
                let name = field_text(child, "name", src);
                if name.is_empty() {
                    continue;
                }
                let class_fqn = format!("{container_fqn}::{name}");
                if let Some(body) = child.child_by_field_name("body") {
                    walk_py_for_calls(src, body, _file, &class_fqn, sites);
                }
            }
            "decorated_definition" => {
                if let Some(inner) = child.child_by_field_name("definition") {
                    match inner.kind() {
                        "function_definition" => py_handle_fn(src, inner, container_fqn, sites),
                        "class_definition" => {
                            let name = field_text(inner, "name", src);
                            if !name.is_empty() {
                                let class_fqn = format!("{container_fqn}::{name}");
                                if let Some(body) = inner.child_by_field_name("body") {
                                    walk_py_for_calls(src, body, _file, &class_fqn, sites);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// Handles a function_definition node: builds the caller FQN and collects call sites.
fn py_handle_fn(
    src: &[u8],
    node: Node<'_>,
    container_fqn: &str,
    sites: &mut Vec<(String, String)>,
) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    let caller_fqn = format!("{container_fqn}::{name}");
    if let Some(body) = node.child_by_field_name("body") {
        collect_py_call_exprs(src, body, &caller_fqn, sites);
    }
}

/// Recursively collects call nodes in a subtree.
fn collect_py_call_exprs(
    src: &[u8],
    node: Node<'_>,
    caller_fqn: &str,
    sites: &mut Vec<(String, String)>,
) {
    if node.kind() == "call"
        && let Some(func) = node.child_by_field_name("function")
    {
        match func.kind() {
            "identifier" => {
                let name = node_text(func, src);
                if !name.is_empty() {
                    sites.push((caller_fqn.to_owned(), name.to_owned()));
                }
            }
            "attribute" => {
                // obj.method -> take the attribute name
                if let Some(attr) = func.child_by_field_name("attribute") {
                    let name = node_text(attr, src);
                    if !name.is_empty() {
                        sites.push((caller_fqn.to_owned(), name.to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            collect_py_call_exprs(src, child, caller_fqn, sites);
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
    fn blank_def_not_indexed() {
        // `def _()` is legal and repeatable; both would map to file::_
        let src = "def _():\n    pass\ndef _():\n    pass";
        let r = parse_python(src, "src/foo.py");
        assert!(r.nodes.iter().all(|n| n.name != "_"));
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
    fn function_content_includes_docstring() {
        let src = "def hello():\n    \"\"\"Greets one user.\"\"\"\n    pass";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "hello").unwrap();
        assert_eq!(node.content, src);
    }

    #[test]
    fn column_offset_recorded() {
        let src = "class C:\n    def m(self):\n        pass";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "m").unwrap();
        assert_eq!(node.line, 2);
        assert_eq!(node.col, 4);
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
        assert!(node.content.starts_with("@decorator"));
    }

    #[test]
    fn decorated_method_in_class() {
        let src = "class Cls:\n    @staticmethod\n    def method():\n        pass";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "method").unwrap();
        assert_eq!(node.kind, NodeKind::Method);
        assert_eq!(node.fqn, "src/foo.py::Cls::method");
        assert!(node.content.trim_start().starts_with("@staticmethod"));
    }

    #[test]
    fn decorated_class() {
        let src = "@dataclass\nclass Point:\n    x: int";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "Point").unwrap();
        assert_eq!(node.kind, NodeKind::Class);
        assert!(node.content.starts_with("@dataclass"));
    }

    use super::extract_call_sites;

    fn has_site(sites: &[(String, String)], caller: &str, callee: &str) -> bool {
        sites.iter().any(|(c, e)| c == caller && e == callee)
    }

    #[test]
    fn call_sites_empty_for_no_calls() {
        let src = "def noop():\n    pass";
        let sites = extract_call_sites(src, "src/foo.py");
        assert!(sites.is_empty());
    }

    #[test]
    fn simple_python_call_extracted() {
        let src = "def a():\n    b()\ndef b():\n    pass";
        let sites = extract_call_sites(src, "src/foo.py");
        assert!(has_site(&sites, "src/foo.py::a", "b"));
    }

    #[test]
    fn method_call_extracted_as_attribute_name() {
        let src = "class S:\n    def run(self):\n        self.helper()\n    def helper(self):\n        pass";
        let sites = extract_call_sites(src, "src/foo.py");
        assert!(has_site(&sites, "src/foo.py::S::run", "helper"));
    }
}
