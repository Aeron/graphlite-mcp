use tree_sitter::Node;

use super::{
    field_text, node_text, node_text_with_leading_comments, parse_tree, synthetic_file_result,
};
use crate::db::{EdgeKind, NodeKind, ParseResult, ParsedEdge, ParsedNode};

/// Parses a Go source file and extracts code symbols and structural edges.
///
/// Extracts: functions, methods (with receiver type), type declarations
/// (struct, interface, alias), constants, variables, and import paths.
pub fn parse_go(source: &str, rel_path: &str) -> ParseResult {
    let Some(tree) = parse_tree(source, tree_sitter_go::LANGUAGE.into()) else {
        return ParseResult::default();
    };

    let mut result = synthetic_file_result(rel_path);

    let src = source.as_bytes();
    let root = tree.root_node();
    let mut cursor = root.walk();

    for child in root.named_children(&mut cursor) {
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

    result.call_sites = extract_call_sites_from_tree(src, root, rel_path);
    result
}

fn handle_function(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    let name = field_text(node, "name", src);
    // Blank identifier is not a real symbol; Go allows repeated `func _()`
    if name.is_empty() || name == "_" {
        return;
    }
    let fqn = format!("{file}::{name}");
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind: NodeKind::Fn,
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text_with_leading_comments(node, &[node], src),
    });
    result.edges.push(ParsedEdge {
        from_fqn: file.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
    });
}

fn handle_method(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    let name = field_text(node, "name", src);
    if name.is_empty() {
        return;
    }
    // Extracting the receiver type name for method containment
    let receiver_type = receiver_type_name(src, node);
    let container_fqn = if receiver_type.is_empty() {
        file.to_owned()
    } else {
        format!("{file}::{receiver_type}")
    };
    let fqn = format!("{container_fqn}::{name}");
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind: NodeKind::Method,
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text_with_leading_comments(node, &[node], src),
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn,
        to_fqn: fqn,
        kind: EdgeKind::Contains,
    });
}

fn handle_type_decl(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    let mut cursor = node.walk();
    for spec in node.named_children(&mut cursor) {
        let kind = match spec.kind() {
            "type_alias" => NodeKind::Type,
            "type_spec" => match spec.child_by_field_name("type").map(|body| body.kind()) {
                Some("struct_type") => NodeKind::Struct,
                Some("interface_type") => NodeKind::Interface,
                _ => NodeKind::Type,
            },
            _ => continue,
        };
        let name = field_text(spec, "name", src);
        if name.is_empty() || name == "_" {
            continue;
        }
        let fqn = format!("{file}::{name}");
        let pos = spec.start_position();
        result.nodes.push(ParsedNode {
            kind,
            name: name.to_owned(),
            fqn: fqn.clone(),
            line: pos.row as u32 + 1,
            col: pos.column as u32,
            content: node_text_with_leading_comments(spec, &[spec, node], src),
        });
        result.edges.push(ParsedEdge {
            from_fqn: file.to_owned(),
            to_fqn: fqn,
            kind: EdgeKind::Contains,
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
    // Unwrapping grouped variables while keeping the declaration as a comment anchor
    let mut cursor = node.walk();
    let specs = node
        .named_children(&mut cursor)
        .find(|child| child.kind() == "var_spec_list")
        .unwrap_or(node);
    for spec in specs.named_children(&mut cursor) {
        if !matches!(spec.kind(), "const_spec" | "var_spec") {
            continue;
        }
        // Filtering out commas included in const name fields
        let mut spec_cursor = spec.walk();
        for name_node in spec
            .children_by_field_name("name", &mut spec_cursor)
            .filter(|child| child.kind() == "identifier")
        {
            let name = node_text(name_node, src);
            if name.is_empty() || name == "_" {
                continue;
            }
            let fqn = format!("{file}::{name}");
            let pos = spec.start_position();
            result.nodes.push(ParsedNode {
                kind,
                name: name.to_owned(),
                fqn: fqn.clone(),
                line: pos.row as u32 + 1,
                col: pos.column as u32,
                content: node_text_with_leading_comments(spec, &[spec, node], src),
            });
            result.edges.push(ParsedEdge {
                from_fqn: file.to_owned(),
                to_fqn: fqn,
                kind: EdgeKind::Contains,
            });
        }
    }
}

fn handle_import(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // Collecting import paths from import_spec children
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "import_spec_list" {
            let mut list_cursor = child.walk();
            for spec in child.named_children(&mut list_cursor) {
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
            });
        }
    }
}

#[cfg(test)]
/// Extracts call sites from a Go source file.
///
/// Returns (caller_fqn, raw_callee_text) pairs for every function call found
/// inside function or method bodies.
pub fn extract_call_sites(source: &str, rel_path: &str) -> Vec<(String, String)> {
    let Some(tree) = parse_tree(source, tree_sitter_go::LANGUAGE.into()) else {
        return vec![];
    };
    extract_call_sites_from_tree(source.as_bytes(), tree.root_node(), rel_path)
}

fn extract_call_sites_from_tree(
    src: &[u8],
    root: Node<'_>,
    rel_path: &str,
) -> Vec<(String, String)> {
    let mut sites = Vec::new();
    let mut cursor = root.walk();

    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "function_declaration" => {
                let name = field_text(child, "name", src);
                if name.is_empty() {
                    continue;
                }
                let caller_fqn = format!("{rel_path}::{name}");
                if let Some(body) = child.child_by_field_name("body") {
                    collect_go_call_exprs(src, body, &caller_fqn, &mut sites);
                }
            }
            "method_declaration" => {
                let name = field_text(child, "name", src);
                if name.is_empty() {
                    continue;
                }
                let recv = receiver_type_name(src, child);
                let caller_fqn = if recv.is_empty() {
                    format!("{rel_path}::{name}")
                } else {
                    format!("{rel_path}::{recv}::{name}")
                };
                if let Some(body) = child.child_by_field_name("body") {
                    collect_go_call_exprs(src, body, &caller_fqn, &mut sites);
                }
            }
            _ => {}
        }
    }
    sites
}

/// Recursively collects call_expression nodes in a subtree.
fn collect_go_call_exprs(
    src: &[u8],
    node: Node<'_>,
    caller_fqn: &str,
    sites: &mut Vec<(String, String)>,
) {
    if node.kind() == "call_expression"
        && let Some(func) = node.child_by_field_name("function")
    {
        match func.kind() {
            "identifier" => {
                let name = node_text(func, src);
                if !name.is_empty() {
                    sites.push((caller_fqn.to_owned(), name.to_owned()));
                }
            }
            "selector_expression" => {
                // Extracting the method/field name from obj.Name
                if let Some(field) = func.child_by_field_name("field") {
                    let name = node_text(field, src);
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
        collect_go_call_exprs(src, child, caller_fqn, sites);
    }
}

/// Extracts the bare type name from a method receiver parameter list.
fn receiver_type_name(src: &[u8], method_node: Node<'_>) -> String {
    // receiver field = parameter_list containing a single parameter_declaration
    let Some(receiver) = method_node.child_by_field_name("receiver") else {
        return String::new();
    };
    let mut cursor = receiver.walk();
    for child in receiver.named_children(&mut cursor) {
        if child.kind() == "parameter_declaration"
            && let Some(type_node) = child.child_by_field_name("type")
        {
            let raw = node_text(type_node, src);
            // Strip pointer prefix: *TypeName -> TypeName
            return raw.trim_start_matches('*').to_owned();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::parse_go;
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
        let r = parse_go("package main", "cmd/main.go");
        assert!(
            r.nodes
                .iter()
                .any(|n| n.kind == NodeKind::File && n.fqn == "cmd/main.go")
        );
    }

    #[test]
    fn top_level_function() {
        let src = "package main\nfunc Run() {}";
        let r = parse_go(src, "cmd/main.go");
        let node = find_node(&r, "Run").unwrap();
        assert_eq!(node.kind, NodeKind::Fn);
        assert_eq!(node.fqn, "cmd/main.go::Run");
        assert_eq!(node.line, 2);
    }

    #[test]
    fn function_content_includes_leading_comments() {
        let src = "package main\n// Run executes one task.\nfunc Run() {}";
        let r = parse_go(src, "cmd/main.go");
        let node = find_node(&r, "Run").unwrap();
        assert_eq!(node.content, "// Run executes one task.\nfunc Run() {}");
        assert_eq!(node.line, 3);
    }

    #[test]
    fn grouped_type_content_includes_specific_and_declaration_comments() {
        let src = "package main\n// Types used by workers.\ntype (\n\t// Reader reads tasks.\n\tReader interface { Read() error }\n)";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "Reader").unwrap();
        assert_eq!(
            node.content,
            "// Reader reads tasks.\n// Types used by workers.\nReader interface { Read() error }"
        );
        assert_eq!(node.line, 5);
    }

    #[test]
    fn grouped_const_content_includes_leading_comment() {
        let src = "package main\nconst (\n\t// RetryLimit bounds retries.\n\tRetryLimit = 3\n)";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "RetryLimit").unwrap();
        assert_eq!(
            node.content,
            "// RetryLimit bounds retries.\nRetryLimit = 3"
        );
    }

    #[test]
    fn column_offset_recorded() {
        let src = "package main\nconst (\n\tFoo = 1\n)";
        let r = parse_go(src, "cmd/main.go");
        let node = find_node(&r, "Foo").unwrap();
        assert_eq!(node.line, 3);
        assert_eq!(node.col, 1);
    }

    #[test]
    fn method_pointer_receiver_strips_star() {
        let src = "package main\ntype Foo struct{}\nfunc (f *Foo) Bar() {}";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "Bar").unwrap();
        assert_eq!(node.kind, NodeKind::Method);
        assert_eq!(node.fqn, "pkg/foo.go::Foo::Bar");
    }

    #[test]
    fn method_value_receiver() {
        let src = "package main\ntype Foo struct{}\nfunc (f Foo) Method() {}";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "Method").unwrap();
        assert_eq!(node.kind, NodeKind::Method);
        assert_eq!(node.fqn, "pkg/foo.go::Foo::Method");
    }

    #[test]
    fn struct_type_declaration() {
        let src = "package main\ntype MyStruct struct { X int }";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "MyStruct").unwrap();
        assert_eq!(node.kind, NodeKind::Struct);
        assert_eq!(node.fqn, "pkg/foo.go::MyStruct");
    }

    #[test]
    fn interface_type_declaration() {
        let src = "package main\ntype Reader interface { Read() error }";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "Reader").unwrap();
        assert_eq!(node.kind, NodeKind::Interface);
    }

    #[test]
    fn single_import() {
        let src = "package main\nimport \"fmt\"";
        let r = parse_go(src, "cmd/main.go");
        assert!(has_import(&r, "fmt"));
    }

    #[test]
    fn grouped_imports() {
        let src = "package main\nimport (\n\t\"fmt\"\n\t\"os\"\n)";
        let r = parse_go(src, "cmd/main.go");
        assert!(has_import(&r, "fmt"));
        assert!(has_import(&r, "os"));
    }

    #[test]
    fn const_declaration() {
        let src = "package main\nconst Pi = 3.14";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "Pi").unwrap();
        assert_eq!(node.kind, NodeKind::Const);
    }

    #[test]
    fn blank_identifier_vars_not_indexed() {
        // Interface-assertion idiom: repeated `var _` would collide on fqn
        let src = "package main\nvar _ Scanner = (*Foo)(nil)\nvar _ Valuer = (*Foo)(nil)";
        let r = parse_go(src, "pkg/foo.go");
        assert!(r.nodes.iter().all(|n| n.name != "_"));
    }

    #[test]
    fn var_declaration() {
        let src = "package main\nvar Count int";
        let r = parse_go(src, "pkg/foo.go");
        let node = find_node(&r, "Count").unwrap();
        assert_eq!(node.kind, NodeKind::Var);
    }

    #[test]
    fn aliases_and_value_specs_index_only_declared_names() {
        let src = "package main
type Alias = int
type (
    GroupedAlias = struct{ Value Alias }
    _ = Alias
)
const C, D = iota, iota
const (
    _, E, F = C, C, D
)
var _, A = D, D
// Package counters
var (
    // Counters with a shared initial value
    B, G = C, C
    H Alias
)
";
        let r = parse_go(src, "pkg/foo.go");
        let expected = [
            ("Alias", NodeKind::Type),
            ("GroupedAlias", NodeKind::Type),
            ("C", NodeKind::Const),
            ("D", NodeKind::Const),
            ("E", NodeKind::Const),
            ("F", NodeKind::Const),
            ("A", NodeKind::Var),
            ("B", NodeKind::Var),
            ("G", NodeKind::Var),
            ("H", NodeKind::Var),
        ];
        for (name, kind) in expected {
            let node = find_node(&r, name).unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(node.kind, kind);
            assert_eq!(node.fqn, format!("pkg/foo.go::{name}"));
        }
        assert_eq!(r.nodes.len(), expected.len() + 1);
        for name in ["B", "G"] {
            assert_eq!(
                find_node(&r, name).unwrap().content,
                "// Counters with a shared initial value\n// Package counters\nB, G = C, C"
            );
        }
    }

    use super::extract_call_sites;

    fn has_site(sites: &[(String, String)], caller: &str, callee: &str) -> bool {
        sites.iter().any(|(c, e)| c == caller && e == callee)
    }

    #[test]
    fn call_sites_empty_for_no_calls() {
        let src = "package main\nfunc Noop() {}";
        let sites = extract_call_sites(src, "cmd/main.go");
        assert!(sites.is_empty());
    }

    #[test]
    fn simple_go_call_extracted() {
        let src = "package main\nfunc A() { B() }\nfunc B() {}";
        let result = parse_go(src, "cmd/main.go");
        assert!(has_site(&result.call_sites, "cmd/main.go::A", "B"));
    }

    #[test]
    fn selector_call_extracted_as_method_name() {
        let src = "package main\ntype S struct{}\nfunc (s *S) Run() { s.Helper() }\nfunc (s *S) Helper() {}";
        let sites = extract_call_sites(src, "pkg/foo.go");
        assert!(has_site(&sites, "pkg/foo.go::S::Run", "Helper"));
    }
}
