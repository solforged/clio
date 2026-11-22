//! clio: a music library in a Tern pane.

mod app;
mod cache;
mod control;
mod daemon;
mod jellyfin;
mod lastfm;
mod library;
mod listenbrainz;
mod massistant;
mod musicbrainz;
mod paths;
mod player;
mod retag;
mod scan;
mod scrobble;
mod secret;
mod sendspin;

use std::{
    env, fmt,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    control::Request, jellyfin::Jellyfin, lastfm::LastFm, library::Library,
    listenbrainz::ListenBrainz, massistant::MusicAssistant, musicbrainz::MusicBrainz,
    scan::Progress,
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

/// Why a command ends early: nobody reads what it prints any more, as after
/// `clio listens | head`. Nothing went wrong, so `main` reports nothing.
#[derive(Debug)]
struct ReaderLeft;

impl fmt::Display for ReaderLeft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("nobody reads the output any more")
    }
}

/// The exit status of a command its reader left: the one a shell gives a
/// command that the signal of a closed pipe ended, 128 and the signal's 13.
const CUT_SHORT: u8 = 128 + 13;

/// Prints `line` to standard output and sends it off at once, as the reader
/// of `clio watch` waits on every line. `println!` panics when that fails;
/// this hands the failure back, as `ReaderLeft` when the reader has gone.
fn say_line(line: fmt::Arguments<'_>) -> Result<()> {
    let mut out = io::stdout().lock();
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => bail!(ReaderLeft),
        printed => Ok(printed?),
    }
}

/// `println!` for what a command prints: `say!("{n} tracks")?`.
macro_rules! say {
    ($($arg:tt)*) => {
        $crate::say_line(format_args!($($arg)*))
    };
}
pub(crate) use say;

const USAGE: &str = "\
usage:
  clio                               browse the library and play it (in a Tern pane)
                                     selected local tracks show embedded JPEG/PNG
                                     artwork, or cover, folder or front images beside the file
  clio scan [DIR]...                 scan DIRs into the library (default: the folders
                                     scanned before, else the music folder, and the
                                     connected servers)
  clio jellyfin URL USER COMMAND...  connect a Jellyfin server as USER; COMMAND prints
                                     the server's API key, and runs when clio needs it
  clio massistant URL COMMAND...     connect a Music Assistant server, for what it has
                                     from streaming services; COMMAND prints an access
                                     token of the server's, and runs when clio needs it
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
  clio daemon stop                   stop the daemon and wait for it to shut down";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.is::<ReaderLeft>() => ExitCode::from(CUT_SHORT),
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
            say!("Connected to {url} as {user}; `clio scan` lists its tracks")
        }
        ["massistant", url, token_command @ ..] if !token_command.is_empty() => {
            let library = Library::open(&paths::database()?)?;
            let tracks = MusicAssistant::connect(&library, url, token_command)?;
            say!(
                "Connected to {url}; `clio scan` lists its {}",
                counted(tracks, "track")
            )
        }
        ["tag", "--write", album, release] => tag(album, Some(release), true),
        ["tag", album] => tag(album, None, false),
        ["tag", album, release] => tag(album, Some(release), false),
        ["listenbrainz", "--off"] => {
            ListenBrainz::disconnect(&Library::open(&paths::database()?)?)?;
            say!("No listen goes to ListenBrainz any more")
        }
        ["listenbrainz", command @ ..] if !command.is_empty() => {
            let name = ListenBrainz::connect(&Library::open(&paths::database()?)?, command)?;
            say!("Scrobbling to ListenBrainz as {name}")
        }
        ["lastfm", "--off"] => {
            LastFm::disconnect(&Library::open(&paths::database()?)?)?;
            say!("No listen goes to Last.fm any more")
        }
        ["lastfm", "authorize", command @ ..] if !command.is_empty() => authorize(command),
        ["lastfm", command @ ..] if !command.is_empty() => {
            let library = Library::open(&paths::database()?)?;
            let name = LastFm::connect(&library, command).context("Last.fm")?;
            say!("Scrobbling to Last.fm as {name}")
        }
        ["listens"] => listens(),
        ["duplicates"] => duplicates(),
        ["foryou"] => foryou(None),
        ["foryou", playlist] if !playlist.starts_with('-') => foryou(Some(playlist)),
        ["ctl", name] => {
            let request =
                Request::named(name).with_context(|| format!("unknown command {name:?}"))?;
            say!("{}", serde_json::to_string(&control::request(&request)?)?)
        }
        ["watch"] => control::watch(),
        ["daemon"] => daemon::run(),
        ["daemon", "stop"] => control::stop_daemon(),
        ["help" | "--help" | "-h"] => say!("{USAGE}"),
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
    if dirs.is_empty()
        && let Some(server) = MusicAssistant::open(&library)?
    {
        server.sync(&mut library, &mut summary, &mut progress)?;
    }
    if live {
        let _ = write!(err, "\r\x1b[K");
    }
    say!("Scanned {}", summary.line())?;
    let copies = library.stats()?.duplicates;
    if copies > 0 {
        say!(
            "{} left out of the listings as copies: `clio duplicates` lists them",
            counted(copies, "file")
        )?;
    }
    for (path, why) in &summary.failed {
        say!("  {}: {why}", path.display())?;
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
    say!(
        "{} — {}: {}",
        chosen.album,
        chosen.album_artist,
        counted(files.len() as u64, "file")
    )?;

    let musicbrainz = MusicBrainz::new();
    let id = match release {
        Some(id) => id.to_owned(),
        None => {
            let candidates =
                musicbrainz.search(&chosen.album, &chosen.album_artist, files.len())?;
            say!("Releases at MusicBrainz:")?;
            for c in &candidates {
                say!(
                    "  {}  {} — {}  [{} {} {}, {}]",
                    c.id,
                    c.title,
                    c.artist,
                    c.date,
                    c.country,
                    c.status,
                    counted(c.tracks as u64, "track")
                )?;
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
    say!(
        "{} — {} ({}): {matched} of {} {are} of it",
        release.title,
        release.artist,
        release.id,
        counted(matches.len() as u64, "file")
    )?;
    for found in &matches {
        let name = found.track.path.rsplit('/').next().unwrap_or_default();
        if found.tags.is_none() {
            say!("  {name}: no track like it")?;
            continue;
        }
        say!("  {name}  ({:.0}% alike)", found.fit * 100.0)?;
        for change in found.changes() {
            say!("    {}: {:?} → {:?}", change.tag, change.from, change.to)?;
        }
    }
    if write {
        let written = retag::write(&matches);
        // The library takes the new tags from the files, before anything
        // more is printed: a reader that has left ends the command there.
        let roots = library.roots()?;
        scan::scan(&mut library, &roots, |_| {})?;
        for (path, why) in &written.failed {
            say!("  {}: {why}", path.display())?;
        }
        say!(
            "Wrote the tags of {}",
            counted(written.files as u64, "file")
        )?;
    }
    Ok(())
}

/// `clio lastfm authorize`: has the user approve the API account in a
/// browser, and prints the session key that comes of it.
fn authorize(command: &[&str]) -> Result<()> {
    let (name, session) = LastFm::authorize(command, |address| {
        say!("Approve the API account at\n  {address}\nthen press Enter here.")?;
        io::stdin().read_line(&mut String::new())?;
        Ok(())
    })
    .context("Last.fm")?;
    say!(
        "Approved by {name}. The session key is\n  {session}\nKeep it with the other two: \
         `clio lastfm COMMAND...` takes a command that prints all three."
    )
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
        if logged.waiting.is_empty() {
            say!("{}  {artist} — {}", logged.at, listen.title)?;
        } else {
            say!(
                "{}  {artist} — {}  (not yet at {})",
                logged.at,
                listen.title,
                logged.waiting
            )?;
        }
    }
    Ok(())
}

/// `clio duplicates`: prints the tracks the library has several files of:
/// under each, the file the listings show and the copies they leave out.
fn duplicates() -> Result<()> {
    let library = Library::open(&paths::database()?)?;
    let copies = library.duplicates()?;
    if copies.is_empty() {
        return say!("The library has no track twice");
    }
    let mut shown = "";
    for copy in &copies {
        // The copies of one track come together.
        if copy.shown != shown {
            shown = &copy.shown;
            say!("{} — {}\n  listed  {shown}", copy.artist, copy.title)?;
        }
        say!("  copy    {}", copy.path)?;
    }
    let bytes: u64 = copies.iter().map(|copy| copy.size).sum();
    say!(
        "{} left out of the listings, {} MB",
        counted(copies.len() as u64, "file"),
        grouped((bytes + 500_000) / 1_000_000)
    )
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
            say!("{}  {}", playlist.id, playlist.title)?;
        }
        return Ok(());
    };
    let playlist = account.playlist(id)?;
    let finder = library.finder()?;
    let mut here = 0;
    say!("{}", playlist.title)?;
    for recording in &playlist.recordings {
        let found = finder
            .find(&recording.id, &recording.artist, &recording.title)
            .is_some();
        here += usize::from(found);
        let mark = if found { '*' } else { ' ' };
        say!("{mark} {} — {}", recording.artist, recording.title)?;
    }
    say!("{here} of {} are in the library", playlist.recordings.len())
}
