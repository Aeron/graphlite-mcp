use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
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
        floats_to_blob, get_edges_from, get_edges_to, get_node_by_fqn, get_node_by_id,
        parse_edge_kind, parse_node_row,
    },
    migrations,
    types::{
        EdgeKind, EdgeWithNode, GraphStats, Language, Neighbors, Node, NodeKind, NodeWithDegree,
        ParseResult, TraverseDir, TraverseNode, TraverseResult,
    },
};

// Retry window for a connection blocked by another writer, shared by every
// connection this store opens (including two separate graphlite
// processes pointed at the same project database)
const BUSY_TIMEOUT_SECS: u64 = 30;
const VECTOR_INDEX_NAME: &str = "node_embeddings_embedding_idx";
const MAX_EMBEDDING_CHARS: usize = 2_000;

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
    pub async fn open(path: &Path, model_name: &str, embedding_dimensions: usize) -> Result<Self> {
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
        migrations::check_version(&write_conn).await?;
        migrations::run(&write_conn, model_name, embedding_dimensions).await?;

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
    pub(crate) async fn open_read_only(path: &Path, model_name: &str) -> Result<Option<Self>> {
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
        if migrations::check_version(&tx).await? == 0 {
            bail!(
                "graph database is not initialized; run graphlite tool index or use a fresh --db-dir"
            );
        }
        migrations::check_schema_and_model(&tx, model_name).await?;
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
        Self::write_file_in_tx(&tx, rel_path, language, mtime, result).await?;
        Self::invalidate_calls(&tx).await?;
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
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        for (rel_path, language, mtime, result) in batch {
            Self::write_file_in_tx(&tx, &rel_path, language, mtime, result).await?;
        }
        Self::invalidate_calls(&tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Rewrites one file's nodes, edges, call sites, and index state in an open transaction.
    ///
    /// Callers own the transaction and its commit; this only stages the writes.
    async fn write_file_in_tx(
        tx: &libsql::Transaction,
        rel_path: &str,
        language: Language,
        mtime: i64,
        result: ParseResult,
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
        for node in result.nodes {
            // Skipping duplicate FQNs within one file; the unique index would
            // otherwise abort the whole transaction (e.g. Go `var _` idioms)
            if fqn_to_id.contains_key(&node.fqn) {
                continue;
            }
            let mut rows = tx
                .query(
                    "insert into nodes (kind, name, fqn, file, line, col, language, content)
                     values (?, ?, ?, ?, ?, ?, ?, ?)
                     returning id",
                    libsql::params_from_iter(vec![
                        Value::Text(node.kind.to_string()),
                        Value::Text(node.name),
                        Value::Text(node.fqn.clone()),
                        Value::Text(rel_path.to_owned()),
                        Value::Integer(node.line as i64),
                        Value::Integer(node.col as i64),
                        Value::Text(language.to_string()),
                        Value::Text(node.content),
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
            libsql::params_from_iter(vec![
                Value::Text(rel_path.to_owned()),
                Value::Text(language.to_string()),
                Value::Integer(mtime),
            ]),
        )
        .await?;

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

    /// Removes all indexed data for files at or under a directory prefix.
    ///
    /// notify reports a directory removal as one event on the directory path,
    /// not one event per contained file, so per-file cleanup never fires for
    /// them; the watcher uses this to sweep the stale rows directly. Returns
    /// the number of file rows removed.
    pub async fn delete_files_under_prefix(&self, rel_prefix: &str) -> Result<usize> {
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        let nested = format!("{rel_prefix}/");
        tx.execute(
            "delete from nodes where file = ? or instr(file, ?) = 1",
            libsql::params_from_iter([
                Value::Text(rel_prefix.to_owned()),
                Value::Text(nested.clone()),
            ]),
        )
        .await?;
        let removed = tx
            .execute(
                "delete from files where path = ? or instr(path, ?) = 1",
                libsql::params_from_iter([Value::Text(rel_prefix.to_owned()), Value::Text(nested)]),
            )
            .await?;
        let removed = usize::try_from(removed)?;
        if removed != 0 {
            Self::invalidate_calls(&tx).await?;
        }
        tx.commit().await?;
        Ok(removed)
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
        let mut clauses: Vec<String> = vec!["instr(name, ?) = 1".to_owned()];
        let mut params: Vec<Value> = vec![Value::Text(prefix.to_owned())];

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
            "select id, kind, fqn, file, line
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
        let conn = &self.read_conn;
        let mut rows = conn
            .query(
                "select id, kind, fqn, file, line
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

    /// Returns embedding inputs for symbols without stored vectors.
    pub async fn pending_embedding_inputs(&self) -> Result<Vec<(i64, String)>> {
        let mut rows = self
            .read_conn
            .query(
                "select n.id, n.language, n.kind, n.fqn, n.content
                 from nodes n
                 left join node_embeddings e on e.node_id = n.id
                 where n.kind != 'file' and n.content != '' and e.node_id is null
                 order by n.id",
                (),
            )
            .await?;
        let mut inputs = Vec::new();
        while let Some(row) = rows.next().await? {
            let node_id: i64 = row.get(0)?;
            let language: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let fqn: String = row.get(3)?;
            let content: String = row.get(4)?;
            let content: String = content.chars().take(MAX_EMBEDDING_CHARS).collect();
            inputs.push((node_id, format!("{language} {kind} {fqn}\n{content}")));
        }
        Ok(inputs)
    }

    /// Stores vectors for indexed symbol nodes.
    pub async fn insert_embeddings(&self, embeddings: Vec<(i64, Vec<f32>)>) -> Result<()> {
        if embeddings.is_empty() {
            return Ok(());
        }
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        for (node_id, embedding) in embeddings {
            tx.execute(
                "insert or replace into node_embeddings (node_id, embedding)
                 select ?, ? where exists (select 1 from nodes where id = ?)",
                libsql::params_from_iter([
                    Value::Integer(node_id),
                    Value::Blob(floats_to_blob(&embedding)),
                    Value::Integer(node_id),
                ]),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Finds code symbols ordered by semantic similarity.
    pub async fn semantic_search(
        &self,
        query_embedding: &[f32],
        language: Option<Language>,
        kind: Option<NodeKind>,
        limit: i64,
    ) -> Result<Vec<(Node, f64)>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let tx = self.read_transaction().await?;
        let conn = &tx;
        if count(conn, "select count(*) from node_embeddings").await? == 0
            && count(conn, "select count(*) from nodes where kind != 'file'").await? > 0
        {
            return Err(anyhow!(
                "semantic index is empty; run graph_index or tool index to build embeddings"
            ));
        }

        let embedding = floats_to_blob(query_embedding);
        let (sql, params) = if language.is_none() && kind.is_none() {
            (
                format!(
                    "select n.id, n.kind, n.fqn, n.file, n.line,
                            1.0 - vector_distance_cos(e.embedding, ?1) as score
                     from vector_top_k('{VECTOR_INDEX_NAME}', ?1, ?2) v
                     join node_embeddings e on e.rowid = v.id
                     join nodes n on n.id = e.node_id
                     order by score desc"
                ),
                vec![Value::Blob(embedding), Value::Integer(limit)],
            )
        } else {
            let mut clauses = Vec::new();
            let mut params = vec![Value::Blob(embedding)];
            if let Some(language) = language {
                clauses.push("n.language = ?");
                params.push(Value::Text(language.to_string()));
            }
            if let Some(kind) = kind {
                clauses.push("n.kind = ?");
                params.push(Value::Text(kind.to_string()));
            }
            params.push(Value::Integer(limit));
            (
                format!(
                    "select n.id, n.kind, n.fqn, n.file, n.line,
                            1.0 - vector_distance_cos(e.embedding, ?) as score
                     from node_embeddings e
                     join nodes n on n.id = e.node_id
                     where {}
                     order by score desc
                     limit ?",
                    clauses.join(" and ")
                ),
                params,
            )
        };

        let mut rows = conn.query(&sql, libsql::params_from_iter(params)).await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push((parse_node_row(&row)?, row.get(5)?));
        }
        Ok(results)
    }

    /// Returns nodes that have an edge pointing to `fqn` (callers and importers).
    pub async fn callers(&self, fqn: &str) -> Result<Vec<EdgeWithNode>> {
        let conn = &self.read_conn;
        let mut rows = conn
            .query(
                "select n.id, n.kind, n.fqn, n.file, n.line, e.kind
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
            let kind_str: String = row.get(5)?;
            out.push(EdgeWithNode {
                from_node,
                kind: parse_edge_kind(&kind_str)?,
            });
        }
        Ok(out)
    }

    /// Returns all outgoing edges from the node with the given FQN.
    pub async fn callees(&self, fqn: &str) -> Result<Vec<(String, EdgeKind)>> {
        let conn = &self.read_conn;
        let mut rows = conn
            .query(
                "select e.to_fqn, e.kind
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
            out.push((to_fqn, parse_edge_kind(&kind_str)?));
        }
        Ok(out)
    }

    /// Returns immediate in/out neighbors of the node identified by `fqn`.
    pub async fn neighbors(&self, fqn: &str, kind_filter: Option<EdgeKind>) -> Result<Neighbors> {
        let tx = self.read_transaction().await?;
        let conn = &tx;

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
            outgoing.push((to_fqn, parse_edge_kind(&kind_str)?));
        }

        // Collecting incoming edges (only from nodes in our graph)
        let mut in_params = vec![Value::Text(fqn.to_owned())];
        let in_sql = if let Some(kf) = kind_filter {
            in_params.push(Value::Text(kf.to_string()));
            "select n.id, n.kind, n.fqn, n.file, n.line, e.kind
             from edges e
             join nodes n on n.id = e.from_id
             where e.to_fqn = ? and e.kind = ? order by n.file, n.line"
        } else {
            "select n.id, n.kind, n.fqn, n.file, n.line, e.kind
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
            let kind_str: String = row.get(5)?;
            incoming.push((node, parse_edge_kind(&kind_str)?));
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
        let tx = self.read_transaction().await?;
        let conn = &tx;
        let max_depth = max_depth.min(5);

        let Some(start) = get_node_by_fqn(conn, start_fqn).await? else {
            return Ok(TraverseResult {
                nodes: vec![],
                edges: vec![],
            });
        };

        let mut visited: HashSet<i64> = HashSet::new();
        let mut queue: VecDeque<(i64, String, u32)> = VecDeque::new();
        visited.insert(start.id);
        queue.push_back((start.id, start.fqn.clone(), 0));

        let mut result_nodes: Vec<TraverseNode> = vec![TraverseNode {
            node: start,
            depth: 0,
        }];
        let mut result_edges: Vec<(String, String, EdgeKind)> = vec![];

        while let Some((id, fqn, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }

            if matches!(direction, TraverseDir::Out | TraverseDir::Both) {
                let out_edges = get_edges_from(conn, id).await?;
                for (to_fqn, kind) in out_edges {
                    result_edges.push((fqn.clone(), to_fqn.clone(), kind));
                    if let Some(target) = get_node_by_fqn(conn, &to_fqn).await?
                        && visited.insert(target.id)
                    {
                        queue.push_back((target.id, to_fqn, depth + 1));
                        result_nodes.push(TraverseNode {
                            node: target,
                            depth: depth + 1,
                        });
                    }
                }
            }

            if matches!(direction, TraverseDir::In | TraverseDir::Both) {
                let in_edges = get_edges_to(conn, &fqn).await?;
                for (caller_id, caller_fqn, kind) in in_edges {
                    result_edges.push((caller_fqn.clone(), fqn.clone(), kind));
                    if let Some(caller) = get_node_by_id(conn, caller_id).await?
                        && visited.insert(caller.id)
                    {
                        queue.push_back((caller.id, caller_fqn, depth + 1));
                        result_nodes.push(TraverseNode {
                            node: caller,
                            depth: depth + 1,
                        });
                    }
                }
            }
        }

        Ok(TraverseResult {
            nodes: result_nodes,
            edges: result_edges,
        })
    }

    /// Returns the top `top_n` nodes ordered by total edge degree (in + out).
    pub async fn hubs(&self, top_n: i64) -> Result<Vec<NodeWithDegree>> {
        let conn = &self.read_conn;
        let mut rows = conn
            .query(
                "select n.id, n.kind, n.fqn, n.file, n.line,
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
            let out_degree: i64 = row.get(5)?;
            let in_degree: i64 = row.get(6)?;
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
    async fn persisted_call_sites(
        conn: &Connection,
    ) -> Result<Vec<(i64, String, String, Language)>> {
        let mut rows = conn
            .query(
                "select c.caller_id, n.fqn, c.raw_callee, n.language
                 from call_sites c
                 join nodes n on n.id = c.caller_id
                 order by c.caller_id, c.raw_callee",
                (),
            )
            .await?;
        let mut sites = Vec::new();
        while let Some(row) = rows.next().await? {
            let language: String = row.get(3)?;
            let Ok(language) = language.parse::<Language>() else {
                tracing::warn!(%language, "unknown language stored for call site; skipping");
                continue;
            };
            sites.push((row.get(0)?, row.get(1)?, row.get(2)?, language));
        }
        Ok(sites)
    }

    /// Rebuilds stale call edges from one transaction snapshot.
    pub(crate) async fn rebuild_calls(
        &self,
        resolve: impl Fn(&str, &str, &HashMap<String, Vec<String>>) -> Option<String>,
    ) -> Result<()> {
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        // Treating a missing marker as stale also repairs databases from older binaries
        if tx
            .query("select 1 from meta where key = 'calls_current'", ())
            .await?
            .next()
            .await?
            .is_some()
        {
            return Ok(());
        }

        let names = Self::name_index(&tx).await?;
        let sites = Self::persisted_call_sites(&tx).await?;
        let edges: HashSet<_> = sites
            .into_iter()
            .filter_map(|(caller_id, caller, raw, language)| {
                let target = resolve(&raw, &caller, names.get(&language)?)?;
                Some((caller_id, target))
            })
            .collect();

        // Replacing derived edges and recording freshness in the same commit
        tx.execute("delete from edges where kind = 'calls'", ())
            .await?;
        for (caller_id, target) in &edges {
            tx.execute(
                "insert into edges (from_id, to_fqn, kind) values (?, ?, 'calls')",
                libsql::params![*caller_id, target.as_str()],
            )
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

    use super::{GraphStore, count, migrations};
    use crate::db::{
        EdgeKind, Language, NodeKind, ParseResult, ParsedEdge, ParsedNode, TraverseDir,
    };

    async fn new_store() -> (GraphStore, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = GraphStore::open(&dir.path().join("test.db"), "test-model", 2)
            .await
            .unwrap();
        (store, dir)
    }

    #[tokio::test]
    async fn concurrent_open_is_migration_and_model_safe() {
        let file = NamedTempFile::new().unwrap();
        let first = GraphStore::open(file.path(), "test-model", 2);
        let second = GraphStore::open(file.path(), "test-model", 2);
        let (first, second) = tokio::join!(first, second);
        first.unwrap();
        second.unwrap();
    }

    #[tokio::test]
    async fn opens_new_storage_privately_and_preserves_existing_modes() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let root = TempDir::new().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let path = root.path().join("new/data/graph.db");
        let store = GraphStore::open(&path, "test-model", 2).await.unwrap();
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
        assert!(
            GraphStore::open_read_only(&path, "test-model")
                .await
                .unwrap()
                .is_some()
        );
        drop(store);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let _reopened = GraphStore::open(&path, "test-model", 2).await.unwrap();
        assert_eq!(mode(&path), 0o640);
    }

    #[tokio::test]
    async fn rejects_symlink_and_special_database_paths() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.db");
        std::os::unix::fs::symlink(dir.path().join("absent"), &path).unwrap();
        assert!(GraphStore::open(&path, "test-model", 2).await.is_err());
        assert!(
            GraphStore::open_read_only(&path, "test-model")
                .await
                .is_err()
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(path.with_extension("db-journal")).unwrap();
        assert!(GraphStore::open(&path, "test-model", 2).await.is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn preflight_does_not_modify_database_on_queries_or_rejection() {
        for (version, old_layout, model, expected_error) in [
            (1, false, "test-model", None),
            (1, false, "wrong-model", Some("embedding model mismatch")),
            (
                1,
                true,
                "test-model",
                Some("incompatible graph database layout"),
            ),
            (
                7,
                false,
                "test-model",
                Some("unsupported graph database schema version 7"),
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("graph.db");
            {
                let db = Builder::new_local(&path).build().await.unwrap();
                let conn = db.connect().unwrap();
                if old_layout {
                    conn.execute("create table files (path text primary key, language text not null, mtime integer not null, indexed_at integer not null, node_count integer not null default 0, edge_count integer not null default 0)", ()).await.unwrap();
                } else {
                    migrations::run(&conn, "test-model", 2).await.unwrap();
                }
                conn.execute(&format!("pragma user_version = {version}"), ())
                    .await
                    .unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let opened = GraphStore::open_read_only(&path, model).await;
            if let Some(expected) = expected_error {
                let error = opened.err().expect("read-only open should fail");
                assert!(error.to_string().contains(expected), "{error:#}");
                let error = GraphStore::open(&path, model, 2)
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
                    content: String::new(),
                },
                ParsedNode {
                    kind: NodeKind::Struct,
                    name: "Foo".into(),
                    fqn: "src/lib.rs::Foo".into(),
                    line: 1,
                    col: 0,
                    content: "struct Foo {}".into(),
                },
                ParsedNode {
                    kind: NodeKind::Method,
                    name: "new".into(),
                    fqn: "src/lib.rs::Foo::new".into(),
                    line: 2,
                    col: 0,
                    content: "fn new() -> Self { Self {} }".into(),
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
    async fn semantic_search_uses_vector_index_and_filters() {
        let (store, dir) = sample_store().await;
        let pending = store.pending_embedding_inputs().await.unwrap();
        assert_eq!(pending.len(), 2);
        let error = store
            .semantic_search(&[1.0, 0.0], None, None, 1)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "semantic index is empty; run graph_index or tool index to build embeddings"
        );
        let nodes = store.file_symbols("src/lib.rs").await.unwrap();
        let foo_id = nodes
            .iter()
            .find(|node| node.fqn == "src/lib.rs::Foo")
            .unwrap()
            .id;
        let new_id = nodes
            .iter()
            .find(|node| node.fqn == "src/lib.rs::Foo::new")
            .unwrap()
            .id;
        store
            .insert_embeddings(vec![(foo_id, vec![1.0, 0.0]), (new_id, vec![0.0, 1.0])])
            .await
            .unwrap();

        // Reopening the database to exercise persisted vector index compatibility
        drop(store);
        let store = GraphStore::open(&dir.path().join("test.db"), "test-model", 2)
            .await
            .unwrap();

        let nearest = store
            .semantic_search(&[1.0, 0.0], None, None, 1)
            .await
            .unwrap();
        assert_eq!(nearest[0].0.fqn, "src/lib.rs::Foo");
        let methods = store
            .semantic_search(&[1.0, 0.0], Some(Language::Rust), Some(NodeKind::Method), 5)
            .await
            .unwrap();
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0].0.fqn, "src/lib.rs::Foo::new");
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
                            content: String::new(),
                        }],
                        edges: vec![],
                        call_sites: vec![],
                    },
                )
                .await
                .unwrap();
        }
        let found = store.find_nodes("A_b%", None, None, 10).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].fqn, "src/a.rs::A_b%");
        assert!(
            store
                .find_nodes("a_b", None, None, 10)
                .await
                .unwrap()
                .iter()
                .all(|node| node.fqn == "src/b.rs::a_b%")
        );
    }

    #[tokio::test]
    async fn delete_files_under_prefix_matches_literal_directory() {
        let (store, _dir) = new_store().await;
        for (path, name) in [
            ("src/a_b%/one.rs", "one"),
            ("src/a_b%/sub/two.rs", "two"),
            ("src/axb%/keep.rs", "keep"),
            ("src/a_bX/keep.rs", "also_keep"),
            ("src/a_b%more/keep.rs", "third_keep"),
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
                            content: String::new(),
                        }],
                        edges: vec![],
                        call_sites: vec![],
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(
            store.delete_files_under_prefix("src/a_b%").await.unwrap(),
            2
        );
        let files = store.indexed_file_mtimes().await.unwrap();
        assert_eq!(files.len(), 3);
        assert!(files.keys().all(|path| path.contains("keep.rs")));
        assert!(
            store
                .file_symbols("src/a_b%/one.rs")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.file_symbols("src/axb%/keep.rs").await.unwrap().len(),
            1
        );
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
        assert!(callers.iter().any(|c| c.from_node.fqn == "src/lib.rs::Foo"));
    }

    #[tokio::test]
    async fn callers_empty_for_unreferenced_node() {
        let (store, _dir) = sample_store().await;
        assert!(store.callers("src/lib.rs").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn callees_lists_outgoing_edges() {
        let (store, _dir) = sample_store().await;
        let callees = store.callees("src/lib.rs::Foo").await.unwrap();
        assert!(callees.iter().any(|(fqn, _)| fqn == "src/lib.rs::Foo::new"));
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
                .iter()
                .any(|(node, _)| node.fqn == "src/lib.rs::Foo")
        );
    }

    #[tokio::test]
    async fn neighbors_kind_filter_excludes_mismatched() {
        let (store, _dir) = sample_store().await;
        let n = store
            .neighbors("src/lib.rs::Foo", Some(EdgeKind::Imports))
            .await
            .unwrap();
        assert!(n.outgoing.is_empty());
        assert!(n.incoming.is_empty());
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
        for prefix in [None, Some("src"), Some("src/lib.rs")] {
            let result = match prefix {
                Some(prefix) => store.delete_files_under_prefix(prefix).await.map(|_| ()),
                None => store.delete_file("src/lib.rs").await,
            };
            let error = result.unwrap_err();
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
                GraphStore::persisted_call_sites(&store.read_conn)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn call_sites_persist_cascade_and_reindex() {
        let (store, _dir) = sample_store().await;
        let sites = GraphStore::persisted_call_sites(&store.read_conn)
            .await
            .unwrap();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].1, "src/lib.rs::Foo::new");
        assert_eq!(sites[0].2, "Foo");
        assert_eq!(sites[0].3, Language::Rust);

        let mut updated = sample_result();
        updated.call_sites = vec![("src/lib.rs::Foo::new".into(), "new".into())];
        store
            .index_file("src/lib.rs", Language::Rust, 2, updated)
            .await
            .unwrap();
        let sites = GraphStore::persisted_call_sites(&store.read_conn)
            .await
            .unwrap();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].2, "new");

        store.delete_file("src/lib.rs").await.unwrap();
        assert!(
            GraphStore::persisted_call_sites(&store.read_conn)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delete_files_under_prefix_removes_nested_and_exact_matches() {
        let (store, _dir) = new_store().await;
        let empty = || ParseResult {
            nodes: vec![],
            edges: vec![],
            call_sites: vec![],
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
        let mtimes = store.indexed_file_mtimes().await.unwrap();
        assert!(!mtimes.contains_key("cmd/root.go"));
        assert!(!mtimes.contains_key("cmd/deploy.go"));
        assert_eq!(mtimes.get("other/keep.go"), Some(&1));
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
                    content: String::new(),
                },
                ParsedNode {
                    kind: NodeKind::Fn,
                    name: "bar".into(),
                    fqn: "src/lib.rs::bar".into(),
                    line: 1,
                    col: 0,
                    content: "fn bar() {}".into(),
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
        let (neighbors, traversal, stats, semantic) = tokio::join!(
            store.neighbors("src/lib.rs::Foo", None),
            store.traverse("src/lib.rs::Foo", TraverseDir::Both, 2),
            store.stats(),
            store.semantic_search(&[1.0, 0.0], Some(Language::Rust), None, 1),
        );
        let neighbors = neighbors.unwrap();
        assert!(neighbors.outgoing.is_empty());
        assert!(neighbors.incoming.is_empty());
        let traversal = traversal.unwrap();
        assert!(traversal.nodes.is_empty());
        assert!(traversal.edges.is_empty());
        let stats = stats.unwrap();
        assert_eq!(
            (stats.total_nodes, stats.total_edges, stats.total_files),
            (0, 0, 0)
        );
        assert!(semantic.unwrap().is_empty());

        // Hydrating discovered nodes and counts from the unchanged snapshot after the commit
        let edges = super::get_edges_from(&tx, start.id).await.unwrap();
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
    async fn index_files_records_all_paths_in_one_batch() {
        let (store, _dir) = new_store().await;
        let empty = || ParseResult {
            nodes: vec![],
            edges: vec![],
            call_sites: vec![],
        };
        store
            .index_files(vec![
                ("src/a.rs".into(), Language::Rust, 1, empty()),
                ("src/b.rs".into(), Language::Rust, 2, empty()),
            ])
            .await
            .unwrap();
        let mtimes = store.indexed_file_mtimes().await.unwrap();
        assert_eq!(mtimes.len(), 2);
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
            content: "var _ = value".into(),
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
        let store = Arc::new(GraphStore::open(&path, "test-model", 2).await.unwrap());
        scan_project(&root, &root, &store).await.unwrap();
        resolve_call_graph(&store).await.unwrap();

        fs::rename(root.join("old.rs"), root.join("new.rs")).unwrap();
        assert!(scan_project(&root, &root, &store).await.unwrap());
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
        assert!(resolve_call_graph(&store).await.is_err());
        assert_eq!(
            store.callees("main.rs::caller").await.unwrap(),
            [("old.rs::callee".into(), EdgeKind::Calls)]
        );
        drop(store);

        let store = Arc::new(GraphStore::open(&path, "test-model", 2).await.unwrap());
        store
            .write_conn
            .lock()
            .await
            .execute("drop trigger fail_calls", ())
            .await
            .unwrap();
        assert!(!scan_project(&root, &root, &store).await.unwrap());
        resolve_call_graph(&store).await.unwrap();
        assert_eq!(
            store.callees("main.rs::caller").await.unwrap(),
            [("new.rs::callee".into(), EdgeKind::Calls)]
        );
        store
            .rebuild_calls(|_, _, _| panic!("clean call graph must not be rebuilt"))
            .await
            .unwrap();
    }
}
