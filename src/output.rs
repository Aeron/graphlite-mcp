use crate::db::types::{
    Confidence, EdgeKind, EdgeWithNode, Neighbors, Node, NodeWithDegree, TraverseResult,
};

/// Converts one graph node into its compact navigation row.
pub(crate) fn node_json(node: &Node) -> serde_json::Value {
    serde_json::json!({
        "fqn": node.fqn,
        "kind": node.kind,
        "line": node.line,
    })
}

/// Adds edge confidence to a structured row.
pub(crate) fn with_confidence(
    mut value: serde_json::Value,
    confidence: Confidence,
) -> serde_json::Value {
    value["confidence"] = serde_json::json!(confidence);
    value
}

/// Converts graph nodes into compact navigation rows.
pub(crate) fn nodes_json(nodes: &[Node]) -> serde_json::Value {
    serde_json::Value::Array(nodes.iter().map(node_json).collect())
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
                    "score": score,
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
                with_confidence(
                    serde_json::json!({
                        "fqn": edge.from_node.fqn,
                        "kind": edge.from_node.kind,
                        "line": edge.from_node.line,
                        "via": edge.kind,
                    }),
                    edge.confidence,
                )
            })
            .collect(),
    )
}

/// Converts outgoing graph edges into compact callee rows.
pub(crate) fn callees_json(callees: &[(String, EdgeKind, Confidence)]) -> serde_json::Value {
    serde_json::Value::Array(
        callees
            .iter()
            .map(|(fqn, kind, confidence)| {
                with_confidence(
                    serde_json::json!({ "to_fqn": fqn, "kind": kind }),
                    *confidence,
                )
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
