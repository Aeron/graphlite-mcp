use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::Arc,
};

use anyhow::Result;
use libsql::{Builder, Database, Value};

use super::{
    helpers::{get_edges_from, get_edges_to, get_node_by_fqn, get_node_by_id, parse_node_row, unix_secs},
    migrations,
    types::{
        Confidence, EdgeKind, EdgeWithNode, FileEntry, GraphStats, Language, Neighbors,
        Node, NodeKind, NodeWithDegree, ParseResult, TraverseDir, TraverseNode, TraverseResult,
    },
};

pub struct GraphStore {
    db: Arc<Database>,
}

impl GraphStore {
    /// Opens (or creates) the graph database at `path`, applying all pending migrations.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let db = Builder::new_local(path).build().await?;
        let conn = db.connect()?;
        migrations::run(&conn).await?;
        Ok(GraphStore { db: Arc::new(db) })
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
        let conn = self.db.connect()?;
        let now = unix_secs();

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
        for node in &result.nodes {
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

        tx.commit().await?;
        Ok(())
    }

    /// Removes all indexed data for a source file.
    pub async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let conn = self.db.connect()?;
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

    /// Returns the stored mtime for `rel_path`, or None when the file is not indexed.
    pub async fn file_mtime(&self, rel_path: &str) -> Result<Option<i64>> {
        let conn = self.db.connect()?;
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
        let conn = self.db.connect()?;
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
        let conn = self.db.connect()?;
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
        let conn = self.db.connect()?;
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
            let kind = kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains);
            let conf_str: String = row.get(12)?;
            let confidence = conf_str.parse::<Confidence>().unwrap_or(Confidence::Extracted);
            out.push(EdgeWithNode { from_node, to_fqn, kind, confidence });
        }
        Ok(out)
    }

    /// Returns all outgoing edges from the node with the given FQN.
    pub async fn callees(&self, fqn: &str) -> Result<Vec<(String, EdgeKind, Confidence)>> {
        let conn = self.db.connect()?;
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
            let kind = kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains);
            let conf_str: String = row.get(2)?;
            let confidence = conf_str.parse::<Confidence>().unwrap_or(Confidence::Extracted);
            out.push((to_fqn, kind, confidence));
        }
        Ok(out)
    }

    /// Returns immediate in/out neighbors of the node identified by `fqn`.
    pub async fn neighbors(&self, fqn: &str, kind_filter: Option<EdgeKind>) -> Result<Neighbors> {
        let conn = self.db.connect()?;

        // Collecting outgoing edges (to_fqn may be unresolved/external)
        let out_sql = if let Some(kf) = kind_filter {
            format!(
                "select to_fqn, kind from edges e
                 join nodes n on n.id = e.from_id
                 where n.fqn = ? and e.kind = '{}' order by e.kind",
                kf
            )
        } else {
            "select to_fqn, kind from edges e
             join nodes n on n.id = e.from_id
             where n.fqn = ? order by e.kind"
                .to_owned()
        };
        let mut rows = conn
            .query(
                &out_sql,
                libsql::params_from_iter([Value::Text(fqn.to_owned())]),
            )
            .await?;
        let mut outgoing: Vec<(String, EdgeKind)> = Vec::new();
        while let Some(row) = rows.next().await? {
            let to_fqn: String = row.get(0)?;
            let kind_str: String = row.get(1)?;
            let kind = kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains);
            outgoing.push((to_fqn, kind));
        }

        // Collecting incoming edges (only from nodes in our graph)
        let in_sql = if let Some(kf) = kind_filter {
            format!(
                "select n.id, n.kind, n.name, n.fqn, n.file, n.line, n.col,
                        n.language, n.confidence, n.indexed_at, e.kind
                 from edges e
                 join nodes n on n.id = e.from_id
                 where e.to_fqn = ? and e.kind = '{}' order by n.file, n.line",
                kf
            )
        } else {
            "select n.id, n.kind, n.name, n.fqn, n.file, n.line, n.col,
                    n.language, n.confidence, n.indexed_at, e.kind
             from edges e
             join nodes n on n.id = e.from_id
             where e.to_fqn = ? order by n.file, n.line"
                .to_owned()
        };
        let mut rows = conn
            .query(
                &in_sql,
                libsql::params_from_iter([Value::Text(fqn.to_owned())]),
            )
            .await?;
        let mut incoming: Vec<(Node, EdgeKind)> = Vec::new();
        while let Some(row) = rows.next().await? {
            let node = parse_node_row(&row)?;
            let kind_str: String = row.get(10)?;
            let kind = kind_str.parse::<EdgeKind>().unwrap_or(EdgeKind::Contains);
            incoming.push((node, kind));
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
        let conn = self.db.connect()?;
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
                    if let Some(target) = get_node_by_fqn(&conn, &to_fqn).await? {
                        if visited.insert(target.id) {
                            result_nodes.push(TraverseNode {
                                node: target.clone(),
                                depth: depth + 1,
                            });
                            queue.push_back((target.id, target.fqn, depth + 1));
                        }
                    }
                }
            }

            if matches!(direction, TraverseDir::In | TraverseDir::Both) {
                let in_edges = get_edges_to(&conn, &fqn).await?;
                for (caller_id, caller_fqn, kind) in in_edges {
                    result_edges.push((caller_fqn.clone(), fqn.clone(), kind));
                    if let Some(caller) = get_node_by_id(&conn, caller_id).await? {
                        if visited.insert(caller.id) {
                            result_nodes.push(TraverseNode {
                                node: caller.clone(),
                                depth: depth + 1,
                            });
                            queue.push_back((caller.id, caller_fqn, depth + 1));
                        }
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
        let conn = self.db.connect()?;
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
        let conn = self.db.connect()?;

        let mut rows = conn.query("select count(*) from nodes", ()).await?;
        let total_nodes: i64 = rows.next().await?.map(|r| r.get(0).unwrap_or(0)).unwrap_or(0);

        let mut rows = conn.query("select count(*) from edges", ()).await?;
        let total_edges: i64 = rows.next().await?.map(|r| r.get(0).unwrap_or(0)).unwrap_or(0);

        let mut rows = conn.query("select count(*) from files", ()).await?;
        let total_files: i64 = rows.next().await?.map(|r| r.get(0).unwrap_or(0)).unwrap_or(0);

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

    /// Returns all indexed file entries.
    #[allow(dead_code)]
    pub async fn indexed_files(&self) -> Result<Vec<FileEntry>> {
        let conn = self.db.connect()?;
        let mut rows = conn
            .query(
                "select path, language, mtime, indexed_at, node_count, edge_count
                 from files order by path",
                (),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let path: String = row.get(0)?;
            let lang_str: String = row.get(1)?;
            let mtime: i64 = row.get(2)?;
            let indexed_at: i64 = row.get(3)?;
            let node_count: i64 = row.get(4)?;
            let edge_count: i64 = row.get(5)?;
            out.push(FileEntry {
                path,
                language: lang_str.parse::<Language>().unwrap_or(Language::Rust),
                mtime,
                indexed_at,
                node_count,
                edge_count,
            });
        }
        Ok(out)
    }
}
