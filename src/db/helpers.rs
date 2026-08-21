use anyhow::Result;
use libsql::Value;

use super::types::{Confidence, EdgeKind, Language, Node, NodeKind};

/// Returns the current Unix timestamp in whole seconds.
pub(super) fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Converts float values to libsql's little-endian vector BLOB representation.
pub(super) fn floats_to_blob(data: &[f32]) -> Vec<u8> {
    data.iter().flat_map(|value| value.to_le_bytes()).collect()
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

    let language = lang_str.parse::<Language>().unwrap_or_else(|_| {
        tracing::warn!(language = %lang_str, "unknown language stored in node row; defaulting to rust");
        Language::Rust
    });

    Ok(Node {
        id,
        kind: kind_str.parse::<NodeKind>().unwrap_or(NodeKind::Unknown),
        name,
        fqn,
        file,
        line,
        col,
        language,
        confidence: parse_confidence(conf_str),
        indexed_at,
    })
}

pub(super) fn parse_edge_kind(value: String) -> EdgeKind {
    value.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains)
}

pub(super) fn parse_confidence(value: String) -> Confidence {
    value.parse::<Confidence>().unwrap_or(Confidence::Extracted)
}

/// Fetches a single node by FQN, returning None when not found.
pub(super) async fn get_node_by_fqn(conn: &libsql::Connection, fqn: &str) -> Result<Option<Node>> {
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
pub(super) async fn get_node_by_id(conn: &libsql::Connection, id: i64) -> Result<Option<Node>> {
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
        out.push((to_fqn, parse_edge_kind(kind_str)));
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
        out.push((from_id, from_fqn, parse_edge_kind(kind_str)));
    }
    Ok(out)
}
