//! clio: a music library in a Tern pane.

mod app;
mod cache;
mod control;
mod daemon;
mod jellyfin;
mod library;
mod musicbrainz;
mod paths;
mod player;
mod retag;
mod scan;

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    control::Request, jellyfin::Jellyfin, library::Library, musicbrainz::MusicBrainz,
    scan::Progress,
};

const USAGE: &str = "\
usage:
  clio                               browse the library and play it (in a Tern pane)
  clio scan [DIR]...                 scan DIRs into the library (default: the folders
                                     scanned before, else the music folder, and the
                                     connected server)
  clio jellyfin URL USER COMMAND...  connect a Jellyfin server as USER; COMMAND prints
                                     the server's API key, and runs when clio needs it
  clio tag ALBUM [RELEASE]           look ALBUM up at MusicBrainz and print what the
                                     release RELEASE (default: the best match) would
                                     change in the tags of ALBUM's files
  clio tag --write ALBUM RELEASE     write those tags into the files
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
        ["tag", "--write", album, release] => tag(album, Some(release), true),
        ["tag", album] => tag(album, None, false),
        ["tag", album, release] => tag(album, Some(release), false),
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

/// `clio tag`: prints what a MusicBrainz release would change in the tags of
/// an album's files, and with `write` writes it. Without `release` the
/// releases found for the album are listed and the first is taken.
fn tag(album: &str, release: Option<&str>, write: bool) -> Result<()> {
    let mut library = Library::open(&paths::database()?)?;
    // An album named exactly so, else the only one named like it.
    let albums = library.albums(album, 0)?;
    let exact: Vec<_> = albums
        .iter()
        .filter(|known| known.album.eq_ignore_ascii_case(album))
        .collect();
    let chosen = match (exact.as_slice(), albums.as_slice()) {
        ([one], _) => *one,
        (_, [one]) => one,
        (_, []) => bail!("no album is named like {album:?}"),
        _ => {
            for known in &albums {
                eprintln!("  {} — {}", known.album, known.album_artist);
            }
            bail!("several albums are named like {album:?}");
        }
    };
    let files = library.album_files(&chosen.album, &chosen.album_artist)?;
    ensure!(
        !files.is_empty(),
        "{} has no files here: its tags are its server's",
        chosen.album
    );
    println!(
        "{} — {}: {} files",
        chosen.album,
        chosen.album_artist,
        files.len()
    );

    let musicbrainz = MusicBrainz::new();
    let id = match release {
        Some(id) => id.to_owned(),
        None => {
            let candidates =
                musicbrainz.search(&chosen.album, &chosen.album_artist, files.len())?;
            println!("Releases at MusicBrainz:");
            for c in &candidates {
                println!(
                    "  {}  {} — {}  [{} {} {}, {} tracks]",
                    c.id, c.title, c.artist, c.date, c.country, c.status, c.tracks
                );
            }
            let first = candidates.first().context("MusicBrainz finds none")?;
            first.id.clone()
        }
    };
    let release = musicbrainz.release(&id)?;
    let matches = retag::compare(files, &release);
    let matched = matches.iter().filter(|found| found.tags.is_some()).count();
    println!(
        "{} — {} ({}): {matched} of {} files are tracks of it",
        release.title,
        release.artist,
        release.id,
        matches.len()
    );
    for found in &matches {
        let name = found.track.path.rsplit('/').next().unwrap_or_default();
        if found.tags.is_none() {
            println!("  {name}: no track like it");
            continue;
        }
        println!("  {name}  ({:.0}% alike)", found.fit * 100.0);
        for change in found.changes() {
            println!("    {}: {:?} → {:?}", change.tag, change.from, change.to);
        }
    }
    if write {
        let written = retag::write(&matches);
        for (path, why) in &written.failed {
            println!("  {}: {why}", path.display());
        }
        // The library takes the new tags from the files.
        let roots = library.roots()?;
        scan::scan(&mut library, &roots, |_| {})?;
        println!("Wrote the tags of {} files", written.files);
    }
    Ok(())
}
