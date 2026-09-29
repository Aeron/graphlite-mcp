use std::{path::Path, sync::Arc};

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    tool, tool_handler, tool_router,
};

use super::params::{
    EmptyParams, FileSymbolsParams, FindParams, FqnParams, HubsParams, IndexParams,
    NeighborsParams, SemanticSearchParams, TraverseParams, parse_optional,
};
use crate::{
    db::{EdgeKind, Language, NodeKind, TraverseDir},
    indexer,
    output::{
        callees_json, callers_json, hubs_json, neighbors_json, nodes_json, semantic_json,
        traverse_json,
    },
    worker::ProjectHandle,
};

const INSTRUCTIONS: &str = include_str!("instructions.md");

pub struct GraphServer {
    project: Arc<ProjectHandle>,

    #[allow(dead_code)]
    tool_router: ToolRouter<GraphServer>,
}

#[tool_router]
impl GraphServer {
    pub(crate) fn new(project: Arc<ProjectHandle>, no_semantic_search: bool) -> Self {
        Self {
            project,
            tool_router: Self::routes(no_semantic_search),
        }
    }

    fn routes(no_semantic_search: bool) -> ToolRouter<Self> {
        let mut tool_router = Self::tool_router();
        if no_semantic_search {
            tool_router.remove_route("graph_semantic_search");
        }
        tool_router
    }

    /// Re-scans the project (or a specific path) and updates the graph.
    #[tool(
        description = "Forces a fresh scan of the project or a source path under the selected project root, then refreshes the call graph when files changed and pending semantic embeddings whenever enabled. Accepts a project-relative path, the same path prefixed by the selected root directory name, or an absolute path inside the root. Runs incrementally and skips files unchanged since the last index. Omit path to scan everything. Use after the final write when multiple writes may share a Unix-second mtime. Returns updated counts as a compact TOON object."
    )]
    async fn graph_index(
        &self,
        Parameters(p): Parameters<IndexParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let root = self.project.root();
        let _maintenance = self.project.maintenance().lock().await;

        let result = async {
            let target = match p.path {
                Some(path) => root.join(indexer::resolve_project_relative_path(
                    Path::new(&path),
                    root,
                )?),
                None => root.to_path_buf(),
            };
            let changed = indexer::scan_project(&target, root, store).await?;
            if changed {
                indexer::resolve_call_graph(store).await?;
            }
            if let Some(embedding) = self.project.embedding() {
                indexer::refresh_embeddings(store, embedding).await?;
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
        let store = self.project.store();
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

        let store = self.project.store();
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
        let store = self.project.store();
        let embedding = self
            .project
            .embedding()
            .ok_or_else(|| tool_err_mcp("semantic search is disabled"))?;
        let query_embedding = embedding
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
        let store = self.project.store();
        let root = self.project.root();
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

    /// Returns nodes that have an edge pointing to the given target.
    #[tool(
        description = "Finds nodes with edges pointing to an exact target: callers ('calls'), importers ('imports'), or parent containers ('contains'). Import targets are raw language-specific paths, not node FQNs; pass the raw path to find importers. Returns flat TOON rows with fqn, node kind, line, edge kind as via, and confidence. 'extracted' is parser-derived; 'inferred' is call-resolution-derived and may miss polymorphic dispatch."
    )]
    async fn graph_callers(
        &self,
        Parameters(p): Parameters<FqnParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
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
        let store = self.project.store();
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
        let store = self.project.store();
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

        let store = self.project.store();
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
        let store = self.project.store();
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
        server_info()
    }
}

pub(crate) fn server_info() -> ServerInfo {
    ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new(
            "graphlite-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS.to_string())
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
    use super::*;

    #[test]
    fn no_semantic_search_removes_mcp_tool() {
        assert!(GraphServer::routes(false).has_route("graph_semantic_search"));
        assert!(!GraphServer::routes(true).has_route("graph_semantic_search"));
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
