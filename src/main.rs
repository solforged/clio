//! clio: a music library in a Tern pane.

mod app;
mod cache;
mod control;
mod daemon;
mod jellyfin;
mod lastfm;
mod library;
mod listenbrainz;
mod musicbrainz;
mod paths;
mod player;
mod retag;
mod scan;
mod scrobble;
mod secret;

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    control::Request, jellyfin::Jellyfin, lastfm::LastFm, library::Library,
    listenbrainz::ListenBrainz, musicbrainz::MusicBrainz, scan::Progress,
};

/// Who clio says it is to the services it asks.
const AGENT: &str = concat!("clio/", env!("CARGO_PKG_VERSION"));

/// How many listens `clio listens` prints.
const LISTENS: usize = 50;

/// `n` with thousands separators.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `n` of what `noun` names, as it is said: `1 track`, `1,234 tracks`.
fn counted(n: u64, noun: &str) -> String {
    format!("{} {noun}{}", grouped(n), if n == 1 { "" } else { "s" })
}

const USAGE: &str = "\
usage:
  clio                               browse the library and play it (in a Tern pane)
                                     selected local tracks show embedded JPEG/PNG
                                     artwork, or cover, folder or front images beside the file
  clio scan [DIR]...                 scan DIRs into the library (default: the folders
                                     scanned before, else the music folder, and the
                                     connected server)
  clio jellyfin URL USER COMMAND...  connect a Jellyfin server as USER; COMMAND prints
                                     the server's API key, and runs when clio needs it
  clio tag ALBUM [RELEASE]           look ALBUM up at MusicBrainz and print what the
                                     release RELEASE (default: the best match) would
                                     change in the tags of ALBUM's files
  clio tag --write ALBUM RELEASE     write those tags into the files
  clio listenbrainz COMMAND...       connect a ListenBrainz account: listens go to it,
                                     and the For you tab shows what it recommends;
                                     COMMAND prints the user token, and runs when clio
                                     needs it
  clio lastfm authorize COMMAND...   have a Last.fm user approve an API account, and
                                     print the session key that comes of it; COMMAND
                                     prints the account's API key and shared secret
  clio lastfm COMMAND...             scrobble to Last.fm; COMMAND prints the API key,
                                     the shared secret and the session key
  clio listenbrainz|lastfm --off     disconnect that account
  clio listens                       print the last listens, and where each has yet
                                     to go
  clio duplicates                    print the tracks the library has several files
                                     of: the file the listings show, and its copies
  clio foryou [PLAYLIST]             print the playlists ListenBrainz made for the
                                     connected account, or the recordings of PLAYLIST
                                     with a * before each one the library has
  clio ctl toggle|next|prev|stop|status
                                     control the player; prints its status as JSON
  clio watch                         print the status as JSON at every playback change
  clio daemon                        play in the background; the browser starts one
                                     when asked to play
  clio daemon stop                   stop the daemon and wait for it to shut down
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
        ["listenbrainz", "--off"] => {
            ListenBrainz::disconnect(&Library::open(&paths::database()?)?)?;
            println!("No listen goes to ListenBrainz any more");
            Ok(())
        }
        ["listenbrainz", command @ ..] if !command.is_empty() => {
            let name = ListenBrainz::connect(&Library::open(&paths::database()?)?, command)?;
            println!("Scrobbling to ListenBrainz as {name}");
            Ok(())
        }
        ["lastfm", "--off"] => {
            LastFm::disconnect(&Library::open(&paths::database()?)?)?;
            println!("No listen goes to Last.fm any more");
            Ok(())
        }
        ["lastfm", "authorize", command @ ..] if !command.is_empty() => authorize(command),
        ["lastfm", command @ ..] if !command.is_empty() => {
            let library = Library::open(&paths::database()?)?;
            let name = LastFm::connect(&library, command).context("Last.fm")?;
            println!("Scrobbling to Last.fm as {name}");
            Ok(())
        }
        ["listens"] => listens(),
        ["duplicates"] => duplicates(),
        ["foryou"] => foryou(None),
        ["foryou", playlist] if !playlist.starts_with('-') => foryou(Some(playlist)),
        ["ctl", name] => {
            let request =
                Request::named(name).with_context(|| format!("unknown command {name:?}"))?;
            println!("{}", serde_json::to_string(&control::request(&request)?)?);
            Ok(())
        }
        ["watch"] => control::watch(),
        ["daemon"] => daemon::run(),
        ["daemon", "stop"] => control::stop_daemon(),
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
    let copies = library.stats()?.duplicates;
    if copies > 0 {
        println!(
            "{} left out of the listings as copies: `clio duplicates` lists them",
            counted(copies, "file")
        );
    }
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
        "{} — {}: {}",
        chosen.album,
        chosen.album_artist,
        counted(files.len() as u64, "file")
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
                    "  {}  {} — {}  [{} {} {}, {}]",
                    c.id,
                    c.title,
                    c.artist,
                    c.date,
                    c.country,
                    c.status,
                    counted(c.tracks as u64, "track")
                );
            }
            let first = candidates.first().context("MusicBrainz finds none")?;
            first.id.clone()
        }
    };
    let release = musicbrainz.release(&id)?;
    let matches = retag::compare(files, &release);
    let matched = matches.iter().filter(|found| found.tags.is_some()).count();
    let are = if matched == 1 {
        "is a track"
    } else {
        "are tracks"
    };
    println!(
        "{} — {} ({}): {matched} of {} {are} of it",
        release.title,
        release.artist,
        release.id,
        counted(matches.len() as u64, "file")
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
        println!(
            "Wrote the tags of {}",
            counted(written.files as u64, "file")
        );
    }
    Ok(())
}

/// `clio lastfm authorize`: has the user approve the API account in a
/// browser, and prints the session key that comes of it.
fn authorize(command: &[&str]) -> Result<()> {
    let (name, session) = LastFm::authorize(command, |address| {
        println!("Approve the API account at\n  {address}\nthen press Enter here.");
        io::stdin().read_line(&mut String::new())?;
        Ok(())
    })
    .context("Last.fm")?;
    println!(
        "Approved by {name}. The session key is\n  {session}\nKeep it with the other two: \
         `clio lastfm COMMAND...` takes a command that prints all three."
    );
    Ok(())
}

/// `clio listens`: prints the last listens, the newest first, and the
/// services each has yet to go to.
fn listens() -> Result<()> {
    let library = Library::open(&paths::database()?)?;
    for logged in library.listens(LISTENS)? {
        let listen = &logged.listen;
        let artist = if listen.artist.is_empty() {
            "Unknown artist"
        } else {
            &listen.artist
        };
        print!("{}  {artist} — {}", logged.at, listen.title);
        if !logged.waiting.is_empty() {
            print!("  (not yet at {})", logged.waiting);
        }
        println!();
    }
    Ok(())
}

/// `clio duplicates`: prints the tracks the library has several files of:
/// under each, the file the listings show and the copies they leave out.
fn duplicates() -> Result<()> {
    let library = Library::open(&paths::database()?)?;
    let copies = library.duplicates()?;
    if copies.is_empty() {
        println!("The library has no track twice");
        return Ok(());
    }
    let mut shown = "";
    for copy in &copies {
        // The copies of one track come together.
        if copy.shown != shown {
            shown = &copy.shown;
            println!("{} — {}\n  listed  {shown}", copy.artist, copy.title);
        }
        println!("  copy    {}", copy.path);
    }
    let bytes: u64 = copies.iter().map(|copy| copy.size).sum();
    println!(
        "{} left out of the listings, {} MB",
        counted(copies.len() as u64, "file"),
        grouped((bytes + 500_000) / 1_000_000)
    );
    Ok(())
}

/// `clio foryou`: prints the playlists ListenBrainz made for the connected
/// account, the newest first, or the recordings of `playlist` with a `*`
/// before each one the library has.
fn foryou(playlist: Option<&str>) -> Result<()> {
    let library = Library::open(&paths::database()?)?;
    let account = ListenBrainz::open(&library, None)?
        .context("no ListenBrainz account is connected: `clio listenbrainz COMMAND...`")?;
    let Some(id) = playlist else {
        for playlist in account.playlists()? {
            println!("{}  {}", playlist.id, playlist.title);
        }
        return Ok(());
    };
    let playlist = account.playlist(id)?;
    let finder = library.finder()?;
    let mut here = 0;
    println!("{}", playlist.title);
    for recording in &playlist.recordings {
        let found = finder
            .find(&recording.id, &recording.artist, &recording.title)
            .is_some();
        here += usize::from(found);
        let mark = if found { '*' } else { ' ' };
        println!("{mark} {} — {}", recording.artist, recording.title);
    }
    println!("{here} of {} are in the library", playlist.recordings.len());
    Ok(())
}
