use clap::Parser;
use tracing::info;

mod config;
mod db;
mod errors;
mod ignores;
mod indexer;
mod mcp;
mod parser;
mod watcher;

use config::Config;
use mcp::GraphServer;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    config.init_logging()?;

    info!(
        project = config.explicit_project_path().unwrap_or("<auto>"),
        scan_on_start = config.scan_on_start,
        watch = config.watch,
        "starting graphlite-mcp"
    );

    GraphServer::new(config).run().await
}
