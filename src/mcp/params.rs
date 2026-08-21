use schemars::JsonSchema;
use serde::Deserialize;

/// Parameters for the graph_index tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndexParams {
    /// Project-relative source file or directory to re-index.
    /// When omitted, the entire project is scanned.
    pub path: Option<String>,
}

/// Parameters for the graph_find tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindParams {
    /// Case-sensitive prefix of an unqualified symbol name, not an FQN or
    /// full-text query.
    #[schemars(length(min = 1))]
    pub name: String,
    /// Exact source-language filter: "rust", "go", or "python".
    pub language: Option<String>,
    /// Exact node-kind filter: "file", "fn", "method", "struct", "enum",
    /// "trait", "interface", "class", "mod", "const", "var", "type", or
    /// "unknown". File nodes are excluded unless kind is "file".
    pub kind: Option<String>,
    /// Maximum number of results to return (default 20, max 100).
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<i64>,
}

/// Parameters for the graph_semantic_search tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SemanticSearchParams {
    /// Natural-language intent or concept to find in code.
    #[schemars(length(min = 1))]
    pub query: String,
    /// Exact source-language filter: "rust", "go", or "python".
    pub language: Option<String>,
    /// Exact non-file node-kind filter.
    pub kind: Option<String>,
    /// Maximum number of results to return (default 20, max 100).
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<i64>,
}

/// Parameters for the graph_file_symbols tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileSymbolsParams {
    /// Exact project-relative source file path (e.g. "src/db/store.rs").
    pub file: String,
}

/// Parameters for FQN-based graph tools.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FqnParams {
    /// Exact FQN returned by another graph tool. Format:
    /// "{relative_file_path}::{container}::{name}" or
    /// "{relative_file_path}::{name}" for a top-level symbol.
    pub fqn: String,
}

/// Parameters for the graph_neighbors tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NeighborsParams {
    /// Exact FQN returned by another graph tool.
    pub fqn: String,
    /// Exact edge-kind filter: "contains" (parent scope to child), "imports"
    /// (file to module or path), "implements" (type to trait or interface), or
    /// "calls" (caller to callee).
    pub kind: Option<String>,
}

/// Parameters for the graph_traverse tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TraverseParams {
    /// Exact FQN returned by another graph tool.
    pub fqn: String,
    /// Edge direction: "out" (default) follows dependencies, "in" follows
    /// dependents, and "both" follows the local neighborhood.
    pub direction: Option<String>,
    /// Maximum BFS depth (default 2, max 5).
    #[schemars(range(min = 1, max = 5))]
    pub depth: Option<i64>,
}

/// Parameters for the graph_hubs tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct HubsParams {
    /// Number of top hub nodes to return (default 10, max 50).
    #[schemars(range(min = 1, max = 50))]
    pub top_n: Option<i64>,
}

/// Empty parameter struct for tools that take no arguments.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyParams {}
