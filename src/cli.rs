use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    config::Config,
    db::{GraphStore, LeaderGuard},
    indexer,
    input::{
        FileSymbolsParams, FindParams, FqnParams, HubsParams, IndexParams, NeighborsParams,
        TraverseParams,
    },
    output::{
        callees_json, callers_json, file_symbols_json, hubs_json, neighbors_json, nodes_json,
        toon_text, traverse_json,
    },
};

/// Parses top-level server and graph management commands.
#[derive(Parser)]
#[command(name = "graphlite", version, about)]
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
    Index(IndexParams),
    /// Shows graph-level statistics.
    Stats,
    /// Finds symbols by case-sensitive name prefix.
    Find(FindParams),
    /// Lists all symbols in one source file.
    FileSymbols(FileSymbolsParams),
    /// Lists nodes with edges pointing to one symbol.
    Callers(FqnParams),
    /// Lists outgoing edges from one symbol.
    Callees(FqnParams),
    /// Lists immediate incoming and outgoing neighbors.
    Neighbors(NeighborsParams),
    /// Traverses graph dependencies breadth first.
    Traverse(TraverseParams),
    /// Lists nodes with the highest total edge degree.
    Hubs(HubsParams),
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

/// Runs one graph operation without starting the MCP server.
pub(crate) async fn run(config: &Config, args: ToolArgs) -> Result<()> {
    let format = args.format;
    match args.command {
        ToolCommand::Index(args) => index(config, format, args).await,
        ToolCommand::Stats => stats(config, format).await,
        ToolCommand::Find(args) => find(config, format, args).await,
        ToolCommand::FileSymbols(args) => file_symbols(config, format, args).await,
        ToolCommand::Callers(args) => callers(config, format, args).await,
        ToolCommand::Callees(args) => callees(config, format, args).await,
        ToolCommand::Neighbors(args) => neighbors(config, format, args).await,
        ToolCommand::Traverse(args) => traverse(config, format, args).await,
        ToolCommand::Hubs(args) => hubs(config, format, args).await,
    }
}

async fn index(config: &Config, format: OutputFormat, args: IndexParams) -> Result<()> {
    let project_path = config.resolve_project_path(&[])?;
    let root = indexer::canonical_project_root(Path::new(&project_path))?;
    let target = indexer::resolve_index_target(args.path.as_deref(), &root)?;

    // Opening storage only after validating the project and scan target
    config.prepare_db_dir()?;
    let db_path = config.db_path_for(&project_path);
    let _leader = LeaderGuard::try_acquire(&db_path)?.ok_or_else(|| {
        anyhow::anyhow!("cannot index: another process owns database maintenance")
    })?;
    let store = Arc::new(GraphStore::open(&db_path).await?);

    // Updating parsed nodes before derived graph data
    indexer::index_project(&target, &root, &store, args.force).await?;
    write_value(format, store.stats().await?)
}

async fn stats(config: &Config, format: OutputFormat) -> Result<()> {
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, empty_stats());
    };
    write_value(format, store.stats().await?)
}

async fn find(config: &Config, format: OutputFormat, args: FindParams) -> Result<()> {
    if args.name.trim().is_empty() {
        bail!("name must not be blank");
    }
    let limit = args.limit.unwrap_or(20).clamp(1, 100);
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, json!([]));
    };
    write_value(
        format,
        nodes_json(
            &store
                .find_nodes(&args.name, args.language, args.kind, limit)
                .await?,
        ),
    )
}

async fn file_symbols(
    config: &Config,
    format: OutputFormat,
    args: FileSymbolsParams,
) -> Result<()> {
    let (root, store) = open_store(config).await?;
    let relative = indexer::resolve_project_relative_path(args.file.as_ref(), &root)?;
    let file = indexer::file_key(&relative)?;
    let nodes = match store {
        Some(store) => store.file_symbols(file).await?,
        None => Vec::new(),
    };
    write_value(format, file_symbols_json(file, &nodes)?)
}

async fn callers(config: &Config, format: OutputFormat, args: FqnParams) -> Result<()> {
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, callers_json(&Default::default()));
    };
    write_value(format, callers_json(&store.callers(&args.fqn).await?))
}

async fn callees(config: &Config, format: OutputFormat, args: FqnParams) -> Result<()> {
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, callees_json(&Default::default()));
    };
    write_value(format, callees_json(&store.callees(&args.fqn).await?))
}

async fn neighbors(config: &Config, format: OutputFormat, args: NeighborsParams) -> Result<()> {
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, neighbors_json(&Default::default()));
    };
    write_value(
        format,
        neighbors_json(&store.neighbors(&args.fqn, args.kind).await?),
    )
}

async fn traverse(config: &Config, format: OutputFormat, args: TraverseParams) -> Result<()> {
    let direction = args.direction.unwrap_or_default();
    let depth = args.depth.unwrap_or(2).clamp(1, 5) as u32;
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, traverse_json(&Default::default()));
    };
    write_value(
        format,
        traverse_json(&store.traverse(&args.fqn, direction, depth).await?),
    )
}

async fn hubs(config: &Config, format: OutputFormat, args: HubsParams) -> Result<()> {
    let top_n = args.top_n.unwrap_or(10).clamp(1, 50);
    let (_, Some(store)) = open_store(config).await? else {
        return write_value(format, json!([]));
    };
    write_value(format, hubs_json(&store.hubs(top_n).await?))
}

async fn open_store(config: &Config) -> Result<(PathBuf, Option<GraphStore>)> {
    let project_path = config.resolve_project_path(&[])?;
    let db_path = config.db_path_for(&project_path);
    let store = GraphStore::open_read_only(&db_path).await?;
    Ok((PathBuf::from(project_path), store))
}

fn empty_stats() -> Value {
    json!({
        "calls_current": false,
        "total_nodes": 0,
        "total_edges": 0,
        "total_files": 0,
        "nodes_by_language": {},
        "nodes_by_kind": {},
    })
}

fn write_value(format: OutputFormat, value: impl Serialize) -> Result<()> {
    let text = match format {
        OutputFormat::Text => toon_text(value)?,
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
            Cli::try_parse_from(["graphlite", "serve"]).unwrap().command,
            Command::Serve
        ));
        assert!(matches!(
            Cli::try_parse_from(["graphlite", "tool", "stats"])
                .unwrap()
                .command,
            Command::Tool(_)
        ));
    }

    #[test]
    fn root_and_home_opt_ins_are_bare_switches() {
        for flag in ["--allow-root", "--allow-home"] {
            assert!(Cli::try_parse_from(["graphlite", flag, "serve"]).is_ok());
            assert!(Cli::try_parse_from(["graphlite", flag, "true", "serve"]).is_err());
            assert!(Cli::try_parse_from(["graphlite", &format!("{flag}=true"), "serve"]).is_err());
        }
    }

    #[test]
    fn parses_indexing_switches() {
        for (flags, enabled) in [
            (&["--watch", "--scan-on-start"][..], true),
            (&["--watch=false", "--scan-on-start=false"][..], false),
            (
                &[
                    "--watch=true",
                    "--no-watch",
                    "--scan-on-start=true",
                    "--no-scan-on-start",
                ][..],
                false,
            ),
        ] {
            let cli = Cli::try_parse_from(
                ["graphlite", "serve"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )
            .unwrap();
            assert_eq!(cli.config.watch(), enabled, "{flags:?}");
            assert_eq!(cli.config.scan_on_start(), enabled, "{flags:?}");
        }
    }

    #[test]
    fn tool_filters_use_exact_enum_values() {
        let cli = Cli::try_parse_from([
            "graphlite",
            "tool",
            "find",
            "run",
            "--language",
            "rust",
            "--kind",
            "fn",
        ])
        .unwrap();
        let Command::Tool(args) = cli.command else {
            panic!("expected tool command")
        };
        let ToolCommand::Find(args) = args.command else {
            panic!("expected find command")
        };
        assert_eq!(args.language, Some(crate::db::Language::Rust));
        assert_eq!(args.kind, Some(crate::db::NodeKind::Fn));
        for (command, option) in [
            ("find", "--language"),
            ("find", "--kind"),
            ("neighbors", "--kind"),
            ("traverse", "--direction"),
        ] {
            assert!(
                Cli::try_parse_from(["graphlite", "tool", command, "run", option, "invalid"])
                    .is_err()
            );
        }
    }

    #[test]
    fn parses_global_options_after_nested_subcommands() {
        let cli = Cli::try_parse_from([
            "graphlite",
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
