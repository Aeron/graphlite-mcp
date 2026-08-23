use clap::Parser;
use tracing::info;

mod cli;
mod config;
mod db;
mod embedding;
mod indexer;
mod mcp;
mod output;
mod parser;
mod tool_params;

use cli::{Cli, Command};
use mcp::GraphServer;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Cli { config, command } = Cli::parse();
    config.init_logging(matches!(&command, Command::Serve))?;

    match command {
        Command::Serve => {
            info!(
                project = config.explicit_project_path().unwrap_or("<auto>"),
                scan_on_start = config.scan_on_start,
                watch = config.watch,
                "starting graphlite-mcp"
            );
            GraphServer::new(config).run().await
        }
        Command::Tool(args) => cli::run(&config, *args).await,
    }
}
