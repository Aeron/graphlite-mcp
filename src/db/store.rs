use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use libsql::{Builder, Database, Value};
use tokio::sync::Mutex;

use super::{
    helpers::{
        get_edges_from, get_edges_to, get_node_by_fqn, get_node_by_id, parse_confidence,
        parse_edge_kind, parse_node_row, unix_secs,
    },
    migrations,
    types::{
        Confidence, EdgeKind, EdgeWithNode, GraphStats, Language, Neighbors, Node, NodeKind,
        NodeWithDegree, ParseResult, TraverseDir, TraverseNode, TraverseResult,
    },
};

// Retry window for a connection blocked by another writer, shared by every
// connection this store opens (including two separate graphlite-mcp
// processes pointed at the same project database).
const BUSY_TIMEOUT_SECS: u64 = 30;

pub struct GraphStore {
    db: Arc<Database>,
    // Serializing writers in-process so SQLite's single-writer rule is never hit;
    // reads stay lock-free and run concurrently under WAL.
    write_lock: Mutex<()>,
}

impl GraphStore {
    /// Opens (or creates) the graph database at `path`, applying all pending migrations.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let db = Builder::new_local(path).build().await?;
        let conn = db.connect()?;
        // A second graphlite-mcp process opening this same file (e.g. another
        // Zed window on the same project) can hold the write lock while this
        // connection runs migrations; retry instead of failing immediately.
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;

        conn.execute("pragma foreign_keys = on", ()).await?;
        // Enabling WAL so reads (queries) proceed concurrently with an indexing
        // write; synchronous=normal shortens each write's lock window under WAL.
        // journal_mode returns a row (the resulting mode), so query rather than execute.
        conn.query("pragma journal_mode = wal", ()).await?;
        conn.execute("pragma synchronous = normal", ()).await?;

        migrations::run(&conn).await?;
        Ok(GraphStore {
            db: Arc::new(db),
            write_lock: Mutex::new(()),
        })
    }

    /// Opens a connection with a busy-wait timeout.
    ///
    /// Concurrent writers (startup scan, file watcher, on-demand index, and
    /// a second graphlite-mcp process on the same project) share one database
    /// file; the timeout makes a blocked writer retry for up to
    /// `BUSY_TIMEOUT_SECS` instead of failing immediately with "database is locked".
    async fn conn(&self) -> Result<libsql::Connection> {
        let conn = self.db.connect()?;
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        conn.execute("pragma foreign_keys = on", ()).await?;
        Ok(conn)
    }

    /// Replaces all nodes and edges for `rel_path` with the newly parsed result.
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
        let _guard = self.write_lock.lock().await;
        let conn = self.conn().await?;
        let now = unix_secs();
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        Self::write_file_in_tx(&tx, rel_path, language, mtime, &result, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replaces the indexed data for many files in a single transaction.
    ///
    /// The file watcher uses this to collapse a burst of change events into one
    /// write, rather than one transaction per file.
    pub async fn index_files(
        &self,
        batch: Vec<(String, Language, i64, ParseResult)>,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let _guard = self.write_lock.lock().await;
        let conn = self.conn().await?;
        let now = unix_secs();
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        for (rel_path, language, mtime, result) in &batch {
            Self::write_file_in_tx(&tx, rel_path, *language, *mtime, result, now).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Rewrites one file's nodes, edges, and index state inside an open transaction.
    ///
    /// Callers own the transaction and its commit; this only stages the writes.
    async fn write_file_in_tx(
        tx: &libsql::Transaction,
        rel_path: &str,
        language: Language,
        mtime: i64,
        result: &ParseResult,
        now: i64,
    ) -> Result<()> {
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
        for node in &result.nodes {
            // Skipping duplicate FQNs within one file; the unique index would
            // otherwise abort the whole transaction (e.g. Go `var _` idioms)
            if fqn_to_id.contains_key(&node.fqn) {
                continue;
            }
            let mut rows = tx
                .query(
                    "insert into nodes (kind, name, fqn, file, line, col, language, confidence, indexed_at)
                     values (?, ?, ?, ?, ?, ?, ?, ?, ?)
                     returning id",
                    libsql::params_from_iter(vec![
                        Value::Text(node.kind.to_string()),
                        Value::Text(node.name.clone()),
                        Value::Text(node.fqn.clone()),
                        Value::Text(rel_path.to_owned()),
                        Value::Integer(node.line as i64),
                        Value::Integer(node.col as i64),
                        Value::Text(language.to_string()),
                        Value::Text(node.confidence.to_string()),
                        Value::Integer(now),
                    ]),
                )
                .await?;
            if let Some(row) = rows.next().await? {
                let id: i64 = row.get(0)?;
                fqn_to_id.insert(node.fqn.clone(), id);
            }
        }

        // Inserting edges; skipping any whose from_fqn could not be resolved to an id
        for edge in &result.edges {
            let Some(&from_id) = fqn_to_id.get(&edge.from_fqn) else {
                continue;
            };
            tx.execute(
                "insert into edges (from_id, to_fqn, kind, confidence, indexed_at)
                 values (?, ?, ?, ?, ?)",
                libsql::params_from_iter(vec![
                    Value::Integer(from_id),
                    Value::Text(edge.to_fqn.clone()),
                    Value::Text(edge.kind.to_string()),
                    Value::Text(edge.confidence.to_string()),
                    Value::Integer(now),
                ]),
            )
            .await?;
        }

        // Recording the file's index state
        tx.execute(
            "insert or replace into files (path, language, mtime, indexed_at, node_count, edge_count)
             values (?, ?, ?, ?, ?, ?)",
            libsql::params_from_iter(vec![
                Value::Text(rel_path.to_owned()),
                Value::Text(language.to_string()),
                Value::Integer(mtime),
                Value::Integer(now),
                Value::Integer(result.nodes.len() as i64),
                Value::Integer(result.edges.len() as i64),
            ]),
        )
        .await?;

        Ok(())
    }

    /// Removes all indexed data for a source file.
    pub async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        let conn = self.conn().await?;
        conn.execute(
            "delete from nodes where file = ?",
            libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
        )
        .await?;
        conn.execute(
            "delete from files where path = ?",
            libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
        )
        .await?;
        Ok(())
    }

    /// Removes all indexed data for files at or under a directory prefix.
    ///
    /// notify reports a directory removal as one event on the directory path,
    /// not one event per contained file, so per-file cleanup never fires for
    /// them; the watcher uses this to sweep the stale rows directly. Returns
    /// the number of file rows removed.
    pub async fn delete_files_under_prefix(&self, rel_prefix: &str) -> Result<usize> {
        let _guard = self.write_lock.lock().await;
        let conn = self.conn().await?;
        let nested = format!("{rel_prefix}/%");
        let mut rows = conn
            .query(
                "select path from files where path = ? or path like ?",
                libsql::params_from_iter([
                    Value::Text(rel_prefix.to_owned()),
                    Value::Text(nested.clone()),
                ]),
            )
            .await?;
        let mut removed = 0usize;
        while rows.next().await?.is_some() {
            removed += 1;
        }
        conn.execute(
            "delete from nodes where file = ? or file like ?",
            libsql::params_from_iter([
                Value::Text(rel_prefix.to_owned()),
                Value::Text(nested.clone()),
            ]),
        )
        .await?;
        conn.execute(
            "delete from files where path = ? or path like ?",
            libsql::params_from_iter([Value::Text(rel_prefix.to_owned()), Value::Text(nested)]),
        )
        .await?;
        Ok(removed)
    }

    /// Returns the stored mtime for `rel_path`, or None when the file is not indexed.
    pub async fn file_mtime(&self, rel_path: &str) -> Result<Option<i64>> {
        let conn = self.conn().await?;
        let mut rows = conn
            .query(
                "select mtime from files where path = ? limit 1",
                libsql::params_from_iter([Value::Text(rel_path.to_owned())]),
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(Some(row.get(0)?)),
            None => Ok(None),
        }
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
        let conn = self.conn().await?;
        let mut clauses: Vec<String> = vec!["name like ?".to_owned()];
        let mut params: Vec<Value> = vec![Value::Text(format!("{prefix}%"))];

        // Hiding file nodes from general queries unless explicitly requested
        if kind.map(|k| k != NodeKind::File).unwrap_or(true) {
            clauses.push("kind != 'file'".to_owned());
        }
        if let Some(lang) = language {
            clauses.push("language = ?".to_owned());
            params.push(Value::Text(lang.to_string()));
        }
        if let Some(k) = kind {
            clauses.push("kind = ?".to_owned());
            params.push(Value::Text(k.to_string()));
        }
        params.push(Value::Integer(limit));

        let where_clause = format!("where {}", clauses.join(" and "));
        let sql = format!(
            "select id, kind, name, fqn, file, line, col, language, confidence, indexed_at
             from nodes {where_clause}
             order by name limit ?"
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
        let conn = self.conn().await?;
        let mut rows = conn
            .query(
                "select id, kind, name, fqn, file, line, col, language, confidence, indexed_at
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

    /// Returns nodes that have an edge pointing to `fqn` (callers and importers).
    pub async fn callers(&self, fqn: &str) -> Result<Vec<EdgeWithNode>> {
        let conn = self.conn().await?;
        let mut rows = conn
            .query(
                "select n.id, n.kind, n.name, n.fqn, n.file, n.line, n.col,
                        n.language, n.confidence, n.indexed_at,
                        e.to_fqn, e.kind, e.confidence
                 from edges e
                 join nodes n on n.id = e.from_id
                 where e.to_fqn = ?
                 order by n.file, n.line",
                libsql::params_from_iter([Value::Text(fqn.to_owned())]),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let from_node = parse_node_row(&row)?;
            let to_fqn: String = row.get(10)?;
            let kind_str: String = row.get(11)?;
            let kind = parse_edge_kind(kind_str);
            let conf_str: String = row.get(12)?;
            let confidence = parse_confidence(conf_str);
            out.push(EdgeWithNode {
                from_node,
                to_fqn,
                kind,
                confidence,
            });
        }
        Ok(out)
    }

    /// Returns all outgoing edges from the node with the given FQN.
    pub async fn callees(&self, fqn: &str) -> Result<Vec<(String, EdgeKind, Confidence)>> {
        let conn = self.conn().await?;
        let mut rows = conn
            .query(
                "select e.to_fqn, e.kind, e.confidence
                 from edges e
                 join nodes n on n.id = e.from_id
                 where n.fqn = ?
                 order by e.kind, e.to_fqn",
                libsql::params_from_iter([Value::Text(fqn.to_owned())]),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let to_fqn: String = row.get(0)?;
            let kind_str: String = row.get(1)?;
            let kind = parse_edge_kind(kind_str);
            let conf_str: String = row.get(2)?;
            let confidence = parse_confidence(conf_str);
            out.push((to_fqn, kind, confidence));
        }
        Ok(out)
    }

    /// Returns immediate in/out neighbors of the node identified by `fqn`.
    pub async fn neighbors(&self, fqn: &str, kind_filter: Option<EdgeKind>) -> Result<Neighbors> {
        let conn = self.conn().await?;

        // Collecting outgoing edges (to_fqn may be unresolved/external)
        let mut out_params = vec![Value::Text(fqn.to_owned())];
        let out_sql = if let Some(kf) = kind_filter {
            out_params.push(Value::Text(kf.to_string()));
            "select e.to_fqn, e.kind from edges e
             join nodes n on n.id = e.from_id
             where n.fqn = ? and e.kind = ? order by e.kind"
        } else {
            "select e.to_fqn, e.kind from edges e
             join nodes n on n.id = e.from_id
             where n.fqn = ? order by e.kind"
        };
        let mut rows = conn
            .query(out_sql, libsql::params_from_iter(out_params))
            .await?;
        let mut outgoing: Vec<(String, EdgeKind)> = Vec::new();
        while let Some(row) = rows.next().await? {
            let to_fqn: String = row.get(0)?;
            let kind_str: String = row.get(1)?;
            outgoing.push((to_fqn, parse_edge_kind(kind_str)));
        }

        // Collecting incoming edges (only from nodes in our graph)
        let mut in_params = vec![Value::Text(fqn.to_owned())];
        let in_sql = if let Some(kf) = kind_filter {
            in_params.push(Value::Text(kf.to_string()));
            "select n.id, n.kind, n.name, n.fqn, n.file, n.line, n.col,
                    n.language, n.confidence, n.indexed_at, e.kind
             from edges e
             join nodes n on n.id = e.from_id
             where e.to_fqn = ? and e.kind = ? order by n.file, n.line"
        } else {
            "select n.id, n.kind, n.name, n.fqn, n.file, n.line, n.col,
                    n.language, n.confidence, n.indexed_at, e.kind
             from edges e
             join nodes n on n.id = e.from_id
             where e.to_fqn = ? order by n.file, n.line"
        };
        let mut rows = conn
            .query(in_sql, libsql::params_from_iter(in_params))
            .await?;
        let mut incoming: Vec<(Node, EdgeKind)> = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = parse_node_row(&row)?;
            let kind_str: String = row.get(10)?;
            incoming.push((node, parse_edge_kind(kind_str)));
        }

        Ok(Neighbors { outgoing, incoming })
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
        let conn = self.conn().await?;
        let max_depth = max_depth.min(5);

        let Some(start) = get_node_by_fqn(&conn, start_fqn).await? else {
            return Ok(TraverseResult {
                start_fqn: start_fqn.to_owned(),
                nodes: vec![],
                edges: vec![],
            });
        };

        let mut visited: HashSet<i64> = HashSet::new();
        let mut result_nodes: Vec<TraverseNode> = vec![TraverseNode {
            node: start.clone(),
            depth: 0,
        }];
        let mut result_edges: Vec<(String, String, EdgeKind)> = vec![];
        let mut queue: VecDeque<(i64, String, u32)> = VecDeque::new();

        visited.insert(start.id);
        queue.push_back((start.id, start.fqn.clone(), 0));

        while let Some((id, fqn, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }

            if matches!(direction, TraverseDir::Out | TraverseDir::Both) {
                let out_edges = get_edges_from(&conn, id).await?;
                for (to_fqn, kind) in out_edges {
                    result_edges.push((fqn.clone(), to_fqn.clone(), kind));
                    if let Some(target) = get_node_by_fqn(&conn, &to_fqn).await?
                        && visited.insert(target.id)
                    {
                        result_nodes.push(TraverseNode {
                            node: target.clone(),
                            depth: depth + 1,
                        });
                        queue.push_back((target.id, target.fqn, depth + 1));
                    }
                }
            }

            if matches!(direction, TraverseDir::In | TraverseDir::Both) {
                let in_edges = get_edges_to(&conn, &fqn).await?;
                for (caller_id, caller_fqn, kind) in in_edges {
                    result_edges.push((caller_fqn.clone(), fqn.clone(), kind));
                    if let Some(caller) = get_node_by_id(&conn, caller_id).await?
                        && visited.insert(caller.id)
                    {
                        result_nodes.push(TraverseNode {
                            node: caller.clone(),
                            depth: depth + 1,
                        });
                        queue.push_back((caller.id, caller_fqn, depth + 1));
                    }
                }
            }
        }

        Ok(TraverseResult {
            start_fqn: start_fqn.to_owned(),
            nodes: result_nodes,
            edges: result_edges,
        })
    }

    /// Returns the top `top_n` nodes ordered by total edge degree (in + out).
    pub async fn hubs(&self, top_n: i64) -> Result<Vec<NodeWithDegree>> {
        let conn = self.conn().await?;
        let mut rows = conn
            .query(
                "select n.id, n.kind, n.name, n.fqn, n.file, n.line, n.col,
                        n.language, n.confidence, n.indexed_at,
                        (select count(*) from edges where from_id = n.id) as out_deg,
                        (select count(*) from edges where to_fqn = n.fqn) as in_deg
                 from nodes n
                 where n.kind != 'file'
                 order by (out_deg + in_deg) desc
                 limit ?",
                libsql::params_from_iter([Value::Integer(top_n)]),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = parse_node_row(&row)?;
            let out_degree: i64 = row.get(10)?;
            let in_degree: i64 = row.get(11)?;
            out.push(NodeWithDegree {
                node,
                out_degree,
                in_degree,
                total_degree: out_degree + in_degree,
            });
        }
        Ok(out)
    }

    /// Returns aggregate statistics for the code graph.
    pub async fn stats(&self) -> Result<GraphStats> {
        let conn = self.conn().await?;

        let total_nodes = count(&conn, "select count(*) from nodes").await?;
        let total_edges = count(&conn, "select count(*) from edges").await?;
        let total_files = count(&conn, "select count(*) from files").await?;

        let mut rows = conn
            .query(
                "select language, count(*) from nodes group by language order by count(*) desc",
                (),
            )
            .await?;
        let mut nodes_by_language = Vec::new();
        while let Some(row) = rows.next().await? {
            let lang: String = row.get(0)?;
            let cnt: i64 = row.get(1)?;
            nodes_by_language.push((lang, cnt));
        }

        let mut rows = conn
            .query(
                "select kind, count(*) from nodes where kind != 'file' group by kind order by count(*) desc",
                (),
            )
            .await?;
        let mut nodes_by_kind = Vec::new();
        while let Some(row) = rows.next().await? {
            let kind: String = row.get(0)?;
            let cnt: i64 = row.get(1)?;
            nodes_by_kind.push((kind, cnt));
        }

        Ok(GraphStats {
            total_nodes,
            total_edges,
            total_files,
            nodes_by_language,
            nodes_by_kind,
        })
    }

    /// Returns all indexed file paths and their languages.
    ///
    /// Used by the call-graph resolution pass to iterate over files that
    /// need their call sites re-parsed.
    pub async fn all_indexed_files(&self) -> Result<Vec<(String, Language)>> {
        let conn = self.conn().await?;
        let mut rows = conn.query("select path, language from files", ()).await?;
        let mut files = Vec::new();
        while let Some(row) = rows.next().await? {
            let path: String = row.get(0)?;
            let lang_str: String = row.get(1)?;
            if let Ok(lang) = lang_str.parse::<Language>() {
                files.push((path, lang));
            }
        }
        Ok(files)
    }

    /// Builds a language-scoped map of short symbol name to all FQNs with that name.
    ///
    /// Used by the call-graph resolution pass to resolve raw callee names.
    pub async fn name_index(&self) -> Result<HashMap<Language, HashMap<String, Vec<String>>>> {
        let conn = self.conn().await?;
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

    /// Returns a map of FQN to database node id for all nodes in a file.
    ///
    /// Used to look up `from_id` when inserting calls edges.
    pub async fn file_fqn_ids(&self, file: &str) -> Result<HashMap<String, i64>> {
        let conn = self.conn().await?;
        let mut rows = conn
            .query(
                "select fqn, id from nodes where file = ?",
                libsql::params_from_iter([Value::Text(file.to_owned())]),
            )
            .await?;
        let mut map = HashMap::new();
        while let Some(row) = rows.next().await? {
            let fqn: String = row.get(0)?;
            let id: i64 = row.get(1)?;
            map.insert(fqn, id);
        }
        Ok(map)
    }

    /// Deletes all existing `calls` edges to allow a clean re-resolution.
    pub async fn delete_calls_edges(&self) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        let conn = self.conn().await?;
        conn.execute("delete from edges where kind = 'calls'", ())
            .await?;
        Ok(())
    }

    /// Batch-inserts resolved calls edges with `inferred` confidence.
    ///
    /// Returns the number of edges inserted.
    pub async fn insert_calls_edges(&self, edges: &[(i64, String)]) -> Result<usize> {
        if edges.is_empty() {
            return Ok(0);
        }
        let _guard = self.write_lock.lock().await;
        let conn = self.conn().await?;
        let now = unix_secs();
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        for (from_id, to_fqn) in edges {
            tx.execute(
                "insert into edges (from_id, to_fqn, kind, confidence, indexed_at)
                 values (?, ?, 'calls', 'inferred', ?)",
                libsql::params_from_iter(vec![
                    Value::Integer(*from_id),
                    Value::Text(to_fqn.clone()),
                    Value::Integer(now),
                ]),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(edges.len())
    }
}

async fn count(conn: &libsql::Connection, sql: &str) -> Result<i64> {
    let mut rows = conn.query(sql, ()).await?;
    Ok(rows
        .next()
        .await?
        .map(|r| r.get(0).unwrap_or(0))
        .unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::GraphStore;
    use crate::db::{
        Confidence, EdgeKind, Language, NodeKind, ParseResult, ParsedEdge, ParsedNode, TraverseDir,
    };

    async fn new_store() -> (GraphStore, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = GraphStore::open(&dir.path().join("test.db")).await.unwrap();
        (store, dir)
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
                    confidence: Confidence::Extracted,
                },
                ParsedNode {
                    kind: NodeKind::Struct,
                    name: "Foo".into(),
                    fqn: "src/lib.rs::Foo".into(),
                    line: 1,
                    col: 0,
                    confidence: Confidence::Extracted,
                },
                ParsedNode {
                    kind: NodeKind::Method,
                    name: "new".into(),
                    fqn: "src/lib.rs::Foo::new".into(),
                    line: 2,
                    col: 0,
                    confidence: Confidence::Extracted,
                },
            ],
            edges: vec![
                ParsedEdge {
                    from_fqn: "src/lib.rs".into(),
                    to_fqn: "src/lib.rs::Foo".into(),
                    kind: EdgeKind::Contains,
                    confidence: Confidence::Extracted,
                },
                ParsedEdge {
                    from_fqn: "src/lib.rs::Foo".into(),
                    to_fqn: "src/lib.rs::Foo::new".into(),
                    kind: EdgeKind::Contains,
                    confidence: Confidence::Extracted,
                },
            ],
        }
    }

    #[tokio::test]
    async fn file_mtime_none_for_unknown() {
        let (store, _dir) = new_store().await;
        assert_eq!(store.file_mtime("src/lib.rs").await.unwrap(), None);
    }

    #[tokio::test]
    async fn file_mtime_returns_stored_value() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 12345, sample_result())
            .await
            .unwrap();
        assert_eq!(store.file_mtime("src/lib.rs").await.unwrap(), Some(12345));
    }

    #[tokio::test]
    async fn file_symbols_excludes_file_node() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let nodes = store.file_symbols("src/lib.rs").await.unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|n| n.kind != NodeKind::File));
    }

    #[tokio::test]
    async fn file_symbols_ordered_by_line() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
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
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let results = store.find_nodes("Fo", None, None, 10).await.unwrap();
        assert!(results.iter().any(|n| n.name == "Foo"));
    }

    #[tokio::test]
    async fn find_nodes_no_match_returns_empty() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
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
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let results = store
            .find_nodes("", None, Some(NodeKind::Struct), 10)
            .await
            .unwrap();
        assert!(results.iter().all(|n| n.kind == NodeKind::Struct));
        assert!(results.iter().any(|n| n.name == "Foo"));
    }

    #[tokio::test]
    async fn find_nodes_language_filter_excludes_other_langs() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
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
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let results = store.find_nodes("", None, None, 1).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn callers_finds_parent_container() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let callers = store.callers("src/lib.rs::Foo::new").await.unwrap();
        assert!(callers.iter().any(|c| c.from_node.fqn == "src/lib.rs::Foo"));
    }

    #[tokio::test]
    async fn callers_empty_for_unreferenced_node() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        assert!(store.callers("src/lib.rs").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn callees_lists_outgoing_edges() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let callees = store.callees("src/lib.rs::Foo").await.unwrap();
        assert!(
            callees
                .iter()
                .any(|(fqn, _, _)| fqn == "src/lib.rs::Foo::new")
        );
    }

    #[tokio::test]
    async fn neighbors_outgoing() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let n = store.neighbors("src/lib.rs::Foo", None).await.unwrap();
        assert!(
            n.outgoing
                .iter()
                .any(|(fqn, _)| fqn == "src/lib.rs::Foo::new")
        );
    }

    #[tokio::test]
    async fn neighbors_incoming() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let n = store.neighbors("src/lib.rs::Foo::new", None).await.unwrap();
        assert!(
            n.incoming
                .iter()
                .any(|(node, _)| node.fqn == "src/lib.rs::Foo")
        );
    }

    #[tokio::test]
    async fn neighbors_kind_filter_excludes_mismatched() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let n = store
            .neighbors("src/lib.rs::Foo", Some(EdgeKind::Imports))
            .await
            .unwrap();
        assert!(n.outgoing.is_empty());
        assert!(n.incoming.is_empty());
    }

    #[tokio::test]
    async fn traverse_out_reaches_descendants() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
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
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let result = store
            .traverse("src/lib.rs::Foo::new", TraverseDir::In, 2)
            .await
            .unwrap();
        let fqns: Vec<_> = result.nodes.iter().map(|n| n.node.fqn.as_str()).collect();
        assert!(fqns.contains(&"src/lib.rs::Foo"));
        assert!(fqns.contains(&"src/lib.rs"));
    }

    #[tokio::test]
    async fn traverse_depth_limits_expansion() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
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
    async fn delete_file_removes_nodes_and_mtime() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        store.delete_file("src/lib.rs").await.unwrap();
        assert!(store.file_symbols("src/lib.rs").await.unwrap().is_empty());
        assert_eq!(store.file_mtime("src/lib.rs").await.unwrap(), None);
    }

    #[tokio::test]
    async fn delete_files_under_prefix_removes_nested_and_exact_matches() {
        let (store, _dir) = new_store().await;
        let empty = || ParseResult {
            nodes: vec![],
            edges: vec![],
        };
        store
            .index_file("cmd/root.go", Language::Go, 1, empty())
            .await
            .unwrap();
        store
            .index_file("cmd/deploy.go", Language::Go, 1, empty())
            .await
            .unwrap();
        store
            .index_file("other/keep.go", Language::Go, 1, empty())
            .await
            .unwrap();

        let removed = store.delete_files_under_prefix("cmd").await.unwrap();
        assert_eq!(removed, 2);
        assert_eq!(store.file_mtime("cmd/root.go").await.unwrap(), None);
        assert_eq!(store.file_mtime("cmd/deploy.go").await.unwrap(), None);
        assert_eq!(store.file_mtime("other/keep.go").await.unwrap(), Some(1));
    }

    #[tokio::test]
    async fn reindex_replaces_stale_nodes() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();

        let updated = ParseResult {
            nodes: vec![
                ParsedNode {
                    kind: NodeKind::File,
                    name: "lib".into(),
                    fqn: "src/lib.rs".into(),
                    line: 0,
                    col: 0,
                    confidence: Confidence::Extracted,
                },
                ParsedNode {
                    kind: NodeKind::Fn,
                    name: "bar".into(),
                    fqn: "src/lib.rs::bar".into(),
                    line: 1,
                    col: 0,
                    confidence: Confidence::Extracted,
                },
            ],
            edges: vec![ParsedEdge {
                from_fqn: "src/lib.rs".into(),
                to_fqn: "src/lib.rs::bar".into(),
                kind: EdgeKind::Contains,
                confidence: Confidence::Extracted,
            }],
        };
        store
            .index_file("src/lib.rs", Language::Rust, 2, updated)
            .await
            .unwrap();

        let nodes = store.file_symbols("src/lib.rs").await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "bar");
        assert_eq!(store.file_mtime("src/lib.rs").await.unwrap(), Some(2));
    }

    #[tokio::test]
    async fn hubs_ordered_by_degree_descending() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let hubs = store.hubs(10).await.unwrap();
        assert!(!hubs.is_empty());
        assert!(
            hubs.windows(2)
                .all(|w| w[0].total_degree >= w[1].total_degree)
        );
    }

    #[tokio::test]
    async fn stats_counts_match_indexed_data() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_files, 1);
        assert_eq!(stats.total_nodes, 3); // file node + Foo + new
        assert_eq!(stats.total_edges, 2);
        assert_eq!(
            stats.nodes_by_language.first().map(|(l, _)| l.as_str()),
            Some("rust")
        );
    }

    #[tokio::test]
    async fn stats_empty_when_no_data() {
        let (store, _dir) = new_store().await;
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.total_nodes, 0);
        assert_eq!(stats.total_edges, 0);
    }

    #[tokio::test]
    async fn name_index_maps_short_names() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let idx = store.name_index().await.unwrap();
        let rust = idx.get(&Language::Rust).unwrap();
        // sample_result has nodes named "lib" (File), "Foo" (Struct), "new" (Fn)
        // file nodes excluded from name_index
        assert!(rust.contains_key("Foo"));
        assert!(rust.contains_key("new"));
        assert!(!rust.contains_key("lib"));
    }

    #[tokio::test]
    async fn file_fqn_ids_covers_all_nodes() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let map = store.file_fqn_ids("src/lib.rs").await.unwrap();
        assert!(map.contains_key("src/lib.rs"));
        assert!(map.contains_key("src/lib.rs::Foo"));
        assert!(map.contains_key("src/lib.rs::Foo::new"));
    }

    #[tokio::test]
    async fn all_indexed_files_returns_indexed_path() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let files = store.all_indexed_files().await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "src/lib.rs");
        assert_eq!(files[0].1, Language::Rust);
    }

    #[tokio::test]
    async fn index_files_records_all_paths_in_one_batch() {
        let (store, _dir) = new_store().await;
        let empty = || ParseResult {
            nodes: vec![],
            edges: vec![],
        };
        store
            .index_files(vec![
                ("src/a.rs".into(), Language::Rust, 1, empty()),
                ("src/b.rs".into(), Language::Rust, 2, empty()),
            ])
            .await
            .unwrap();
        let files = store.all_indexed_files().await.unwrap();
        assert_eq!(files.len(), 2);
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
            confidence: Confidence::Extracted,
        };
        let result = ParseResult {
            nodes: vec![dup("pkg/foo.go::_"), dup("pkg/foo.go::_")],
            edges: vec![],
        };
        // Second identical fqn must be skipped, not error out the transaction
        store
            .index_file("pkg/foo.go", Language::Go, 1, result)
            .await
            .unwrap();
        let map = store.file_fqn_ids("pkg/foo.go").await.unwrap();
        assert_eq!(map.len(), 1);
    }

    #[tokio::test]
    async fn delete_file_cascades_source_edges() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        store.delete_file("src/lib.rs").await.unwrap();
        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_edges, 0);
    }

    #[tokio::test]
    async fn insert_and_delete_calls_edges() {
        let (store, _dir) = new_store().await;
        store
            .index_file("src/lib.rs", Language::Rust, 1, sample_result())
            .await
            .unwrap();
        let map = store.file_fqn_ids("src/lib.rs").await.unwrap();
        let from_id = *map.get("src/lib.rs::Foo::new").unwrap();

        // Inserting a calls edge
        let n = store
            .insert_calls_edges(&[(from_id, "src/lib.rs::Foo".to_owned())])
            .await
            .unwrap();
        assert_eq!(n, 1);

        // Edge should appear in callees: Vec<(to_fqn, kind, confidence)>
        let callees = store.callees("src/lib.rs::Foo::new").await.unwrap();
        assert!(
            callees
                .iter()
                .any(|(to, kind, _)| to == "src/lib.rs::Foo" && *kind == EdgeKind::Calls)
        );

        // Deleting calls edges removes it
        store.delete_calls_edges().await.unwrap();
        let callees = store.callees("src/lib.rs::Foo::new").await.unwrap();
        assert!(!callees.iter().any(|(_, kind, _)| *kind == EdgeKind::Calls));
    }
}
