use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::anyhow;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    serde_json,
    service::{NotificationContext, QuitReason},
    tool, tool_handler, tool_router,
};
use tokio::sync::{Mutex, Notify, OnceCell};

use super::params::{
    EmptyParams, FileSymbolsParams, FindParams, FqnParams, HubsParams, IndexParams,
    NeighborsParams, SemanticSearchParams, TraverseParams, parse_optional,
};
use crate::{
    config::Config,
    db::{EdgeKind, GraphStore, Language, LeaderGuard, NodeKind, TraverseDir},
    embedding::EmbeddingService,
    indexer::{self, watcher::FileWatcher},
    output::{
        callees_json, callers_json, hubs_json, neighbors_json, nodes_json, semantic_json,
        traverse_json,
    },
};

const INSTRUCTIONS: &str = include_str!("instructions.md");

pub struct GraphServer {
    /// Resolved absolute path to the project root directory.
    project_root: OnceLock<PathBuf>,
    /// Graph database opened once and shared with background tasks.
    store: OnceCell<Arc<GraphStore>>,
    /// File watcher; kept alive as long as the server runs.
    _watcher: OnceLock<FileWatcher>,
    _leader: OnceLock<Arc<LeaderGuard>>,
    maintenance: Arc<Mutex<()>>,
    embedding: EmbeddingService,
    config: Config,
    shutdown: Arc<Notify>,

    #[allow(dead_code)]
    tool_router: ToolRouter<GraphServer>,
}

#[tool_router]
impl GraphServer {
    pub fn new(config: Config) -> Self {
        let embedding = EmbeddingService::new(
            config.embedding_model,
            config.embedding_cache_dir(),
            config.embedding_max_batch_size,
        );
        let mut tool_router = Self::tool_router();
        if config.no_semantic_search {
            tool_router.remove_route("graph_semantic_search");
        }
        GraphServer {
            project_root: OnceLock::new(),
            store: OnceCell::new(),
            _watcher: OnceLock::new(),
            _leader: OnceLock::new(),
            maintenance: Arc::new(Mutex::new(())),
            embedding,
            config,
            shutdown: Arc::new(Notify::new()),
            tool_router,
        }
    }

    /// Drives the MCP server to completion over stdio.
    pub async fn run(self) -> anyhow::Result<()> {
        let shutdown = Arc::clone(&self.shutdown);
        let service = self.serve(rmcp::transport::stdio()).await?;
        tracing::info!("graphlite-mcp listening; project root resolves on initialize");

        tokio::select! {
            result = service.waiting() => {
                match &result {
                    Ok(QuitReason::Closed | QuitReason::Cancelled) => {
                        tracing::debug!(reason = ?result, "server stopped");
                    }
                    Ok(QuitReason::JoinError(e)) => {
                        tracing::warn!(error = %e, "server send task failed");
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(error = %e, "server loop panicked");
                    }
                }
                result.map(|_| ()).map_err(anyhow::Error::from)
            }
            _ = shutdown.notified() => {
                tokio::task::yield_now().await;
                Err(anyhow!("exiting: initialization failed (see logs)"))
            }
        }
    }

    /// Returns the shared graph store, or an error when the project path was not
    /// resolved or the store has not finished opening yet.
    async fn store(&self) -> Result<&Arc<GraphStore>, McpError> {
        if self.project_root.get().is_none() {
            return Err(tool_err_mcp(
                "store unavailable: project path not yet resolved",
            ));
        }
        self.store.get().ok_or_else(|| {
            tool_err_mcp("graph store not yet available; initialization still in progress")
        })
    }

    /// Re-scans the project (or a specific path) and updates the graph.
    #[tool(
        description = "Forces a fresh scan of the project or a source path under the selected project root, then refreshes the call graph when files changed and pending semantic embeddings whenever enabled. Accepts a project-relative path, the same path prefixed by the selected root directory name, or an absolute path inside the root. Runs incrementally and skips files unchanged since the last index. Requires this server to own database maintenance; followers return a tool error. Omit path to scan everything. Use after the final write when multiple writes may share a Unix-second mtime. Returns updated counts as a compact TOON object."
    )]
    async fn graph_index(
        &self,
        Parameters(p): Parameters<IndexParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.store().await?;
        if self._leader.get().is_none() {
            return tool_err(
                "graph index unavailable: another process owns database maintenance; restart this process after the leader exits",
            );
        }
        let root = self
            .project_root
            .get()
            .ok_or_else(|| tool_err_mcp("project root not resolved"))?;
        let _maintenance = self.maintenance.lock().await;

        let result = async {
            let target = match p.path {
                Some(path) => root.join(indexer::resolve_project_relative_path(
                    Path::new(&path),
                    root,
                )?),
                None => root.clone(),
            };
            let changed = indexer::scan_project(&target, root, store).await?;
            if changed {
                indexer::resolve_call_graph(store).await?;
            }
            if !self.config.no_semantic_search {
                indexer::refresh_embeddings(store, &self.embedding).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;

        match result {
            Ok(()) => {
                let stats = store
                    .stats()
                    .await
                    .map_err(|e| tool_err_mcp(e.to_string()))?;
                tool_ok(stats)
            }
            Err(e) => tool_err(e),
        }
    }

    /// Returns aggregate statistics for the code graph.
    #[tool(
        description = "Returns node, edge, and file counts for the code graph, broken down by language and kind, as a compact TOON object. Call this before other graph tools; if total_nodes is 0, run graph_index first."
    )]
    async fn graph_stats(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.store().await?;
        let stats = store
            .stats()
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;
        tool_ok(stats)
    }

    /// Finds nodes by name prefix.
    #[tool(
        description = "Locates code symbols by case-sensitive unqualified name prefix, not full text. Use graph_semantic_search for concepts and grep for exact text. Optional language and kind filters narrow results; file nodes are excluded unless kind is 'file'. Returns flat TOON rows with fqn, kind, and line."
    )]
    async fn graph_find(
        &self,
        Parameters(p): Parameters<FindParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.name.trim().is_empty() {
            return tool_err("name must not be blank");
        }
        let language: Option<Language> = parse_optional::<Language>(p.language.as_deref())
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        let kind: Option<NodeKind> = parse_optional::<NodeKind>(p.kind.as_deref())
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        let limit = p.limit.unwrap_or(20).clamp(1, 100);

        let store = self.store().await?;
        let nodes = store
            .find_nodes(&p.name, language, kind, limit)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;

        tool_ok(nodes_json(&nodes))
    }

    /// Finds code symbols by semantic meaning.
    #[tool(
        description = "Finds code symbols by semantic meaning rather than identifier spelling. Use for intent queries such as 'retry failed requests', then pass returned FQNs to graph_neighbors or graph_traverse. Optional language and non-file kind filters narrow results. Returns flat TOON rows with fqn, kind, file, line, and cosine similarity score; higher scores are better."
    )]
    async fn graph_semantic_search(
        &self,
        Parameters(p): Parameters<SemanticSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.query.trim().is_empty() {
            return tool_err("query must not be blank");
        }
        let language: Option<Language> = parse_optional::<Language>(p.language.as_deref())
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        let kind: Option<NodeKind> = parse_optional::<NodeKind>(p.kind.as_deref())
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        if kind == Some(NodeKind::File) {
            return tool_err("kind 'file' is not searchable");
        }
        let limit = p.limit.unwrap_or(20).clamp(1, 100);
        let store = self.store().await?;
        let query_embedding = self
            .embedding
            .embed_owned(p.query)
            .await
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        let results = store
            .semantic_search(&query_embedding, language, kind, limit)
            .await
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        tool_ok(semantic_json(&results))
    }

    /// Returns all symbols in a source file, ordered by line.
    #[tool(
        description = "Lists all code symbols in a known source file, ordered by line. Accepts a project-relative path, the same path prefixed by the selected root directory name, or an absolute path inside the root. Returns flat TOON rows with fqn, kind, and line."
    )]
    async fn graph_file_symbols(
        &self,
        Parameters(p): Parameters<FileSymbolsParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.store().await?;
        let root = self
            .project_root
            .get()
            .ok_or_else(|| tool_err_mcp("project root not resolved"))?;
        let file = match indexer::resolve_project_relative_path(Path::new(&p.file), root) {
            Ok(path) => path.to_string_lossy().replace('\\', "/"),
            Err(error) => return tool_err(error),
        };
        let nodes = store
            .file_symbols(&file)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;
        tool_ok(nodes_json(&nodes))
    }

    /// Returns nodes that have an edge pointing to the given FQN.
    #[tool(
        description = "Finds nodes with edges pointing to an exact FQN: callers ('calls'), importers ('imports'), or parent containers ('contains'). Returns flat TOON rows with fqn, node kind, line, edge kind as via, and confidence. 'extracted' is parser-derived; 'inferred' is call-resolution-derived and may miss polymorphic dispatch."
    )]
    async fn graph_callers(
        &self,
        Parameters(p): Parameters<FqnParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.store().await?;
        let callers = store
            .callers(&p.fqn)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;
        tool_ok(callers_json(&callers))
    }

    /// Returns all outgoing edges from the given FQN.
    #[tool(
        description = "Finds all outgoing edges from an exact FQN: what the node contains, imports, or calls. Returns flat TOON rows with to_fqn, edge kind, and confidence. 'extracted' is parser-derived; 'inferred' is call-resolution-derived and may miss polymorphic dispatch."
    )]
    async fn graph_callees(
        &self,
        Parameters(p): Parameters<FqnParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.store().await?;
        let callees = store
            .callees(&p.fqn)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;
        tool_ok(callees_json(&callees))
    }

    /// Returns direct in/out neighbors of the node with the given FQN.
    #[tool(
        description = "Returns immediate incoming and outgoing neighbors of an exact FQN; use for one-hop navigation around a known symbol, lighter than graph_traverse. Optional kind filter: 'contains', 'imports', or 'calls'. Flat TOON output has outgoing rows with fqn and edge kind as via; incoming rows also include node kind and line."
    )]
    async fn graph_neighbors(
        &self,
        Parameters(p): Parameters<NeighborsParams>,
    ) -> Result<CallToolResult, McpError> {
        let kind: Option<EdgeKind> = parse_optional::<EdgeKind>(p.kind.as_deref())
            .map_err(|error| tool_err_mcp(error.to_string()))?;
        let store = self.store().await?;
        let neighbors = store
            .neighbors(&p.fqn, kind)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;

        tool_ok(neighbors_json(&neighbors))
    }

    /// Runs BFS traversal from the given FQN.
    #[tool(
        description = "Traverses deeper dependency chains from an exact start FQN; use after locating a symbol, not for discovery from scratch. direction 'out' (default) follows dependencies, 'in' follows dependents, and 'both' follows the local neighborhood. depth is 1-5 (default 2). Returns TOON node rows with depth, fqn, kind, and line plus edge rows with from_fqn, kind, and to_fqn."
    )]
    async fn graph_traverse(
        &self,
        Parameters(p): Parameters<TraverseParams>,
    ) -> Result<CallToolResult, McpError> {
        let direction = match TraverseDir::parse(p.direction.as_deref()) {
            Ok(direction) => direction,
            Err(e) => return tool_err(e),
        };
        let depth = p.depth.unwrap_or(2).clamp(1, 5) as u32;

        let store = self.store().await?;
        let result = store
            .traverse(&p.fqn, direction, depth)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;

        tool_ok(traverse_json(&result))
    }

    /// Returns the top-N nodes by total edge degree.
    #[tool(
        description = "Returns the top nodes by total edge degree as flat TOON rows with fqn, kind, line, in_degree, and out_degree. Use early to orient in an unfamiliar project and find architectural hotspots. High out_degree means the node depends on many things; high in_degree means many things depend on it."
    )]
    async fn graph_hubs(
        &self,
        Parameters(p): Parameters<HubsParams>,
    ) -> Result<CallToolResult, McpError> {
        let top_n = p.top_n.unwrap_or(10).clamp(1, 50);
        let store = self.store().await?;
        let hubs = store
            .hubs(top_n)
            .await
            .map_err(|e| tool_err_mcp(e.to_string()))?;
        tool_ok(hubs_json(&hubs))
    }
}

#[tool_handler]
impl ServerHandler for GraphServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "graphlite-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS.to_string())
    }

    #[allow(deprecated)]
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        // Guarding against double-initialization; project_root is set as soon as the
        // path resolves, so it remains the correct sentinel even when DB open fails
        if self.project_root.get().is_some() {
            return;
        }

        let peer = context.peer.peer_info();
        let supports_roots = peer.is_some_and(|info| info.capabilities.roots.is_some());
        const LIST_ROOTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

        let root_uris = if supports_roots {
            match tokio::time::timeout(LIST_ROOTS_TIMEOUT, context.peer.list_roots()).await {
                Ok(Ok(result)) => result.roots.into_iter().map(|r| r.uri).collect::<Vec<_>>(),
                Ok(Err(e)) => {
                    tracing::warn!("list_roots failed: {e}");
                    vec![]
                }
                Err(_) => {
                    tracing::warn!("list_roots timed out; falling back to CWD");
                    vec![]
                }
            }
        } else {
            vec![]
        };

        let project_path = match self.config.resolve_project_path(&root_uris) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("fatal: {e}");
                let _ = context
                    .peer
                    .notify_logging_message(LoggingMessageNotificationParam::new(
                        LoggingLevel::Error,
                        serde_json::json!(e.to_string()),
                    ))
                    .await;
                self.shutdown.notify_one();
                return;
            }
        };

        let root = PathBuf::from(&project_path);
        let db_path = self.config.db_path_for(&project_path);
        tracing::info!(root = %root.display(), db = ?db_path, "resolved paths");

        let _ = self.project_root.set(root.clone());

        // Opening the database (creates it if absent)
        let model = self.config.embedding_model;
        let fastembed_model = model.into();
        let dimensions = fastembed::TextEmbedding::get_model_info(&fastembed_model)
            .expect("configured embedding model must be supported")
            .dim;
        let store = match GraphStore::open(&db_path, &model.to_string(), dimensions).await {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::error!("failed to open graph store: {e}");
                self.shutdown.notify_one();
                return;
            }
        };
        let leader = match LeaderGuard::try_acquire(&db_path) {
            Ok(leader) => leader,
            Err(error) => {
                tracing::error!(
                    db = %db_path.display(),
                    error = %error,
                    "failed to acquire database maintenance lock"
                );
                self.shutdown.notify_one();
                return;
            }
        };
        let Some(leader) = leader else {
            let _ = self.store.set(Arc::clone(&store));
            tracing::info!(
                db = %db_path.display(),
                "database maintenance owned by another process; running as follower with read-only maintenance"
            );
            return;
        };
        let leader = Arc::new(leader);
        let _ = self._leader.set(Arc::clone(&leader));
        let _ = self.store.set(Arc::clone(&store));
        tracing::info!(db = %db_path.display(), "database maintenance leader acquired");

        // Starting background maintenance when needed
        let scan_on_start = self.config.scan_on_start;
        let refresh_embeddings = !self.config.no_semantic_search;
        if scan_on_start || refresh_embeddings {
            let root_clone = root.clone();
            let store_clone = Arc::clone(&store);
            let embedding = self.embedding.clone();
            let maintenance = Arc::clone(&self.maintenance);
            let _leader = Arc::clone(&leader);
            tokio::spawn(async move {
                let _maintenance = maintenance.lock().await;
                let changed = if scan_on_start {
                    match indexer::scan_project(&root_clone, &root_clone, &store_clone).await {
                        Ok(changed) => changed,
                        Err(error) => {
                            tracing::error!("background scan failed: {error}");
                            false
                        }
                    }
                } else {
                    false
                };
                if changed && let Err(error) = indexer::resolve_call_graph(&store_clone).await {
                    tracing::error!("call-graph resolution failed: {error}");
                }
                if refresh_embeddings
                    && let Err(error) = indexer::refresh_embeddings(&store_clone, &embedding).await
                {
                    tracing::error!("semantic embedding refresh failed: {error}");
                }
                drop(_leader);
            });
        }

        // Starting the file watcher if configured
        if self.config.watch {
            let embedding = (!self.config.no_semantic_search).then(|| self.embedding.clone());
            match FileWatcher::spawn(
                root,
                Arc::clone(&store),
                Arc::clone(&leader),
                Arc::clone(&self.maintenance),
                embedding,
            ) {
                Ok(w) => {
                    if self._watcher.set(w).is_err() {
                        tracing::warn!("watcher already set");
                    } else {
                        tracing::info!("file watcher started");
                    }
                }
                Err(e) => {
                    tracing::warn!("file watcher failed to start: {e}");
                }
            }
        }
    }
}

/// Encodes uniform structured output as TOON text.
fn tool_ok(value: impl serde::Serialize) -> Result<CallToolResult, McpError> {
    let body = serde_toon::to_string(&value)
        .map_err(|e| tool_err_mcp(format!("failed to encode TOON output: {e}")))?;
    Ok(CallToolResult::success(vec![Content::text(body)]))
}

fn tool_err(msg: impl std::fmt::Display) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![Content::text(msg.to_string())]))
}

fn tool_err_mcp(msg: impl std::fmt::Display) -> McpError {
    McpError::internal_error(msg.to_string(), None)
}

#[cfg(test)]
mod server_tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn no_semantic_search_removes_mcp_tool() {
        let enabled = crate::cli::Cli::try_parse_from(["graphlite-mcp", "serve"]).unwrap();
        let enabled = GraphServer::new(enabled.config);
        assert!(enabled.tool_router.has_route("graph_semantic_search"));

        let disabled =
            crate::cli::Cli::try_parse_from(["graphlite-mcp", "serve", "--no-semantic-search"])
                .unwrap();
        let disabled = GraphServer::new(disabled.config);
        assert!(!disabled.tool_router.has_route("graph_semantic_search"));
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    use crate::{db::types::Node, output::node_json};

    fn node() -> Node {
        Node {
            id: 42,
            kind: NodeKind::Method,
            fqn: "src/main.rs::Server::run".into(),
            file: "src/main.rs".into(),
            line: 12,
        }
    }

    #[test]
    fn node_json_keeps_only_navigation_fields() {
        assert_eq!(
            node_json(&node()),
            serde_json::json!({
                "fqn": "src/main.rs::Server::run",
                "kind": "method",
                "line": 12,
            })
        );
    }

    #[test]
    fn edge_confidence_is_derived_from_kind() {
        let edges = vec![
            ("src/main.rs::main".into(), EdgeKind::Contains),
            ("src/main.rs::Server::run".into(), EdgeKind::Calls),
        ];
        assert_eq!(
            callees_json(&edges),
            serde_json::json!([
                {
                    "to_fqn": "src/main.rs::main",
                    "kind": "contains",
                    "confidence": "extracted",
                },
                {
                    "to_fqn": "src/main.rs::Server::run",
                    "kind": "calls",
                    "confidence": "inferred",
                },
            ])
        );
    }

    #[test]
    fn uniform_graph_rows_round_trip_as_toon() {
        let expected = serde_json::json!([
            {
                "fqn": "src/main.rs::Server::run",
                "kind": "method",
                "line": 12,
                "via": "calls",
                "confidence": "inferred",
            },
            {
                "fqn": "src/main.rs::main",
                "kind": "fn",
                "line": 30,
                "via": "contains",
                "confidence": "extracted",
            },
        ]);

        let result = tool_ok(expected.clone()).unwrap();
        let RawContent::Text(content) = &result.content[0].raw else {
            panic!("expected text tool content")
        };
        let actual: serde_json::Value = serde_toon::from_str(&content.text).unwrap();

        assert_eq!(actual, expected);
        assert!(content.text.starts_with("[2]{"));
    }

    #[test]
    fn aggregate_graph_stats_round_trip_as_toon_maps() {
        let stats = crate::db::types::GraphStats {
            total_nodes: 3,
            total_edges: 2,
            total_files: 1,
            nodes_by_language: std::collections::BTreeMap::from([("rust".into(), 3)]),
            nodes_by_kind: std::collections::BTreeMap::from([
                ("method".into(), 1),
                ("struct".into(), 1),
            ]),
        };
        let expected = serde_json::json!({
            "total_nodes": 3,
            "total_edges": 2,
            "total_files": 1,
            "nodes_by_language": { "rust": 3 },
            "nodes_by_kind": { "method": 1, "struct": 1 },
        });

        let result = tool_ok(stats).unwrap();
        let RawContent::Text(content) = &result.content[0].raw else {
            panic!("expected text tool content")
        };
        let actual: serde_json::Value = serde_toon::from_str(&content.text).unwrap();

        assert_eq!(actual, expected);
        assert!(content.text.contains("nodes_by_language:\n  rust: 3"));
        assert!(!content.text.contains("[["));
    }
}
