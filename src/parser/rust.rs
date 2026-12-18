use std::collections::HashMap;

use tree_sitter::Node;

use super::{field_text, node_text, parse_tree, synthetic_file_result, walk_named};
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
    // Sharing one method namespace across modules that import the same type
    let mut methods = Vec::new();
    walk_block(src, root, rel_path, rel_path, &mut result, &mut methods);
    emit_methods(src, rel_path, methods, &mut result);
    walk_named(root, |node| {
        if node.kind() == "use_declaration" {
            handle_use(src, node, rel_path, &mut result);
        }
    });
    result
}

struct Method<'tree> {
    implementation: Node<'tree>,
    function: Node<'tree>,
    type_fqn: String,
    local_type: bool,
    fqn: String,
}

fn walk_block<'tree>(
    src: &[u8],
    parent: Node<'tree>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
    methods: &mut Vec<Method<'tree>>,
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
                handle_mod(src, child, file, container_fqn, result, methods);
            }
            "impl_item" => {
                handle_impl(src, child, file, container_fqn, methods);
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
    if kind == NodeKind::Fn
        && let Some(body) = node.child_by_field_name("body")
    {
        collect_call_exprs(src, body, &fqn, &|_| None, &mut result.call_sites);
    }
    let pos = node.start_position();
    result.nodes.push(ParsedNode {
        kind,
        name: name.to_owned(),
        fqn: fqn.clone(),
        line: pos.row as u32 + 1,
        col: pos.column as u32,
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn,
        kind: EdgeKind::Contains,
    });
}

fn handle_mod<'tree>(
    src: &[u8],
    node: Node<'tree>,
    file: &str,
    container_fqn: &str,
    result: &mut ParseResult,
    methods: &mut Vec<Method<'tree>>,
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
    });
    result.edges.push(ParsedEdge {
        from_fqn: container_fqn.to_owned(),
        to_fqn: fqn.clone(),
        kind: EdgeKind::Contains,
    });

    // Walking the module body if it's an inline mod
    if let Some(body) = node.child_by_field_name("body") {
        walk_block(src, body, file, &fqn, result, methods);
    }
}

fn handle_impl<'tree>(
    src: &[u8],
    node: Node<'tree>,
    file: &str,
    container_fqn: &str,
    methods: &mut Vec<Method<'tree>>,
) {
    let Some(receiver) = node.child_by_field_name("type") else {
        return;
    };
    let type_name = strip_generics(node_text(receiver, src));
    if type_name.is_empty() {
        return;
    }
    let local = local_impl_type_fqn(src, node, receiver, file, container_fqn);
    let local_type = local.is_some();
    let type_fqn = local.unwrap_or_else(|| make_fqn(container_fqn, &type_name));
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
            methods.push(Method {
                implementation: node,
                function: child,
                type_fqn: type_fqn.clone(),
                local_type,
                fqn: make_fqn(&method_prefix, name),
            });
        }
    }
}

fn emit_methods(src: &[u8], file: &str, mut methods: Vec<Method<'_>>, result: &mut ParseResult) {
    // Restoring generic arguments only for methods sharing the same short key
    let mut groups = HashMap::new();
    for method in &mut methods {
        groups
            .entry(method.fqn.clone())
            .or_insert_with(Vec::new)
            .push(method);
    }
    for group in groups.into_values().filter(|group| group.len() > 1) {
        let mut qualified = HashMap::new();
        for method in group {
            qualified
                .entry(qualified_method_fqn(src, method))
                .or_insert_with(Vec::new)
                .push(method);
        }

        // Breaking remaining ties between identically spelled impls in source order
        for (key, mut ties) in qualified {
            if let [method] = ties.as_mut_slice() {
                method.fqn = key;
            } else {
                for (index, method) in ties.into_iter().enumerate() {
                    method.fqn = format!("{key}#{}", index + 1);
                }
            }
        }
    }

    // Using final method keys so exact calls survive generic and ordinal disambiguation
    let mut by_name = HashMap::new();
    for method in &methods {
        by_name
            .entry(field_text(method.function, "name", src))
            .or_insert_with(Vec::new)
            .push(method);
    }
    for method in &methods {
        if let Some(body) = method.function.child_by_field_name("body") {
            let self_method = |name: &str| self_method_fqn(by_name.get(name)?, method);
            collect_call_exprs(src, body, &method.fqn, &self_method, &mut result.call_sites);
        }
    }

    for method in methods {
        let fqn = method.fqn;
        let pos = method.function.start_position();
        result.nodes.push(ParsedNode {
            kind: NodeKind::Method,
            name: field_text(method.function, "name", src).to_owned(),
            fqn: fqn.clone(),
            line: pos.row as u32 + 1,
            col: pos.column as u32,
        });
        // Falling back to the file when the receiver has no indexed declaration here
        result.edges.push(ParsedEdge {
            from_fqn: if method.local_type {
                method.type_fqn
            } else {
                file.to_owned()
            },
            to_fqn: fqn,
            kind: EdgeKind::Contains,
        });
    }
}

fn self_method_fqn(methods: &[&Method<'_>], caller: &Method<'_>) -> Option<String> {
    let trait_impl = caller.implementation.child_by_field_name("trait").is_some();
    if trait_impl && !caller.local_type {
        return None;
    }
    // Rejecting trait calls when a competing same-type method could override dispatch
    let mut candidates = methods.iter().filter(|method| {
        method.implementation == caller.implementation
            || (trait_impl && method.type_fqn == caller.type_fqn)
    });
    let target = candidates.next()?;
    (target.implementation == caller.implementation && candidates.next().is_none())
        .then(|| target.fqn.clone())
}

fn qualified_method_fqn(src: &[u8], method: &Method<'_>) -> String {
    let receiver = method.implementation.child_by_field_name("type").unwrap();
    let trait_name = field_text(method.implementation, "trait", src);
    let name = field_text(method.function, "name", src);

    // Restoring receiver arguments without restoring the lexical path or changing file whitespace
    let (scope, spelling) = if method.local_type {
        (
            method.type_fqn.as_str(),
            field_text(receiver, "type_arguments", src),
        )
    } else {
        let raw = node_text(receiver, src);
        let scope = method
            .type_fqn
            .strip_suffix(&strip_generics(raw))
            .expect("fallback type FQN ends with the base receiver");
        (scope, raw)
    };
    let mut prefix = scope.to_owned();
    prefix.extend(spelling.chars().filter(|ch| !ch.is_whitespace()));
    if !trait_name.is_empty() {
        prefix.push_str("::");
        prefix.extend(trait_name.chars().filter(|ch| !ch.is_whitespace()));
    }
    make_fqn(&prefix, name)
}

fn local_impl_type_fqn(
    src: &[u8],
    implementation: Node<'_>,
    receiver: Node<'_>,
    file: &str,
    container_fqn: &str,
) -> Option<String> {
    let receiver = if receiver.kind() == "generic_type" {
        receiver.child_by_field_name("type")?
    } else {
        receiver
    };
    let body = implementation.parent()?;
    let (name, path) = match receiver.kind() {
        "scoped_type_identifier" => (
            field_text(receiver, "name", src),
            receiver.child_by_field_name("path")?,
        ),
        "type_identifier" => {
            let name = node_text(receiver, src);
            if declares_type(src, body, name) {
                return Some(make_fqn(container_fqn, name));
            }
            // Checking only explicit imports at impl scope, without chasing reexports
            let mut cursor = body.walk();
            let mut imports = body
                .named_children(&mut cursor)
                .filter(|child| child.kind() == "use_declaration")
                .filter_map(|child| {
                    impl_use_scope(src, child.child_by_field_name("argument")?, name)
                });
            let path = imports.next()?;
            if imports.next().is_some() {
                return None;
            }
            (name, path)
        }
        _ => return None,
    };

    let (target_body, target_fqn) = match path.kind() {
        "self" => (body, container_fqn),
        "super" => {
            let parent = parent_module(body.parent()?)?;
            (
                parent.child_by_field_name("body").unwrap_or(parent),
                container_fqn.rsplit_once("::")?.0,
            )
        }
        "crate" if matches!(file, "lib.rs" | "main.rs" | "src/lib.rs" | "src/main.rs") => {
            let mut root = body;
            while let Some(parent) = root.parent() {
                root = parent;
            }
            (root, file)
        }
        _ => return None,
    };
    declares_type(src, target_body, name).then(|| make_fqn(target_fqn, name))
}

fn declares_type(src: &[u8], body: Node<'_>, name: &str) -> bool {
    if name.is_empty() || name == "_" {
        return false;
    }
    let mut cursor = body.walk();
    body.named_children(&mut cursor).any(|child| {
        matches!(child.kind(), "struct_item" | "enum_item" | "type_item")
            && field_text(child, "name", src) == name
    })
}

fn impl_use_scope<'tree>(src: &[u8], argument: Node<'tree>, name: &str) -> Option<Node<'tree>> {
    match argument.kind() {
        "scoped_identifier" if field_text(argument, "name", src) == name => {}
        "scoped_use_list" => {
            let list = argument.child_by_field_name("list")?;
            let mut cursor = list.walk();
            if !list
                .named_children(&mut cursor)
                .any(|item| item.kind() == "identifier" && node_text(item, src) == name)
            {
                return None;
            }
        }
        _ => return None,
    }
    argument.child_by_field_name("path")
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
/// bodies. Direct `self::`, `super::`, and `Self::` calls use exact FQNs
/// when known; other supported calls retain their heuristic form.
pub fn extract_call_sites(source: &str, rel_path: &str) -> Vec<(String, String)> {
    parse_rust(source, rel_path).call_sites
}

/// Recursively collects call_expression and method_call_expression in a subtree.
fn collect_call_exprs(
    src: &[u8],
    node: Node<'_>,
    caller_fqn: &str,
    self_method: &impl Fn(&str) -> Option<String>,
    sites: &mut Vec<(String, String)>,
) {
    match node.kind() {
        "function_item" | "closure_expression" => return,
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function")
                && let Some(raw) = rust_callee_name(src, func, caller_fqn, self_method)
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
        collect_call_exprs(src, child, caller_fqn, self_method, sites);
    }
}

/// Extracts the callee name from a function expression in a call_expression node.
fn rust_callee_name(
    src: &[u8],
    func: Node<'_>,
    caller_fqn: &str,
    self_method: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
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
            if let Some(path) = func.child_by_field_name("path") {
                if matches!(path.kind(), "self" | "super") {
                    let (file, _) = caller_fqn.split_once("::")?;
                    return relative_function_fqn(src, func, file, path.kind() == "super");
                }
                if node_text(path, src) == "Self" {
                    return self_method(field_text(func, "name", src));
                }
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
                .and_then(|f| rust_callee_name(src, f, caller_fqn, self_method))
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
    fn function_line_after_comments() {
        let src = "// Handles retries\n/// Runs one task\nfn run() {}";
        let r = parse_rust(src, "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
        assert_eq!(node.line, 3);
    }

    #[test]
    fn impl_method_line_after_comment() {
        let src = "struct Task;\nimpl Task {\n    /// Runs one task\n    fn run(&self) {}\n}";
        let r = parse_rust(src, "src/lib.rs");
        let node = r.nodes.iter().find(|n| n.name == "run").unwrap();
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
    fn only_colliding_methods_restore_impl_arguments_across_modules() {
        let source = r#"
            struct S<T>(T);
            impl S<u16> { fn run() { word(); } fn unique() {} }
            mod inner {
                use super::S;
                impl S< u8 > { fn run() { byte(); } }
            }
        "#;
        let result = parse_rust(source, "a.rs");
        assert_eq!(find_fqn(&result, "unique"), Some("a.rs::S::unique"));
        for (key, target) in [("a.rs::S<u16>::run", "word"), ("a.rs::S<u8>::run", "byte")] {
            assert!(result.nodes.iter().any(|n| n.name == "run" && n.fqn == key));
            assert!(has_edge(&result, "a.rs::S", key, EdgeKind::Contains));
            assert!(has_site(&result.call_sites, key, target));
        }
    }

    #[test]
    fn identically_spelled_impls_use_ordinals_within_their_qualified_key() {
        let source = r#"
            struct S;
            mod a { use super::S; struct T; impl From<T> for S { fn from(_: T) -> S { first() } } }
            impl From<u8> for S { fn from(_: u8) -> S { byte() } }
            mod b { use super::S; struct T; impl From<T> for S { fn from(_: T) -> S { second() } } }
        "#;
        for source in [source.to_owned(), format!("\n\n{source}")] {
            let result = parse_rust(&source, "my dir/a.rs");
            assert_eq!(
                result.call_sites,
                [
                    ("my dir/a.rs::S::From<T>::from#1".into(), "first".into()),
                    ("my dir/a.rs::S::From<u8>::from".into(), "byte".into()),
                    ("my dir/a.rs::S::From<T>::from#2".into(), "second".into()),
                ]
            );
        }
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
