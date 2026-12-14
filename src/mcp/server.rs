use std::{path::Path, sync::Arc};

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    tool, tool_handler, tool_router,
};

use super::params::{
    EmptyParams, FileSymbolsParams, FindParams, FqnParams, HubsParams, IndexParams,
    NeighborsParams, SemanticSearchParams, TraverseParams,
};
use crate::{
    db::NodeKind,
    indexer,
    output::{
        callees_json, callers_json, file_symbols_json, hubs_json, neighbors_json, nodes_json,
        semantic_json, toon_text, traverse_json,
    },
    worker::ProjectHandle,
};

const INSTRUCTIONS: &str = include_str!("instructions.md");

pub struct GraphServer {
    project: Arc<ProjectHandle>,

    tool_router: ToolRouter<GraphServer>,
}

#[tool_router]
impl GraphServer {
    pub(crate) fn new(project: Arc<ProjectHandle>) -> Self {
        let tool_router = Self::routes(project.embedding().is_some());
        Self {
            project,
            tool_router,
        }
    }

    fn routes(semantic_search: bool) -> ToolRouter<Self> {
        let mut tool_router = Self::tool_router();
        if !semantic_search {
            tool_router.remove_route("graph_semantic_search");
        }
        tool_router
    }

    /// Re-scans the project (or a specific path) and updates the graph.
    #[tool(
        description = "Scan project or one source path. Omit `path` for whole project. Repair stale call edges. Refresh pending embeddings when enabled. `force=true` reparses files regardless of mtime and rebuilds call edges. Use force after parser upgrades. TOON object: updated counts."
    )]
    async fn graph_index(
        &self,
        Parameters(p): Parameters<IndexParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let root = self.project.root();
        let _maintenance = self.project.maintenance().lock().await;

        let result = async {
            let target = indexer::resolve_index_target(p.path.as_deref(), root)?;
            indexer::scan_project(&target, root, store, p.force).await?;
            indexer::resolve_call_graph(store, p.force).await?;
            if let Some(embedding) = self.project.embedding() {
                indexer::refresh_embeddings(store, embedding)
                    .await
                    .map_err(|error| {
                        error.context(
                            "structural index is available, but semantic embedding refresh failed",
                        )
                    })?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;

        match result {
            Ok(()) => {
                let stats = store.stats().await.map_err(tool_err_mcp)?;
                tool_ok(stats)
            }
            Err(e) => tool_err(e),
        }
    }

    /// Returns aggregate statistics for the code graph.
    #[tool(
        description = "Check graph first. If `total_nodes=0`, run `graph_index`. TOON object: node, edge, and file totals; node counts by language and kind."
    )]
    async fn graph_stats(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let stats = store.stats().await.map_err(tool_err_mcp)?;
        tool_ok(stats)
    }

    /// Finds nodes by name prefix.
    #[tool(
        description = "Find symbols by case-sensitive unqualified name prefix. Use grep for exact text. Optional `language` and `kind` filters. Skip file nodes unless `kind=file`. TOON rows: `fqn`, `kind`, `line`."
    )]
    async fn graph_find(
        &self,
        Parameters(p): Parameters<FindParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.name.trim().is_empty() {
            return tool_err("name must not be blank");
        }
        let limit = p.limit.unwrap_or(20).clamp(1, 100);

        let store = self.project.store();
        let nodes = store
            .find_nodes(&p.name, p.language, p.kind, limit)
            .await
            .map_err(tool_err_mcp)?;

        tool_ok(nodes_json(&nodes))
    }

    /// Finds code symbols by semantic meaning.
    #[tool(
        description = "Find symbols by intent, not name spelling. Example: 'retry failed requests'. Pass FQNs to `graph_neighbors` or `graph_traverse`. Optional `language` and non-file `kind` filters. TOON rows: `fqn`, `kind`, `file`, `line`, `score` (cosine similarity; higher is better)."
    )]
    async fn graph_semantic_search(
        &self,
        Parameters(p): Parameters<SemanticSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.query.trim().is_empty() {
            return tool_err("query must not be blank");
        }
        if p.kind == Some(NodeKind::File) {
            return tool_err("kind 'file' is not searchable");
        }
        let limit = p.limit.unwrap_or(20).clamp(1, 100);
        let store = self.project.store();
        let embedding = self
            .project
            .embedding()
            .ok_or_else(|| tool_err_mcp("semantic search is disabled"))?;
        let query_embedding = embedding.embed_owned(p.query).await.map_err(tool_err_mcp)?;
        let results = store
            .semantic_search(&query_embedding, p.language, p.kind, limit)
            .await
            .map_err(tool_err_mcp)?;
        tool_ok(semantic_json(&results))
    }

    /// Returns all symbols in a source file, ordered by line.
    #[tool(
        description = "Outline indexed source file. Unsure it matters? Call before reading. Use line numbers to read only needed ranges. Path: project-relative, root-prefixed, or absolute inside root. TOON object: normalized project-relative `file`, `symbols` table (`symbol`, `kind`, `line`) sorted by line. FQN = `file + '::' + symbol`; `symbol` keeps scopes like `Server::run`."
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
        let nodes = store.file_symbols(&file).await.map_err(tool_err_mcp)?;
        tool_ok(file_symbols_json(&file, &nodes).map_err(tool_err_mcp)?)
    }

    /// Returns nodes that have an edge pointing to the given target.
    #[tool(
        description = "Find incoming edges: callers (`calls`), importers (`imports`), parent scopes (`contains`). Pass exact target FQN or raw language-specific import path for importers. TOON rows: `fqn`, `kind` (node), `line`, `via` (edge kind), `confidence`. `extracted` = parser. `inferred` = call resolution; may miss polymorphic dispatch."
    )]
    async fn graph_callers(
        &self,
        Parameters(p): Parameters<FqnParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let callers = store.callers(&p.fqn).await.map_err(tool_err_mcp)?;
        tool_ok(callers_json(&callers))
    }

    /// Returns all outgoing edges from the given FQN.
    #[tool(
        description = "List all outgoing edges from exact FQN: `contains`, `imports`, `calls`. TOON rows: `to_fqn`, `kind` (edge), `confidence`. `extracted` = parser. `inferred` = call resolution; may miss polymorphic dispatch."
    )]
    async fn graph_callees(
        &self,
        Parameters(p): Parameters<FqnParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let callees = store.callees(&p.fqn).await.map_err(tool_err_mcp)?;
        tool_ok(callees_json(&callees))
    }

    /// Returns direct in/out neighbors of the node with the given FQN.
    #[tool(
        description = "One hop in and out from exact FQN. Lighter than `graph_traverse`. Optional `kind`: `contains`, `imports`, `calls`. TOON object: `outgoing` rows (`fqn`, `via`), `incoming` rows (`fqn`, `kind`, `line`, `via`). `via` = edge kind."
    )]
    async fn graph_neighbors(
        &self,
        Parameters(p): Parameters<NeighborsParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let neighbors = store
            .neighbors(&p.fqn, p.kind)
            .await
            .map_err(tool_err_mcp)?;

        tool_ok(neighbors_json(&neighbors))
    }

    /// Runs BFS traversal from the given FQN.
    #[tool(
        description = "Trace deeper chains with BFS. Find symbol first; pass exact start FQN. `direction`: `out` (default, outgoing), `in` (incoming), `both` (both ways). `depth`: 1-5, default 2. TOON object: `nodes` rows (`depth`, `fqn`, `kind`, `line`), `edges` rows (`from_fqn`, `kind`, `to_fqn`)."
    )]
    async fn graph_traverse(
        &self,
        Parameters(p): Parameters<TraverseParams>,
    ) -> Result<CallToolResult, McpError> {
        let direction = p.direction.unwrap_or_default();
        let depth = p.depth.unwrap_or(2).clamp(1, 5) as u32;

        let store = self.project.store();
        let result = store
            .traverse(&p.fqn, direction, depth)
            .await
            .map_err(tool_err_mcp)?;

        tool_ok(traverse_json(&result))
    }

    /// Returns the top-N nodes by total edge degree.
    #[tool(
        description = "Rank non-file nodes by total edge degree (incoming + outgoing). Use early to spot architecture hotspots. TOON rows: `fqn`, `kind`, `line`, `in_degree` (incoming edges), `out_degree` (outgoing edges)."
    )]
    async fn graph_hubs(
        &self,
        Parameters(p): Parameters<HubsParams>,
    ) -> Result<CallToolResult, McpError> {
        let top_n = p.top_n.unwrap_or(10).clamp(1, 50);
        let store = self.project.store();
        let hubs = store.hubs(top_n).await.map_err(tool_err_mcp)?;
        tool_ok(hubs_json(&hubs))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for GraphServer {
    fn get_info(&self) -> ServerConfig {
        server_info(self.project.embedding().is_some())
    }
}

pub(crate) fn server_info(semantic_search: bool) -> ServerConfig {
    let instructions = if semantic_search {
        concat!(
            include_str!("instructions.md"),
            "\n",
            include_str!("semantic-search.md")
        )
    } else {
        INSTRUCTIONS
    };
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new("graphlite", env!("CARGO_PKG_VERSION")))
        .with_instructions(instructions.to_owned())
}

/// Encodes uniform structured output as TOON text.
fn tool_ok(value: impl serde::Serialize) -> Result<CallToolResult, McpError> {
    let body =
        toon_text(value).map_err(|e| tool_err_mcp(format!("failed to encode TOON output: {e}")))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

fn tool_err(msg: impl std::fmt::Display) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(format!(
        "{msg:#}"
    ))]))
}

fn tool_err_mcp(msg: impl std::fmt::Display) -> McpError {
    McpError::internal_error(format!("{msg:#}"), None)
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn tool_errors_preserve_source_chains() {
        let error = || anyhow::anyhow!("missing model").context("embedding inference failed");
        let expected = "embedding inference failed: missing model";
        assert_eq!(tool_err_mcp(error()).message, expected);
        let result = serde_json::to_value(tool_err(error()).unwrap()).unwrap();
        assert_eq!(result["content"][0]["text"], expected);
    }

    #[test]
    fn semantic_search_route_requires_opt_in() {
        assert!(!GraphServer::routes(false).has_route("graph_semantic_search"));
        assert!(GraphServer::routes(true).has_route("graph_semantic_search"));
    }

    #[test]
    fn traverse_schema_uses_compact_descriptions() {
        let routes = GraphServer::routes(false);
        let schema = &routes.get("graph_traverse").unwrap().input_schema;
        assert_eq!(
            schema["properties"]["direction"]["description"],
            "Edge direction: \"out\" (default, outgoing), \"in\" (incoming), or \"both\"."
        );
        let direction = &schema["$defs"]["TraverseDir"];
        assert_eq!(direction["description"], "BFS traversal direction.");
        let both = direction["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| variant["const"] == "both")
            .unwrap();
        assert_eq!(both["description"], "Incoming and outgoing edges.");
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    use crate::{
        db::types::{EdgeKind, Node},
        output::node_json,
    };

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
        let content = result.content[0]
            .as_text()
            .expect("expected text tool content");
        let actual: serde_json::Value = serde_toon::from_str(&content.text).unwrap();

        assert_eq!(actual, expected);
        assert!(content.text.starts_with("[2]{"));
    }

    #[test]
    fn empty_graph_results_use_canonical_toon_arrays() {
        for (expected, text) in [
            (serde_json::json!([]), "[]"),
            (
                serde_json::json!({"incoming": [], "outgoing": []}),
                "incoming: []\noutgoing: []",
            ),
        ] {
            let result = tool_ok(expected.clone()).unwrap();
            let content = result.content[0]
                .as_text()
                .expect("expected text tool content");
            assert_eq!(content.text, text);
            let actual: serde_json::Value = serde_toon::from_str(&content.text).unwrap();
            assert_eq!(actual, expected);
        }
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
        let content = result.content[0]
            .as_text()
            .expect("expected text tool content");
        let actual: serde_json::Value = serde_toon::from_str(&content.text).unwrap();

        assert_eq!(actual, expected);
        assert!(content.text.contains("nodes_by_language:\n  rust: 3"));
        assert!(!content.text.contains("[["));
    }
}
