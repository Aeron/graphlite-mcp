use std::str::FromStr;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;

/// Parameters for the graph_index tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct IndexParams {
    /// Source file or directory under the selected project root. Accepts a
    /// project-relative path, the same path prefixed by the root directory name,
    /// or an absolute path inside the root. Omit to scan the entire project.
    pub(crate) path: Option<String>,
}

/// Parameters for the graph_find tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct FindParams {
    /// Case-sensitive prefix of an unqualified symbol name, not an FQN or
    /// full-text query.
    #[schemars(length(min = 1))]
    pub(crate) name: String,
    /// Exact source-language filter: "rust", "go", or "python".
    #[arg(long)]
    pub(crate) language: Option<String>,
    /// Exact node-kind filter: "file", "fn", "method", "struct", "enum",
    /// "trait", "interface", "class", "mod", "const", "var", "type", or
    /// "unknown". File nodes are excluded unless kind is "file".
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Maximum number of results to return (default 20, max 100).
    #[arg(long)]
    #[schemars(range(min = 1, max = 100))]
    pub(crate) limit: Option<i64>,
}

/// Parameters for the graph_semantic_search tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct SemanticSearchParams {
    /// Natural-language intent or concept to find in code.
    #[schemars(length(min = 1))]
    pub(crate) query: String,
    /// Exact source-language filter: "rust", "go", or "python".
    #[arg(long)]
    pub(crate) language: Option<String>,
    /// Exact non-file node-kind filter.
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Maximum number of results to return (default 20, max 100).
    #[arg(long)]
    #[schemars(range(min = 1, max = 100))]
    pub(crate) limit: Option<i64>,
}

/// Parameters for the graph_file_symbols tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct FileSymbolsParams {
    /// Source file under the selected project root. Accepts a project-relative
    /// path, the same path prefixed by the root directory name, or an absolute
    /// path inside the root.
    pub(crate) file: String,
}

/// Parameters for FQN-based graph tools.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct FqnParams {
    /// Exact FQN returned by another graph tool. Format:
    /// "{relative_file_path}::{container}::{name}" or
    /// "{relative_file_path}::{name}" for a top-level symbol.
    pub(crate) fqn: String,
}

/// Parameters for the graph_neighbors tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct NeighborsParams {
    /// Exact FQN returned by another graph tool.
    pub(crate) fqn: String,
    /// Exact edge-kind filter: "contains" (parent scope to child), "imports"
    /// (file to module or path), or "calls" (caller to callee).
    #[arg(long)]
    pub(crate) kind: Option<String>,
}

/// Parameters for the graph_traverse tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct TraverseParams {
    /// Exact FQN returned by another graph tool.
    pub(crate) fqn: String,
    /// Edge direction: "out" (default) follows dependencies, "in" follows
    /// dependents, and "both" follows the local neighborhood.
    #[arg(long)]
    pub(crate) direction: Option<String>,
    /// Maximum BFS depth (default 2, max 5).
    #[arg(long)]
    #[schemars(range(min = 1, max = 5))]
    pub(crate) depth: Option<i64>,
}

/// Parameters for the graph_hubs tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct HubsParams {
    /// Number of top hub nodes to return (default 10, max 50).
    #[arg(long)]
    #[schemars(range(min = 1, max = 50))]
    pub(crate) top_n: Option<i64>,
}

pub(crate) fn parse_optional<T>(value: Option<&str>) -> Result<Option<T>, T::Err>
where
    T: FromStr,
{
    value.map(str::parse).transpose()
}
