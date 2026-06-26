use anyhow::Result;
use libsql::Value;

use super::types::{Confidence, Edge, EdgeKind, Language, Node, NodeKind};

/// Returns the current Unix timestamp in whole seconds.
pub(super) fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Deserializes a node row from a database query result.
///
/// Expects columns in the order selected by store queries:
/// 0=id, 1=kind, 2=name, 3=fqn, 4=file, 5=line, 6=col,
/// 7=language, 8=confidence, 9=indexed_at.
pub(super) fn parse_node_row(row: &libsql::Row) -> Result<Node> {
    let id: i64 = row.get(0)?;
    let kind_str: String = row.get(1)?;
    let name: String = row.get(2)?;
    let fqn: String = row.get(3)?;
    let file: String = row.get(4)?;
    let line: i64 = row.get(5)?;
    let col: i64 = row.get(6)?;
    let lang_str: String = row.get(7)?;
    let conf_str: String = row.get(8)?;
    let indexed_at: i64 = row.get(9)?;

    Ok(Node {
        id,
        kind: kind_str.parse::<NodeKind>().unwrap_or(NodeKind::Unknown),
        name,
        fqn,
        file,
        line,
        col,
        language: lang_str.parse::<Language>().unwrap_or(Language::Rust),
        confidence: conf_str.parse::<Confidence>().unwrap_or(Confidence::Extracted),
        indexed_at,
    })
}

/// Deserializes an edge row from a database query result.
///
/// Expects columns: 0=id, 1=from_id, 2=to_fqn, 3=kind, 4=confidence, 5=indexed_at.
#[allow(dead_code)]
pub(super) fn parse_edge_row(row: &libsql::Row) -> Result<Edge> {
    let id: i64 = row.get(0)?;
    let from_id: i64 = row.get(1)?;
    let to_fqn: String = row.get(2)?;
    let kind_str: String = row.get(3)?;
    let conf_str: String = row.get(4)?;
    let indexed_at: i64 = row.get(5)?;

    Ok(Edge {
        id,
        from_id,
        to_fqn,
        kind: kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains),
        confidence: conf_str.parse::<Confidence>().unwrap_or(Confidence::Extracted),
        indexed_at,
    })
}

/// Fetches a single node by FQN, returning None when not found.
pub(super) async fn get_node_by_fqn(
    conn: &libsql::Connection,
    fqn: &str,
) -> Result<Option<Node>> {
    let mut rows = conn
        .query(
            "select id, kind, name, fqn, file, line, col, language, confidence, indexed_at
             from nodes where fqn = ? limit 1",
            libsql::params_from_iter([Value::Text(fqn.to_owned())]),
        )
        .await?;
    match rows.next().await? {
        Some(row) => Ok(Some(parse_node_row(&row)?)),
        None => Ok(None),
    }
}

/// Fetches a single node by database identifier, returning None when not found.
pub(super) async fn get_node_by_id(
    conn: &libsql::Connection,
    id: i64,
) -> Result<Option<Node>> {
    let mut rows = conn
        .query(
            "select id, kind, name, fqn, file, line, col, language, confidence, indexed_at
             from nodes where id = ? limit 1",
            libsql::params_from_iter([Value::Integer(id)]),
        )
        .await?;
    match rows.next().await? {
        Some(row) => Ok(Some(parse_node_row(&row)?)),
        None => Ok(None),
    }
}

/// Fetches all outgoing edges from a node identifier.
///
/// Returns (to_fqn, kind) pairs.
pub(super) async fn get_edges_from(
    conn: &libsql::Connection,
    from_id: i64,
) -> Result<Vec<(String, EdgeKind)>> {
    let mut rows = conn
        .query(
            "select to_fqn, kind from edges where from_id = ?",
            libsql::params_from_iter([Value::Integer(from_id)]),
        )
        .await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        let to_fqn: String = row.get(0)?;
        let kind_str: String = row.get(1)?;
        let kind = kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains);
        out.push((to_fqn, kind));
    }
    Ok(out)
}

/// Fetches all incoming edges targeting a FQN.
///
/// Returns (from_id, from_fqn, kind) tuples.
pub(super) async fn get_edges_to(
    conn: &libsql::Connection,
    to_fqn: &str,
) -> Result<Vec<(i64, String, EdgeKind)>> {
    let mut rows = conn
        .query(
            "select n.id, n.fqn, e.kind from edges e
             join nodes n on n.id = e.from_id
             where e.to_fqn = ?",
            libsql::params_from_iter([Value::Text(to_fqn.to_owned())]),
        )
        .await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        let from_id: i64 = row.get(0)?;
        let from_fqn: String = row.get(1)?;
        let kind_str: String = row.get(2)?;
        let kind = kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains);
        out.push((from_id, from_fqn, kind));
    }
    Ok(out)
}

/// Builds a placeholder list for use in an IN clause: "(?, ?, ...)".
#[allow(dead_code)]
pub(super) fn placeholders(n: usize) -> String {
    if n == 0 {
        return "()".to_owned();
    }
    let inner = std::iter::repeat_n("?", n).collect::<Vec<_>>().join(", ");
    format!("({inner})")
}
