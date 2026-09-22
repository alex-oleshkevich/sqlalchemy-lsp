mod alembic;
mod cli;
mod config;
mod features;
mod model;
mod parsing;
mod pipeline;
mod server;
mod state;
mod util;

use clap::{Parser, Subcommand};
use server::Backend;
use tower_lsp_server::{LspService, Server};

use cli::check::{CheckArgs, run_check};
use cli::schema::{SchemaArgs, run_schema};
use cli::stats::{StatsArgs, run_stats};

#[derive(Parser)]
#[command(
    name = "sqlalchemy-lsp",
    version = concat!(env!("CARGO_PKG_VERSION"), " (build: ", env!("BUILD_TIMESTAMP"), ")"),
    about = "Language server for SQLAlchemy ORM intelligence"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the language server over stdio
    Lsp {
        /// Communicate over stdio (the only supported transport; accepted for editor compatibility)
        #[arg(long)]
        stdio: bool,
    },
    /// Run headless diagnostics (CI linter)
    Check(CheckArgs),
    /// Print workspace ER schema
    Schema(SchemaArgs),
    /// Print workspace model statistics
    Stats(StatsArgs),
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Lsp { stdio: true }) {
        Command::Lsp { .. } => run_lsp().await,
        Command::Check(args) => std::process::exit(run_check(args)),
        Command::Schema(args) => std::process::exit(run_schema(args)),
        Command::Stats(args) => std::process::exit(run_stats(args)),
    }
}

async fn run_lsp() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    tracing::info!(
        "{} v{} (built {}) starting",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        env!("BUILD_TIMESTAMP"),
    );

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let (service, socket) = LspService::new(Backend::new);
    // Default concurrency (4) is too low for rapid typing: each didChange notification
    // holds its slot until Pass 1 publishes diagnostics, so a keystroke burst can
    // saturate the pool and stall the stdin read loop for every other request.
    Server::new(stdin, stdout, socket)
        .concurrency_level(32)
        .serve(service)
        .await;
}
