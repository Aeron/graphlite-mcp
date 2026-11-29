use std::collections::HashMap;

use tree_sitter::Node;

use super::{field_text, node_text, parse_tree, synthetic_file_result};
use crate::db::{EdgeKind, NodeKind, ParseResult, ParsedEdge, ParsedNode};

/// Parses a Python source file and extracts code symbols and structural edges.
///
/// Extracts: functions (def), classes, and import statements.
/// Methods inside classes are extracted with the class as their container.
pub fn parse_python(source: &str, rel_path: &str) -> ParseResult {
    let Some(tree) = parse_tree(source, tree_sitter_python::LANGUAGE.into()) else {
        return ParseResult::default();
    };

    let mut result = synthetic_file_result(rel_path);

    let src = source.as_bytes();
    let root = tree.root_node();
    let overloads = OverloadImports::from_module(src, root);
    walk_definitions(src, root, rel_path, &overloads, &mut result);
    result
}

#[derive(Default)]
struct OverloadImports<'a> {
    names: Vec<&'a str>,
    modules: Vec<&'a str>,
}

impl<'a> OverloadImports<'a> {
    fn from_module(src: &'a [u8], root: Node<'_>) -> Self {
        let is_typing = |name: &str| matches!(name, "typing" | "typing_extensions");
        let mut imports = Self::default();

        // Collecting direct module imports without tracking rebinding
        let mut cursor = root.walk();
        for stmt in root.named_children(&mut cursor) {
            let from_typing = match stmt.kind() {
                "import_statement" => false,
                "import_from_statement" if is_typing(field_text(stmt, "module_name", src)) => true,
                _ => continue,
            };
            let mut cursor = stmt.walk();
            for imported in stmt.children_by_field_name("name", &mut cursor) {
                let (name, binding) = if imported.kind() == "aliased_import" {
                    (
                        field_text(imported, "name", src),
                        field_text(imported, "alias", src),
                    )
                } else {
                    let name = node_text(imported, src);
                    (name, name)
                };
                match from_typing {
                    true if name == "overload" => imports.names.push(binding),
                    false if is_typing(name) => imports.modules.push(binding),
                    _ => {}
                }
            }
        }
        imports
    }

    fn decorates(&self, src: &[u8], node: Node<'_>) -> bool {
        if node.kind() != "decorated_definition" {
            return false;
        }
        let mut cursor = node.walk();
        node.named_children(&mut cursor).any(|child| {
            if child.kind() != "decorator" {
                return false;
            }
            child.named_child(0).is_some_and(|expr| match expr.kind() {
                "identifier" => self.names.contains(&node_text(expr, src)),
                "attribute" => {
                    field_text(expr, "attribute", src) == "overload"
                        && self.modules.contains(&field_text(expr, "object", src))
                }
                _ => false,
            })
        })
    }
}

fn walk_definitions(
    src: &[u8],
    parent: Node<'_>,
    container_fqn: &str,
    overloads: &OverloadImports<'_>,
    result: &mut ParseResult,
) {
    let module = parent.kind() == "module";
    let kind = if module {
        NodeKind::Fn
    } else {
        NodeKind::Method
    };
    let mut cursor = parent.walk();
    let mut fallback_stubs = HashMap::new();

    // Keeping the first overload stub only when no ordinary definition exists in this body
    if !overloads.names.is_empty() || !overloads.modules.is_empty() {
        for child in parent.named_children(&mut cursor) {
            let definition = child.child_by_field_name("definition").unwrap_or(child);
            if definition.kind() == "function_definition" {
                let name = field_text(definition, "name", src);
                if overloads.decorates(src, child) {
                    fallback_stubs.entry(name).or_insert(Some(child));
                } else {
                    fallback_stubs.insert(name, None);
                }
            }
        }
    }

    for child in parent.named_children(&mut cursor) {
        let definition = child.child_by_field_name("definition").unwrap_or(child);
        match definition.kind() {
            "function_definition" => {
                let name = field_text(definition, "name", src);
                if !fallback_stubs.is_empty()
                    && overloads.decorates(src, child)
                    && fallback_stubs.get(name) != Some(&Some(child))
                {
                    continue;
                }
                handle_function(src, definition, child, container_fqn, kind, result);
            }
            "class_definition" => {
                handle_class(src, definition, child, container_fqn, overloads, result);
            }
            "import_statement" if module => {
                handle_import(src, child, container_fqn, result);
            }
            "import_from_statement" if module => {
                handle_import_from(src, child, container_fqn, result);
            }
            _ => {}
        }
    }
}

fn handle_function(
    src: &[u8],
    node: Node<'_>,
    content_node: Node<'_>,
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
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text(content_node, src).to_owned(),
    });
    // Collecting calls only from definitions selected for indexing
    if let Some(body) = node.child_by_field_name("body") {
        collect_py_call_exprs(src, body, &fqn, &mut result.call_sites);
    }
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
    });
}

fn handle_class(
    src: &[u8],
    node: Node<'_>,
    content_node: Node<'_>,
    container_fqn: &str,
    overloads: &OverloadImports<'_>,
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
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text(content_node, src).to_owned(),
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn.clone(),
        kind: EdgeKind::Contains,
    });

    if let Some(body) = node.child_by_field_name("body") {
        walk_definitions(src, body, &fqn, overloads, result);
    }
}

fn handle_import(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // import_statement: one or more dotted_name children
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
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
                    });
                }
            }
        }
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
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_py_call_exprs(src, child, caller_fqn, sites);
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
    fn nested_plain_class_indexes_methods_and_calls() {
        let src = "class Outer:
    class Inner:
        @staticmethod
        def run():
            target()
";
        let r = parse_python(src, "src/foo.py");
        let inner = find_node(&r, "Inner").unwrap();
        let method = find_node(&r, "run").unwrap();
        assert_eq!(inner.kind, NodeKind::Class);
        assert_eq!(inner.fqn, "src/foo.py::Outer::Inner");
        assert_eq!(method.kind, NodeKind::Method);
        assert_eq!(method.fqn, "src/foo.py::Outer::Inner::run");
        assert!(method.content.starts_with("@staticmethod"));
        let inner_fqn = inner.fqn.as_str();
        for (from, to) in [
            ("src/foo.py::Outer", inner_fqn),
            (inner_fqn, method.fqn.as_str()),
        ] {
            assert!(
                r.edges.iter().any(|e| {
                    e.kind == EdgeKind::Contains && e.from_fqn == from && e.to_fqn == to
                })
            );
        }
        assert!(has_site(&r.call_sites, &method.fqn, "target"));
    }

    #[test]
    fn overloads_yield_to_implementation_and_its_calls() {
        let src = "from typing import overload

@overload
def load(value: int) -> int:
    return stub_call(value)

@overload
def load(value: str) -> str: ...

def load(value):
    return read_value(value)
";
        let r = parse_python(src, "src/foo.py");
        let node = find_node(&r, "load").unwrap();
        assert_eq!(node.line, 10);
        assert_eq!(
            node.content.trim_end(),
            "def load(value):\n    return read_value(value)"
        );
        assert_eq!(r.nodes.iter().filter(|n| n.fqn == node.fqn).count(), 1);
        assert_eq!(
            r.edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Contains && e.to_fqn == node.fqn)
                .count(),
            1
        );
        assert_eq!(r.call_sites.len(), 1);
        assert!(has_site(&r.call_sites, &node.fqn, "read_value"));
    }

    #[test]
    fn aliased_overloads_keep_one_stub_without_an_implementation_in_scope() {
        let src = "import typing_extensions as te
from typing import overload as variant

@variant
def load(value: int) -> int: ...

@variant
def load(value: str) -> str: ...

class Reader:
    @staticmethod
    @te.overload
    def load(value: int) -> int: ...

    @staticmethod
    def load(value):
        return read_value(value)
";
        let r = parse_python(src, "src/foo.py");
        let loads: Vec<_> = r.nodes.iter().filter(|n| n.name == "load").collect();
        assert_eq!(loads.len(), 2);
        let (stub, method) = (loads[0], loads[1]);
        assert_eq!(stub.fqn, "src/foo.py::load");
        assert_eq!(
            stub.content.trim_end(),
            "@variant\ndef load(value: int) -> int: ..."
        );
        assert_eq!(method.fqn, "src/foo.py::Reader::load");
        assert_eq!((method.line, method.col), (16, 4));
        assert!(
            method
                .content
                .starts_with("@staticmethod\n    def load(value):")
        );
        assert!(has_site(&r.call_sites, &method.fqn, "read_value"));
    }

    #[test]
    fn unrelated_overload_decorator_preserves_ordinary_definitions() {
        let src = "from custom import overload
from typing import overload as signature

@signature
def parse(value: int) -> int: ...

@overload
def parse(value):
    return ordinary(value)

def parse(value):
    return later(value)
";
        let r = parse_python(src, "src/foo.py");
        let functions: Vec<_> = r.nodes.iter().filter(|n| n.name == "parse").collect();
        assert_eq!(functions.len(), 2);
        assert!(
            functions[0]
                .content
                .starts_with("@overload\ndef parse(value):")
        );
        assert!(functions[1].content.starts_with("def parse(value):"));
        assert!(has_site(&r.call_sites, &functions[0].fqn, "ordinary"));
        assert!(has_site(&r.call_sites, &functions[1].fqn, "later"));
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

    fn has_site(sites: &[(String, String)], caller: &str, callee: &str) -> bool {
        sites.iter().any(|(c, e)| c == caller && e == callee)
    }

    #[test]
    fn call_sites_empty_for_no_calls() {
        let src = "def noop():\n    pass";
        assert!(parse_python(src, "src/foo.py").call_sites.is_empty());
    }

    #[test]
    fn simple_python_call_extracted() {
        let src = "def a():\n    b()\ndef b():\n    pass";
        let result = parse_python(src, "src/foo.py");
        assert!(has_site(&result.call_sites, "src/foo.py::a", "b"));
    }

    #[test]
    fn method_call_extracted_as_attribute_name() {
        let src = "class S:\n    def run(self):\n        self.helper()\n    def helper(self):\n        pass";
        let r = parse_python(src, "src/foo.py");
        assert!(has_site(&r.call_sites, "src/foo.py::S::run", "helper"));
    }
}
