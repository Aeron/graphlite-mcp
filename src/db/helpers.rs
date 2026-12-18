use anyhow::{Context, Result};
use libsql::Value;

use super::types::{EdgeKind, Node, NodeKind};

/// Deserializes a node row from a database query result.
///
/// Expects columns in the order selected by store queries:
/// 0=id, 1=kind, 2=fqn, 3=line.
pub(super) fn parse_node_row(row: &libsql::Row) -> Result<Node> {
    let id: i64 = row.get(0)?;
    let kind_str: String = row.get(1)?;
    let fqn: String = row.get(2)?;
    let line: i64 = row.get(3)?;

    Ok(Node {
        id,
        kind: kind_str.parse::<NodeKind>().unwrap_or(NodeKind::Unknown),
        fqn,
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
            "select id, kind, fqn, line
             from nodes where fqn = ? limit 1",
            libsql::params_from_iter([Value::Text(fqn.to_owned())]),
        )
        .await?;
    match rows.next().await? {
        Some(row) => Ok(Some(parse_node_row(&row)?)),
        None => Ok(None),
    }
}

/// Computes the exclusive upper bound for a literal prefix in UTF-8 binary order.
pub(super) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    for (offset, ch) in prefix.char_indices().rev() {
        // Carrying past the largest scalar and skipping the surrogate gap
        let next = if ch == '\u{d7ff}' {
            0xe000
        } else {
            u32::from(ch) + 1
        };
        if let Some(next) = char::from_u32(next) {
            let mut bound = prefix[..offset].to_owned();
            bound.push(next);
            return Some(bound);
        }
    }
    None
}

const EDGE_LIST_LIMIT: usize = 250;

/// Reads one extra row to distinguish an exact fit from a truncated list.
pub(super) async fn read_edge_list<T>(
    conn: &libsql::Connection,
    sql: &str,
    fqn: &str,
    kind: Option<EdgeKind>,
    parse: impl Fn(&libsql::Row) -> Result<T>,
) -> Result<super::types::EdgeList<T>> {
    let mut rows = conn
        .query(
            sql,
            libsql::params![
                fqn,
                kind.map(|kind| kind.to_string()),
                EDGE_LIST_LIMIT as i64 + 1
            ],
        )
        .await?;
    let mut result = super::types::EdgeList::default();
    while let Some(row) = rows.next().await? {
        if result.rows.len() == EDGE_LIST_LIMIT {
            result.truncated = true;
            break;
        }
        result.rows.push(parse(&row)?);
    }
    Ok(result)
}
