mod alembic;
mod cli;
mod codes;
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
        Command::Check(args) => {
            init_cli_tracing(&args.paths);
            std::process::exit(run_check(args))
        }
        Command::Schema(args) => {
            init_cli_tracing(&args.paths);
            std::process::exit(run_schema(args))
        }
        Command::Stats(args) => {
            init_cli_tracing(&args.paths);
            std::process::exit(run_stats(args))
        }
    }
}

/// Tracing for the CLI subcommands (REQ-CONV-05): `RUST_LOG` wins, then the
/// project config's `log_level` (default `warn`); `log_file` redirects output
/// to a file, otherwise stderr. Never stdout. The config is read from the same
/// workspace root `check` uses; an unreadable config just falls back to defaults.
/// (`lsp` mode configures its own logging at startup, before any workspace is known.)
fn init_cli_tracing(paths: &[std::path::PathBuf]) {
    let root = cli::check::determine_root(paths);
    let cfg = config::load_config(&root);

    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::try_new(cfg.log_level.as_deref().unwrap_or("warn"))
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"))
    });
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false);

    let file = cfg.log_file.as_deref().and_then(|f| {
        let path = std::path::Path::new(f);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    // `try_init`: a second init (tests, embedding) must not panic.
    let _ = match file {
        Some(file) => builder.with_writer(std::sync::Mutex::new(file)).try_init(),
        None => builder.with_writer(std::io::stderr).try_init(),
    };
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
