use clap::{Args, Parser, Subcommand, ValueEnum};
use clio::config::{ImportMode, LoadedConfig, PathPreset};
use clio::daemon::{
    DaemonEvent, DaemonOptions, DaemonRequest, DaemonResponse, PlaybackSnapshot,
    PlaybackStatusKind, SpawnContext, run_daemon, send_request, subscribe_events, unix_now_ms,
};
use clio::import::{
    ImportOptions, ImportReport, ReviewSummary, add_review_mbid_candidate, apply_review_as_is,
    apply_review_candidate, import_paths, list_reviews, load_review_payload, skip_review_item,
};
use clio::model::{CreditRole, ReleaseDetail, ReleaseRow, TrackRow};
use clio::ops::{
    AttrEdit, AttrScope, OrganizePlan, RetagPlan, apply_attr, apply_organize, apply_retag,
    apply_undo, plan_organize, plan_retag,
};
use clio::player::queue::{QueueEntry, RepeatMode};
use clio::provider::{CachedHttpClient, HttpTransport};
use clio::query::Query;
use clio::scan::{ScanOptions, ScanReport, scan_library};
use clio::store::{ListOptions, SortBy, Store, UndoBatchInfo};
use clio::tags::{FieldEdit, TagPatch};
use std::io::{self, IsTerminal, Write};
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

    /// Path to library.db (defaults to local data dir or CLIO_DB).
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Override the configured library root directory.
    #[arg(long, global = true)]
    root: Option<PathBuf>,

    /// Path to the daemon Unix socket (defaults to runtime dir or CLIO_SOCKET).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SortArg {
    Library,
    Title,
    Artist,
    Album,
    Year,
    Length,
    Added,
    Path,
}

impl From<SortArg> for SortBy {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Library => Self::Library,
            SortArg::Title => Self::Title,
            SortArg::Artist => Self::Artist,
            SortArg::Album => Self::Album,
            SortArg::Year => Self::Year,
            SortArg::Length => Self::Length,
            SortArg::Added => Self::Added,
            SortArg::Path => Self::Path,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PresetArg {
    Simple,
    #[value(name = "nas-depth5")]
    NasDepth5,
}

impl From<PresetArg> for PathPreset {
    fn from(value: PresetArg) -> Self {
        match value {
            PresetArg::Simple => Self::Simple,
            PresetArg::NasDepth5 => Self::NasDepth5,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ImportModeArg {
    Reflink,
    Copy,
    Move,
    #[value(name = "in-place")]
    InPlace,
}

impl From<ImportModeArg> for ImportMode {
    fn from(value: ImportModeArg) -> Self {
        match value {
            ImportModeArg::Reflink => Self::Reflink,
            ImportModeArg::Copy => Self::Copy,
            ImportModeArg::Move => Self::Move,
            ImportModeArg::InPlace => Self::InPlace,
        }
    }
}

#[derive(Debug, Args)]
struct ImportArgs {
    /// File placement mode (`reflink`, `copy`, `move`, or `in-place`).
    #[arg(long, value_enum)]
    mode: Option<ImportModeArg>,
    /// Shorthand for `--mode move`.
    #[arg(long = "move", conflicts_with = "mode")]
    move_files: bool,
    /// Override layout preset (`simple` or `nas-depth5`).
    #[arg(long, value_enum)]
    preset: Option<PresetArg>,
    /// Import directly using existing local tags without online lookups.
    #[arg(long = "as-is", alias = "no-autotag")]
    as_is: bool,
    /// Always queue incoming releases into `clio review` instead of auto-applying.
    #[arg(long)]
    review: bool,
    /// Skip all online provider requests (MusicBrainz, AcoustID, Cover Art Archive).
    #[arg(long)]
    offline: bool,
    /// Skip in-process Chromaprint audio fingerprinting.
    #[arg(long)]
    no_fingerprint: bool,
    /// Skip Cover Art Archive lookups.
    #[arg(long)]
    no_art: bool,
    /// Match and preview without modifying files or database.
    #[arg(long)]
    dry_run: bool,
    /// Attach release-level flexible attribute(s) (`key=value`, repeatable).
    #[arg(short = 's', long = "set")]
    set: Vec<String>,
    /// Incoming files or folders to import.
    #[arg(required = true)]
    paths: Vec<PathBuf>,
}

#[derive(Debug, Args)]
struct ReviewArgs {
    /// List queued review items without launching interactive mode.
    #[arg(long)]
    list: bool,
    /// Include already-applied and skipped items with `--list`.
    #[arg(long)]
    all: bool,
    /// Apply a candidate for a queued review ID non-interactively.
    #[arg(long)]
    apply: Option<i64>,
    /// 1-based candidate index to use with `--apply` (default: 1).
    #[arg(long, default_value_t = 1)]
    candidate: usize,
    /// Import a queued review ID using its existing local tags.
    #[arg(long = "as-is")]
    as_is: Option<i64>,
    /// Look up an explicit MusicBrainz release ID and attach it to a queued review ID.
    #[arg(long, num_args = 2, value_names = ["REVIEW_ID", "MBID"])]
    mbid: Option<Vec<String>>,
    /// Mark a queued review ID as skipped.
    #[arg(long)]
    skip: Option<i64>,
    /// Attach release-level flexible attribute(s) (`key=value`, repeatable).
    #[arg(short = 's', long = "set")]
    set: Vec<String>,
    /// Override layout preset (`simple` or `nas-depth5`).
    #[arg(long, value_enum)]
    preset: Option<PresetArg>,
}

#[derive(Debug, Args)]
struct RetagArgs {
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    artist: Option<String>,
    #[arg(long)]
    album_artist: Option<String>,
    #[arg(long)]
    album: Option<String>,
    #[arg(long)]
    genre: Option<String>,
    #[arg(long)]
    year: Option<i32>,
    #[arg(long)]
    original_year: Option<i32>,
    #[arg(long)]
    track: Option<u32>,
    #[arg(long)]
    track_total: Option<u32>,
    #[arg(long)]
    disc: Option<u32>,
    #[arg(long)]
    disc_total: Option<u32>,
    #[arg(long)]
    work: Option<String>,
    #[arg(long)]
    movement: Option<String>,
    #[arg(long)]
    movement_number: Option<u32>,
    #[arg(long)]
    composer: Option<String>,
    #[arg(long)]
    original_composer: Option<String>,
    #[arg(long)]
    conductor: Option<String>,
    #[arg(long)]
    arranger: Option<String>,
    #[arg(long)]
    lyricist: Option<String>,
    #[arg(long)]
    producer: Option<String>,
    #[arg(long)]
    engineer: Option<String>,
    #[arg(long)]
    label: Option<String>,
    #[arg(long)]
    catalog_number: Option<String>,
    #[arg(long)]
    isrc: Option<String>,
    /// Clear a tag field (repeatable, e.g. `--clear genre --clear work`).
    #[arg(long = "clear")]
    clear: Vec<String>,
    /// Preview tag diffs without modifying files.
    #[arg(long)]
    dry_run: bool,
    /// Apply changes without prompting for confirmation.
    #[arg(short = 'y', long)]
    yes: bool,
    /// Query terms selecting tracks to retag.
    #[arg(allow_hyphen_values = true)]
    terms: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print resolved configuration and local state paths.
    Config,
    /// Parse a query expression and print its AST.
    Query {
        /// Query terms (e.g. `composer:beethoven year:1990s`).
        #[arg(allow_hyphen_values = true)]
        terms: Vec<String>,
    },
    /// Index an existing library root non-invasively.
    Scan {
        /// Optional library directory (defaults to library.root in config.toml).
        root: Option<PathBuf>,
        /// Re-read tags and hashes even when file size and mtime match the store.
        #[arg(long)]
        full: bool,
    },
    /// List tracks or releases matching a query.
    Ls {
        /// Group output by release/album instead of individual tracks.
        #[arg(short = 'a', long = "albums", alias = "releases")]
        albums: bool,
        /// Sort key for results.
        #[arg(long, value_enum, default_value_t = SortArg::Library)]
        sort: SortArg,
        /// Reverse the sort order.
        #[arg(long)]
        desc: bool,
        /// Maximum number of rows to print.
        #[arg(short = 'n', long)]
        limit: Option<usize>,
        /// Show only tracks whose files are currently missing on disk.
        #[arg(long)]
        missing: bool,
        /// Include missing tracks alongside present files.
        #[arg(long)]
        include_missing: bool,
        /// Query terms (empty matches the full library).
        #[arg(allow_hyphen_values = true)]
        terms: Vec<String>,
    },
    /// Show detailed metadata for releases and tracks matching a query.
    Show {
        /// Maximum number of releases to display.
        #[arg(short = 'n', long, default_value_t = 5)]
        limit: usize,
        /// Include missing tracks in release views.
        #[arg(long)]
        include_missing: bool,
        /// Query terms selecting releases or tracks to inspect.
        #[arg(allow_hyphen_values = true)]
        terms: Vec<String>,
    },
    /// Preview and apply folder/filename organization rules.
    Organize {
        /// Override the configured layout preset (`simple` or `nas-depth5`).
        #[arg(long, value_enum)]
        preset: Option<PresetArg>,
        /// Preview planned moves without touching files.
        #[arg(long)]
        dry_run: bool,
        /// Apply planned moves without prompting.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Query terms (empty organizes the entire library).
        #[arg(allow_hyphen_values = true)]
        terms: Vec<String>,
    },
    /// Edit embedded audio tags and refresh SQLite in an undoable batch.
    Retag(Box<RetagArgs>),
    /// Set or unset SQLite flexible attributes on matching releases or tracks.
    Attr {
        /// Attribute assignment in `key=value` form (repeatable).
        #[arg(short = 's', long = "set")]
        set: Vec<String>,
        /// Attribute key to remove (repeatable).
        #[arg(short = 'u', long = "unset")]
        unset: Vec<String>,
        /// Target matching tracks instead of releases (default: releases).
        #[arg(long)]
        tracks: bool,
        /// Query terms selecting releases or tracks.
        #[arg(allow_hyphen_values = true)]
        terms: Vec<String>,
    },
    /// Undo a prior organize, retag, or attr batch (or list recent batches).
    Undo {
        /// List recent undoable batches instead of reverting one.
        #[arg(long)]
        list: bool,
        /// Maximum batches to show with `--list`.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Specific batch ID to revert (defaults to the latest active batch).
        batch_id: Option<i64>,
    },
    /// Import incoming files into the library (non-blocking with review queue).
    Import(Box<ImportArgs>),
    /// Inspect and resolve queued uncertain matches.
    Review(ReviewArgs),
    /// Play tracks matching a query (or resume paused playback when empty).
    Play {
        /// Append matched tracks to the end of the queue.
        #[arg(long)]
        append: bool,
        /// Insert matched tracks immediately after the current track.
        #[arg(long, conflicts_with = "append")]
        next: bool,
        /// Shuffle matched tracks while keeping classical works intact.
        #[arg(long)]
        shuffle: bool,
        /// Jump to a 1-based index in the current queue.
        #[arg(long)]
        index: Option<usize>,
        /// Query terms (empty resumes paused playback).
        #[arg(allow_hyphen_values = true)]
        terms: Vec<String>,
    },
    /// Toggle play/pause on active playback (or resume saved queue).
    Pause,
    /// Stop playback and checkpoint the queue.
    Stop,
    /// Advance to the next item in the queue.
    Next,
    /// Restart current track (>3s in) or step to the previous item.
    Prev,
    /// Seek to a position (`30`, `1:30`) or relative offset (`+10`, `-10`).
    Seek {
        #[arg(allow_hyphen_values = true)]
        target: String,
    },
    /// Read or set playback volume (`0`..=`100`).
    Volume { percent: Option<f64> },
    /// Show current playback and daemon status.
    Status,
    /// Inspect or modify the active playback queue.
    Queue {
        /// Clear the queue and stop playback.
        #[arg(long)]
        clear: bool,
        /// Shuffle the remaining queue while keeping classical works intact.
        #[arg(long)]
        shuffle: bool,
        /// Set repeat mode (`off`, `all`, or `one`).
        #[arg(long)]
        repeat: Option<String>,
    },
    /// Stream live playback and queue events (newline-delimited JSON with `--jsonl`).
    Events {
        /// Emit one JSON object per line (used by Tern and scripts).
        #[arg(long)]
        jsonl: bool,
    },
    /// Run or stop the local playback and IPC daemon.
    Daemon {
        /// Ask an already-running daemon to shut down cleanly.
        #[arg(long)]
        stop: bool,
        /// Disable Linux MPRIS2 D-Bus registration.
        #[arg(long)]
        no_mpris: bool,
        /// Use silent in-memory backend instead of `mpv` (for headless testing).
        #[arg(long)]
        null_backend: bool,
    },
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
    let mut loaded =
        LoadedConfig::load(cli.config.as_deref(), cli.db.as_deref()).map_err(|e| e.to_string())?;
    if let Some(root) = &cli.root {
        loaded.config.library.root = root.clone();
    }
    if let Some(sock) = &cli.socket {
        loaded.paths.socket_path = sock.clone();
    }
    let spawn_ctx = SpawnContext {
        config: cli.config.clone(),
        db: cli.db.clone(),
        root: cli.root.clone(),
        socket: Some(loaded.paths.socket_path.clone()),
        null_backend: std::env::var_os("CLIO_NULL_BACKEND").is_some(),
        no_mpris: std::env::var_os("CLIO_NO_MPRIS").is_some(),
    };

    match cli.command {
        Command::Config => {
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
        Command::Scan { root, full } => {
            let scan_root = root.unwrap_or_else(|| loaded.config.library.root.clone());
            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let opts = ScanOptions {
                full,
                clutter: loaded.config.library.clutter.clone(),
            };
            let report = scan_library(&mut store, &scan_root, &opts).map_err(|e| e.to_string())?;
            if cli.json {
                let out = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
                println!("{out}");
            } else {
                print_scan_report(&report);
            }
            Ok(())
        }
        Command::Ls {
            albums,
            sort,
            desc,
            limit,
            missing,
            include_missing,
            terms,
        } => {
            let query = Query::parse(&terms.join(" ")).map_err(|e| e.to_string())?;
            let store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let opts = ListOptions {
                sort: sort.into(),
                desc,
                limit,
                include_missing,
                only_missing: missing,
                approx_threshold: loaded.config.import.auto_apply_threshold,
            };

            if albums {
                let rows = store
                    .query_releases(&query, &opts)
                    .map_err(|e| e.to_string())?;
                if cli.json {
                    let out = serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?;
                    println!("{out}");
                } else {
                    print_release_rows(&rows);
                }
            } else {
                let rows = store
                    .query_tracks(&query, &opts)
                    .map_err(|e| e.to_string())?;
                if cli.json {
                    let out = serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?;
                    println!("{out}");
                } else {
                    print_track_rows(&rows);
                }
            }
            Ok(())
        }
        Command::Show {
            limit,
            include_missing,
            terms,
        } => {
            let query = Query::parse(&terms.join(" ")).map_err(|e| e.to_string())?;
            let store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let opts = ListOptions {
                sort: SortBy::Library,
                desc: false,
                limit: Some(limit),
                include_missing,
                only_missing: false,
                approx_threshold: loaded.config.import.auto_apply_threshold,
            };
            let releases = store
                .show_releases(&query, &opts)
                .map_err(|e| e.to_string())?;
            if cli.json {
                let out = serde_json::to_string_pretty(&releases).map_err(|e| e.to_string())?;
                println!("{out}");
            } else if releases.is_empty() {
                println!("No matching releases.");
            } else {
                for (idx, release) in releases.iter().enumerate() {
                    if idx > 0 {
                        println!();
                    }
                    print_release_detail(release);
                }
            }
            Ok(())
        }
        Command::Organize {
            preset,
            dry_run,
            yes,
            terms,
        } => {
            if let Some(p) = preset {
                loaded.config.library.preset = p.into();
            }
            let query = Query::parse(&terms.join(" ")).map_err(|e| e.to_string())?;
            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let root = loaded.config.library.root.clone();
            let plan =
                plan_organize(&store, &loaded.config, &root, &query).map_err(|e| e.to_string())?;

            if dry_run {
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?
                    );
                } else {
                    print_organize_plan(&plan);
                }
                return Ok(());
            }

            if !plan.conflicts.is_empty() {
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?
                    );
                } else {
                    print_organize_plan(&plan);
                }
                return Err(format!(
                    "aborted due to {} conflict(s)",
                    plan.conflicts.len()
                ));
            }

            if plan.moves.is_empty() && plan.cover_moves.is_empty() {
                if cli.json {
                    let res =
                        apply_organize(&mut store, &root, &plan).map_err(|e| e.to_string())?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
                    );
                } else {
                    println!(
                        "Everything already matches the layout ({} unchanged).",
                        plan.unchanged
                    );
                }
                return Ok(());
            }

            if !yes {
                print_organize_plan(&plan);
                if !confirm_prompt(&format!(
                    "Apply {} move(s) and {} cover move(s)?",
                    plan.moves.len(),
                    plan.cover_moves.len()
                ))? {
                    println!("Cancelled.");
                    return Ok(());
                }
            }

            let res = apply_organize(&mut store, &root, &plan).map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Organized {} track(s) and {} cover(s) ({} unchanged). Undo with: clio undo {}",
                    res.moved_tracks,
                    res.moved_covers,
                    res.unchanged,
                    res.batch_id.unwrap_or(0)
                );
            }
            Ok(())
        }
        Command::Retag(args) => {
            let patch = build_tag_patch(&args)?;
            let query = Query::parse(&args.terms.join(" ")).map_err(|e| e.to_string())?;
            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let root = loaded.config.library.root.clone();
            let plan = plan_retag(&store, &loaded.config, &root, &query, &patch)
                .map_err(|e| e.to_string())?;

            if args.dry_run {
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?
                    );
                } else {
                    print_retag_plan(&plan);
                }
                return Ok(());
            }

            if plan.edits.is_empty() {
                if cli.json {
                    let res = apply_retag(&mut store, &root, &plan).map_err(|e| e.to_string())?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
                    );
                } else {
                    println!("No tag changes needed ({} unchanged).", plan.unchanged);
                }
                return Ok(());
            }

            if !args.yes {
                print_retag_plan(&plan);
                if !confirm_prompt(&format!("Write tags to {} track(s)?", plan.edits.len()))? {
                    println!("Cancelled.");
                    return Ok(());
                }
            }

            let res = apply_retag(&mut store, &root, &plan).map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Retagged {} track(s) ({} unchanged). Undo with: clio undo {}",
                    res.updated_tracks,
                    res.unchanged,
                    res.batch_id.unwrap_or(0)
                );
            }
            Ok(())
        }
        Command::Attr {
            set,
            unset,
            tracks,
            terms,
        } => {
            let mut edits = Vec::new();
            for item in &set {
                edits.push(AttrEdit::parse_set(item).map_err(|e| e.to_string())?);
            }
            for key in &unset {
                edits.push(AttrEdit::unset(key).map_err(|e| e.to_string())?);
            }
            let query = Query::parse(&terms.join(" ")).map_err(|e| e.to_string())?;
            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let scope = if tracks {
                AttrScope::Tracks
            } else {
                AttrScope::Releases
            };
            let res = apply_attr(&mut store, &loaded.config, &query, scope, &edits)
                .map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
                );
            } else if res.changes.is_empty() {
                println!("No attribute changes.");
            } else {
                for ch in &res.changes {
                    let before = ch.before.as_deref().unwrap_or("<none>");
                    let after = ch.after.as_deref().unwrap_or("<unset>");
                    println!(
                        "  [{}] {} · {}: {before} -> {after}",
                        ch.scope, ch.label, ch.key
                    );
                }
                if let Some(id) = res.batch_id {
                    println!("Recorded batch #{id}. Undo with: clio undo {id}");
                }
            }
            Ok(())
        }
        Command::Undo {
            list,
            limit,
            batch_id,
        } => {
            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            if list {
                let batches = store.list_undo_batches(limit).map_err(|e| e.to_string())?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&batches).map_err(|e| e.to_string())?
                    );
                } else {
                    print_undo_batches(&batches);
                }
                return Ok(());
            }

            let root = loaded.config.library.root.clone();
            let res = apply_undo(&mut store, &root, batch_id).map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Undid batch #{} ({}) — reverted {} operation(s).",
                    res.batch.id, res.batch.summary, res.reverted_ops
                );
            }
            Ok(())
        }
        Command::Import(args) => {
            if let Some(p) = args.preset {
                loaded.config.library.preset = p.into();
            }
            let mut opts = ImportOptions::from_config(&loaded.config);
            if let Some(m) = args.mode {
                opts.mode = m.into();
            } else if args.move_files {
                opts.mode = ImportMode::Move;
            }
            opts.no_autotag = args.as_is;
            opts.force_review = args.review;
            opts.offline = args.offline;
            if args.no_fingerprint {
                opts.fingerprint = false;
            }
            if args.no_art {
                opts.fetch_art = false;
            }
            opts.dry_run = args.dry_run;
            for spec in &args.set {
                opts.extra_attrs
                    .push(AttrEdit::parse_set(spec).map_err(|e| e.to_string())?);
            }

            let http = if !opts.no_autotag && !opts.offline {
                Some(
                    CachedHttpClient::new(Some(&loaded.paths.cache_dir))
                        .map_err(|e| e.to_string())?,
                )
            } else {
                None
            };
            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let root = loaded.config.library.root.clone();
            let report = import_paths(
                &mut store,
                &loaded.config,
                &root,
                &args.paths,
                &opts,
                http.as_ref().map(|h| h as &dyn HttpTransport),
            )
            .map_err(|e| e.to_string())?;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
                );
            } else {
                print_import_report(&report);
            }
            Ok(())
        }
        Command::Review(args) => {
            if let Some(p) = args.preset {
                loaded.config.library.preset = p.into();
            }
            let mut extra_attrs = Vec::new();
            for spec in &args.set {
                let edit = AttrEdit::parse_set(spec).map_err(|e| e.to_string())?;
                if let Some(v) = edit.value {
                    extra_attrs.push((edit.key, v));
                }
            }

            let mut store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
            let root = loaded.config.library.root.clone();

            if let Some(id) = args.skip {
                skip_review_item(&mut store, id).map_err(|e| e.to_string())?;
                if cli.json {
                    println!(r#"{{"review_id":{id},"status":"skipped"}}"#);
                } else {
                    println!("Skipped review item #{id}.");
                }
                return Ok(());
            }

            if let Some(pair) = &args.mbid {
                let review_id: i64 = pair[0]
                    .parse()
                    .map_err(|_| format!("invalid review ID: `{}`", pair[0]))?;
                let http = CachedHttpClient::new(Some(&loaded.paths.cache_dir))
                    .map_err(|e| e.to_string())?;
                let payload = add_review_mbid_candidate(&mut store, review_id, &pair[1], &http)
                    .map_err(|e| e.to_string())?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                    );
                } else if let Some(top) = payload.candidates.first() {
                    println!(
                        "Added candidate #1 for review #{review_id}: {} — {} ({:.0}%)",
                        top.release.album_artist,
                        top.release.title,
                        top.score * 100.0
                    );
                }
                return Ok(());
            }

            if let Some(id) = args.as_is {
                let summary =
                    apply_review_as_is(&mut store, &loaded.config, &root, id, &extra_attrs)
                        .map_err(|e| e.to_string())?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?
                    );
                } else {
                    println!(
                        "Imported review #{id} as-is: {} — {} ({} track(s)) -> {} (undo: clio undo {})",
                        summary.album_artist,
                        summary.release_title,
                        summary.track_count,
                        summary.dest_dir,
                        summary.batch_id.unwrap_or(0)
                    );
                }
                return Ok(());
            }

            if let Some(id) = args.apply {
                let idx = args.candidate.saturating_sub(1);
                let http = CachedHttpClient::new(Some(&loaded.paths.cache_dir))
                    .map_err(|e| e.to_string())?;
                let summary = apply_review_candidate(
                    &mut store,
                    &loaded.config,
                    &root,
                    id,
                    idx,
                    &extra_attrs,
                    Some(&http),
                )
                .map_err(|e| e.to_string())?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?
                    );
                } else {
                    println!(
                        "Imported review #{id}: {} — {} ({} track(s)) -> {} (undo: clio undo {})",
                        summary.album_artist,
                        summary.release_title,
                        summary.track_count,
                        summary.dest_dir,
                        summary.batch_id.unwrap_or(0)
                    );
                }
                return Ok(());
            }

            if args.list || cli.json || !io::stdin().is_terminal() {
                let items = list_reviews(&store, args.all).map_err(|e| e.to_string())?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?
                    );
                } else {
                    print_review_list(&items);
                }
                return Ok(());
            }

            run_interactive_review(
                &mut store,
                &loaded.config,
                &root,
                &loaded.paths.cache_dir,
                &extra_attrs,
            )
        }
        Command::Daemon {
            stop,
            no_mpris,
            null_backend,
        } => {
            if stop {
                let resp = run_async(send_request(
                    &loaded.paths.socket_path,
                    &spawn_ctx,
                    &DaemonRequest::Shutdown,
                ))?;
                let snap = unwrap_daemon_ok(resp)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&snap).map_err(|e| e.to_string())?
                    );
                } else {
                    println!("Daemon stopped.");
                }
                return Ok(());
            }
            let opts = DaemonOptions {
                enable_mpris: !no_mpris,
                null_backend,
            };
            run_async(run_daemon(loaded.config, loaded.paths, opts))
        }
        Command::Play {
            append,
            next,
            shuffle,
            index,
            terms,
        } => {
            let req = if let Some(idx) = index {
                if idx == 0 {
                    return Err("queue index is 1-based (must be >= 1)".to_string());
                }
                DaemonRequest::PlayIndex { index: idx - 1 }
            } else {
                DaemonRequest::PlayQuery {
                    query: terms.join(" "),
                    append,
                    next,
                    shuffle,
                }
            };
            let resp = run_async(send_request(&loaded.paths.socket_path, &spawn_ctx, &req))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Pause => {
            let resp = run_async(send_request(
                &loaded.paths.socket_path,
                &spawn_ctx,
                &DaemonRequest::Pause,
            ))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Stop => {
            let resp = run_async(send_request(
                &loaded.paths.socket_path,
                &spawn_ctx,
                &DaemonRequest::Stop,
            ))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Next => {
            let resp = run_async(send_request(
                &loaded.paths.socket_path,
                &spawn_ctx,
                &DaemonRequest::Next,
            ))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Prev => {
            let resp = run_async(send_request(
                &loaded.paths.socket_path,
                &spawn_ctx,
                &DaemonRequest::Prev,
            ))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Seek { target } => {
            let req = parse_seek_arg(&target)?;
            let resp = run_async(send_request(&loaded.paths.socket_path, &spawn_ctx, &req))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Volume { percent } => {
            let req = match percent {
                Some(p) => DaemonRequest::SetVolume {
                    volume: (p / 100.0).clamp(0.0, 1.0),
                },
                None => DaemonRequest::Status,
            };
            let resp = run_async(send_request(&loaded.paths.socket_path, &spawn_ctx, &req))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&snap).map_err(|e| e.to_string())?
                );
            } else {
                println!("Volume: {:.0}%", snap.volume * 100.0);
            }
            Ok(())
        }
        Command::Status => {
            let resp = run_async(send_request(
                &loaded.paths.socket_path,
                &spawn_ctx,
                &DaemonRequest::Status,
            ))?;
            let (snap, _) = unwrap_daemon_ok(resp)?;
            output_snapshot(&snap, cli.json)
        }
        Command::Queue {
            clear,
            shuffle,
            repeat,
        } => {
            if clear {
                let resp = run_async(send_request(
                    &loaded.paths.socket_path,
                    &spawn_ctx,
                    &DaemonRequest::ClearQueue,
                ))?;
                let (snap, _) = unwrap_daemon_ok(resp)?;
                return output_snapshot(&snap, cli.json);
            }
            if let Some(mode_str) = repeat {
                let mode: RepeatMode = mode_str.parse()?;
                let resp = run_async(send_request(
                    &loaded.paths.socket_path,
                    &spawn_ctx,
                    &DaemonRequest::SetRepeat { mode },
                ))?;
                let _ = unwrap_daemon_ok(resp)?;
            }
            if shuffle {
                let resp = run_async(send_request(
                    &loaded.paths.socket_path,
                    &spawn_ctx,
                    &DaemonRequest::Shuffle,
                ))?;
                let _ = unwrap_daemon_ok(resp)?;
            }
            let resp = run_async(send_request(
                &loaded.paths.socket_path,
                &spawn_ctx,
                &DaemonRequest::QueueList,
            ))?;
            let (snap, queue) = unwrap_daemon_ok(resp)?;
            let entries = queue.unwrap_or_default();
            if cli.json {
                let payload = serde_json::json!({
                    "snapshot": snap,
                    "queue": entries,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else {
                print_queue(&snap, &entries);
            }
            Ok(())
        }
        Command::Events { jsonl } => {
            let as_json = jsonl || cli.json;
            let res = run_async(subscribe_events(
                &loaded.paths.socket_path,
                &spawn_ctx,
                |ev| {
                    let mut stdout = io::stdout().lock();
                    if as_json {
                        let line = serde_json::to_string(&ev)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        writeln!(stdout, "{line}")?;
                    } else {
                        match ev {
                            DaemonEvent::State { snapshot } => {
                                writeln!(stdout, "{}", format_snapshot_line(&snapshot))?;
                            }
                            DaemonEvent::QueueChanged { len, cursor } => {
                                writeln!(stdout, "queue: {len} track(s), cursor={cursor:?}")?;
                            }
                            DaemonEvent::Error { message } => {
                                writeln!(stdout, "error: {message}")?;
                            }
                        }
                    }
                    stdout.flush()
                },
            ));
            match res {
                Ok(()) => Ok(()),
                Err(msg) if msg.contains("Broken pipe") => Ok(()),
                Err(msg) => Err(msg),
            }
        }
        Command::Player => {
            Err("not implemented yet — see docs/design.md for the slice plan".to_string())
        }
    }
}

fn build_tag_patch(args: &RetagArgs) -> Result<TagPatch, String> {
    let mut patch = TagPatch::default();
    if let Some(v) = &args.title {
        patch.title = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.artist {
        patch.artist = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.album_artist {
        patch.album_artist = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.album {
        patch.album = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.genre {
        patch.genre = FieldEdit::Set(v.clone());
    }
    if let Some(v) = args.year {
        patch.year = FieldEdit::Set(v);
    }
    if let Some(v) = args.original_year {
        patch.original_year = FieldEdit::Set(v);
    }
    if let Some(v) = args.track {
        patch.track_number = FieldEdit::Set(v);
    }
    if let Some(v) = args.track_total {
        patch.track_total = FieldEdit::Set(v);
    }
    if let Some(v) = args.disc {
        patch.disc_number = FieldEdit::Set(v);
    }
    if let Some(v) = args.disc_total {
        patch.disc_total = FieldEdit::Set(v);
    }
    if let Some(v) = &args.work {
        patch.work = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.movement {
        patch.movement = FieldEdit::Set(v.clone());
    }
    if let Some(v) = args.movement_number {
        patch.movement_number = FieldEdit::Set(v);
    }
    if let Some(v) = &args.composer {
        patch.composer = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.original_composer {
        patch.original_composer = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.conductor {
        patch.conductor = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.arranger {
        patch.arranger = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.lyricist {
        patch.lyricist = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.producer {
        patch.producer = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.engineer {
        patch.engineer = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.label {
        patch.label = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.catalog_number {
        patch.catalog_number = FieldEdit::Set(v.clone());
    }
    if let Some(v) = &args.isrc {
        patch.isrc = FieldEdit::Set(v.clone());
    }

    for field in &args.clear {
        match field.to_ascii_lowercase().as_str() {
            "title" => patch.title = FieldEdit::Clear,
            "artist" => patch.artist = FieldEdit::Clear,
            "album_artist" | "album-artist" | "albumartist" => {
                patch.album_artist = FieldEdit::Clear
            }
            "album" => patch.album = FieldEdit::Clear,
            "genre" => patch.genre = FieldEdit::Clear,
            "year" => patch.year = FieldEdit::Clear,
            "original_year" | "original-year" => patch.original_year = FieldEdit::Clear,
            "track" | "track_number" => patch.track_number = FieldEdit::Clear,
            "track_total" | "track-total" => patch.track_total = FieldEdit::Clear,
            "disc" | "disc_number" => patch.disc_number = FieldEdit::Clear,
            "disc_total" | "disc-total" => patch.disc_total = FieldEdit::Clear,
            "work" => patch.work = FieldEdit::Clear,
            "movement" => patch.movement = FieldEdit::Clear,
            "movement_number" | "movement-number" => patch.movement_number = FieldEdit::Clear,
            "composer" => patch.composer = FieldEdit::Clear,
            "original_composer" | "original-composer" => patch.original_composer = FieldEdit::Clear,
            "conductor" => patch.conductor = FieldEdit::Clear,
            "arranger" => patch.arranger = FieldEdit::Clear,
            "lyricist" => patch.lyricist = FieldEdit::Clear,
            "producer" => patch.producer = FieldEdit::Clear,
            "engineer" => patch.engineer = FieldEdit::Clear,
            "label" => patch.label = FieldEdit::Clear,
            "catalog_number" | "catalog-number" => patch.catalog_number = FieldEdit::Clear,
            "isrc" => patch.isrc = FieldEdit::Clear,
            other => return Err(format!("unknown tag field for --clear: `{other}`")),
        }
    }

    Ok(patch)
}

fn confirm_prompt(question: &str) -> Result<bool, String> {
    if !io::stdin().is_terminal() {
        return Err("refusing to modify files without a TTY (pass --yes or --dry-run)".to_string());
    }
    print!("{question} [y/N] ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn print_organize_plan(plan: &OrganizePlan) {
    if !plan.conflicts.is_empty() {
        println!("Conflicts ({}):", plan.conflicts.len());
        for conflict in &plan.conflicts {
            println!("  ! {conflict}");
        }
    }
    if plan.moves.is_empty() && plan.cover_moves.is_empty() {
        println!("No moves planned ({} unchanged).", plan.unchanged);
        return;
    }
    println!(
        "Planned moves: {} track(s), {} cover(s) ({} unchanged):",
        plan.moves.len(),
        plan.cover_moves.len(),
        plan.unchanged
    );
    for mv in &plan.moves {
        println!("  {} -> {}", mv.from_rel, mv.to_rel);
    }
    for cmv in &plan.cover_moves {
        println!("  [cover] {} -> {}", cmv.from_rel, cmv.to_rel);
    }
}

fn print_retag_plan(plan: &RetagPlan) {
    if plan.edits.is_empty() {
        println!("No tag edits planned ({} unchanged).", plan.unchanged);
        return;
    }
    println!(
        "Planned tag writes: {} track(s) ({} unchanged):",
        plan.edits.len(),
        plan.unchanged
    );
    for edit in &plan.edits {
        println!("  {}", edit.rel_path);
        for diff in &edit.diffs {
            let before = diff.before.as_deref().unwrap_or("<none>");
            let after = diff.after.as_deref().unwrap_or("<clear>");
            println!("    {}: {before} -> {after}", diff.field);
        }
    }
}

fn print_undo_batches(batches: &[UndoBatchInfo]) {
    if batches.is_empty() {
        println!("No undo batches recorded.");
        return;
    }
    for b in batches {
        let state = if b.undone_at.is_some() {
            "undone"
        } else {
            "active"
        };
        println!(
            "  #{:<4} [{:<8}] {:<6}  {} ({} op(s))",
            b.id, b.kind, state, b.summary, b.op_count
        );
    }
}

fn print_scan_report(report: &ScanReport) {
    println!(
        "Scanned {} audio files in {} ms ({})",
        report.scanned_files,
        report.elapsed_ms,
        report.root.display()
    );
    println!(
        "  added: {}  updated: {}  moved: {}  unchanged: {}  restored: {}  missing: {}  errors: {}",
        report.added,
        report.updated,
        report.moved,
        report.unchanged,
        report.restored,
        report.marked_missing,
        report.errors.len()
    );
    for err in report.errors.iter().take(10) {
        eprintln!("  error: {} ({})", err.rel_path, err.message);
    }
    if report.errors.len() > 10 {
        eprintln!("  ... and {} more errors", report.errors.len() - 10);
    }
}

fn print_track_rows(rows: &[TrackRow]) {
    if rows.is_empty() {
        println!("No matching tracks.");
        return;
    }
    for row in rows {
        let num = match (row.disc_number, row.track_number) {
            (Some(d), Some(t)) if d > 1 => format!("{d}-{t:02}"),
            (_, Some(t)) => format!("{t:02}"),
            _ => "--".to_string(),
        };
        let year = row
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let missing = if row.missing { " [missing]" } else { "" };
        println!(
            "{num:>5}  {} - {}  [{} · {year}]  {}  {}{missing}",
            row.artist,
            row.title,
            row.album,
            format_duration(row.length_ms),
            row.format.to_ascii_uppercase(),
        );
    }
}

fn print_release_rows(rows: &[ReleaseRow]) {
    if rows.is_empty() {
        println!("No matching releases.");
        return;
    }
    for row in rows {
        let year = row
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let formats = row
            .formats
            .iter()
            .map(|f| f.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join("/");
        let missing = if row.missing_tracks > 0 {
            format!(" ({} missing)", row.missing_tracks)
        } else {
            String::new()
        };
        println!(
            "{} — {}  ({year}, {}, {} tracks, {}, {formats}){missing}",
            row.album_artist,
            row.title,
            row.idiom,
            row.track_count,
            format_duration(row.total_length_ms),
        );
    }
}

fn print_release_detail(rel: &ReleaseDetail) {
    let year = rel
        .year
        .map(|y| y.to_string())
        .unwrap_or_else(|| "----".to_string());
    println!("{} — {} ({year})", rel.album_artist, rel.title);

    let mut meta = vec![
        format!("idiom: {}", rel.idiom),
        format!("provenance: {}", rel.provenance.source.as_str()),
    ];
    if let Some(label) = &rel.label {
        let cat = rel
            .catalog_number
            .as_deref()
            .map(|c| format!(" [{c}]"))
            .unwrap_or_default();
        meta.push(format!("label: {label}{cat}"));
    }
    if let Some(art) = &rel.art_path {
        meta.push(format!("art: {art}"));
    }
    println!("  {}", meta.join(" · "));

    if let Some(mbid) = &rel.mb_release_id {
        println!("  mb_release: {mbid}");
    }
    if !rel.attrs.is_empty() {
        let pairs = rel
            .attrs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("  attrs: {pairs}");
    }

    for track in &rel.tracks {
        let num = match (track.disc_number, track.track_number) {
            (Some(d), Some(t)) if d > 1 => format!("{d}-{t:02}"),
            (_, Some(t)) => format!("{t:02}"),
            _ => "--".to_string(),
        };
        let specs = format_specs(
            &track.format,
            track.sample_rate,
            track.bit_depth,
            track.bitrate_kbps,
        );
        let missing = if track.missing { " [missing]" } else { "" };
        println!(
            "  {num:>5}  {}  {}  ({specs}){missing}",
            track.title,
            format_duration(track.length_ms)
        );
        if track.artist != rel.album_artist {
            println!("         artist: {}", track.artist);
        }
        if let Some(work) = &track.work {
            let mov = track
                .movement
                .as_deref()
                .map(|m| format!(" / {m}"))
                .unwrap_or_default();
            println!("         work: {work}{mov}");
        }
        let extra_credits: Vec<String> = track
            .credits
            .iter()
            .filter(|c| !matches!(c.role, CreditRole::Artist | CreditRole::AlbumArtist))
            .map(|c| match &c.instrument {
                Some(inst) => format!("{}: {} ({inst})", c.role.as_str(), c.name),
                None => format!("{}: {}", c.role.as_str(), c.name),
            })
            .collect();
        if !extra_credits.is_empty() {
            println!("         credits: {}", extra_credits.join("; "));
        }
        if !track.attrs.is_empty() {
            let pairs = track
                .attrs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            println!("         attrs: {pairs}");
        }
        println!("         path: {}", track.rel_path);
    }
}

fn format_duration(length_ms: u64) -> String {
    let total_secs = length_ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn format_specs(
    format: &str,
    sample_rate: Option<u32>,
    bit_depth: Option<u8>,
    bitrate_kbps: Option<u32>,
) -> String {
    let mut parts = vec![format.to_ascii_uppercase()];
    if let (Some(bits), Some(rate)) = (bit_depth, sample_rate) {
        parts.push(format!("{bits}bit/{:.1}kHz", f64::from(rate) / 1000.0));
    } else if let Some(rate) = sample_rate {
        parts.push(format!("{:.1}kHz", f64::from(rate) / 1000.0));
    }
    if let Some(kbps) = bitrate_kbps {
        parts.push(format!("{kbps}kbps"));
    }
    parts.join(" ")
}

fn print_import_report(report: &ImportReport) {
    println!(
        "Import finished in {} ms — {} imported, {} queued for review, {} error(s).",
        report.elapsed_ms,
        report.imported.len(),
        report.queued.len(),
        report.errors.len()
    );
    for item in &report.imported {
        let score = item
            .score
            .map(|s| format!(" ({:.0}%)", s * 100.0))
            .unwrap_or_default();
        let undo = item
            .batch_id
            .map(|id| format!(" · undo: clio undo {id}"))
            .unwrap_or_default();
        println!(
            "  + {} — {} [{}]{score} ({} track(s)) -> {}{undo}",
            item.album_artist,
            item.release_title,
            item.provenance.as_str(),
            item.track_count,
            item.dest_dir
        );
    }
    for q in &report.queued {
        let id = q.review_id.map(|i| format!("#{i} ")).unwrap_or_default();
        let top = q
            .top_candidate
            .as_deref()
            .map(|t| format!(" · top: {t}"))
            .unwrap_or_default();
        println!(
            "  ? {id}{} [{}] ({} track(s)){top}",
            q.source_dir.display(),
            q.reason,
            q.track_count
        );
    }
    if !report.queued.is_empty() {
        println!("Run `clio review` to resolve queued releases.");
    }
    for err in &report.errors {
        eprintln!("  ! {err}");
    }
}

fn print_review_list(items: &[ReviewSummary]) {
    if items.is_empty() {
        println!("Review queue is empty.");
        return;
    }
    for item in items {
        let score = item
            .best_score
            .map(|s| format!("{:.0}%", s * 100.0))
            .unwrap_or_else(|| " --".to_string());
        let top = item.top_candidate.as_deref().unwrap_or("no candidates");
        println!(
            "  #{:<4} [{:<7}] {:<24} {:>4}  {} ({} track(s)) · {top}",
            item.id, item.status, item.reason, score, item.source_dir, item.track_count
        );
    }
}

fn run_interactive_review(
    store: &mut Store,
    config: &clio::config::Config,
    root: &std::path::Path,
    cache_dir: &std::path::Path,
    base_attrs: &[(String, String)],
) -> Result<(), String> {
    let pending = list_reviews(store, false).map_err(|e| e.to_string())?;
    if pending.is_empty() {
        println!("Review queue is empty.");
        return Ok(());
    }

    let http = CachedHttpClient::new(Some(cache_dir)).map_err(|e| e.to_string())?;

    for item in pending {
        let mut session_attrs = base_attrs.to_vec();
        loop {
            let (row, payload) = load_review_payload(store, item.id).map_err(|e| e.to_string())?;
            println!();
            println!(
                "=== Review #{} [{}] {} ({} track(s)) ===",
                row.id,
                row.reason,
                row.source_dir,
                payload.group.files.len()
            );
            for (idx, f) in payload.group.files.iter().enumerate() {
                println!(
                    "  {:>2}. {} — {} ({})",
                    idx + 1,
                    f.artist.as_deref().unwrap_or("?"),
                    f.title.as_deref().unwrap_or(&f.file_name),
                    format_duration(f.length_ms)
                );
            }
            if payload.candidates.is_empty() {
                println!("  Candidates: none");
            } else {
                println!("  Candidates:");
                for (idx, c) in payload.candidates.iter().enumerate() {
                    let year = c
                        .release
                        .year
                        .map(|y| y.to_string())
                        .unwrap_or_else(|| "----".into());
                    println!(
                        "    [{}] {:.0}%  {} — {} ({year}) [{}] · {}",
                        idx + 1,
                        c.score * 100.0,
                        c.release.album_artist,
                        c.release.title,
                        c.release.mb_release_id,
                        c.reasons.join(", ")
                    );
                }
            }
            if !session_attrs.is_empty() {
                let s = session_attrs
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("  Attrs: {s}");
            }

            print!(
                "[a]pply #1  [1-9] pick  [u]se as-is  [m]bid  [s]et attr  [k]eep  [x]skip  [q]uit > "
            );
            io::stdout().flush().map_err(|e| e.to_string())?;
            let mut line = String::new();
            io::stdin()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            let choice = line.trim();

            match choice {
                "a" | "A" => {
                    if payload.candidates.is_empty() {
                        println!("No candidates to apply; enter `u` (as-is) or `m` (MBID).");
                        continue;
                    }
                    let summary = apply_review_candidate(
                        store,
                        config,
                        root,
                        row.id,
                        0,
                        &session_attrs,
                        Some(&http),
                    )
                    .map_err(|e| e.to_string())?;
                    println!(
                        "Imported {} — {} -> {} (undo: clio undo {})",
                        summary.album_artist,
                        summary.release_title,
                        summary.dest_dir,
                        summary.batch_id.unwrap_or(0)
                    );
                    break;
                }
                "u" | "U" => {
                    let summary = apply_review_as_is(store, config, root, row.id, &session_attrs)
                        .map_err(|e| e.to_string())?;
                    println!(
                        "Imported as-is: {} — {} -> {} (undo: clio undo {})",
                        summary.album_artist,
                        summary.release_title,
                        summary.dest_dir,
                        summary.batch_id.unwrap_or(0)
                    );
                    break;
                }
                "m" | "M" => {
                    print!("MusicBrainz release MBID > ");
                    io::stdout().flush().map_err(|e| e.to_string())?;
                    let mut mbid = String::new();
                    io::stdin()
                        .read_line(&mut mbid)
                        .map_err(|e| e.to_string())?;
                    match add_review_mbid_candidate(store, row.id, mbid.trim(), &http) {
                        Ok(_) => println!("Loaded MusicBrainz release as candidate #1."),
                        Err(e) => eprintln!("Lookup failed: {e}"),
                    }
                }
                "s" | "S" => {
                    print!("Attribute (key=value) > ");
                    io::stdout().flush().map_err(|e| e.to_string())?;
                    let mut spec = String::new();
                    io::stdin()
                        .read_line(&mut spec)
                        .map_err(|e| e.to_string())?;
                    match AttrEdit::parse_set(spec.trim()) {
                        Ok(AttrEdit {
                            key,
                            value: Some(v),
                        }) => session_attrs.push((key, v)),
                        Ok(_) => println!("Empty value ignored."),
                        Err(e) => eprintln!("{e}"),
                    }
                }
                "k" | "K" | "" => {
                    println!("Kept review #{} pending.", row.id);
                    break;
                }
                "x" | "X" => {
                    skip_review_item(store, row.id).map_err(|e| e.to_string())?;
                    println!("Skipped review #{}.", row.id);
                    break;
                }
                "q" | "Q" => return Ok(()),
                other => {
                    if let Ok(n) = other.parse::<usize>()
                        && n >= 1
                        && n <= payload.candidates.len()
                    {
                        let summary = apply_review_candidate(
                            store,
                            config,
                            root,
                            row.id,
                            n - 1,
                            &session_attrs,
                            Some(&http),
                        )
                        .map_err(|e| e.to_string())?;
                        println!(
                            "Imported {} — {} -> {} (undo: clio undo {})",
                            summary.album_artist,
                            summary.release_title,
                            summary.dest_dir,
                            summary.batch_id.unwrap_or(0)
                        );
                        break;
                    }
                    println!("Unrecognized choice `{other}`.");
                }
            }
        }
    }
    Ok(())
}

fn run_async<F, T, E>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start async runtime: {e}"))?;
    rt.block_on(fut).map_err(|e| e.to_string())
}

fn unwrap_daemon_ok(
    resp: DaemonResponse,
) -> Result<(PlaybackSnapshot, Option<Vec<QueueEntry>>), String> {
    match resp {
        DaemonResponse::Ok { snapshot, queue } => Ok((*snapshot, queue)),
        DaemonResponse::Err { message } => Err(message),
    }
}

fn parse_seek_arg(raw: &str) -> Result<DaemonRequest, String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('+') {
        let ms = parse_time_ms(rest)?;
        return Ok(DaemonRequest::SeekRelative {
            delta_ms: ms as i64,
        });
    }
    if let Some(rest) = trimmed.strip_prefix('-') {
        let ms = parse_time_ms(rest)?;
        return Ok(DaemonRequest::SeekRelative {
            delta_ms: -(ms as i64),
        });
    }
    let ms = parse_time_ms(trimmed)?;
    Ok(DaemonRequest::Seek { position_ms: ms })
}

fn parse_time_ms(raw: &str) -> Result<u64, String> {
    if let Some((m, s)) = raw.split_once(':') {
        let mins: u64 = m
            .parse()
            .map_err(|_| format!("invalid seek position `{raw}`"))?;
        let secs: f64 = s
            .parse()
            .map_err(|_| format!("invalid seek position `{raw}`"))?;
        if secs < 0.0 || secs >= 60.0 {
            return Err(format!("invalid seek seconds in `{raw}`"));
        }
        return Ok(mins * 60_000 + (secs * 1000.0).round() as u64);
    }
    let secs: f64 = raw
        .parse()
        .map_err(|_| format!("invalid seek position `{raw}` (use seconds or mm:ss)"))?;
    if secs < 0.0 {
        return Err(format!("negative seek value `{raw}`"));
    }
    Ok((secs * 1000.0).round() as u64)
}

fn output_snapshot(snap: &PlaybackSnapshot, as_json: bool) -> Result<(), String> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(snap).map_err(|e| e.to_string())?
        );
    } else {
        println!("{}", format_snapshot_line(snap));
    }
    Ok(())
}

fn format_snapshot_line(snap: &PlaybackSnapshot) -> String {
    let glyph = match snap.state {
        PlaybackStatusKind::Playing => "▶",
        PlaybackStatusKind::Paused => "⏸",
        PlaybackStatusKind::Stopped => "■",
    };
    let Some(track) = &snap.current else {
        return format!("{glyph} Stopped · queue empty");
    };
    let pos_ms = snap.extrapolated_position_ms(unix_now_ms());
    let cur_idx = snap.cursor.map(|i| i + 1).unwrap_or(0);
    format!(
        "{glyph} {} — {}  [{}]  {} / {}  vol {:.0}%  queue {}/{}  repeat {}",
        track.artist,
        track.title,
        track.album,
        format_duration(pos_ms),
        format_duration(track.length_ms),
        snap.volume * 100.0,
        cur_idx,
        snap.queue_len,
        snap.repeat,
    )
}

fn print_queue(snap: &PlaybackSnapshot, entries: &[QueueEntry]) {
    if entries.is_empty() {
        println!("Queue is empty.");
        return;
    }
    println!(
        "Queue ({} track(s), repeat {}, volume {:.0}%):",
        entries.len(),
        snap.repeat,
        snap.volume * 100.0
    );
    for (idx, entry) in entries.iter().enumerate() {
        let marker = if snap.cursor == Some(idx) {
            match snap.state {
                PlaybackStatusKind::Playing => "▶",
                PlaybackStatusKind::Paused => "⏸",
                PlaybackStatusKind::Stopped => "·",
            }
        } else {
            " "
        };
        println!(
            "  {marker} {:>3}. {} — {}  [{}]  {}",
            idx + 1,
            entry.artist,
            entry.title,
            entry.album,
            format_duration(entry.length_ms)
        );
    }
}
