use anyhow::Context;
use serde::Serialize;
use serde_json::Value;

use crate::db::types::{EdgeKind, EdgeWithNode, Neighbors, Node, NodeWithDegree, TraverseResult};

/// Encodes TOON with safe display escapes for controls the encoder leaves raw.
pub(crate) fn toon_text(value: impl Serialize) -> anyhow::Result<String> {
    let text = serde_toon::to_string(&value)?;
    if !text.contains(needs_display_escape) {
        return Ok(text);
    }

    // Escaping values before encoding so unquoted strings stay valid TOON
    let mut value = serde_json::to_value(value)?;
    escape_text_values(&mut value);
    Ok(serde_toon::to_string(&value)?)
}

fn needs_display_escape(c: char) -> bool {
    matches!(c, '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}')
}

fn escape_text_values(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(escape_text_values),
        Value::Object(fields) => fields.values_mut().for_each(escape_text_values),
        Value::String(text) if text.contains(needs_display_escape) => {
            let mut escaped = String::with_capacity(text.len());
            for c in text.chars() {
                if needs_display_escape(c) {
                    escaped.extend(c.escape_unicode());
                } else {
                    escaped.push(c);
                }
            }
            *text = escaped;
        }
        _ => {}
    }
}

/// Converts one graph node into its compact navigation row.
pub(crate) fn node_json(node: &Node) -> serde_json::Value {
    serde_json::json!({
        "fqn": node.fqn,
        "kind": node.kind,
        "line": node.line,
    })
}

/// Converts graph nodes into compact navigation rows.
pub(crate) fn nodes_json(nodes: &[Node]) -> serde_json::Value {
    serde_json::Value::Array(nodes.iter().map(node_json).collect())
}

/// Converts file symbols into rows qualified relative to one shared path.
pub(crate) fn file_symbols_json(file: &str, nodes: &[Node]) -> anyhow::Result<Value> {
    let prefix = format!("{file}::");
    let symbols = nodes
        .iter()
        .map(|node| {
            let symbol = node
                .fqn
                .strip_prefix(&prefix)
                .with_context(|| format!("symbol FQN {} does not start with {prefix}", node.fqn))?;
            Ok(serde_json::json!({
                "symbol": symbol,
                "kind": node.kind,
                "line": node.line,
            }))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(serde_json::json!({ "file": file, "symbols": symbols }))
}

/// Converts semantic matches into compact result rows.
pub(crate) fn semantic_json(matches: &[(Node, f64)]) -> serde_json::Value {
    serde_json::Value::Array(
        matches
            .iter()
            .map(|(node, score)| {
                serde_json::json!({
                    "fqn": node.fqn,
                    "kind": node.kind,
                    "file": node.file,
                    "line": node.line,
                    "score": (*score * 1000.0).round() / 1000.0,
                })
            })
            .collect(),
    )
}

/// Converts incoming graph edges into compact caller rows.
pub(crate) fn callers_json(callers: &[EdgeWithNode]) -> serde_json::Value {
    serde_json::Value::Array(
        callers
            .iter()
            .map(|edge| {
                serde_json::json!({
                    "fqn": edge.from_node.fqn,
                    "kind": edge.from_node.kind,
                    "line": edge.from_node.line,
                    "via": edge.kind,
                    "confidence": edge.kind.confidence(),
                })
            })
            .collect(),
    )
}

/// Converts outgoing graph edges into compact callee rows.
pub(crate) fn callees_json(callees: &[(String, EdgeKind)]) -> serde_json::Value {
    serde_json::Value::Array(
        callees
            .iter()
            .map(|(fqn, kind)| {
                serde_json::json!({
                    "to_fqn": fqn,
                    "kind": kind,
                    "confidence": kind.confidence(),
                })
            })
            .collect(),
    )
}

/// Converts immediate graph neighbors into outgoing and incoming rows.
pub(crate) fn neighbors_json(neighbors: &Neighbors) -> serde_json::Value {
    let outgoing: Vec<_> = neighbors
        .outgoing
        .iter()
        .map(|(fqn, kind)| serde_json::json!({ "fqn": fqn, "via": kind }))
        .collect();
    let incoming: Vec<_> = neighbors
        .incoming
        .iter()
        .map(|(node, kind)| {
            serde_json::json!({
                "fqn": node.fqn,
                "kind": node.kind,
                "line": node.line,
                "via": kind,
            })
        })
        .collect();

    serde_json::json!({
        "outgoing": outgoing,
        "incoming": incoming,
    })
}

/// Converts a graph traversal into node and edge rows.
pub(crate) fn traverse_json(result: &TraverseResult) -> serde_json::Value {
    let nodes: Vec<_> = result
        .nodes
        .iter()
        .map(|item| {
            let mut node = node_json(&item.node);
            node["depth"] = serde_json::json!(item.depth);
            node
        })
        .collect();
    let edges: Vec<_> = result
        .edges
        .iter()
        .map(|(from, to, kind)| serde_json::json!({ "from_fqn": from, "to_fqn": to, "kind": kind }))
        .collect();

    serde_json::json!({ "nodes": nodes, "edges": edges })
}

/// Converts high-degree graph nodes into compact hub rows.
pub(crate) fn hubs_json(hubs: &[NodeWithDegree]) -> serde_json::Value {
    serde_json::Value::Array(
        hubs.iter()
            .map(|hub| {
                let mut node = node_json(&hub.node);
                node["out_degree"] = serde_json::json!(hub.out_degree);
                node["in_degree"] = serde_json::json!(hub.in_degree);
                node
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::types::NodeKind;

    #[test]
    fn toon_text_escapes_controls_in_values_without_breaking_tables() {
        let rows = serde_json::json!([{
            "file": "ta\u{85}rget.rs",
            "fqn": "ta\u{85}rget.rs::run\u{1b}\n",
        }]);
        let text = toon_text(&rows).unwrap();
        assert!(text.starts_with("[1]{"), "{text}");
        assert!(!text.contains(['\u{85}', '\u{1b}']));
        assert_eq!(
            serde_toon::from_str::<Value>(&text).unwrap(),
            serde_json::json!([{
                "file": r"ta\u{85}rget.rs",
                "fqn": "ta\\u{85}rget.rs::run\u{1b}\n",
            }])
        );
    }

    #[test]
    fn semantic_json_rounds_scores_to_three_decimal_places() {
        let node = Node {
            id: 1,
            kind: NodeKind::Fn,
            fqn: "src/main.rs::main".into(),
            file: "src/main.rs".into(),
            line: 1,
        };

        let result = semantic_json(&[(node, 0.419_962_346_553_802_5)]);

        assert_eq!(result[0]["score"], serde_json::json!(0.42));
    }
}
