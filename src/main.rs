use clap::{Parser, Subcommand};
use clio::config::LoadedConfig;
use clio::query::Query;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "clio",
    version,
    about = "Fast, friendly music library manager, autotagger, and Tern-integrated player"
)]
struct Cli {
    /// Path to config.toml (defaults to platform XDG config or CLIO_CONFIG).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print resolved configuration and local state paths.
    Config,
    /// Parse a query expression and print its AST.
    Query {
        /// Query terms (e.g. `composer:beethoven year:1990s`).
        terms: Vec<String>,
    },
    /// Index an existing library root non-invasively (Slice 1).
    Scan { root: Option<PathBuf> },
    /// Import incoming files into the library (Slice 3).
    Import { paths: Vec<PathBuf> },
    /// Resolve queued uncertain matches interactively (Slice 3).
    Review,
    /// List tracks or releases matching a query (Slice 1).
    Ls { terms: Vec<String> },
    /// Show detailed metadata for a release, work, or track (Slice 1).
    Show { terms: Vec<String> },
    /// Preview and apply folder/filename organization rules (Slice 2).
    Organize { terms: Vec<String> },
    /// Undo a prior mutation batch (Slice 2).
    Undo { batch_id: Option<String> },
    /// Play tracks matching a query (Slice 4).
    Play { terms: Vec<String> },
    /// Toggle pause on active playback (Slice 4).
    Pause,
    /// Advance to the next item in the queue (Slice 4).
    Next,
    /// Return to the previous item in the queue (Slice 4).
    Prev,
    /// Show current playback and daemon status (Slice 4).
    Status,
    /// Inspect or modify the active playback queue (Slice 4).
    Queue,
    /// Stream newline-delimited JSON playback and job events (Slice 4).
    Events {
        #[arg(long)]
        jsonl: bool,
    },
    /// Run the local playback and IPC daemon (Slice 4).
    Daemon,
    /// Open the fullscreen interactive TSP player surface (Slice 5).
    Player,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("clio: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Config => {
            let loaded = LoadedConfig::load(cli.config.as_deref()).map_err(|e| e.to_string())?;
            if cli.json {
                let out = serde_json::to_string_pretty(&loaded).map_err(|e| e.to_string())?;
                println!("{out}");
            } else {
                let source = if loaded.from_file {
                    loaded.paths.config_file.display().to_string()
                } else {
                    format!("{} (default)", loaded.paths.config_file.display())
                };
                println!("# config:   {source}");
                println!("# database: {}", loaded.paths.database_file.display());
                println!("# cache:    {}", loaded.paths.cache_dir.display());
                println!("# socket:   {}", loaded.paths.socket_path.display());
                let body = toml::to_string_pretty(&loaded.config).map_err(|e| e.to_string())?;
                print!("{body}");
            }
            Ok(())
        }
        Command::Query { terms } => {
            let expr = terms.join(" ");
            let parsed = Query::parse(&expr).map_err(|e| e.to_string())?;
            if cli.json {
                let out = serde_json::to_string_pretty(&parsed).map_err(|e| e.to_string())?;
                println!("{out}");
            } else {
                println!("{parsed:#?}");
            }
            Ok(())
        }
        Command::Scan { .. }
        | Command::Import { .. }
        | Command::Review
        | Command::Ls { .. }
        | Command::Show { .. }
        | Command::Organize { .. }
        | Command::Undo { .. }
        | Command::Play { .. }
        | Command::Pause
        | Command::Next
        | Command::Prev
        | Command::Status
        | Command::Queue
        | Command::Events { .. }
        | Command::Daemon
        | Command::Player => {
            Err("not implemented yet — see docs/design.md for the slice plan".to_string())
        }
    }
}
