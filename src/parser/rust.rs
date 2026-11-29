use tree_sitter::Node;

use super::{
    field_text, node_text, node_text_with_leading_comments, parse_tree, synthetic_file_result,
};
use crate::db::{EdgeKind, NodeKind, ParseResult, ParsedEdge, ParsedNode};

/// Parses a Rust source file and extracts code symbols and structural edges.
///
/// Extracts: functions, methods (from impl blocks), structs, enums, traits,
/// type aliases, constants, modules, and use declarations (as import edges).
pub fn parse_rust(source: &str, rel_path: &str) -> ParseResult {
    let Some(tree) = parse_tree(source, tree_sitter_rust::LANGUAGE.into()) else {
        return ParseResult::default();
    };

    let mut result = synthetic_file_result(rel_path);

    let src = source.as_bytes();
    let root = tree.root_node();
    walk_block(src, root, rel_path, rel_path, &mut result);
    result.call_sites = extract_call_sites_from_tree(src, root, rel_path);
    result
}

fn walk_block(
    src: &[u8],
    parent: Node<'_>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "function_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Fn, result);
            }
            "struct_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Struct, result);
            }
            "enum_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Enum, result);
            }
            "trait_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Trait, result);
            }
            "type_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Type, result);
            }
            "const_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Const, result);
            }
            "static_item" => {
                handle_named_item(src, child, container_fqn, NodeKind::Var, result);
            }
            "mod_item" => {
                handle_mod(src, child, file, container_fqn, result);
            }
            "impl_item" => {
                handle_impl(src, child, container_fqn, result);
            }
            "use_declaration" => {
                handle_use(src, child, file, result);
            }
            _ => {}
        }
    }
}

fn handle_named_item(
    src: &[u8],
    node: Node<'_>,
    container_fqn: &str,
    kind: NodeKind,
    result: &mut ParseResult,
) {
    let name = field_text(node, "name", src);
    // Blank identifier is not a symbol; `const _: () = assert!(..)` repeats
    if name.is_empty() || name == "_" {
        return;
    }
    let fqn = make_fqn(container_fqn, name);
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind,
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text_with_leading_comments(node, &[node], src),
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
    });
}

fn handle_mod(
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
    let fqn = make_fqn(container_fqn, name);
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind: NodeKind::Mod,
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
        content: node_text_with_leading_comments(node, &[node], src),
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn.clone(),
        kind: EdgeKind::Contains,
    });

    // Walking the module body if it's an inline mod
    if let Some(body) = node.child_by_field_name("body") {
        walk_block(src, body, file, &fqn, result);
    }
}

fn handle_impl(src: &[u8], node: Node<'_>, container_fqn: &str, result: &mut ParseResult) {
    let Some(type_fqn) = impl_type_fqn(src, node, container_fqn) else {
        return;
    };
    // Trait impls qualify method FQNs by trait so methods sharing a name across
    // impls of one type (e.g. Display::fmt vs Debug::fmt on Foo) stay distinct;
    // inherent impls keep the plain container::Type::method form
    let trait_name = strip_generics(field_text(node, "trait", src));
    let method_prefix = if trait_name.is_empty() {
        type_fqn.clone()
    } else {
        make_fqn(&type_fqn, &trait_name)
    };

    // Walking the impl body for method declarations
    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for child in body.named_children(&mut cursor) {
            if child.kind() != "function_item" {
                continue;
            }
            let name = field_text(child, "name", src);
            if name.is_empty() || name == "_" {
                continue;
            }
            let fqn = make_fqn(&method_prefix, name);
            let pos = child.start_position();
            result.nodes.push(ParsedNode {
                kind: NodeKind::Method,
                name: name.to_owned(),
                fqn: fqn.clone(),
                line: pos.row as u32 + 1,
                col: pos.column as u32,
                content: node_text_with_leading_comments(child, &[child], src),
            });
            // Containment points to the type node, not the trait-qualified prefix
            result.edges.push(ParsedEdge {
                from_fqn: type_fqn.clone(),
                to_fqn: fqn,
                kind: EdgeKind::Contains,
            });
        }
    }
}

fn impl_type_fqn(src: &[u8], node: Node<'_>, container_fqn: &str) -> Option<String> {
    let type_name = strip_generics(field_text(node, "type", src));
    if type_name.is_empty() {
        return None;
    }
    let parent = node.parent()?;
    let mut cursor = parent.walk();
    let mut imported_scope = None;
    // Checking every sibling so forward local declarations outrank parent imports
    for child in parent.named_children(&mut cursor) {
        if matches!(child.kind(), "struct_item" | "enum_item" | "type_item")
            && field_text(child, "name", src) == type_name
        {
            return Some(make_fqn(container_fqn, &type_name));
        }
        if child.kind() == "use_declaration"
            && let Some(path) = child.child_by_field_name("argument")
            && path.kind() == "scoped_identifier"
            && field_text(path, "name", src) == type_name
        {
            let scope = field_text(path, "path", src);
            if scope == "super" || scope == "crate" {
                imported_scope = Some(scope);
            }
        }
    }
    let container = match imported_scope {
        Some("super") => container_fqn
            .rsplit_once("::")
            .map_or(container_fqn, |(parent, _)| parent),
        Some("crate") => container_fqn.split("::").next().unwrap_or(container_fqn),
        _ => container_fqn,
    };
    Some(make_fqn(container, &type_name))
}

fn handle_use(src: &[u8], node: Node<'_>, file: &str, result: &mut ParseResult) {
    // Capturing the argument without visibility, the use keyword, or the semicolon
    let path = field_text(node, "argument", src);
    if path.is_empty() {
        return;
    }
    result.edges.push(ParsedEdge {
        from_fqn: file.to_owned(),
        to_fqn: path.to_owned(),
        kind: EdgeKind::Imports,
    });
}

#[cfg(test)]
/// Extracts call sites from a Rust source file.
///
/// Returns (caller_fqn, callee) pairs for calls inside function or method
/// bodies. Direct `self::` and `super::` calls use same-file function FQNs
/// when known; other callee names retain their existing heuristic form.
pub fn extract_call_sites(source: &str, rel_path: &str) -> Vec<(String, String)> {
    let Some(tree) = parse_tree(source, tree_sitter_rust::LANGUAGE.into()) else {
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
    walk_for_calls(src, root, rel_path, &mut sites);
    sites
}

/// Walks declaration-level nodes to locate function/method bodies.
fn walk_for_calls(
    src: &[u8],
    parent: Node<'_>,
    container_fqn: &str,
    sites: &mut Vec<(String, String)>,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "function_item" => {
                let name = field_text(child, "name", src);
                if name.is_empty() {
                    continue;
                }
                let caller_fqn = format!("{container_fqn}::{name}");
                if let Some(body) = child.child_by_field_name("body") {
                    collect_call_exprs(src, body, &caller_fqn, sites);
                }
            }
            "impl_item" => {
                let Some(type_fqn) = impl_type_fqn(src, child, container_fqn) else {
                    continue;
                };
                // Mirroring handle_impl's trait-qualified prefix so a caller
                // inside a trait method matches its node FQN
                let trait_name = strip_generics(field_text(child, "trait", src));
                let impl_fqn = if trait_name.is_empty() {
                    type_fqn
                } else {
                    make_fqn(&type_fqn, &trait_name)
                };
                if let Some(body) = child.child_by_field_name("body") {
                    walk_for_calls(src, body, &impl_fqn, sites);
                }
            }
            "mod_item" => {
                let name = field_text(child, "name", src);
                if name.is_empty() {
                    continue;
                }
                let mod_fqn = format!("{container_fqn}::{name}");
                if let Some(body) = child.child_by_field_name("body") {
                    walk_for_calls(src, body, &mod_fqn, sites);
                }
            }
            _ => {}
        }
    }
}

/// Recursively collects call_expression and method_call_expression in a subtree.
fn collect_call_exprs(
    src: &[u8],
    node: Node<'_>,
    caller_fqn: &str,
    sites: &mut Vec<(String, String)>,
) {
    match node.kind() {
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function")
                && let Some(raw) = rust_callee_name(src, func, caller_fqn)
            {
                sites.push((caller_fqn.to_owned(), raw));
            }
        }
        "method_call_expression" => {
            if let Some(method_node) = node.child_by_field_name("method") {
                let name = node_text(method_node, src);
                if !name.is_empty() {
                    sites.push((caller_fqn.to_owned(), name.to_owned()));
                }
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_call_exprs(src, child, caller_fqn, sites);
    }
}

/// Extracts the callee name from a function expression in a call_expression node.
fn rust_callee_name(src: &[u8], func: Node<'_>, caller_fqn: &str) -> Option<String> {
    match func.kind() {
        "identifier" => {
            let name = node_text(func, src);
            if name.is_empty() {
                None
            } else {
                Some(name.to_owned())
            }
        }
        "scoped_identifier" => {
            if let Some(path) = func.child_by_field_name("path")
                && matches!(path.kind(), "self" | "super")
            {
                let (file, _) = caller_fqn.split_once("::")?;
                return relative_function_fqn(src, func, file, path.kind() == "super");
            }
            // Returning the full text for container-hint disambiguation (e.g. "Type::method")
            let text = node_text(func, src);
            if text.is_empty() {
                None
            } else {
                Some(text.to_owned())
            }
        }
        "field_expression" => {
            // Called fn-pointer accessed via field: obj.fn_ptr()
            func.child_by_field_name("field")
                .map(|f| node_text(f, src).to_owned())
                .filter(|s| !s.is_empty())
        }
        "generic_function" => {
            // foo::<T>() -> recurse into the inner function node
            func.child_by_field_name("function")
                .and_then(|f| rust_callee_name(src, f, caller_fqn))
        }
        _ => None,
    }
}

fn relative_function_fqn(
    src: &[u8],
    func: Node<'_>,
    file: &str,
    parent_scope: bool,
) -> Option<String> {
    // Finding the lexical module because an impl's type FQN may point elsewhere
    let mut scope = func.parent()?;
    while !matches!(scope.kind(), "mod_item" | "source_file") {
        scope = scope.parent()?;
    }
    if parent_scope {
        scope = parent_module(scope)?;
    }

    // NOTE: Matching only direct functions in this file, without chasing imports
    let name = field_text(func, "name", src);
    if name.is_empty() {
        return None;
    }
    let body = scope.child_by_field_name("body").unwrap_or(scope);
    let mut cursor = body.walk();
    let mut matches = body
        .named_children(&mut cursor)
        .filter(|&item| field_text(item, "name", src) == name);
    if matches.next()?.kind() != "function_item" || matches.next().is_some() {
        return None;
    }

    let mut path = vec![name];
    while scope.kind() == "mod_item" {
        path.push(field_text(scope, "name", src));
        scope = parent_module(scope)?;
    }
    path.push(file);
    path.reverse();
    Some(path.join("::"))
}

fn parent_module(module: Node<'_>) -> Option<Node<'_>> {
    let parent = module.parent()?;
    match parent.kind() {
        "source_file" => Some(parent),
        "declaration_list" => parent.parent().filter(|node| node.kind() == "mod_item"),
        _ => None,
    }
}

fn strip_generics(text: &str) -> String {
    let mut depth = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_owned()
}

/// Builds a FQN by joining `parent` and `name` with "::".
fn make_fqn(parent: &str, name: &str) -> String {
    format!("{parent}::{name}")
}

#[cfg(test)]
mod tests {
    use super::parse_rust;
    use crate::db::{EdgeKind, NodeKind};

    fn has_node(r: &crate::db::ParseResult, name: &str, kind: NodeKind) -> bool {
        r.nodes.iter().any(|n| n.name == name && n.kind == kind)
    }

    fn find_fqn<'a>(r: &'a crate::db::ParseResult, name: &str) -> Option<&'a str> {
        r.nodes
            .iter()
            .find(|n| n.name == name)
            .map(|n| n.fqn.as_str())
    }

    fn has_edge(r: &crate::db::ParseResult, from: &str, to: &str, kind: EdgeKind) -> bool {
        r.edges
            .iter()
            .any(|e| e.from_fqn == from && e.to_fqn == to && e.kind == kind)
    }

    #[test]
    fn empty_source_yields_only_file_node() {
        let r = parse_rust("", "src/lib.rs");
        assert_eq!(r.nodes.len(), 1);
        assert_eq!(r.nodes[0].kind, NodeKind::File);
        assert_eq!(r.nodes[0].fqn, "src/lib.rs");
        assert!(r.edges.is_empty());
    }

    #[test]
    fn blank_const_not_indexed() {
        // `const _` compile-time assertions repeat and would collide on fqn
        let r = parse_rust("const _: () = ();\nconst _: () = ();", "src/lib.rs");
        assert!(r.nodes.iter().all(|n| n.name != "_"));
    }

    #[test]
    fn top_level_function() {
        let r = parse_rust("fn foo() {}", "src/lib.rs");
        assert!(has_node(&r, "foo", NodeKind::Fn));
        assert_eq!(find_fqn(&r, "foo"), Some("src/lib.rs::foo"));
        assert!(has_edge(
            &r,
            "src/lib.rs",
            "src/lib.rs::foo",
            EdgeKind::Contains
        ));
    }

    #[test]
    fn function_line_number() {
        let r = parse_rust("\nfn bar() {}", "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "bar").unwrap();
        assert_eq!(node.line, 2);
    }

    #[test]
    fn leading_comments_extend_function_content() {
        let src = "// Handles retries\n/// Runs one task\nfn run() {}";
        let r = parse_rust(src, "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
        assert_eq!(node.content, src);
        assert_eq!(node.line, 3);
    }

    #[test]
    fn blank_line_excludes_unrelated_comment() {
        let src = "// License header\n\n/// Runs one task\nfn run() {}";
        let r = parse_rust(src, "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
        assert_eq!(node.content, "/// Runs one task\nfn run() {}");
    }

    #[test]
    fn leading_comment_context_is_bounded() {
        let src = format!("// {}\nfn run() {{}}", "x".repeat(600));
        let r = parse_rust(&src, "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
        assert_eq!(node.content.find("\nfn run() {}"), Some(500));
    }

    #[test]
    fn leading_comment_cap_preserves_multibyte_boundaries_and_order() {
        for (count, suffix) in [(495, "\n/"), (496, "\n"), (497, ""), (498, "")] {
            let src = format!("// {}\n// Last\nfn run() {{}}", "\u{e9}".repeat(count));
            let r = parse_rust(&src, "src/lib.rs");
            let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
            let expected = format!("// {}{suffix}", "\u{e9}".repeat(count.min(497)));
            assert_eq!(expected.chars().count(), 500);
            assert_eq!(node.content, format!("{expected}\nfn run() {{}}"));
        }
    }

    #[test]
    fn impl_method_content_includes_leading_comments() {
        let src = "struct Task;\nimpl Task {\n    /// Runs one task\n    fn run(&self) {}\n}";
        let r = parse_rust(src, "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
        assert!(node.content.starts_with("/// Runs one task\nfn run"));
        assert_eq!(node.line, 4);
    }

    #[test]
    fn column_offset_recorded() {
        let r = parse_rust("mod inner { fn inside() {} }", "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "inside").unwrap();
        assert_eq!(node.line, 1);
        assert_eq!(node.col, 12);
    }

    #[test]
    fn struct_extraction() {
        let r = parse_rust("struct Point { x: i32, y: i32 }", "src/lib.rs");
        assert!(has_node(&r, "Point", NodeKind::Struct));
        assert_eq!(find_fqn(&r, "Point"), Some("src/lib.rs::Point"));
    }

    #[test]
    fn enum_extraction() {
        let r = parse_rust("enum Color { Red, Green, Blue }", "src/lib.rs");
        assert!(has_node(&r, "Color", NodeKind::Enum));
    }

    #[test]
    fn trait_extraction() {
        let r = parse_rust("trait Display { fn fmt(&self); }", "src/lib.rs");
        assert!(has_node(&r, "Display", NodeKind::Trait));
    }

    #[test]
    fn type_alias_extraction() {
        let r = parse_rust("type Count = i64;", "src/lib.rs");
        assert!(has_node(&r, "Count", NodeKind::Type));
    }

    #[test]
    fn const_extraction() {
        let r = parse_rust("const MAX: usize = 100;", "src/lib.rs");
        assert!(has_node(&r, "MAX", NodeKind::Const));
    }

    #[test]
    fn static_extraction() {
        let r = parse_rust("static GLOBAL: u8 = 0;", "src/lib.rs");
        assert!(has_node(&r, "GLOBAL", NodeKind::Var));
    }

    #[test]
    fn impl_methods_scoped_under_type() {
        let src = "struct Foo {} impl Foo { fn new() -> Self { Foo {} } fn get(&self) {} }";
        let r = parse_rust(src, "src/lib.rs");
        assert!(has_node(&r, "new", NodeKind::Method));
        assert_eq!(find_fqn(&r, "new"), Some("src/lib.rs::Foo::new"));
        assert_eq!(find_fqn(&r, "get"), Some("src/lib.rs::Foo::get"));
        assert!(has_edge(
            &r,
            "src/lib.rs::Foo",
            "src/lib.rs::Foo::new",
            EdgeKind::Contains
        ));
    }

    #[test]
    fn trait_impl_methods_get_distinct_fqns() {
        // Display::fmt and Debug::fmt on the same type must not collide
        let src = "struct Foo {} impl Display for Foo { fn fmt(&self) {} } impl Debug for Foo { fn fmt(&self) {} }";
        let r = parse_rust(src, "src/lib.rs");
        let fmts: Vec<&str> = r
            .nodes
            .iter()
            .filter(|n| n.name == "fmt" && n.kind == NodeKind::Method)
            .map(|n| n.fqn.as_str())
            .collect();
        assert!(fmts.contains(&"src/lib.rs::Foo::Display::fmt"));
        assert!(fmts.contains(&"src/lib.rs::Foo::Debug::fmt"));
        // Both stay contained by the type node, not the trait-qualified prefix
        assert!(has_edge(
            &r,
            "src/lib.rs::Foo",
            "src/lib.rs::Foo::Display::fmt",
            EdgeKind::Contains
        ));
        assert!(has_edge(
            &r,
            "src/lib.rs::Foo",
            "src/lib.rs::Foo::Debug::fmt",
            EdgeKind::Contains
        ));
    }

    #[test]
    fn generic_impl_methods_stay_contained_by_base_type() {
        let src = "struct Foo<T>(T); trait Tr<T> {} impl<T> Tr<T> for Foo<T> { fn run(&self) {} }";
        let r = parse_rust(src, "src/lib.rs");
        assert_eq!(find_fqn(&r, "run"), Some("src/lib.rs::Foo::Tr::run"));
        assert!(has_edge(
            &r,
            "src/lib.rs::Foo",
            "src/lib.rs::Foo::Tr::run",
            EdgeKind::Contains
        ));
    }

    #[test]
    fn use_declaration_produces_import_edge() {
        let r = parse_rust("use std::collections::HashMap;", "src/lib.rs");
        let import = r
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Imports)
            .unwrap();
        assert_eq!(import.from_fqn, "src/lib.rs");
        assert_eq!(import.to_fqn, "std::collections::HashMap");
    }

    #[test]
    fn public_and_multiline_use_declarations_preserve_exact_targets() {
        for (source, target) in [
            (
                "pub use std::collections::HashMap;",
                "std::collections::HashMap",
            ),
            (
                "pub(crate) use std::collections::HashMap;",
                "std::collections::HashMap",
            ),
            (
                "use\n    std::collections::HashMap\n;",
                "std::collections::HashMap",
            ),
            (
                "pub use\n    std::collections::HashMap\n;",
                "std::collections::HashMap",
            ),
            (
                "pub use std::{\n    fmt,\n    io,\n};",
                "std::{\n    fmt,\n    io,\n}",
            ),
        ] {
            let r = parse_rust(source, "src/lib.rs");
            let imports: Vec<_> = r
                .edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Imports)
                .collect();
            assert_eq!(imports.len(), 1, "{source}");
            assert_eq!(imports[0].from_fqn, "src/lib.rs");
            assert_eq!(imports[0].to_fqn, target, "{source}");
        }
    }

    #[test]
    fn inline_mod_recurses_into_body() {
        let src = "mod inner { fn inside() {} }";
        let r = parse_rust(src, "src/lib.rs");
        assert!(has_node(&r, "inner", NodeKind::Mod));
        assert_eq!(find_fqn(&r, "inner"), Some("src/lib.rs::inner"));
        assert!(has_node(&r, "inside", NodeKind::Fn));
        assert_eq!(find_fqn(&r, "inside"), Some("src/lib.rs::inner::inside"));
        assert!(has_edge(
            &r,
            "src/lib.rs",
            "src/lib.rs::inner",
            EdgeKind::Contains
        ));
        assert!(has_edge(
            &r,
            "src/lib.rs::inner",
            "src/lib.rs::inner::inside",
            EdgeKind::Contains
        ));
    }

    #[test]
    fn inline_mod_impl_methods_and_calls_keep_module_container() {
        let src = "mod inner { struct Foo; impl Foo { fn run(&self) { self.helper(); outer(); } fn helper(&self) {} } fn outer() {} }";
        let r = parse_rust(src, "src/lib.rs");
        assert_eq!(find_fqn(&r, "Foo"), Some("src/lib.rs::inner::Foo"));
        assert_eq!(find_fqn(&r, "run"), Some("src/lib.rs::inner::Foo::run"));
        assert_eq!(
            find_fqn(&r, "helper"),
            Some("src/lib.rs::inner::Foo::helper")
        );
        assert!(has_edge(
            &r,
            "src/lib.rs::inner",
            "src/lib.rs::inner::Foo",
            EdgeKind::Contains
        ));
        assert!(has_edge(
            &r,
            "src/lib.rs::inner::Foo",
            "src/lib.rs::inner::Foo::run",
            EdgeKind::Contains
        ));
        assert!(has_site(
            &r.call_sites,
            "src/lib.rs::inner::Foo::run",
            "helper"
        ));
        assert!(has_site(
            &r.call_sites,
            "src/lib.rs::inner::Foo::run",
            "outer"
        ));
        assert_eq!(extract_call_sites(src, "src/lib.rs"), r.call_sites);
    }

    #[test]
    fn nested_mod_impl_uses_forward_local_type() {
        let src = "mod outer { mod inner { impl Foo { fn run() { helper(); } } struct Foo; fn helper() {} } }";
        let r = parse_rust(src, "src/lib.rs");
        assert_eq!(find_fqn(&r, "Foo"), Some("src/lib.rs::outer::inner::Foo"));
        assert_eq!(
            find_fqn(&r, "run"),
            Some("src/lib.rs::outer::inner::Foo::run")
        );
        assert!(has_edge(
            &r,
            "src/lib.rs::outer::inner::Foo",
            "src/lib.rs::outer::inner::Foo::run",
            EdgeKind::Contains
        ));
        assert!(has_site(
            &r.call_sites,
            "src/lib.rs::outer::inner::Foo::run",
            "helper"
        ));
        assert_eq!(extract_call_sites(src, "src/lib.rs"), r.call_sites);
    }

    #[test]
    fn inline_mod_impl_uses_imported_crate_type() {
        let src = "struct Foo; mod inner { use crate::Foo; impl Foo { fn run() { helper(); } } fn helper() {} }";
        let r = parse_rust(src, "src/lib.rs");
        assert_eq!(find_fqn(&r, "run"), Some("src/lib.rs::Foo::run"));
        assert!(has_edge(
            &r,
            "src/lib.rs::Foo",
            "src/lib.rs::Foo::run",
            EdgeKind::Contains
        ));
        assert!(has_site(&r.call_sites, "src/lib.rs::Foo::run", "helper"));
    }

    #[test]
    fn inline_mod_impl_uses_imported_parent_type() {
        let src = "struct Foo; mod inner { use super::Foo; impl Foo { fn run() { helper(); } } fn helper() {} }";
        let r = parse_rust(src, "src/lib.rs");
        assert_eq!(find_fqn(&r, "Foo"), Some("src/lib.rs::Foo"));
        assert_eq!(find_fqn(&r, "run"), Some("src/lib.rs::Foo::run"));
        assert!(has_edge(
            &r,
            "src/lib.rs::Foo",
            "src/lib.rs::Foo::run",
            EdgeKind::Contains
        ));
        assert!(has_site(&r.call_sites, "src/lib.rs::Foo::run", "helper"));
        assert_eq!(extract_call_sites(src, "src/lib.rs"), r.call_sites);
    }

    #[test]
    fn multiple_items_in_same_file() {
        let src = "struct A {} fn b() {} enum C { X }";
        let r = parse_rust(src, "src/lib.rs");
        // file node + 3 items
        assert_eq!(r.nodes.len(), 4);
    }

    use super::extract_call_sites;

    fn has_site(sites: &[(String, String)], caller: &str, callee: &str) -> bool {
        sites.iter().any(|(c, e)| c == caller && e == callee)
    }

    #[test]
    fn call_sites_empty_for_no_calls() {
        let sites = extract_call_sites("fn foo() {}", "src/lib.rs");
        assert!(sites.is_empty());
    }

    #[test]
    fn simple_function_call_extracted() {
        let src = "fn a() { b(); }\nfn b() {}";
        let result = parse_rust(src, "src/lib.rs");
        assert!(has_site(&result.call_sites, "src/lib.rs::a", "b"));
    }

    #[test]
    fn method_call_extracted_as_short_name() {
        let src = "struct S; impl S { fn run(&self) { self.helper(); } fn helper(&self) {} }";
        let sites = extract_call_sites(src, "src/lib.rs");
        assert!(has_site(&sites, "src/lib.rs::S::run", "helper"));
    }

    #[test]
    fn trait_method_caller_fqn_is_trait_qualified() {
        // Caller FQN must match the trait-qualified node FQN from parse_rust
        let src = "struct Foo {} impl Display for Foo { fn fmt(&self) { helper(); } }";
        let sites = extract_call_sites(src, "src/lib.rs");
        assert!(has_site(&sites, "src/lib.rs::Foo::Display::fmt", "helper"));
    }

    #[test]
    fn generic_trait_method_caller_fqn_uses_base_names() {
        let src = "struct Foo<T>(T); trait Tr<T> {} impl<T> Tr<T> for Foo<T> { fn run(&self) { helper(); } }";
        let sites = extract_call_sites(src, "src/lib.rs");
        assert!(has_site(&sites, "src/lib.rs::Foo::Tr::run", "helper"));
    }

    #[test]
    fn scoped_call_extracted_with_full_path() {
        let src = "fn a() { Other::new(); }";
        let sites = extract_call_sites(src, "src/lib.rs");
        assert!(has_site(&sites, "src/lib.rs::a", "Other::new"));
    }

    #[test]
    fn relative_calls_use_impl_lexical_module() {
        let src = r#"
            struct T;
            fn target() {}
            mod inner {
                use super::T;
                fn target() {}
                impl T {
                    fn run() { self /* scope */ :: target(); super::target(); }
                }
            }
        "#;
        let sites = extract_call_sites(src, "src/lib.rs");
        let caller = "src/lib.rs::T::run";
        assert_eq!(sites.len(), 2);
        assert!(has_site(&sites, caller, "src/lib.rs::inner::target"));
        assert!(has_site(&sites, caller, "src/lib.rs::target"));
    }

    #[test]
    fn caller_fqn_includes_impl_type() {
        let src = "struct T; impl T { fn run(&self) { helper(); } }\nfn helper() {}";
        let sites = extract_call_sites(src, "src/lib.rs");
        assert!(has_site(&sites, "src/lib.rs::T::run", "helper"));
    }

    #[test]
    fn calls_inside_mod_attributed_correctly() {
        let src = "mod inner { fn foo() { bar(); } fn bar() {} }";
        let sites = extract_call_sites(src, "src/lib.rs");
        assert!(has_site(&sites, "src/lib.rs::inner::foo", "bar"));
    }
}
