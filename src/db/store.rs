use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::OpenOptions,
    io::ErrorKind,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use libsql::{Builder, Connection, Database, OpenFlags, Value};
use tokio::sync::Mutex;

use super::{
    helpers::{
        get_node_by_fqn, parse_edge_kind, parse_node_row, prefix_upper_bound, read_edge_list,
    },
    migrations,
    types::{
        EdgeKind, EdgeList, EdgeWithNode, GraphStats, Language, Neighbors, Node, NodeKind,
        NodeWithDegree, ParseResult, TraverseDir, TraverseNode, TraverseResult,
    },
};

// Retry window for a connection blocked by another writer, shared by every
// connection this store opens (including two separate graphlite
// processes pointed at the same project database)
const BUSY_TIMEOUT_SECS: u64 = 30;
const TRAVERSE_NODE_LIMIT: usize = 250;
const TRAVERSE_EDGE_LIMIT: usize = 500;

/// Checks for a regular file without following symlinks.
fn regular_file_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => bail!(
            "refusing database path {}: expected a regular file",
            path.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("checking database path {}", path.display()))
        }
    }
}

fn check_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        regular_file_exists(Path::new(&sidecar))?;
    }
    Ok(())
}

pub struct GraphStore {
    db: Database,
    read_conn: Connection,
    write_conn: Mutex<Connection>,
}

impl GraphStore {
    /// Opens or initializes a graph database for indexing.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::config::create_private_dir_all(parent)?;
        }
        check_sidecars(path)?;

        // Reserving new files privately before SQLite creates any sidecars
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => (),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                regular_file_exists(path)?;
            }
            Err(error) => return Err(error.into()),
        }
        let db = Builder::new_local(path)
            .flags(OpenFlags::SQLITE_OPEN_READ_WRITE)
            .build()
            .await?;
        let write_conn = db.connect()?;
        Self::configure_conn(&write_conn).await?;

        // Checking compatibility before changing persistent SQLite settings
        migrations::run(&write_conn).await?;

        // Enabling WAL so reads (queries) proceed concurrently with an indexing
        // write; synchronous=normal shortens each write's lock window under WAL.
        // journal_mode returns a row (the resulting mode), so query rather than execute.
        write_conn.query("pragma journal_mode = wal", ()).await?;
        write_conn
            .execute("pragma synchronous = normal", ())
            .await?;
        let read_conn = db.connect()?;
        Self::configure_conn(&read_conn).await?;

        Ok(Self {
            db,
            read_conn,
            write_conn: Mutex::new(write_conn),
        })
    }

    /// Opens an existing graph for queries without initializing or migrating it.
    pub(crate) async fn open_read_only(path: &Path) -> Result<Option<Self>> {
        if !regular_file_exists(path)? {
            return Ok(None);
        }
        check_sidecars(path)?;
        let db = Builder::new_local(path)
            .flags(OpenFlags::SQLITE_OPEN_READ_ONLY)
            .build()
            .await?;
        let read_conn = db.connect()?;
        Self::configure_conn(&read_conn).await?;
        let tx = read_conn.transaction().await?;
        if !migrations::is_initialized(&tx).await? {
            bail!(
                "graph database is not initialized; run graphlite tool index or use a fresh --db-dir"
            );
        }
        tx.commit().await?;

        Ok(Some(Self {
            db,
            write_conn: Mutex::new(read_conn.clone()),
            read_conn,
        }))
    }

    async fn configure_conn(conn: &Connection) -> Result<()> {
        // Waiting while another process holds the write lock to avoid a transient failure
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        conn.execute("pragma foreign_keys = on", ()).await?;
        Ok(())
    }

    /// Opens an isolated deferred transaction for multi-query reads.
    async fn read_transaction(&self) -> Result<libsql::Transaction> {
        let conn = self.db.connect()?;
        Self::configure_conn(&conn).await?;
        Ok(conn
            .transaction_with_behavior(libsql::TransactionBehavior::Deferred)
            .await?)
    }

    /// Replaces all nodes, edges, and call sites for `rel_path` with the parsed result.
    ///
    /// Runs inside a single transaction for atomicity. The unique FQN constraint
    /// deduplicates nodes; cascade-delete on nodes propagates to their edges.
    pub async fn index_file(
        &self,
        rel_path: &str,
        language: Language,
        mtime: i64,
        result: ParseResult,
    ) -> Result<()> {
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;

        // Removing stale data for this file before reinserting
        tx.execute(
            "delete from nodes where file = ?",
            libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
        )
        .await?;
        tx.execute(
            "delete from files where path = ?",
            libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
        )
        .await?;

        // Inserting nodes; building fqn -> id map for subsequent edge insertion
        let mut fqn_to_id: HashMap<String, i64> = HashMap::new();
        for node in result.nodes {
            // Skipping duplicate FQNs within one file; the unique index would
            // otherwise abort the whole transaction (e.g. Go `var _` idioms)
            if fqn_to_id.contains_key(&node.fqn) {
                continue;
            }
            let mut rows = tx
                .query(
                    "insert into nodes (kind, name, fqn, file, line, col, language)
                     values (?, ?, ?, ?, ?, ?, ?)
                     returning id",
                    libsql::params_from_iter(vec![
                        Value::Text(node.kind.to_string()),
                        Value::Text(node.name),
                        Value::Text(node.fqn.clone()),
                        Value::Text(rel_path.to_owned()),
                        Value::Integer(node.line as i64),
                        Value::Integer(node.col as i64),
                        Value::Text(language.to_string()),
                    ]),
                )
                .await?;
            if let Some(row) = rows.next().await? {
                let id: i64 = row.get(0)?;
                fqn_to_id.insert(node.fqn, id);
            }
        }

        // Inserting edges; skipping any whose from_fqn could not be resolved to an id
        for edge in result.edges {
            let Some(&from_id) = fqn_to_id.get(&edge.from_fqn) else {
                continue;
            };
            tx.execute(
                "insert into edges (from_id, to_fqn, kind)
                 values (?, ?, ?)",
                libsql::params_from_iter(vec![
                    Value::Integer(from_id),
                    Value::Text(edge.to_fqn),
                    Value::Text(edge.kind.to_string()),
                ]),
            )
            .await?;
        }

        // Persisting call sites with their database caller identifiers
        for (caller_fqn, raw_callee) in result.call_sites {
            let Some(&caller_id) = fqn_to_id.get(&caller_fqn) else {
                continue;
            };
            tx.execute(
                "insert into call_sites (caller_id, raw_callee) values (?, ?)",
                libsql::params_from_iter(vec![Value::Integer(caller_id), Value::Text(raw_callee)]),
            )
            .await?;
        }

        // Recording the file's index state
        tx.execute(
            "insert or replace into files (path, language, mtime)
             values (?, ?, ?)",
            libsql::params_from_iter([
                Value::Text(rel_path.to_owned()),
                Value::Text(language.to_string()),
                Value::Integer(mtime),
            ]),
        )
        .await?;
        Self::invalidate_calls(&tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes all indexed data for a source file.
    pub async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        tx.execute(
            "delete from nodes where file = ?",
            libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
        )
        .await?;
        tx.execute(
            "delete from files where path = ?",
            libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
        )
        .await?;
        Self::invalidate_calls(&tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Finds nodes whose name starts with `prefix`.
    ///
    /// Optional `language` and `kind` filters narrow the result. File nodes (kind=file) are
    /// excluded unless explicitly requested via kind="file".
    pub async fn find_nodes(
        &self,
        prefix: &str,
        language: Option<Language>,
        kind: Option<NodeKind>,
        limit: i64,
    ) -> Result<Vec<Node>> {
        let conn = &self.read_conn;
        let mut clauses = vec!["name >= ?"];
        let mut params = vec![Value::Text(prefix.to_owned())];
        if let Some(upper) = prefix_upper_bound(prefix) {
            clauses.push("name < ?");
            params.push(Value::Text(upper));
        }

        // Hiding file nodes from general queries unless explicitly requested
        if kind.map(|k| k != NodeKind::File).unwrap_or(true) {
            clauses.push("kind != 'file'");
        }
        if let Some(lang) = language {
            clauses.push("language = ?");
            params.push(Value::Text(lang.to_string()));
        }
        if let Some(k) = kind {
            clauses.push("kind = ?");
            params.push(Value::Text(k.to_string()));
        }
        params.push(Value::Integer(limit));

        let where_clause = format!("where {}", clauses.join(" and "));
        let sql = format!(
            "select id, kind, fqn, line
             from nodes {where_clause}
             order by name, fqn limit ?"
        );

        let mut rows = conn.query(&sql, libsql::params_from_iter(params)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(parse_node_row(&row)?);
        }
        Ok(out)
    }

    /// Returns all nodes in a given source file, ordered by line.
    pub async fn file_symbols(&self, file: &str) -> Result<Vec<Node>> {
        let conn = &self.read_conn;
        let mut rows = conn
            .query(
                "select id, kind, fqn, line
                 from nodes where file = ? and kind != 'file' order by line",
                libsql::params_from_iter([Value::Text(file.to_owned())]),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(parse_node_row(&row)?);
        }
        Ok(out)
    }

    /// Returns a bounded list of edges pointing to `fqn` (callers and importers).
    pub async fn callers(&self, fqn: &str) -> Result<EdgeList<EdgeWithNode>> {
        Self::incoming_edges(&self.read_conn, fqn, None).await
    }

    /// Returns a bounded list of outgoing edges from the node with the given FQN.
    pub async fn callees(&self, fqn: &str) -> Result<EdgeList<(String, EdgeKind)>> {
        Self::outgoing_edges(&self.read_conn, fqn, None).await
    }

    /// Returns immediate in/out neighbors from the same graph snapshot.
    pub async fn neighbors(&self, fqn: &str, kind: Option<EdgeKind>) -> Result<Neighbors> {
        let tx = self.read_transaction().await?;
        Ok(Neighbors {
            outgoing: Self::outgoing_edges(&tx, fqn, kind).await?,
            incoming: Self::incoming_edges(&tx, fqn, kind).await?,
        })
    }

    async fn incoming_edges(
        conn: &Connection,
        fqn: &str,
        kind: Option<EdgeKind>,
    ) -> Result<EdgeList<EdgeWithNode>> {
        read_edge_list(
            conn,
            "select n.id, n.kind, n.fqn, n.line, e.kind
             from edges e join nodes n on n.id = e.from_id
             where e.to_fqn = ?1 and (?2 is null or e.kind = ?2)
             order by n.file, n.line, n.fqn, e.kind limit ?3",
            fqn,
            kind,
            |row| {
                Ok(EdgeWithNode {
                    from_node: parse_node_row(row)?,
                    kind: parse_edge_kind(&row.get::<String>(4)?)?,
                })
            },
        )
        .await
    }

    async fn outgoing_edges(
        conn: &Connection,
        fqn: &str,
        kind: Option<EdgeKind>,
    ) -> Result<EdgeList<(String, EdgeKind)>> {
        read_edge_list(
            conn,
            "select e.to_fqn, e.kind
             from edges e join nodes n on n.id = e.from_id
             where n.fqn = ?1 and (?2 is null or e.kind = ?2)
             order by e.kind, e.to_fqn limit ?3",
            fqn,
            kind,
            |row| Ok((row.get(0)?, parse_edge_kind(&row.get::<String>(1)?)?)),
        )
        .await
    }

    /// Runs BFS from the node with FQN `start_fqn`, up to `max_depth` hops.
    ///
    /// `direction` controls which edges are followed. Depth is capped at 5.
    pub async fn traverse(
        &self,
        start_fqn: &str,
        direction: TraverseDir,
        max_depth: u32,
    ) -> Result<TraverseResult> {
        let tx = self.read_transaction().await?;
        let Some(start) = get_node_by_fqn(&tx, start_fqn).await? else {
            return Ok(TraverseResult::default());
        };
        let mut visited = HashSet::from([start.id]);
        let mut seen_edges = HashSet::new();
        let mut result = TraverseResult {
            nodes: vec![TraverseNode {
                node: start,
                depth: 0,
            }],
            ..Default::default()
        };

        // Using discovery order as the BFS queue, with no second copy of each FQN
        let mut index = 0;
        while let Some(current) = result.nodes.get(index) {
            let (id, depth) = (current.node.id, current.depth);
            if depth >= max_depth.min(5) {
                break;
            }
            for outgoing in [true, false] {
                let mut rows = if outgoing && direction != TraverseDir::In {
                    // Leaving the target nullable so raw import paths survive traversal
                    tx.query(
                        "select distinct n.id, n.kind, e.to_fqn, n.line, e.kind
                         from edges e left join nodes n on n.fqn = e.to_fqn
                         where e.from_id = ? order by e.to_fqn, e.kind",
                        libsql::params![id],
                    )
                    .await?
                } else if !outgoing && direction != TraverseDir::Out {
                    tx.query(
                        "select distinct n.id, n.kind, n.fqn, n.line, e.kind
                         from edges e join nodes n on n.id = e.from_id
                         where e.to_fqn = ? order by n.fqn, e.kind",
                        libsql::params![result.nodes[index].node.fqn.as_str()],
                    )
                    .await?
                } else {
                    continue;
                };
                while let Some(row) = rows.next().await? {
                    let neighbor: Option<i64> = row.get(0)?;
                    let kind = parse_edge_kind(&row.get::<String>(4)?)?;
                    // Keeping the first encounter when both endpoints report the same edge
                    if let Some(other) = neighbor {
                        let edge = if outgoing {
                            (id, other, kind)
                        } else {
                            (other, id, kind)
                        };
                        if !seen_edges.insert(edge) {
                            continue;
                        }
                    }
                    let discover = neighbor.is_some_and(|other| visited.insert(other));
                    if result.edges.len() == TRAVERSE_EDGE_LIMIT
                        || (discover && result.nodes.len() == TRAVERSE_NODE_LIMIT)
                    {
                        result.truncated = true;
                        return Ok(result);
                    }

                    let fqn = result.nodes[index].node.fqn.clone();
                    let other = if discover {
                        let node = parse_node_row(&row)?;
                        let other = node.fqn.clone();
                        result.nodes.push(TraverseNode {
                            node,
                            depth: depth + 1,
                        });
                        other
                    } else {
                        row.get(2)?
                    };
                    result.edges.push(if outgoing {
                        (fqn, other, kind)
                    } else {
                        (other, fqn, kind)
                    });
                }
            }
            index += 1;
        }
        Ok(result)
    }

    /// Returns the top `top_n` nodes ordered by total edge degree (in + out).
    pub async fn hubs(&self, top_n: i64) -> Result<Vec<NodeWithDegree>> {
        let conn = &self.read_conn;
        let mut rows = conn
            .query(
                "select n.id, n.kind, n.fqn, n.line,
                        (select count(*) from edges where from_id = n.id) as out_deg,
                        (select count(*) from edges where to_fqn = n.fqn) as in_deg
                 from nodes n
                 where n.kind != 'file'
                 order by (out_deg + in_deg) desc, n.fqn
                 limit ?",
                libsql::params_from_iter([Value::Integer(top_n)]),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = parse_node_row(&row)?;
            let out_degree: i64 = row.get(4)?;
            let in_degree: i64 = row.get(5)?;
            out.push(NodeWithDegree {
                node,
                out_degree,
                in_degree,
            });
        }
        Ok(out)
    }

    /// Returns aggregate statistics for the code graph.
    pub async fn stats(&self) -> Result<GraphStats> {
        let tx = self.read_transaction().await?;
        let conn = &tx;

        let total_nodes = count(conn, "select count(*) from nodes").await?;
        let total_edges = count(conn, "select count(*) from edges").await?;
        let total_files = count(conn, "select count(*) from files").await?;

        let mut rows = conn
            .query("select language, count(*) from nodes group by language", ())
            .await?;
        let mut nodes_by_language = BTreeMap::new();
        while let Some(row) = rows.next().await? {
            let lang: String = row.get(0)?;
            let cnt: i64 = row.get(1)?;
            nodes_by_language.insert(lang, cnt);
        }

        let mut rows = conn
            .query(
                "select kind, count(*) from nodes where kind != 'file' group by kind",
                (),
            )
            .await?;
        let mut nodes_by_kind = BTreeMap::new();
        while let Some(row) = rows.next().await? {
            let kind: String = row.get(0)?;
            let cnt: i64 = row.get(1)?;
            nodes_by_kind.insert(kind, cnt);
        }

        Ok(GraphStats {
            calls_current: Self::calls_current(conn).await?,
            total_nodes,
            total_edges,
            total_files,
            nodes_by_language,
            nodes_by_kind,
        })
    }

    /// Returns one startup snapshot of indexed paths and mtimes.
    pub async fn indexed_file_mtimes(&self) -> Result<HashMap<String, i64>> {
        let conn = &self.read_conn;
        let mut rows = conn.query("select path, mtime from files", ()).await?;
        let mut mtimes = HashMap::new();
        while let Some(row) = rows.next().await? {
            mtimes.insert(row.get(0)?, row.get(1)?);
        }
        Ok(mtimes)
    }

    /// Loads indexed mtimes only for the given files and directory subtrees.
    pub(crate) async fn scoped_file_mtimes<'a>(
        &self,
        scopes: impl Iterator<Item = &'a str>,
    ) -> Result<HashMap<String, i64>> {
        let tx = self.read_transaction().await?;
        let query = tx
            .prepare(
                "select path, mtime from files
             where path = ?1 or (path >= ?2 and path < ?3)",
            )
            .await?;
        let mut mtimes = HashMap::new();
        for scope in scopes {
            query.reset();
            // Bounding literal descendants with the byte immediately after '/' in binary order
            let mut rows = query
                .query(libsql::params![
                    scope,
                    format!("{scope}/"),
                    format!("{scope}0")
                ])
                .await?;
            while let Some(row) = rows.next().await? {
                mtimes.insert(row.get(0)?, row.get(1)?);
            }
        }
        Ok(mtimes)
    }

    async fn calls_current(conn: &Connection) -> Result<bool> {
        Ok(conn
            .query("select 1 from meta where key = 'calls_current'", ())
            .await?
            .next()
            .await?
            .is_some())
    }

    async fn invalidate_calls(tx: &libsql::Transaction) -> Result<()> {
        tx.execute("delete from meta where key = 'calls_current'", ())
            .await?;
        Ok(())
    }

    /// Builds a language-scoped map of short symbol name to all FQNs with that name.
    async fn name_index(
        conn: &Connection,
    ) -> Result<HashMap<Language, HashMap<String, Vec<String>>>> {
        let mut rows = conn
            .query(
                "select language, name, fqn from nodes where kind != 'file'",
                (),
            )
            .await?;
        let mut map: HashMap<Language, HashMap<String, Vec<String>>> = HashMap::new();
        while let Some(row) = rows.next().await? {
            let lang_str: String = row.get(0)?;
            let Ok(language) = lang_str.parse::<Language>() else {
                tracing::warn!(language = %lang_str, "unknown language stored in name index; skipping");
                continue;
            };
            let name: String = row.get(1)?;
            let fqn: String = row.get(2)?;
            map.entry(language)
                .or_default()
                .entry(name)
                .or_default()
                .push(fqn);
        }
        Ok(map)
    }

    /// Returns persisted call sites with caller identity and language.
    async fn persisted_call_sites(conn: &Connection) -> Result<libsql::Rows> {
        Ok(conn
            .query(
                "select c.caller_id, n.fqn, c.raw_callee, n.language
             from call_sites c join nodes n on n.id = c.caller_id",
                (),
            )
            .await?)
    }

    /// Rebuilds stale call edges from one transaction snapshot.
    pub(crate) async fn rebuild_calls(
        &self,
        force: bool,
        resolve: impl Fn(&str, &str, &HashMap<String, Vec<String>>) -> Option<String>,
    ) -> Result<()> {
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        // Treating a missing marker as stale also repairs databases from older binaries
        if !force && Self::calls_current(&tx).await? {
            return Ok(());
        }

        // Resolving each site against the same global name index without buffering the sites
        let names = Self::name_index(&tx).await?;
        let mut sites = Self::persisted_call_sites(&tx).await?;
        let mut edges = HashSet::new();
        while let Some(row) = sites.next().await? {
            let language: String = row.get(3)?;
            let Ok(language) = language.parse::<Language>() else {
                tracing::warn!(%language, "unknown language stored for call site; skipping");
                continue;
            };
            if let Some(symbols) = names.get(&language)
                && let Some(target) =
                    resolve(&row.get::<String>(2)?, &row.get::<String>(1)?, symbols)
            {
                edges.insert((row.get::<i64>(0)?, target));
            }
        }
        drop(sites);

        // Replacing derived edges and recording freshness in the same commit
        tx.execute("delete from edges where kind = 'calls'", ())
            .await?;
        let insert = tx
            .prepare("insert into edges (from_id, to_fqn, kind) values (?, ?, 'calls')")
            .await?;
        for (caller_id, target) in &edges {
            // Resetting the libsql statement so the next bind replaces its previous values
            insert.reset();
            insert
                .execute(libsql::params![*caller_id, target.as_str()])
                .await?;
        }
        tx.execute(
            "insert or replace into meta (key, value) values ('calls_current', '1')",
            (),
        )
        .await?;
        tx.commit().await?;
        tracing::info!(resolved = edges.len(), "call-graph resolution complete");
        Ok(())
    }
}

async fn count(conn: &libsql::Connection, sql: &str) -> Result<i64> {
    let mut rows = conn.query(sql, ()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow!("count query returned no rows: {sql}"))?;
    match row.get_value(0)? {
        Value::Integer(value) => Ok(value),
        value => Err(anyhow!(
            "count query returned non-integer value {value:?}: {sql}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use libsql::Builder;
    use tempfile::{NamedTempFile, TempDir};

    use super::{GraphStore, TRAVERSE_EDGE_LIMIT, count, migrations};
    use crate::db::{
        EdgeKind, Language, NodeKind, ParseResult, ParsedEdge, ParsedNode, TraverseDir,
    };

    async fn new_store() -> (GraphStore, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = GraphStore::open(&dir.path().join("test.db")).await.unwrap();
        (store, dir)
    }

    #[tokio::test]
    async fn concurrent_open_is_schema_safe() {
        let file = NamedTempFile::new().unwrap();
        let first = GraphStore::open(file.path());
        let second = GraphStore::open(file.path());
        let (first, second) = tokio::join!(first, second);
        first.unwrap();
        second.unwrap();
    }

    #[tokio::test]
    async fn current_database_opens_while_a_write_is_pending() {
        let (store, dir) = new_store().await;
        let conn = store.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await
            .unwrap();
        tx.execute(
            "insert into files (path, language, mtime) values ('src/lib.rs', 'rust', 123)",
            (),
        )
        .await
        .unwrap();

        // Keeping SQLite's blocking busy wait off the test runtime thread
        let path = dir.path().join("test.db");
        let mut reader = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current()
                .block_on(async { GraphStore::open(&path).await?.stats().await })
        });
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(2), &mut reader).await;
        tx.rollback().await.unwrap();
        if snapshot.is_err() {
            reader.await.unwrap().unwrap();
        }
        assert_eq!(
            snapshot
                .expect("opening a current database waited for the writer")
                .unwrap()
                .unwrap()
                .total_files,
            0
        );
    }

    #[tokio::test]
    async fn opens_new_storage_privately_and_preserves_existing_modes() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let root = TempDir::new().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let path = root.path().join("new/data/graph.db");
        let store = GraphStore::open(&path).await.unwrap();
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(root.path()), 0o755);
        assert_eq!(mode(&root.path().join("new")), 0o700);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        for file in [
            &path,
            &path.with_extension("db-wal"),
            &path.with_extension("db-shm"),
        ] {
            assert_eq!(mode(file), 0o600, "{}", file.display());
        }
        assert!(GraphStore::open_read_only(&path).await.unwrap().is_some());
        drop(store);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let _reopened = GraphStore::open(&path).await.unwrap();
        assert_eq!(mode(&path), 0o640);
    }

    #[tokio::test]
    async fn rejects_symlink_and_special_database_paths() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.db");
        std::os::unix::fs::symlink(dir.path().join("absent"), &path).unwrap();
        assert!(GraphStore::open(&path).await.is_err());
        assert!(GraphStore::open_read_only(&path).await.is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(path.with_extension("db-journal")).unwrap();
        assert!(GraphStore::open(&path).await.is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn preflight_does_not_modify_database_on_queries_or_rejection() {
        for (version, bad_layout, expected_error) in [
            (1, false, None),
            (
                2,
                false,
                Some("unsupported graph database schema version 2"),
            ),
            (1, true, Some("incompatible graph database layout (nodes)")),
            (
                7,
                false,
                Some("unsupported graph database schema version 7"),
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("graph.db");
            {
                let db = Builder::new_local(&path).build().await.unwrap();
                let conn = db.connect().unwrap();
                migrations::run(&conn).await.unwrap();
                if bad_layout {
                    conn.execute(
                        "alter table nodes add column content text not null default ''",
                        (),
                    )
                    .await
                    .unwrap();
                }
                conn.execute(&format!("pragma user_version = {version}"), ())
                    .await
                    .unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let opened = GraphStore::open_read_only(&path).await;
            if let Some(expected) = expected_error {
                let error = opened.err().expect("read-only open should fail");
                assert!(error.to_string().contains(expected), "{error:#}");
                let error = GraphStore::open(&path)
                    .await
                    .err()
                    .expect("write open should fail");
                assert!(error.to_string().contains(expected), "{error:#}");
            } else {
                let store = opened.unwrap().unwrap();
                assert_eq!(store.stats().await.unwrap().total_files, 0);
                assert!(store.delete_file("untouched.rs").await.is_err());
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(!path.with_extension("db-wal").exists());
        }
    }

    fn sample_result() -> ParseResult {
        ParseResult {
            nodes: vec![
                ParsedNode {
                    kind: NodeKind::File,
                    name: "lib".into(),
                    fqn: "src/lib.rs".into(),
                    line: 0,
                    col: 0,
                },
                ParsedNode {
                    kind: NodeKind::Struct,
                    name: "Foo".into(),
                    fqn: "src/lib.rs::Foo".into(),
                    line: 1,
                    col: 0,
                },
                ParsedNode {
                    kind: NodeKind::Method,
                    name: "new".into(),
                    fqn: "src/lib.rs::Foo::new".into(),
                    line: 2,
                    col: 0,
                },
            ],
            edges: vec![
                ParsedEdge {
                    from_fqn: "src/lib.rs".into(),
                    to_fqn: "src/lib.rs::Foo".into(),
                    kind: EdgeKind::Contains,
                },
                ParsedEdge {
                    from_fqn: "src/lib.rs::Foo".into(),
                    to_fqn: "src/lib.rs::Foo::new".into(),
                    kind: EdgeKind::Contains,
                },
            ],
            call_sites: vec![("src/lib.rs::Foo::new".into(), "Foo".into())],
        }
    }

    async fn sample_store() -> (GraphStore, TempDir) {
        let (store, dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        (store, dir)
    }

    #[tokio::test]
    async fn file_symbols_excludes_file_node() {
        let (store, _dir) = sample_store().await;
        let nodes = store.file_symbols("src/lib.rs").await.unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|n| n.kind != NodeKind::File));
    }

    #[tokio::test]
    async fn file_symbols_ordered_by_line() {
        let (store, _dir) = sample_store().await;
        let nodes = store.file_symbols("src/lib.rs").await.unwrap();
        assert!(nodes.windows(2).all(|w| w[0].line <= w[1].line));
    }

    #[tokio::test]
    async fn file_symbols_empty_for_unknown_file() {
        let (store, _dir) = new_store().await;
        assert!(store.file_symbols("no/such.rs").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn find_nodes_prefix_matches() {
        let (store, _dir) = sample_store().await;
        let results = store.find_nodes("Fo", None, None, 10).await.unwrap();
        assert!(results.iter().any(|n| n.fqn == "src/lib.rs::Foo"));
    }

    #[tokio::test]
    async fn find_nodes_prefix_is_case_sensitive_and_literal() {
        let (store, _dir) = new_store().await;
        for (path, name) in [
            ("src/a.rs", "A_b%"),
            ("src/b.rs", "a_b%"),
            ("src/c.rs", "Axb%"),
            ("src/d.rs", "Élan"),
            ("src/e.rs", "élan"),
            ("src/f.rs", "\u{d7ff}before_gap"),
            ("src/g.rs", "\u{e000}after_gap"),
            ("src/h.rs", "a\u{10ffff}suffix"),
            ("src/i.rs", "b_after_carry"),
            ("src/j.rs", "\u{10ffff}suffix"),
        ] {
            store
                .index_file(
                    path,
                    Language::Rust,
                    1,
                    ParseResult {
                        nodes: vec![ParsedNode {
                            kind: NodeKind::Fn,
                            name: name.into(),
                            fqn: format!("{path}::{name}"),
                            line: 1,
                            col: 0,
                        }],
                        edges: vec![],
                        call_sites: vec![],
                    },
                )
                .await
                .unwrap();
        }
        for (prefix, expected) in [
            ("A_b%", "src/a.rs::A_b%"),
            ("a_b", "src/b.rs::a_b%"),
            ("É", "src/d.rs::Élan"),
            ("\u{d7ff}", "src/f.rs::\u{d7ff}before_gap"),
            ("a\u{10ffff}", "src/h.rs::a\u{10ffff}suffix"),
            ("\u{10ffff}", "src/j.rs::\u{10ffff}suffix"),
        ] {
            let found = store.find_nodes(prefix, None, None, 10).await.unwrap();
            assert_eq!(found.len(), 1, "prefix {prefix:?}");
            assert_eq!(found[0].fqn, expected);
        }
    }

    #[tokio::test]
    async fn find_nodes_no_match_returns_empty() {
        let (store, _dir) = sample_store().await;
        assert!(
            store
                .find_nodes("Zzz", None, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn find_nodes_kind_filter() {
        let (store, _dir) = sample_store().await;
        let results = store
            .find_nodes("", None, Some(NodeKind::Struct), 10)
            .await
            .unwrap();
        assert!(results.iter().all(|n| n.kind == NodeKind::Struct));
        assert!(results.iter().any(|n| n.fqn == "src/lib.rs::Foo"));
    }

    #[tokio::test]
    async fn find_nodes_language_filter_excludes_other_langs() {
        let (store, _dir) = sample_store().await;
        assert!(
            store
                .find_nodes("Foo", Some(Language::Go), None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn find_nodes_respects_limit() {
        let (store, _dir) = sample_store().await;
        let results = store.find_nodes("", None, None, 1).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn callers_finds_parent_container() {
        let (store, _dir) = sample_store().await;
        let callers = store.callers("src/lib.rs::Foo::new").await.unwrap();
        assert!(
            callers
                .rows
                .iter()
                .any(|c| c.from_node.fqn == "src/lib.rs::Foo")
        );
    }

    #[tokio::test]
    async fn callers_empty_for_unreferenced_node() {
        let (store, _dir) = sample_store().await;
        assert!(store.callers("src/lib.rs").await.unwrap().rows.is_empty());
    }

    #[tokio::test]
    async fn callees_lists_outgoing_edges() {
        let (store, _dir) = sample_store().await;
        let callees = store.callees("src/lib.rs::Foo").await.unwrap();
        assert!(
            callees
                .rows
                .iter()
                .any(|(fqn, _)| fqn == "src/lib.rs::Foo::new")
        );
    }

    #[tokio::test]
    async fn stored_unknown_edge_kind_is_rejected() {
        let (store, _dir) = sample_store().await;
        store
            .write_conn
            .lock()
            .await
            .execute("update edges set kind = 'invalid'", ())
            .await
            .unwrap();

        // Checking every edge reader against the corrupted stored kind
        for error in [
            store.callers("src/lib.rs::Foo::new").await.unwrap_err(),
            store.callees("src/lib.rs::Foo").await.unwrap_err(),
            store.neighbors("src/lib.rs", None).await.unwrap_err(),
            store
                .neighbors("src/lib.rs::Foo::new", None)
                .await
                .unwrap_err(),
            store
                .traverse("src/lib.rs", TraverseDir::Out, 1)
                .await
                .unwrap_err(),
            store
                .traverse("src/lib.rs::Foo::new", TraverseDir::In, 1)
                .await
                .unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(message.contains("unknown edge kind"), "{message}");
            assert!(message.contains("invalid"), "{message}");
        }
    }

    #[tokio::test]
    async fn neighbors_outgoing() {
        let (store, _dir) = sample_store().await;
        let n = store.neighbors("src/lib.rs::Foo", None).await.unwrap();
        assert!(
            n.outgoing
                .rows
                .iter()
                .any(|(fqn, _)| fqn == "src/lib.rs::Foo::new")
        );
    }

    #[tokio::test]
    async fn neighbors_incoming() {
        let (store, _dir) = sample_store().await;
        let n = store.neighbors("src/lib.rs::Foo::new", None).await.unwrap();
        assert!(
            n.incoming
                .rows
                .iter()
                .any(|edge| edge.from_node.fqn == "src/lib.rs::Foo")
        );
    }

    #[tokio::test]
    async fn neighbors_kind_filter_excludes_mismatched() {
        let (store, _dir) = sample_store().await;
        let n = store
            .neighbors("src/lib.rs::Foo", Some(EdgeKind::Imports))
            .await
            .unwrap();
        assert!(n.outgoing.rows.is_empty());
        assert!(n.incoming.rows.is_empty());
    }

    #[tokio::test]
    async fn traverse_out_reaches_descendants() {
        let (store, _dir) = sample_store().await;
        let result = store
            .traverse("src/lib.rs", TraverseDir::Out, 2)
            .await
            .unwrap();
        let fqns: Vec<_> = result.nodes.iter().map(|n| n.node.fqn.as_str()).collect();
        assert!(fqns.contains(&"src/lib.rs"));
        assert!(fqns.contains(&"src/lib.rs::Foo"));
        assert!(fqns.contains(&"src/lib.rs::Foo::new"));
    }

    #[tokio::test]
    async fn traverse_in_reaches_ancestors() {
        let (store, _dir) = sample_store().await;
        let result = store
            .traverse("src/lib.rs::Foo::new", TraverseDir::In, 2)
            .await
            .unwrap();
        let fqns: Vec<_> = result.nodes.iter().map(|n| n.node.fqn.as_str()).collect();
        assert!(fqns.contains(&"src/lib.rs::Foo"));
        assert!(fqns.contains(&"src/lib.rs"));
    }

    #[tokio::test]
    async fn traverse_both_reports_each_edge_only_once() {
        let (store, _dir) = sample_store().await;
        let fqn = "src/lib.rs::Foo";
        let result = store.traverse(fqn, TraverseDir::Both, 2).await.unwrap();
        assert_eq!(
            result.edges,
            [
                (
                    fqn.into(),
                    "src/lib.rs::Foo::new".into(),
                    EdgeKind::Contains
                ),
                ("src/lib.rs".into(), fqn.into(), EdgeKind::Contains),
            ]
        );
    }

    #[tokio::test]
    async fn traverse_depth_limits_expansion() {
        let (store, _dir) = sample_store().await;
        let result = store
            .traverse("src/lib.rs", TraverseDir::Out, 1)
            .await
            .unwrap();
        let fqns: Vec<_> = result.nodes.iter().map(|n| n.node.fqn.as_str()).collect();
        assert!(fqns.contains(&"src/lib.rs"));
        assert!(fqns.contains(&"src/lib.rs::Foo"));
        // Foo::new is depth 2; should not appear
        assert!(!fqns.contains(&"src/lib.rs::Foo::new"));
    }

    #[tokio::test]
    async fn traverse_edge_budget_counts_unique_edges_including_unresolved_imports() {
        let (store, _dir) = new_store().await;
        let file = "wide.rs";
        for count in [TRAVERSE_EDGE_LIMIT, TRAVERSE_EDGE_LIMIT + 1] {
            let mut parsed = crate::parser::parse_rust("use target000;", file);
            for i in 0..count {
                parsed.edges.push(crate::db::ParsedEdge {
                    from_fqn: file.into(),
                    to_fqn: format!("target{i:03}"),
                    kind: EdgeKind::Imports,
                });
            }
            store
                .index_file(file, Language::Rust, 1, parsed)
                .await
                .unwrap();
            let result = store.traverse(file, TraverseDir::Both, 2).await.unwrap();
            assert_eq!(result.nodes.len(), 1);
            assert_eq!(result.edges.len(), TRAVERSE_EDGE_LIMIT);
            assert_eq!(
                result.edges[0],
                (file.into(), "target000".into(), EdgeKind::Imports)
            );
            assert_eq!(result.truncated, count > TRAVERSE_EDGE_LIMIT);
        }
    }

    #[tokio::test]
    async fn traverse_missing_start_returns_empty() {
        let (store, _dir) = new_store().await;
        let result = store
            .traverse("no::such::node", TraverseDir::Out, 2)
            .await
            .unwrap();
        assert!(result.nodes.is_empty());
        assert!(result.edges.is_empty());
    }

    #[tokio::test]
    async fn scoped_mtimes_include_each_scope_without_matching_sibling_prefixes() {
        let (store, _dir) = new_store().await;
        for (path, mtime) in [("scope_/a.rs", 1), ("scope_0/b.rs", 2), ("other.rs", 3)] {
            store
                .index_file(path, Language::Rust, mtime, ParseResult::default())
                .await
                .unwrap();
        }
        let mtimes = store
            .scoped_file_mtimes(["scope_", "other.rs"].into_iter())
            .await
            .unwrap();
        assert_eq!(mtimes.len(), 2);
        assert_eq!(mtimes.get("scope_/a.rs"), Some(&1));
        assert_eq!(mtimes.get("other.rs"), Some(&3));
    }

    #[tokio::test]
    async fn delete_file_removes_nodes_and_mtime() {
        let (store, _dir) = sample_store().await;
        store.delete_file("src/lib.rs").await.unwrap();
        assert!(store.file_symbols("src/lib.rs").await.unwrap().is_empty());
        assert!(store.indexed_file_mtimes().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn deletions_roll_back_when_file_metadata_delete_fails() {
        let (store, _dir) = sample_store().await;
        store
            .write_conn
            .lock()
            .await
            .execute(
                "create trigger fail_file_delete before delete on files
                 begin select raise(abort, 'blocked file deletion'); end",
                (),
            )
            .await
            .unwrap();

        // Checking rollback after node deletion and its cascades have run
        let error = store.delete_file("src/lib.rs").await.unwrap_err();
        assert!(error.to_string().contains("blocked file deletion"));
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_nodes, 3);
        assert_eq!(stats.total_edges, 2);
        assert_eq!(stats.total_files, 1);
        assert_eq!(
            store.indexed_file_mtimes().await.unwrap().get("src/lib.rs"),
            Some(&1)
        );
        assert_eq!(
            count(&store.read_conn, "select count(*) from call_sites")
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn colliding_declarations_keep_separate_parents_and_calls_after_reopen() {
        let (store, dir) = new_store().await;
        let rust = r#"
            struct S;
            fn byte() -> S { S }
            fn word() -> S { S }
            impl From<u8> for S { fn from(_: u8) -> Self { byte() } }
            impl From<u16> for S { fn from(_: u16) -> Self { word() } }
        "#;
        let go = r#"package example
            func First() {}
            func Second() {}
            func init() { First() }
            func init() { Second() }
        "#;
        for (file, language, source) in [("a.rs", Language::Rust, rust), ("b.go", Language::Go, go)]
        {
            let result = crate::parser::parse_file(source, file, language);
            store.index_file(file, language, 1, result).await.unwrap();
        }
        drop(store);

        // Rebuilding from persisted sites without access to either syntax tree
        let store = GraphStore::open(&dir.path().join("test.db")).await.unwrap();
        crate::indexer::resolve_call_graph(&store, false)
            .await
            .unwrap();
        for (parent, caller, target) in [
            ("a.rs::S", "a.rs::S::From<u8>::from", "a.rs::byte"),
            ("a.rs::S", "a.rs::S::From<u16>::from", "a.rs::word"),
            ("b.go", "b.go::init#1", "b.go::First"),
            ("b.go", "b.go::init#2", "b.go::Second"),
        ] {
            let incoming = store.callers(caller).await.unwrap().rows;
            assert_eq!(incoming.len(), 1, "{caller}");
            assert_eq!(incoming[0].kind, EdgeKind::Contains);
            assert_eq!(incoming[0].from_node.fqn, parent);
            assert_eq!(
                store.callees(caller).await.unwrap().rows,
                vec![(target.to_owned(), EdgeKind::Calls)],
                "{caller}"
            );
        }
    }

    #[tokio::test]
    async fn call_sites_persist_cascade_and_reindex() {
        let (store, _dir) = sample_store().await;
        let mut sites = GraphStore::persisted_call_sites(&store.read_conn)
            .await
            .unwrap();
        let site = sites.next().await.unwrap().unwrap();
        assert_eq!(site.get::<String>(1).unwrap(), "src/lib.rs::Foo::new");
        assert_eq!(site.get::<String>(2).unwrap(), "Foo");
        assert_eq!(site.get::<String>(3).unwrap(), "rust");
        assert!(sites.next().await.unwrap().is_none());

        let mut updated = sample_result();
        updated.call_sites = vec![("src/lib.rs::Foo::new".into(), "new".into())];
        store
            .index_file("src/lib.rs", Language::Rust, 2, updated)
            .await
            .unwrap();
        let mut sites = GraphStore::persisted_call_sites(&store.read_conn)
            .await
            .unwrap();
        let site = sites.next().await.unwrap().unwrap();
        assert_eq!(site.get::<String>(2).unwrap(), "new");
        assert!(sites.next().await.unwrap().is_none());

        store.delete_file("src/lib.rs").await.unwrap();
        assert!(
            GraphStore::persisted_call_sites(&store.read_conn)
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn reindex_replaces_stale_nodes() {
        let (store, _dir) = sample_store().await;

        let updated = ParseResult {
            nodes: vec![
                ParsedNode {
                    kind: NodeKind::File,
                    name: "lib".into(),
                    fqn: "src/lib.rs".into(),
                    line: 0,
                    col: 0,
                },
                ParsedNode {
                    kind: NodeKind::Fn,
                    name: "bar".into(),
                    fqn: "src/lib.rs::bar".into(),
                    line: 1,
                    col: 0,
                },
            ],
            edges: vec![ParsedEdge {
                from_fqn: "src/lib.rs".into(),
                to_fqn: "src/lib.rs::bar".into(),
                kind: EdgeKind::Contains,
            }],
            call_sites: vec![],
        };
        store
            .index_file("src/lib.rs", Language::Rust, 2, updated)
            .await
            .unwrap();

        let nodes = store.file_symbols("src/lib.rs").await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].fqn, "src/lib.rs::bar");
        let mtimes = store.indexed_file_mtimes().await.unwrap();
        assert_eq!(mtimes.get("src/lib.rs"), Some(&2));
    }

    #[tokio::test]
    async fn hubs_ordered_by_degree_descending() {
        let (store, _dir) = sample_store().await;
        let hubs = store.hubs(10).await.unwrap();
        assert!(!hubs.is_empty());
        assert!(
            hubs.windows(2)
                .all(|w| { w[0].out_degree + w[0].in_degree >= w[1].out_degree + w[1].in_degree })
        );
    }

    #[tokio::test]
    async fn stats_counts_match_indexed_data() {
        let (store, _dir) = sample_store().await;
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_files, 1);
        assert_eq!(stats.total_nodes, 3); // file node + Foo + new
        assert_eq!(stats.total_edges, 2);
        assert_eq!(stats.nodes_by_language.get("rust"), Some(&3));
        assert_eq!(stats.nodes_by_kind.get("struct"), Some(&1));
        assert_eq!(stats.nodes_by_kind.get("method"), Some(&1));
    }

    #[tokio::test]
    async fn stats_empty_when_no_data() {
        let (store, _dir) = new_store().await;
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.total_nodes, 0);
        assert_eq!(stats.total_edges, 0);
        assert!(stats.nodes_by_language.is_empty());
        assert!(stats.nodes_by_kind.is_empty());
    }

    #[tokio::test]
    async fn count_rejects_missing_rows_and_invalid_columns() {
        let (store, _dir) = new_store().await;
        assert_eq!(count(&store.read_conn, "select 0").await.unwrap(), 0);
        for sql in ["select 1 where 0", "select 'not a count'", "select null"] {
            assert!(count(&store.read_conn, sql).await.is_err(), "{sql}");
        }
    }

    #[tokio::test]
    async fn name_index_maps_short_names() {
        let (store, _dir) = sample_store().await;
        let idx = GraphStore::name_index(&store.read_conn).await.unwrap();
        let rust = idx.get(&Language::Rust).unwrap();
        // sample_result has nodes named "lib" (File), "Foo" (Struct), "new" (Fn)
        // file nodes excluded from name_index
        assert!(rust.contains_key("Foo"));
        assert!(rust.contains_key("new"));
        assert!(!rust.contains_key("lib"));
    }

    #[tokio::test]
    async fn read_connection_excludes_uncommitted_writes() {
        let (store, _dir) = new_store().await;
        let conn = store.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await
            .unwrap();
        tx.execute(
            "insert into files (path, language, mtime) values (?, ?, ?)",
            libsql::params!["src/lib.rs", "rust", 1],
        )
        .await
        .unwrap();

        assert!(store.indexed_file_mtimes().await.unwrap().is_empty());
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn graph_read_snapshot_survives_writer_commit_without_leaking() {
        let (store, _dir) = sample_store().await;

        // Establishing the snapshot before committing a deletion on the writer connection
        let tx = store.read_transaction().await.unwrap();
        let start = super::get_node_by_fqn(&tx, "src/lib.rs::Foo")
            .await
            .unwrap()
            .unwrap();
        store.delete_file("src/lib.rs").await.unwrap();

        // Checking that overlapping public reads use independent current snapshots
        assert!(store.read_conn.is_autocommit());
        let (neighbors, traversal, stats) = tokio::join!(
            store.neighbors("src/lib.rs::Foo", None),
            store.traverse("src/lib.rs::Foo", TraverseDir::Both, 2),
            store.stats(),
        );
        let neighbors = neighbors.unwrap();
        assert!(neighbors.outgoing.rows.is_empty());
        assert!(neighbors.incoming.rows.is_empty());
        let traversal = traversal.unwrap();
        assert!(traversal.nodes.is_empty());
        assert!(traversal.edges.is_empty());
        let stats = stats.unwrap();
        assert_eq!(
            (stats.total_nodes, stats.total_edges, stats.total_files),
            (0, 0, 0)
        );

        // Hydrating discovered nodes and counts from the unchanged snapshot after the commit
        let edges = GraphStore::outgoing_edges(&tx, &start.fqn, None)
            .await
            .unwrap()
            .rows;
        assert_eq!(
            edges,
            vec![("src/lib.rs::Foo::new".to_owned(), EdgeKind::Contains)]
        );
        let target = super::get_node_by_fqn(&tx, &edges[0].0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(target.kind, NodeKind::Method);
        assert_eq!(count(&tx, "select count(*) from nodes").await.unwrap(), 3);
        assert_eq!(count(&tx, "select count(*) from edges").await.unwrap(), 2);
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_fqn_within_file_does_not_abort() {
        let (store, _dir) = new_store().await;
        let dup = |fqn: &str| ParsedNode {
            kind: NodeKind::Var,
            name: "_".into(),
            fqn: fqn.into(),
            line: 1,
            col: 0,
        };
        let result = ParseResult {
            nodes: vec![dup("pkg/foo.go::_"), dup("pkg/foo.go::_")],
            edges: vec![],
            call_sites: vec![],
        };
        // Second identical fqn must be skipped, not error out the transaction
        store
            .index_file("pkg/foo.go", Language::Go, 1, result)
            .await
            .unwrap();
        assert_eq!(store.file_symbols("pkg/foo.go").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delete_file_cascades_source_edges() {
        let (store, _dir) = sample_store().await;
        store.delete_file("src/lib.rs").await.unwrap();
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_edges, 0);
    }

    #[tokio::test]
    async fn failed_call_rebuild_rolls_back_and_retries_after_reopen() {
        use std::{fs, sync::Arc};

        use crate::indexer::{resolve_call_graph, scan_project};

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.rs"), "fn caller() { callee(); }").unwrap();
        fs::write(root.join("old.rs"), "fn callee() {}").unwrap();
        let path = dir.path().join("graph.db");
        let store = Arc::new(GraphStore::open(&path).await.unwrap());
        scan_project(&root, &root, &store, false).await.unwrap();
        resolve_call_graph(&store, false).await.unwrap();

        fs::rename(root.join("old.rs"), root.join("new.rs")).unwrap();
        assert!(scan_project(&root, &root, &store, false).await.unwrap());
        store
            .write_conn
            .lock()
            .await
            .execute(
                "create trigger fail_calls before insert on edges when new.kind = 'calls'
             begin select raise(abort, 'injected call rebuild failure'); end",
                (),
            )
            .await
            .unwrap();
        assert!(resolve_call_graph(&store, false).await.is_err());
        assert!(!store.stats().await.unwrap().calls_current);
        assert_eq!(
            store.callees("main.rs::caller").await.unwrap().rows,
            [("old.rs::callee".into(), EdgeKind::Calls)]
        );
        drop(store);

        let store = Arc::new(GraphStore::open(&path).await.unwrap());
        store
            .write_conn
            .lock()
            .await
            .execute("drop trigger fail_calls", ())
            .await
            .unwrap();
        assert!(!scan_project(&root, &root, &store, false).await.unwrap());
        assert!(!store.stats().await.unwrap().calls_current);
        resolve_call_graph(&store, false).await.unwrap();
        assert!(store.stats().await.unwrap().calls_current);
        assert_eq!(
            store.callees("main.rs::caller").await.unwrap().rows,
            [("new.rs::callee".into(), EdgeKind::Calls)]
        );
        store
            .rebuild_calls(false, |_, _, _| {
                panic!("clean call graph must not be rebuilt")
            })
            .await
            .unwrap();
    }
}
