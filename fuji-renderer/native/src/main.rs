#![deny(unsafe_code)]

mod api;
pub mod cache;
pub mod codec;
pub mod color;
mod config;
pub mod develop;
mod engine;
pub mod hdr;
pub mod highlight;
pub mod image;
pub mod lens;
mod models;
pub mod noise;
mod path_policy;
pub mod pipeline;
mod preview_cache;
pub mod profiles;
pub mod raf;
pub mod raw;
pub mod source;
pub mod white_balance;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "fuji-renderer-native", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the internal HTTP API (the default command).
    Serve,
    /// Validate and render one request using the same JSON contract as POST /render.
    Render {
        #[arg(long, value_name = "PATH")]
        request_json: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let mut config = config::RendererConfig::from_env()?;
    config.validate_startup()?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => api::serve(config).await,
        Command::Render { request_json } => api::run_cli_render(&request_json, &config),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Cli, Command};

    #[test]
    fn cli_accepts_the_equivalence_harness_adapter() {
        let cli = Cli::try_parse_from([
            "fuji-renderer-native",
            "render",
            "--request-json",
            "/tmp/request.json",
        ])
        .expect("valid CLI");
        assert!(matches!(cli.command, Some(Command::Render { .. })));
    }
}
