use std::{fmt::Display, io::Write, path::PathBuf, str::FromStr, sync::Arc};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::{
    config::Config,
    db::{EdgeKind, GraphStore, Language, NodeKind, TraverseDir},
    embedding::EmbeddingService,
    indexer,
    output::{
        callees_json, callers_json, hubs_json, neighbors_json, nodes_json, semantic_json,
        traverse_json,
    },
};

/// Parses top-level server and graph management commands.
#[derive(Parser)]
#[command(name = "graphlite-mcp", version, about)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) config: Config,

    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Selects server mode or direct graph management.
#[derive(Subcommand)]
pub(crate) enum Command {
    /// Runs the MCP server over stdio.
    Serve,
    /// Runs one graph tool directly against the project database.
    Tool(Box<ToolArgs>),
}

/// Holds direct tool output and command selection.
#[derive(Args)]
pub(crate) struct ToolArgs {
    /// Output format for direct tool commands.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text, global = true)]
    format: OutputFormat,

    #[command(subcommand)]
    command: ToolCommand,
}

/// Selects a direct graph operation.
#[derive(Subcommand)]
enum ToolCommand {
    /// Re-indexes the project or one project-relative path.
    Index(IndexArgs),
    /// Shows graph-level statistics.
    Stats,
    /// Finds symbols by case-sensitive name prefix.
    Find(FindArgs),
    /// Finds symbols by semantic meaning.
    SemanticSearch(SemanticSearchArgs),
    /// Lists all symbols in one source file.
    FileSymbols(FileSymbolsArgs),
    /// Lists nodes with edges pointing to one symbol.
    Callers(FqnArgs),
    /// Lists outgoing edges from one symbol.
    Callees(FqnArgs),
    /// Lists immediate incoming and outgoing neighbors.
    Neighbors(NeighborsArgs),
    /// Traverses graph dependencies breadth first.
    Traverse(TraverseArgs),
    /// Lists nodes with the highest total edge degree.
    Hubs(HubsArgs),
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Args)]
struct IndexArgs {
    /// Project-relative source file or directory; omit to index everything.
    path: Option<String>,
}

#[derive(Args)]
struct FindArgs {
    /// Case-sensitive unqualified symbol name prefix.
    name: String,

    /// Exact source language: rust, go, or python.
    #[arg(long)]
    language: Option<String>,

    /// Exact node kind.
    #[arg(long)]
    kind: Option<String>,

    /// Maximum result count.
    #[arg(long)]
    limit: Option<i64>,
}

#[derive(Args)]
struct SemanticSearchArgs {
    /// Natural-language intent or code concept.
    query: String,

    /// Exact source language: rust, go, or python.
    #[arg(long)]
    language: Option<String>,

    /// Exact node kind.
    #[arg(long)]
    kind: Option<String>,

    /// Maximum result count.
    #[arg(long)]
    limit: Option<i64>,
}

#[derive(Args)]
struct FileSymbolsArgs {
    /// Exact project-relative source file path.
    file: String,
}

#[derive(Args)]
struct FqnArgs {
    /// Exact fully-qualified symbol name.
    fqn: String,
}

#[derive(Args)]
struct NeighborsArgs {
    /// Exact fully-qualified symbol name.
    fqn: String,

    /// Edge kind filter: contains, imports, implements, or calls.
    #[arg(long)]
    kind: Option<String>,
}

#[derive(Args)]
struct TraverseArgs {
    /// Exact fully-qualified symbol name.
    fqn: String,

    /// Maximum traversal depth.
    #[arg(long)]
    depth: Option<i64>,

    /// Edge direction: out, in, or both.
    #[arg(long)]
    direction: Option<String>,
}

#[derive(Args)]
struct HubsArgs {
    /// Number of high-degree nodes to return.
    #[arg(long)]
    top_n: Option<i64>,
}

/// Runs one graph operation without starting the MCP server.
pub(crate) async fn run(config: &Config, args: ToolArgs) -> Result<()> {
    let format = args.format;
    match args.command {
        ToolCommand::Index(args) => index(config, format, args).await,
        ToolCommand::Stats => stats(config, format).await,
        ToolCommand::Find(args) => find(config, format, args).await,
        ToolCommand::SemanticSearch(args) => semantic_search(config, format, args).await,
        ToolCommand::FileSymbols(args) => file_symbols(config, format, args).await,
        ToolCommand::Callers(args) => callers(config, format, args).await,
        ToolCommand::Callees(args) => callees(config, format, args).await,
        ToolCommand::Neighbors(args) => neighbors(config, format, args).await,
        ToolCommand::Traverse(args) => traverse(config, format, args).await,
        ToolCommand::Hubs(args) => hubs(config, format, args).await,
    }
}

async fn index(config: &Config, format: OutputFormat, args: IndexArgs) -> Result<()> {
    let (root, store) = open_store(config, true)
        .await?
        .expect("create mode must open a store");
    let target = args
        .path
        .map_or_else(|| root.clone(), |path| root.join(path));

    // Updating parsed nodes first, then resolving cross-file calls
    indexer::scan_project(&target, &root, &store).await?;
    indexer::resolve_call_graph(&root, &store).await?;
    indexer::refresh_embeddings(&store, &embedding(config)).await?;
    write_value(format, json!(store.stats().await?))
}

async fn stats(config: &Config, format: OutputFormat) -> Result<()> {
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, empty_stats());
    };
    write_value(format, json!(store.stats().await?))
}

async fn find(config: &Config, format: OutputFormat, args: FindArgs) -> Result<()> {
    if args.name.trim().is_empty() {
        bail!("name must not be blank");
    }
    let language: Option<Language> = parse_optional(args.language.as_deref())?;
    let kind: Option<NodeKind> = parse_optional(args.kind.as_deref())?;
    let limit = args.limit.unwrap_or(20).clamp(1, 100);
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!([]));
    };
    write_value(
        format,
        nodes_json(&store.find_nodes(&args.name, language, kind, limit).await?),
    )
}

async fn semantic_search(
    config: &Config,
    format: OutputFormat,
    args: SemanticSearchArgs,
) -> Result<()> {
    if args.query.trim().is_empty() {
        bail!("query must not be blank");
    }
    let language: Option<Language> = parse_optional(args.language.as_deref())?;
    let kind: Option<NodeKind> = parse_optional(args.kind.as_deref())?;
    if kind == Some(NodeKind::File) {
        bail!("kind 'file' is not searchable");
    }
    let limit = args.limit.unwrap_or(20).clamp(1, 100);
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!([]));
    };
    let (_, query_embedding) = embedding(config).embed_owned(args.query).await?;
    write_value(
        format,
        semantic_json(
            &store
                .semantic_search(&query_embedding, language, kind, limit)
                .await?,
        ),
    )
}

async fn file_symbols(config: &Config, format: OutputFormat, args: FileSymbolsArgs) -> Result<()> {
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!([]));
    };
    write_value(format, nodes_json(&store.file_symbols(&args.file).await?))
}

async fn callers(config: &Config, format: OutputFormat, args: FqnArgs) -> Result<()> {
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!([]));
    };
    write_value(format, callers_json(&store.callers(&args.fqn).await?))
}

async fn callees(config: &Config, format: OutputFormat, args: FqnArgs) -> Result<()> {
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!([]));
    };
    write_value(format, callees_json(&store.callees(&args.fqn).await?))
}

async fn neighbors(config: &Config, format: OutputFormat, args: NeighborsArgs) -> Result<()> {
    let kind: Option<EdgeKind> = parse_optional(args.kind.as_deref())?;
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!({ "outgoing": [], "incoming": [] }));
    };
    write_value(
        format,
        neighbors_json(&store.neighbors(&args.fqn, kind).await?),
    )
}

async fn traverse(config: &Config, format: OutputFormat, args: TraverseArgs) -> Result<()> {
    let direction = TraverseDir::parse(args.direction.as_deref()).map_err(anyhow::Error::msg)?;
    let depth = args.depth.unwrap_or(2).clamp(1, 5) as u32;
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!({ "nodes": [], "edges": [] }));
    };
    write_value(
        format,
        traverse_json(&store.traverse(&args.fqn, direction, depth).await?),
    )
}

async fn hubs(config: &Config, format: OutputFormat, args: HubsArgs) -> Result<()> {
    let top_n = args.top_n.unwrap_or(10).clamp(1, 50);
    let Some((_, store)) = open_store(config, false).await? else {
        return write_value(format, json!([]));
    };
    write_value(format, hubs_json(&store.hubs(top_n).await?))
}

async fn open_store(config: &Config, create: bool) -> Result<Option<(PathBuf, Arc<GraphStore>)>> {
    // Resolving the direct CLI project from explicit config or CWD
    let project_path = config
        .resolve_project_path(&[])
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let root = PathBuf::from(&project_path);
    let db_path = config.db_path_for(&project_path);
    if !create && !db_path.exists() {
        return Ok(None);
    }
    let model = config.embedding_model;
    let fastembed_model = model.into();
    let dimensions = fastembed::TextEmbedding::get_model_info(&fastembed_model)
        .map_err(|error| anyhow::anyhow!("configured embedding model is not supported: {error}"))?
        .dim;
    let store = GraphStore::open(&db_path, &model.to_string(), dimensions).await?;
    Ok(Some((root, Arc::new(store))))
}

fn embedding(config: &Config) -> EmbeddingService {
    EmbeddingService::new(config.embedding_model.into(), config.embedding_cache_dir())
}

fn parse_optional<T>(value: Option<&str>) -> Result<Option<T>>
where
    T: FromStr,
    T::Err: Display,
{
    value
        .map(str::parse::<T>)
        .transpose()
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

fn empty_stats() -> Value {
    json!({
        "total_nodes": 0,
        "total_edges": 0,
        "total_files": 0,
        "nodes_by_language": {},
        "nodes_by_kind": {},
    })
}

fn write_value(format: OutputFormat, value: Value) -> Result<()> {
    let text = match format {
        OutputFormat::Text => serde_toon::to_string(&value)?,
        OutputFormat::Json => serde_json::to_string_pretty(&value)?,
    };
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    output.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        output.write_all(b"\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serve_and_tool_namespaces() {
        assert!(matches!(
            Cli::try_parse_from(["graphlite-mcp", "serve"])
                .unwrap()
                .command,
            Command::Serve
        ));
        assert!(matches!(
            Cli::try_parse_from(["graphlite-mcp", "tool", "stats"])
                .unwrap()
                .command,
            Command::Tool(_)
        ));
    }

    #[test]
    fn defaults_to_jina_code_embeddings() {
        let cli = Cli::try_parse_from(["graphlite-mcp", "serve"]).unwrap();
        assert!(matches!(
            cli.config.embedding_model,
            crate::config::EmbeddingModel::JinaCode
        ));
    }

    #[test]
    fn parses_global_options_after_nested_subcommands() {
        let cli = Cli::try_parse_from([
            "graphlite-mcp",
            "tool",
            "find",
            "GraphStore",
            "--format",
            "json",
            "--project-path",
            "/tmp/project",
        ])
        .unwrap();
        assert_eq!(cli.config.explicit_project_path(), Some("/tmp/project"));
    }
}
