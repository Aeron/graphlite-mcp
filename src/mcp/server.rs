use std::{path::Path, sync::Arc};

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};

use super::params::{
    EmptyParams, FileSymbolsParams, FindParams, FqnParams, HubsParams, IndexParams,
    NeighborsParams, TraverseParams,
};
use crate::{
    indexer,
    output::{
        callees_json, callers_json, file_symbols_json, hubs_json, neighbors_json, nodes_json,
        toon_text, traverse_json,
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
        Self {
            project,
            tool_router: Self::tool_router(),
        }
    }

    /// Re-scans the project (or a specific path) and updates the graph.
    #[tool(
        description = "Scan project or one source path. Omit `path` for whole project. Repair stale call edges. `force=true` reparses files regardless of mtime and rebuilds call edges. Use force after parser upgrades. TOON object: updated counts."
    )]
    async fn graph_index(
        &self,
        Parameters(p): Parameters<IndexParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let Some(_maintenance) = context
            .ct
            .run_until_cancelled(self.project.maintenance().lock())
            .await
        else {
            return Err(tool_err_mcp("request cancelled"));
        };

        let root = self.project.root();
        let target = match indexer::resolve_index_target(p.path.as_deref(), root) {
            Ok(target) => target,
            Err(error) => return tool_err(error),
        };
        // Checking again because a ready lock can win the cancellation race
        if context.ct.is_cancelled() {
            return Err(tool_err_mcp("request cancelled"));
        }

        // Holding maintenance through call repair even after cancellation
        match indexer::index_project(&target, root, self.project.store(), p.force).await {
            Ok(()) => tool_ok(self.project.stats().await.map_err(tool_err_mcp)?),
            Err(e) => tool_err(e),
        }
    }

    /// Returns aggregate statistics for the code graph.
    #[tool(
        description = "Check graph first. Poll while `startup=pending`. If startup failed or was skipped, counts are empty, or `calls_current=false`, run a full `graph_index` before relying on results. TOON: startup, call freshness, totals and grouped node counts."
    )]
    async fn graph_stats(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        tool_ok(self.project.stats().await.map_err(tool_err_mcp)?)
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
        let relative = match indexer::resolve_project_relative_path(Path::new(&p.file), root) {
            Ok(path) => path,
            Err(error) => return tool_err(error),
        };
        let file = match indexer::file_key(&relative) {
            Ok(file) => file,
            Err(error) => return tool_err(error),
        };
        let nodes = store.file_symbols(file).await.map_err(tool_err_mcp)?;
        tool_ok(file_symbols_json(file, &nodes).map_err(tool_err_mcp)?)
    }

    /// Returns nodes that have an edge pointing to the given target.
    #[tool(
        description = "Find incoming edges: callers (`calls`), importers (`imports`), parent scopes (`contains`). Pass exact target FQN or raw language-specific import path for importers. TOON object: `callers` (max 250 rows with `fqn`, `kind`, `line`, `via`, `confidence`) and `truncated`. `extracted` = parser. `inferred` = call resolution; may miss polymorphic dispatch."
    )]
    async fn graph_callers(
        &self,
        Parameters(p): Parameters<FqnParams>,
    ) -> Result<CallToolResult, McpError> {
        let store = self.project.store();
        let callers = store.callers(&p.fqn).await.map_err(tool_err_mcp)?;
        tool_ok(callers_json(&callers))
    }

    /// Returns a bounded list of outgoing edges from the given FQN.
    #[tool(
        description = "List outgoing edges from exact FQN: `contains`, `imports`, `calls`. TOON object: `callees` (max 250 rows with `to_fqn`, `kind`, `confidence`) and `truncated`. `extracted` = parser. `inferred` = call resolution; may miss polymorphic dispatch."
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
        description = "One hop in and out from exact FQN. Lighter than `graph_traverse`. Optional `kind`: `contains`, `imports`, `calls`. TOON object: `outgoing` rows (`fqn`, `via`), `incoming` rows (`fqn`, `kind`, `line`, `via`). `via` = edge kind. Max 250 rows per direction; check `outgoing_truncated` and `incoming_truncated`."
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
        description = "Trace deeper chains with BFS. Find symbol first; pass exact start FQN. `direction`: `out` (default, outgoing), `in` (incoming), `both` (both ways). `depth`: 1-5, default 2. TOON object: `nodes` (max 250; `depth`, `fqn`, `kind`, `line`), `edges` (max 500; `from_fqn`, `kind`, `to_fqn`), and `truncated`."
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
        server_info()
    }
}

pub(crate) fn server_info() -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new("graphlite", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS.to_owned())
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
    use std::{future::poll_fn, pin::pin, time::Duration};

    use rmcp::ServiceExt;
    use tokio::{io::duplex, sync::Notify};

    use super::*;
    use crate::worker::{Registry, test_spec};

    struct IndexProbe {
        server: GraphServer,
        waiting: Notify,
        finished: Notify,
    }

    impl ServerHandler for IndexProbe {
        fn get_info(&self) -> ServerConfig {
            self.server.get_info()
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, McpError> {
            let mut call = pin!(self.server.call_tool(request, context));
            let result = poll_fn(|cx| {
                let poll = call.as_mut().poll(cx);
                if poll.is_pending() {
                    self.waiting.notify_one();
                }
                poll
            })
            .await;
            self.finished.notify_one();
            result
        }
    }

    #[tokio::test]
    async fn cancelled_graph_index_leaves_the_store_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let project = Registry::default()
            .project(&test_spec(dir.path(), &dir.path().join("graph.db"), false))
            .await
            .unwrap();
        let barrier = project.maintenance().lock().await;
        std::fs::write(dir.path().join("queued.rs"), "fn queued() {}\n").unwrap();
        let before = project.store().indexed_file_mtimes().await.unwrap();
        assert!(before.is_empty());

        let probe = IndexProbe {
            server: GraphServer::new(Arc::clone(&project)),
            waiting: Notify::new(),
            finished: Notify::new(),
        };
        let (upstream, downstream) = duplex(4096);
        tokio::time::timeout(Duration::from_secs(5), async {
            let (worker, client) = tokio::join!(probe.serve(upstream), ().serve(downstream));
            let worker = worker.unwrap();
            let client = client.unwrap();
            let params = CallToolRequestParams::new("graph_index").with_arguments(
                JsonObject::from_iter([("path".into(), "queued.rs".into()), ("force".into(), true.into())]),
            );

            // Dropping the request only after its handler is waiting for maintenance
            {
                let mut request = pin!(client.peer().call_tool(params));
                tokio::select! {
                    result = &mut request => panic!("graph_index finished before cancellation: {result:?}"),
                    () = worker.service().waiting.notified() => {}
                }
            }
            worker.service().finished.notified().await;
        })
        .await
        .expect("cancelled graph_index did not finish while maintenance was held");

        drop(barrier);
        let _maintenance = project.maintenance().lock().await;
        assert_eq!(project.store().indexed_file_mtimes().await.unwrap(), before);
    }

    #[test]
    fn tool_errors_preserve_source_chains() {
        let error = || anyhow::anyhow!("database unavailable").context("index failed");
        let expected = "index failed: database unavailable";
        assert_eq!(tool_err_mcp(error()).message, expected);
        let result = serde_json::to_value(tool_err(error()).unwrap()).unwrap();
        assert_eq!(result["content"][0]["text"], expected);
    }

    #[test]
    fn traverse_schema_uses_compact_descriptions() {
        let routes = GraphServer::tool_router();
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
        db::types::{EdgeKind, Node, NodeKind},
        output::node_json,
    };

    fn node() -> Node {
        Node {
            id: 42,
            kind: NodeKind::Method,
            fqn: "src/main.rs::Server::run".into(),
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
        let edges = crate::db::types::EdgeList {
            rows: vec![
                ("src/main.rs::main".into(), EdgeKind::Contains),
                ("src/main.rs::Server::run".into(), EdgeKind::Calls),
            ],
            truncated: false,
        };
        assert_eq!(
            callees_json(&edges)["callees"],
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
            calls_current: true,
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
            "calls_current": true,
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
