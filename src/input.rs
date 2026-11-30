use clap::{Args, ValueEnum, builder::TypedValueParser};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::db::{EdgeKind, Language, NodeKind, TraverseDir};

/// Parameters for the graph_index tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct IndexParams {
    /// Source file or directory under the selected project root. Accepts a
    /// project-relative path, the same path prefixed by the root directory name,
    /// or an absolute path inside the root. Omit to scan the entire project.
    #[schemars(
        description = "Source file or directory under project root. Project-relative path,\n\
            same path prefixed by root directory name, or absolute path inside root.\n\
            Omit to scan whole project."
    )]
    pub(crate) path: Option<String>,
    /// Reparse files in scope regardless of mtime and rebuild call edges.
    #[arg(long)]
    #[serde(default)]
    #[schemars(
        description = "Forced reparse of files in scope regardless of mtime; rebuilds call edges."
    )]
    pub(crate) force: bool,
}

/// Parameters for the graph_find tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct FindParams {
    /// Case-sensitive prefix of an unqualified symbol name, not an FQN or
    /// full-text query.
    #[schemars(
        description = "Case-sensitive unqualified name prefix. No FQN or full-text query.",
        length(min = 1)
    )]
    pub(crate) name: String,
    /// Exact source-language filter: "rust", "go", or "python".
    #[arg(long, value_enum)]
    pub(crate) language: Option<Language>,
    /// Exact node-kind filter: "file", "fn", "method", "struct", "enum",
    /// "trait", "interface", "class", "mod", "const", "var", "type", or
    /// "unknown". File nodes are excluded unless kind is "file".
    #[arg(long, value_enum)]
    #[schemars(
        description = "Exact node-kind filter: \"file\", \"fn\", \"method\", \"struct\", \"enum\",\n\
            \"trait\", \"interface\", \"class\", \"mod\", \"const\", \"var\", \"type\", or\n\
            \"unknown\". No file nodes unless kind is \"file\"."
    )]
    pub(crate) kind: Option<NodeKind>,
    /// Maximum number of results to return (default 20, max 100).
    #[arg(long)]
    #[schemars(
        description = "Result limit (default 20, max 100).",
        range(min = 1, max = 100)
    )]
    pub(crate) limit: Option<i64>,
}

/// Parameters for the graph_semantic_search tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct SemanticSearchParams {
    /// Natural-language intent or concept to find in code.
    #[schemars(description = "Natural-language intent or concept.", length(min = 1))]
    pub(crate) query: String,
    /// Exact source-language filter: "rust", "go", or "python".
    #[arg(long, value_enum)]
    pub(crate) language: Option<Language>,
    /// Exact non-file node-kind filter.
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(
        NodeKind::value_variants().iter().filter(|kind| **kind != NodeKind::File)
            .filter_map(ValueEnum::to_possible_value)
    ).map(|value| value.parse::<NodeKind>().expect("validated node kind")))]
    #[schemars(extend("not" = serde_json::json!({"const": "file"})))]
    pub(crate) kind: Option<NodeKind>,
    /// Maximum number of results to return (default 20, max 100).
    #[arg(long)]
    #[schemars(
        description = "Result limit (default 20, max 100).",
        range(min = 1, max = 100)
    )]
    pub(crate) limit: Option<i64>,
}

/// Parameters for the graph_file_symbols tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct FileSymbolsParams {
    /// Source file under the selected project root. Accepts a project-relative
    /// path, the same path prefixed by the root directory name, or an absolute
    /// path inside the root.
    #[schemars(
        description = "Source file under project root. Project-relative path, same path prefixed\n\
            by root directory name, or absolute path inside root."
    )]
    pub(crate) file: String,
}

/// Parameters for FQN-based graph tools.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct FqnParams {
    /// Exact FQN returned by another graph tool. Format:
    /// "{relative_file_path}::{container}::{name}" or
    /// "{relative_file_path}::{name}" for a top-level symbol.
    #[schemars(
        description = "Exact FQN: \"{relative_file_path}::{container}::{name}\" or\n\
            \"{relative_file_path}::{name}\" for top-level symbols.\n\
            For importers, use raw import path."
    )]
    pub(crate) fqn: String,
}

/// Parameters for the graph_neighbors tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct NeighborsParams {
    /// Exact FQN returned by another graph tool.
    #[schemars(description = "Exact FQN from another graph tool.")]
    pub(crate) fqn: String,
    /// Exact edge-kind filter: "contains" (parent scope to child), "imports"
    /// (file to module or path), or "calls" (caller to callee).
    #[arg(long, value_enum)]
    pub(crate) kind: Option<EdgeKind>,
}

/// Parameters for the graph_traverse tool.
#[derive(Args, Debug, Deserialize, JsonSchema)]
pub(crate) struct TraverseParams {
    /// Exact FQN returned by another graph tool.
    #[schemars(description = "Exact FQN from another graph tool.")]
    pub(crate) fqn: String,
    /// Edge direction: "out" (default) follows dependencies, "in" follows
    /// dependents, and "both" follows the local neighborhood.
    #[arg(long, value_enum)]
    #[schemars(
        description = "Edge direction: \"out\" (default, outgoing), \"in\" (incoming), or \"both\"."
    )]
    pub(crate) direction: Option<TraverseDir>,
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
    #[schemars(
        description = "Hub count (default 10, max 50).",
        range(min = 1, max = 50)
    )]
    pub(crate) top_n: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn filters_deserialize_as_enums_and_reject_unknown_values() {
        let params: FindParams =
            serde_json::from_value(json!({"name": "run", "language": "rust", "kind": "fn"}))
                .unwrap();
        assert_eq!(params.language, Some(Language::Rust));
        assert_eq!(params.kind, Some(NodeKind::Fn));
        for value in [
            json!({"name": "run", "language": "invalid"}),
            json!({"name": "run", "kind": "invalid"}),
        ] {
            assert!(serde_json::from_value::<FindParams>(value).is_err());
        }
        let params: NeighborsParams =
            serde_json::from_value(json!({"fqn": "run", "kind": "calls"})).unwrap();
        assert_eq!(params.kind, Some(EdgeKind::Calls));
        assert!(
            serde_json::from_value::<NeighborsParams>(json!({"fqn": "run", "kind": "invalid"}))
                .is_err()
        );
        let params: TraverseParams =
            serde_json::from_value(json!({"fqn": "run", "direction": "both"})).unwrap();
        assert_eq!(params.direction, Some(TraverseDir::Both));
        let params: TraverseParams = serde_json::from_value(json!({"fqn": "run"})).unwrap();
        assert_eq!(params.direction.unwrap_or_default(), TraverseDir::Out);
        assert!(
            serde_json::from_value::<TraverseParams>(json!({"fqn": "run", "direction": "invalid"}))
                .is_err()
        );
    }

    #[test]
    fn filter_schemas_expose_exact_enum_values() {
        let schema = to_value(schemars::schema_for!(SemanticSearchParams)).unwrap();
        assert_eq!(
            schema["properties"]["kind"]["not"],
            json!({"const": "file"})
        );
        let values = |definition: &serde_json::Value| {
            definition.get("enum").cloned().unwrap_or_else(|| {
                definition["oneOf"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|variant| variant["const"].clone())
                    .collect()
            })
        };
        let schema = to_value(schemars::schema_for!(FindParams)).unwrap();
        assert_eq!(
            schema["$defs"]["Language"]["enum"],
            json!(["rust", "go", "python"])
        );
        assert_eq!(
            values(&schema["$defs"]["NodeKind"]),
            json!([
                "file",
                "fn",
                "method",
                "struct",
                "enum",
                "trait",
                "interface",
                "class",
                "mod",
                "const",
                "var",
                "type",
                "unknown"
            ])
        );
        let schema = to_value(schemars::schema_for!(NeighborsParams)).unwrap();
        assert_eq!(
            values(&schema["$defs"]["EdgeKind"]),
            json!(["contains", "imports", "calls"])
        );
        let schema = to_value(schemars::schema_for!(TraverseParams)).unwrap();
        assert_eq!(
            values(&schema["$defs"]["TraverseDir"]),
            json!(["out", "in", "both"])
        );
    }
}
