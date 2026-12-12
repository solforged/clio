use clap::{Parser, Subcommand, ValueEnum};
use clio::config::LoadedConfig;
use clio::model::{CreditRole, ReleaseDetail, ReleaseRow, TrackRow};
use clio::query::Query;
use clio::scan::{ScanOptions, ScanReport, scan_library};
use clio::store::{ListOptions, SortBy, Store};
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

#[derive(Debug, Subcommand)]
enum Command {
    /// Print resolved configuration and local state paths.
    Config,
    /// Parse a query expression and print its AST.
    Query {
        /// Query terms (e.g. `composer:beethoven year:1990s`).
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
        terms: Vec<String>,
    },
    /// Import incoming files into the library (Slice 3).
    Import { paths: Vec<PathBuf> },
    /// Resolve queued uncertain matches interactively (Slice 3).
    Review,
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
    let loaded =
        LoadedConfig::load(cli.config.as_deref(), cli.db.as_deref()).map_err(|e| e.to_string())?;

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
        Command::Import { .. }
        | Command::Review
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
