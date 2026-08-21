use tree_sitter::Node;

use super::{field_text, file_stem, node_text, node_text_with_leading_comments};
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
        content: String::new(),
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
    // Blank identifier is not a real symbol; Go allows repeated `func _()`
    if name.is_empty() || name == "_" {
        return;
    }
    let fqn = format!("{file}::{name}");
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind: NodeKind::Fn,
        name,
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text_with_leading_comments(node, &[node], src),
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
    let container_fqn = if receiver_type.is_empty() {
        file.to_owned()
    } else {
        format!("{file}::{receiver_type}")
    };
    let fqn = format!("{container_fqn}::{name}");
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind: NodeKind::Method,
        name,
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text_with_leading_comments(node, &[node], src),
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
        let pos = spec.start_position();
        result.nodes.push(ParsedNode {
            kind,
            name,
            fqn: fqn.clone(),
            line: pos.row as u32 + 1,
            col: pos.column as u32,
            content: node_text_with_leading_comments(spec, &[spec, node], src),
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
            // Blank identifier `var _`/`const _` (interface-assertion idiom) is
            // not a symbol; multiple per file would otherwise collide on fqn
            if name.is_empty() || name == "_" {
                continue;
            }
            let fqn = format!("{file}::{name}");
            let pos = spec.start_position();
            result.nodes.push(ParsedNode {
                kind,
                name,
                fqn: fqn.clone(),
                line: pos.row as u32 + 1,
                col: pos.column as u32,
                content: node_text_with_leading_comments(spec, &[spec, node], src),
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

/// Extracts call sites from a Go source file.
///
/// Returns (caller_fqn, raw_callee_text) pairs for every function call found
/// inside function or method bodies.
pub fn extract_call_sites(source: &str, rel_path: &str) -> Vec<(String, String)> {
    let language: tree_sitter::Language = tree_sitter_go::LANGUAGE.into();
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return vec![];
    }
    let Some(tree) = parser.parse(source.as_bytes(), None) else {
        return vec![];
    };
    let mut sites = Vec::new();
    let src = source.as_bytes();
    let root = tree.root_node();

    for i in 0..root.child_count() {
        let Some(child) = root.child(i) else { continue };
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
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            collect_go_call_exprs(src, child, caller_fqn, sites);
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
        let Some(child) = receiver.child(i) else {
            continue;
        };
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
        let sites = extract_call_sites(src, "cmd/main.go");
        assert!(has_site(&sites, "cmd/main.go::A", "B"));
    }

    #[test]
    fn selector_call_extracted_as_method_name() {
        let src = "package main\ntype S struct{}\nfunc (s *S) Run() { s.Helper() }\nfunc (s *S) Helper() {}";
        let sites = extract_call_sites(src, "pkg/foo.go");
        assert!(has_site(&sites, "pkg/foo.go::S::Run", "Helper"));
    }
}
