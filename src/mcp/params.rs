use schemars::JsonSchema;
use serde::Deserialize;

/// Parameters for the graph_index tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndexParams {
    /// Project-relative path to re-index (file or directory).
    /// When omitted, the entire project is scanned.
    pub path: Option<String>,
}

/// Parameters for the graph_find tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindParams {
    /// Name prefix to search for (case-sensitive).
    pub name: String,
    /// Filter by language: "rust", "go", or "python".
    pub language: Option<String>,
    /// Filter by node kind: "fn", "method", "struct", "enum", "class", etc.
    pub kind: Option<String>,
    /// Maximum number of results to return (default 20, max 100).
    pub limit: Option<i64>,
}

/// Parameters for the graph_file_symbols tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileSymbolsParams {
    /// Project-relative path to the source file (e.g. "src/db/store.rs").
    pub file: String,
}

/// Parameters for the graph_callers tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FqnParams {
    /// Fully-qualified name of the target node (e.g. "src/db/store.rs::GraphStore::open").
    pub fqn: String,
}

/// Parameters for the graph_neighbors tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NeighborsParams {
    /// Fully-qualified name of the node.
    pub fqn: String,
    /// Restrict to edges of this kind: "contains", "imports", "implements", or "calls".
    pub kind: Option<String>,
}

/// Parameters for the graph_traverse tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TraverseParams {
    /// Fully-qualified name of the start node.
    pub fqn: String,
    /// Edge direction: "out" (default), "in", or "both".
    pub direction: Option<String>,
    /// Maximum BFS depth (default 2, max 5).
    pub depth: Option<i64>,
}

/// Parameters for the graph_hubs tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct HubsParams {
    /// Number of top hub nodes to return (default 10, max 50).
    pub top_n: Option<i64>,
}

/// Empty parameter struct for tools that take no arguments.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyParams {}
