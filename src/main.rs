//! clio: a music library in a Tern pane.

mod app;
mod cache;
mod control;
mod daemon;
mod jellyfin;
mod library;
mod paths;
mod player;
mod scan;

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, bail};

use crate::{control::Request, jellyfin::Jellyfin, library::Library, scan::Progress};

const USAGE: &str = "\
usage:
  clio                               browse the library and play it (in a Tern pane)
  clio scan [DIR]...                 scan DIRs into the library (default: the folders
                                     scanned before, else the music folder, and the
                                     connected server)
  clio jellyfin URL USER COMMAND...  connect a Jellyfin server as USER; COMMAND prints
                                     the server's API key, and runs when clio needs it
  clio ctl toggle|next|prev|stop|status
                                     control the player; prints its status as JSON
  clio watch                         print the status as JSON at every playback change
  clio daemon                        play in the background; the browser starts one
                                     when asked to play
";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clio: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => app::run(),
        ["scan", dirs @ ..] if dirs.iter().all(|dir| !dir.starts_with('-')) => scan(dirs),
        ["jellyfin", url, user, key_command @ ..] if !key_command.is_empty() => {
            let library = Library::open(&paths::database()?)?;
            Jellyfin::connect(&library, url, user, key_command)?;
            println!("Connected to {url} as {user}; `clio scan` lists its tracks");
            Ok(())
        }
        ["ctl", name] => {
            let request =
                Request::named(name).with_context(|| format!("unknown command {name:?}"))?;
            println!("{}", serde_json::to_string(&control::request(&request)?)?);
            Ok(())
        }
        ["watch"] => control::watch(),
        ["daemon"] => daemon::run(),
        ["help" | "--help" | "-h"] => {
            print!("{USAGE}");
            Ok(())
        }
        _ => bail!("unknown arguments\n{USAGE}"),
    }
}

/// `clio scan`: scans `dirs`, or every source without them, and prints what
/// changed.
fn scan(dirs: &[&str]) -> Result<()> {
    let mut library = Library::open(&paths::database()?)?;
    let roots: Vec<PathBuf> = if dirs.is_empty() {
        let known = library.roots()?;
        if known.is_empty() {
            vec![paths::default_root()?]
        } else {
            known
        }
    } else {
        dirs.iter().map(PathBuf::from).collect()
    };
    let mut err = io::stderr().lock();
    let live = err.is_terminal();
    let mut progress = |progress: Progress| {
        if live {
            let _ = write!(err, "\rScanning {} / {}", progress.done, progress.total);
        }
    };
    let mut summary = scan::scan(&mut library, &roots, &mut progress)?;
    if dirs.is_empty()
        && let Some(server) = Jellyfin::open(&library)?
    {
        server.sync(&mut library, &mut summary, &mut progress)?;
    }
    if live {
        let _ = write!(err, "\r\x1b[K");
    }
    println!("Scanned {}", summary.line());
    for (path, why) in &summary.failed {
        println!("  {}: {why}", path.display());
    }
    Ok(())
}
