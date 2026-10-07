use anyhow::{Context, Result};
use libsql::Value;

use super::types::{EdgeKind, Node, NodeKind};

/// Converts float values to libsql's little-endian vector BLOB representation.
pub(super) fn floats_to_blob(data: &[f32]) -> Vec<u8> {
    data.iter().flat_map(|value| value.to_le_bytes()).collect()
}

/// Deserializes a node row from a database query result.
///
/// Expects columns in the order selected by store queries:
/// 0=id, 1=kind, 2=fqn, 3=file, 4=line.
pub(super) fn parse_node_row(row: &libsql::Row) -> Result<Node> {
    let id: i64 = row.get(0)?;
    let kind_str: String = row.get(1)?;
    let fqn: String = row.get(2)?;
    let file: String = row.get(3)?;
    let line: i64 = row.get(4)?;

    Ok(Node {
        id,
        kind: kind_str.parse::<NodeKind>().unwrap_or(NodeKind::Unknown),
        fqn,
        file,
        line,
    })
}

/// Parses a stored edge kind, rejecting unknown values.
pub(super) fn parse_edge_kind(value: &str) -> Result<EdgeKind> {
    value
        .parse::<EdgeKind>()
        .with_context(|| format!("unknown edge kind stored in database: {value:?}"))
}

/// Fetches a single node by FQN, returning None when not found.
pub(super) async fn get_node_by_fqn(conn: &libsql::Connection, fqn: &str) -> Result<Option<Node>> {
    let mut rows = conn
        .query(
            "select id, kind, fqn, file, line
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
            "select id, kind, fqn, file, line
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
        out.push((to_fqn, parse_edge_kind(&kind_str)?));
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
        out.push((from_id, from_fqn, parse_edge_kind(&kind_str)?));
    }
    Ok(out)
}
