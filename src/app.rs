//! The library browser: a TSP screen surface over the library and the
//! player. One page: a head row, the totals, a tab per listing, a search
//! bar, and the listing beside the selected row's details; the transport
//! and the key legend sit in the dock.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tern_sdk::{
    Font, Input, Key, Options, Session, SurfaceOptions, Waker, nodes, spans,
    ui::{
        self, Align, Bound, Column, Extent, Node, SliderValue, Span, TableRow, Text, TextAlign,
        TextCell, Tone, Truncate, View,
    },
};

use crate::{
    control::{self, Loaded, Playback, Request, Status},
    counted, grouped,
    jellyfin::Jellyfin,
    library::{Album, Artist, Filter, Library, PAGE, Pick, Scope, Stats, Track},
    listenbrainz::Playlist,
    massistant::MusicAssistant,
    musicbrainz::{Candidate, MusicBrainz, Release},
    paths,
    retag::Written,
    say,
    scan::{self, Progress, Summary},
};

mod artwork;
mod foryou;
mod review;

use foryou::ForYou;
use review::Review;

/// The search field's node id: region `main`, row `bar`, key `search`.
const SEARCH: &str = "main.bar.search";

/// How far ← and → seek.
const SEEK_STEP: Duration = Duration::from_secs(10);

/// What reaches the browser from other threads.
enum Wake {
    /// The player said what it is doing, or what it said made no sense and
    /// the browser no longer follows it.
    Player(Result<Status>),
    /// A scan got this far.
    Scanning(Progress),
    /// A scan finished.
    Scanned(Result<Summary>),
    /// The server marked a track as a favorite, or not, or refused: the
    /// track's id here, and the mark.
    Marked(i64, bool, Result<()>),
    /// MusicBrainz answered a review's question, of this number: the
    /// releases the album may be,
    Candidates(u64, Result<Vec<Candidate>>),
    /// or one of them with its tracks.
    Release(u64, Result<Release>),
    /// A review's tags were written, and the folders scanned again.
    Tagged(Written, Result<Summary>),
    /// ListenBrainz answered the For you tab: the playlists it made,
    Playlists(Result<Vec<Playlist>>),
    /// or, to a question of this number, one of them with its recordings.
    Playlist(u64, Result<Playlist>),
}

/// Hands [`Wake`]s to the browser's loop from any thread.
#[derive(Clone)]
struct Mailbox {
    tx: Sender<Wake>,
    waker: Waker,
}

impl Mailbox {
    /// Queues `wake` and interrupts the loop's wait for input.
    fn post(&self, wake: Wake) {
        if self.tx.send(wake).is_ok() {
            self.waker.wake();
        }
    }
}

/// What the view's handlers report.
#[derive(Clone, Debug)]
enum Msg {
    /// A tab was picked.
    Tab(String),
    /// A row was clicked.
    Select(String),
    /// A row was double-clicked.
    Open(String),
    /// The pager turned to this page, counted from 1.
    Turn(u64),
    /// The selected row's play button.
    Play,
    /// The selected album's or artist's "Show tracks".
    Show,
    /// The selected track's favorite toggle.
    Favorite,
    /// The All / Favorites / Duplicates filter.
    Pick(Pick),
    /// The scope chip: back to the whole library.
    Unscope,
    /// A click in the search field.
    Search,
    /// The search field's clear button.
    ClearSearch,
    /// The Rescan button.
    Rescan,
    /// The transport's buttons.
    Toggle,
    Next,
    Prev,
    /// The transport's slider, in milliseconds.
    Seek(f64),
    /// The selected album's "Look up".
    LookUp,
    /// A release was picked in the review.
    Release(String),
    /// A file was picked in the review.
    File(String),
    /// The review's "Write tags".
    WriteTags,
    /// The review's "Back".
    Back,
    /// The opened playlist's chip: back to the playlists.
    Playlists,
}

/// A listing, one per tab: three of the library, and what ListenBrainz
/// made for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Tracks,
    Albums,
    Artists,
    ForYou,
}

impl Tab {
    const ALL: [Self; 4] = [Self::Tracks, Self::Albums, Self::Artists, Self::ForYou];

    /// The tab id.
    const fn id(self) -> &'static str {
        match self {
            Self::Tracks => "tracks",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::ForYou => "foryou",
        }
    }

    /// What its rows are, plural.
    const fn noun(self) -> &'static str {
        match self {
            Self::ForYou => "playlists",
            _ => self.id(),
        }
    }

    /// The next tab, or the previous one with `back`, wrapping around.
    fn turn(self, back: bool) -> Self {
        let at = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Self::ALL[(at + if back { Self::ALL.len() - 1 } else { 1 }) % Self::ALL.len()]
    }
}

/// One page of a listing and the row selected in it.
struct Listing<T> {
    /// The rows of page `page`.
    rows: Vec<T>,
    /// Rows on all pages.
    total: u64,
    /// The page shown, from 0.
    page: u64,
    /// The selected row of `rows`.
    selected: usize,
}

impl<T> Default for Listing<T> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            total: 0,
            page: 0,
            selected: 0,
        }
    }
}

impl<T> Listing<T> {
    /// The selected row.
    fn current(&self) -> Option<&T> {
        self.rows.get(self.selected)
    }

    /// The page a listing of `total` rows shows when asked for this one.
    fn clamp(&mut self, total: u64) -> u64 {
        self.total = total;
        self.page = self.page.min(total.div_ceil(PAGE).saturating_sub(1));
        self.page
    }

    /// Shows `rows`, keeping the selection in range.
    fn show(&mut self, rows: Vec<T>) {
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        self.rows = rows;
    }

    /// Back to the first row of the first page.
    const fn rewind(&mut self) {
        self.page = 0;
        self.selected = 0;
    }
}

/// The line at the end of the legend: the last thing that happened.
#[derive(Default)]
struct Note {
    text: String,
    error: bool,
}

/// The browser's state.
struct App {
    library: Library,
    /// The database path, for a scan's own connection.
    database: PathBuf,
    mailbox: Mailbox,
    stats: Stats,
    /// The scanned folders.
    roots: Vec<PathBuf>,
    /// The connected Jellyfin server.
    server: Option<Arc<Jellyfin>>,
    /// The connected Music Assistant server.
    assistant: Option<Arc<MusicAssistant>>,
    tab: Tab,
    /// The search text, shared by the tabs.
    query: String,
    /// Whether keys go to the search field.
    searching: bool,
    /// Which of the tracks the Tracks tab lists.
    pick: Pick,
    /// The album or artist the Tracks tab is narrowed to.
    scope: Option<Scope>,
    tracks: Listing<Track>,
    albums: Listing<Album>,
    artists: Listing<Artist>,
    /// What the player said last; its position is as of `heard`.
    playback: Playback,
    heard: Instant,
    /// How far the running scan is.
    scan: Option<Progress>,
    note: Note,
    /// How many listens each scrobbling service has yet to get.
    waiting: Vec<(String, u64)>,
    /// What went wrong when the player last sent listens to those services.
    scrobbling: Option<String>,
    musicbrainz: Arc<MusicBrainz>,
    /// The album whose tags are reviewed, in place of the listings.
    review: Option<Review>,
    /// How many questions were asked of MusicBrainz and ListenBrainz.
    asked: u64,
    /// What the For you tab shows.
    foryou: ForYou,
}

/// Whether a key changed anything.
enum Handled {
    Yes,
    No,
    Quit,
}

impl App {
    fn new(library: Library, database: PathBuf, mailbox: Mailbox) -> Result<Self> {
        let mut app = Self {
            stats: library.stats()?,
            roots: library.roots()?,
            server: Jellyfin::open(&library)?.map(Arc::new),
            assistant: MusicAssistant::open(&library)?.map(Arc::new),
            waiting: library.waiting()?,
            scrobbling: None,
            library,
            database,
            mailbox,
            tab: Tab::Tracks,
            query: String::new(),
            searching: false,
            pick: Pick::All,
            scope: None,
            tracks: Listing::default(),
            albums: Listing::default(),
            artists: Listing::default(),
            playback: Playback::Stopped,
            heard: Instant::now(),
            scan: None,
            note: Note::default(),
            musicbrainz: Arc::new(MusicBrainz::new()),
            review: None,
            asked: 0,
            foryou: ForYou::default(),
        };
        app.reload()?;
        Ok(app)
    }

    /// Which tracks the Tracks tab lists.
    fn filter(&self) -> Filter<'_> {
        Filter {
            query: &self.query,
            pick: self.pick,
            scope: self.scope.as_ref(),
        }
    }

    /// Reads the shown tab's page again.
    fn reload(&mut self) -> Result<()> {
        match self.tab {
            Tab::Tracks => {
                let total = self.library.count_tracks(&self.filter())?;
                let page = self.tracks.clamp(total);
                let rows = self.library.tracks(&self.filter(), page)?;
                self.tracks.show(rows);
            }
            Tab::Albums => {
                let total = self.library.count_albums(&self.query)?;
                let page = self.albums.clamp(total);
                self.albums.show(self.library.albums(&self.query, page)?);
            }
            Tab::Artists => {
                let total = self.library.count_artists(&self.query)?;
                let page = self.artists.clamp(total);
                self.artists.show(self.library.artists(&self.query, page)?);
            }
            // The library may have got what a playlist recommends.
            Tab::ForYou => self.foryou.find(&self.library)?,
        }
        Ok(())
    }

    /// Where the shown tab's listing is: its page, its page count, the
    /// selected row and the rows on the page.
    fn place(&self) -> (u64, u64, usize, usize) {
        fn of<T>(l: &Listing<T>) -> (u64, u64, usize, usize) {
            (l.page, l.total.div_ceil(PAGE), l.selected, l.rows.len())
        }
        match self.tab {
            Tab::Tracks => of(&self.tracks),
            Tab::Albums => of(&self.albums),
            Tab::Artists => of(&self.artists),
            // What ListenBrainz sent is on one page.
            Tab::ForYou => {
                let (selected, rows) = self.foryou.place();
                (0, 1, selected, rows)
            }
        }
    }

    /// Puts the shown tab's listing on `page` with row `selected` selected.
    const fn go(&mut self, page: u64, selected: usize) {
        let (at, row) = match self.tab {
            Tab::Tracks => (&mut self.tracks.page, &mut self.tracks.selected),
            Tab::Albums => (&mut self.albums.page, &mut self.albums.selected),
            Tab::Artists => (&mut self.artists.page, &mut self.artists.selected),
            Tab::ForYou => return self.foryou.select(selected),
        };
        *at = page;
        *row = selected;
    }

    /// Moves the selection by `by` rows, onto the neighboring page at an end.
    fn step(&mut self, by: isize) -> Result<()> {
        let (page, pages, selected, rows) = self.place();
        match selected.checked_add_signed(by) {
            Some(at) if at < rows => self.go(page, at),
            Some(_) if page + 1 < pages => {
                self.go(page + 1, 0);
                self.reload()?;
            }
            // `reload` brings the selection back to the page's last row.
            None if page > 0 => {
                self.go(page - 1, usize::MAX);
                self.reload()?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Shows page `to` (from 0) of the shown tab, if it has one.
    fn turn(&mut self, to: u64) -> Result<()> {
        let (page, pages, ..) = self.place();
        if to < pages && to != page {
            self.go(to, 0);
            self.reload()?;
        }
        Ok(())
    }

    /// Selects row `id` (its place on the page) of the shown tab.
    fn select(&mut self, id: &str) {
        let (page, _, _, rows) = self.place();
        if let Ok(at) = id.parse::<usize>()
            && at < rows
        {
            self.go(page, at);
        }
    }

    /// Shows `tab`.
    fn show(&mut self, tab: Tab) -> Result<()> {
        self.tab = tab;
        if tab == Tab::ForYou {
            // There is nothing to search in what ListenBrainz made.
            self.searching = false;
            self.ask_for_you()?;
        }
        self.reload()
    }

    /// The search text changed: every tab starts over.
    fn searched(&mut self) -> Result<()> {
        self.tracks.rewind();
        self.albums.rewind();
        self.artists.rewind();
        self.reload()
    }

    /// The album or artist selected in the shown tab.
    fn selected_scope(&self) -> Option<Scope> {
        match self.tab {
            Tab::Tracks | Tab::ForYou => None,
            Tab::Albums => self.albums.current().map(|a| Scope::Album {
                album: a.album.clone(),
                album_artist: a.album_artist.clone(),
            }),
            Tab::Artists => self
                .artists
                .current()
                .map(|a| Scope::Artist(a.name.clone())),
        }
    }

    /// Enter on the selected row: plays a track, shows the tracks of an album
    /// or an artist, opens a playlist.
    fn open(&mut self) -> Result<()> {
        let Some(scope) = self.selected_scope() else {
            return self.play();
        };
        self.scope = Some(scope);
        self.pick = Pick::All;
        self.query.clear();
        self.tracks.rewind();
        self.show(Tab::Tracks)
    }

    /// Narrows the Tracks tab to `pick`, or widens it again when it is
    /// narrowed to that already.
    fn toggle(&mut self, pick: Pick) -> Result<()> {
        self.pick = if self.pick == pick { Pick::All } else { pick };
        self.tracks.rewind();
        self.show(Tab::Tracks)
    }

    /// Whether the Tracks tab offers its Duplicates filter: most libraries
    /// have no file twice, and then there is nothing to offer.
    fn offers_duplicates(&self) -> bool {
        self.stats.duplicates > 0 || self.pick == Pick::Duplicates
    }

    /// Whether the Tracks tab is shown with the copies in it.
    fn lists_copies(&self) -> bool {
        self.tab == Tab::Tracks && self.pick == Pick::Duplicates
    }

    /// Plays the selected row: the listed tracks from the selected one, or
    /// the selected album or artist from its first track. A playlist is
    /// opened first.
    fn play(&mut self) -> Result<()> {
        if self.tab == Tab::ForYou {
            return self.open_for_you();
        }
        let (tracks, index) = match self.selected_scope() {
            Some(scope) => (
                self.library.track_ids(&Filter {
                    scope: Some(&scope),
                    ..Filter::default()
                })?,
                0,
            ),
            None => {
                let index = self.tracks.page * PAGE + self.tracks.selected as u64;
                (
                    self.library.track_ids(&self.filter())?,
                    usize::try_from(index)?,
                )
            }
        };
        let status = control::play(tracks, index)?;
        self.hear(status);
        Ok(())
    }

    /// Takes in what the player said.
    fn hear(&mut self, status: Status) {
        self.playback = status.playback;
        self.heard = Instant::now();
        self.scrobbling = status.scrobbling;
        if let Some(error) = status.error {
            self.note = Note {
                text: error,
                error: true,
            };
        }
    }

    /// Sends `request` to the player, while it has a track loaded to act on.
    fn tell(&mut self, request: &Request) -> Result<()> {
        if self.playback.loaded().is_some() {
            let status = control::request(request)?;
            self.hear(status);
        }
        Ok(())
    }

    /// Where playback is: where the player said it was, plus the time since
    /// while the track plays.
    fn position(&self) -> Duration {
        match &self.playback {
            Playback::Stopped | Playback::Loading(_) => Duration::ZERO,
            Playback::Paused(now) => Duration::from_millis(now.position_ms),
            Playback::Playing(now) => (Duration::from_millis(now.position_ms)
                + self.heard.elapsed())
            .min(Duration::from_millis(now.duration_ms)),
        }
    }

    /// Seeks by `by` forward, or back with `back`, within the track.
    fn seek_by(&mut self, by: Duration, back: bool) -> Result<()> {
        let Some(now) = self.playback.loaded() else {
            return Ok(());
        };
        let position = self.position();
        let to = if back {
            position.saturating_sub(by)
        } else {
            (position + by).min(Duration::from_millis(now.duration_ms))
        };
        self.tell(&Request::Seek {
            ms: u64::try_from(to.as_millis()).unwrap_or(u64::MAX),
        })
    }

    /// Flips the selected track's favorite mark.
    fn favorite(&mut self) -> Result<()> {
        if self.tab != Tab::Tracks {
            return Ok(());
        }
        let Some(track) = self.tracks.current() else {
            return Ok(());
        };
        let (id, favorite) = (track.id, !track.favorite);
        // A server's track is marked on its server first, on a thread: the
        // first request of a run waits for the key.
        if let Some(remote) = track.remote_id.clone() {
            let mailbox = self.mailbox.clone();
            if MusicAssistant::has(&track.path) {
                if let Some(server) = self.assistant.clone() {
                    thread::spawn(move || {
                        let marked = server.set_favorite(&remote, favorite);
                        mailbox.post(Wake::Marked(id, favorite, marked));
                    });
                    return Ok(());
                }
            } else if let Some(server) = self.server.clone() {
                thread::spawn(move || {
                    let marked = server.set_favorite(&remote, favorite);
                    mailbox.post(Wake::Marked(id, favorite, marked));
                });
                return Ok(());
            }
        }
        self.mark(id, favorite)
    }

    /// Marks track `id` as a favorite in the library, or not.
    fn mark(&mut self, id: i64, favorite: bool) -> Result<()> {
        self.library.set_favorite(id, favorite)?;
        self.stats = self.library.stats()?;
        self.reload()
    }

    /// Scans the known folders, or the music folder when there are none, and
    /// the connected server, on a thread with its own connection.
    fn rescan(&mut self) -> Result<()> {
        if self.scan.is_some() {
            return Ok(());
        }
        let roots = self.folders()?;
        // A server connected since the browser opened is found here.
        if self.server.is_none() {
            self.server = Jellyfin::open(&self.library)?.map(Arc::new);
        }
        if self.assistant.is_none() {
            self.assistant = MusicAssistant::open(&self.library)?.map(Arc::new);
        }
        let (database, mailbox) = (self.database.clone(), self.mailbox.clone());
        let (server, assistant) = (self.server.clone(), self.assistant.clone());
        self.scan = Some(Progress { done: 0, total: 0 });
        thread::spawn(move || {
            let summary = Library::open(&database).and_then(|mut library| {
                let mut progress = |progress| mailbox.post(Wake::Scanning(progress));
                let mut summary = scan::scan(&mut library, &roots, &mut progress)?;
                if let Some(server) = &server {
                    server.sync(&mut library, &mut summary, &mut progress)?;
                }
                if let Some(server) = &assistant {
                    server.sync(&mut library, &mut summary, &mut progress)?;
                }
                Ok(summary)
            });
            mailbox.post(Wake::Scanned(summary));
        });
        Ok(())
    }

    /// The folders a scan reads: the known ones, or the music folder when
    /// there are none.
    fn folders(&self) -> Result<Vec<PathBuf>> {
        Ok(if self.roots.is_empty() {
            vec![paths::default_root()?]
        } else {
            self.roots.clone()
        })
    }

    /// Applies a message from the view.
    fn update(&mut self, msg: Msg) -> Result<()> {
        match msg {
            Msg::Tab(id) => match Tab::ALL.into_iter().find(|t| t.id() == id) {
                Some(tab) => self.show(tab),
                None => Ok(()),
            },
            Msg::Select(id) => {
                self.select(&id);
                Ok(())
            }
            Msg::Open(id) => {
                self.select(&id);
                self.open()
            }
            Msg::Turn(page) => self.turn(page.saturating_sub(1)),
            Msg::Play => self.play(),
            Msg::Show => self.open(),
            Msg::Favorite => self.favorite(),
            Msg::Pick(pick) => {
                self.pick = pick;
                self.tracks.rewind();
                self.reload()
            }
            Msg::Unscope => {
                self.scope = None;
                self.tracks.rewind();
                self.reload()
            }
            Msg::Search => {
                self.searching = true;
                Ok(())
            }
            Msg::ClearSearch => {
                self.query.clear();
                self.searched()
            }
            Msg::Rescan => self.rescan(),
            Msg::Toggle => self.tell(&Request::Toggle),
            Msg::Next => self.tell(&Request::Next),
            Msg::Prev => self.tell(&Request::Prev),
            Msg::Seek(ms) => self.tell(&Request::Seek {
                ms: ms.max(0.0) as u64,
            }),
            Msg::LookUp => self.look_up(),
            Msg::Release(id) => {
                if let Ok(at) = id.parse() {
                    self.choose(at);
                }
                Ok(())
            }
            Msg::File(id) => {
                if let Ok(at) = id.parse() {
                    self.select_file(at);
                }
                Ok(())
            }
            Msg::WriteTags => self.write_tags(),
            Msg::Back => {
                self.review = None;
                Ok(())
            }
            Msg::Playlists => {
                self.foryou.close();
                Ok(())
            }
        }
    }

    /// Applies a key.
    fn key(&mut self, key: &Key) -> Result<Handled> {
        if key.is("ctrl+c") {
            return Ok(Handled::Quit);
        }
        if self.review.is_some() {
            return self.review_key(key);
        }
        // An empty library shows no listing to move in or search.
        if self.stats.tracks == 0 {
            return Ok(match key.typed() {
                Some("q") => Handled::Quit,
                Some("r") => {
                    self.rescan()?;
                    Handled::Yes
                }
                _ => Handled::No,
            });
        }
        if self.searching {
            return self.search_key(key);
        }
        match key.name.as_str() {
            "escape" if self.tab == Tab::ForYou => self.foryou.close(),
            "escape" if self.scope.is_some() => self.update(Msg::Unscope)?,
            "escape" if !self.query.is_empty() => self.update(Msg::ClearSearch)?,
            "tab" => self.show(self.tab.turn(key.shift))?,
            "up" => self.step(-1)?,
            "down" => self.step(1)?,
            "pageup" => self.turn(self.place().0.saturating_sub(1))?,
            "pagedown" => self.turn(self.place().0 + 1)?,
            "enter" => self.open()?,
            "left" => self.seek_by(SEEK_STEP, true)?,
            "right" => self.seek_by(SEEK_STEP, false)?,
            _ => match key.typed() {
                Some("q") => return Ok(Handled::Quit),
                Some("/") if self.tab != Tab::ForYou => self.searching = true,
                Some("k") => self.step(-1)?,
                Some("j") => self.step(1)?,
                Some("p") => self.play()?,
                Some(" ") => self.tell(&Request::Toggle)?,
                Some("s") => self.tell(&Request::Stop)?,
                Some("n") => self.tell(&Request::Next)?,
                Some("b") => self.tell(&Request::Prev)?,
                Some("f") => self.favorite()?,
                Some("F") => self.toggle(Pick::Favorites)?,
                Some("D") => self.toggle(Pick::Duplicates)?,
                Some("m") => self.look_up()?,
                Some("r") => self.rescan()?,
                Some("-") => self.tell(&Request::Volume { by: -5 })?,
                Some("=" | "+") => self.tell(&Request::Volume { by: 5 })?,
                _ => return Ok(Handled::No),
            },
        }
        Ok(Handled::Yes)
    }

    /// Applies a key while the search field has the keys.
    fn search_key(&mut self, key: &Key) -> Result<Handled> {
        match key.name.as_str() {
            "escape" | "enter" => self.searching = false,
            "tab" => self.show(self.tab.turn(key.shift))?,
            "up" => self.step(-1)?,
            "down" => self.step(1)?,
            "backspace" => {
                if self.query.pop().is_none() {
                    return Ok(Handled::No);
                }
                self.searched()?;
            }
            "paste" => {
                self.query.push_str(key.text.as_deref().unwrap_or_default());
                self.searched()?;
            }
            _ if key.is("ctrl+u") => {
                self.query.clear();
                self.searched()?;
            }
            _ => match key.typed() {
                Some(text) => {
                    self.query.push_str(text);
                    self.searched()?;
                }
                None => return Ok(Handled::No),
            },
        }
        Ok(Handled::Yes)
    }

    /// Applies what another thread reported.
    fn wake(&mut self, wake: Wake) -> Result<()> {
        match wake {
            // A line comes after every round of scrobbling too: what waits
            // for the services may have changed.
            Wake::Player(status) => {
                self.hear(status?);
                self.waiting = self.library.waiting()?;
            }
            Wake::Scanning(progress) => self.scan = Some(progress),
            Wake::Scanned(summary) => {
                self.scan = None;
                let summary = summary?;
                self.note = Note {
                    text: format!("Scanned {}", summary.line()),
                    error: false,
                };
                self.roots = self.library.roots()?;
                self.waiting = self.library.waiting()?;
                self.stats = self.library.stats()?;
                self.reload()?;
            }
            Wake::Marked(id, favorite, marked) => {
                marked?;
                self.mark(id, favorite)?;
            }
            Wake::Candidates(question, found) => self.candidates(question, found)?,
            Wake::Release(question, release) => self.release(question, release)?,
            Wake::Tagged(written, scanned) => self.tagged(&written, scanned)?,
            Wake::Playlists(found) => self.playlists(found)?,
            Wake::Playlist(question, found) => self.playlist(question, found)?,
        }
        Ok(())
    }

    /// Shows `result`'s error, if any, in the legend.
    fn report(&mut self, result: Result<()>) {
        if let Err(e) = result {
            self.note = Note {
                text: format!("{e:#}"),
                error: true,
            };
        }
    }

    /// How long the loop may wait before the transport's clock needs a
    /// redraw: until the next whole second of the playing track.
    fn tick(&self) -> Option<Duration> {
        matches!(self.playback, Playback::Playing(_))
            .then(|| Duration::from_millis(1020 - u64::from(self.position().subsec_millis())))
    }

    /// The whole screen.
    fn view(&self, cover: Option<&str>) -> View<Msg> {
        let mut main: Vec<Node<Msg>> = nodes![self.head()];
        if let Some(trouble) = &self.scrobbling {
            // One line: a long reason is whole in the tooltip.
            let trouble = format!("Scrobbling: {trouble}");
            let line = ui::text(ui::span(trouble.as_str()).style("warning")).key("scrobbling");
            main.push(line.truncate(Truncate::End).title(trouble).into());
        }
        if let Some(review) = &self.review {
            main.extend(review.view());
        } else if self.stats.tracks == 0 {
            main.push(self.blank());
        } else {
            main.push(self.nav().into());
            main.extend(self.bar().map(Into::into));
            main.push(self.body(cover));
        }
        let mut dock: Vec<Node<Msg>> = Vec::new();
        if let Some(now) = self.playback.loaded() {
            dock.push(self.transport(now).into());
        }
        dock.push(self.legend().into());
        View::new().main(main).dock(dock)
    }

    /// The head row: the name, the library's totals and the scanned folders,
    /// then what waits for the scrobbling services, the scan and Rescan.
    fn head(&self) -> ui::Row<Msg> {
        let s = &self.stats;
        let mut about = if s.tracks == 0 {
            Vec::new()
        } else {
            vec![
                counted(s.tracks, "track"),
                counted(s.albums, "album"),
                counted(s.artists, "artist"),
                hours(s.duration_ms),
            ]
        };
        about.extend(self.roots.iter().map(|root| tilde(root)));
        let servers = self.server.iter().map(|server| server.url());
        let servers = servers.chain(self.assistant.iter().map(|server| server.url()));
        about.extend(servers.map(|url| host(url).to_owned()));
        let title = ui::text(spans![
            ui::span("Clio").style("title"),
            "   ",
            ui::span(about.join(" · ")).style("muted")
        ])
        .key("title")
        .truncate(Truncate::End)
        .grow(1.0)
        .basis(0.0);
        let mut end = ui::row().key("end").gap("md").align("center");
        for (at, (service, count)) in self.waiting.iter().enumerate() {
            end = end.child(
                ui::badge(format!("{count} not yet at {service}"))
                    .key(format!("waiting{at}"))
                    .tone(Tone::Warning)
                    .title(format!("Listens {service} has yet to get")),
            );
        }
        if let Some(scan) = self.scan
            && scan.total > 0
        {
            end = end.child(
                ui::progress()
                    .key("scan")
                    .value(scan.done as f64 / scan.total as f64)
                    .label(format!(
                        "{} / {}",
                        grouped(scan.done as u64),
                        grouped(scan.total as u64)
                    ))
                    .min(Bound::w(Extent::Ch(32.0))),
            );
        }
        // An empty library offers its one action, the scan, on the page.
        if self.stats.tracks > 0 || self.scan.is_some() {
            end = end.child(
                ui::button("Rescan")
                    .key("rescan")
                    .icon("repeat")
                    .keys(["r"])
                    .busy(self.scan.is_some())
                    .on_click(Msg::Rescan),
            );
        }
        ui::row()
            .key("head")
            .justify("between")
            .align("center")
            .child(title)
            .child(end)
    }

    /// The page of a library with no tracks: the scan under way, or how to
    /// start one.
    fn blank(&self) -> Node<Msg> {
        if self.scan.is_some() {
            return ui::skeleton()
                .key("loading")
                .shape("rows")
                .rows(8u32)
                .into();
        }
        let folder = self
            .roots
            .first()
            .cloned()
            .or_else(|| paths::default_root().ok())
            .map_or_else(|| "your music folder".to_owned(), |root| tilde(&root));
        ui::empty("No music yet")
            .key("blank")
            .icon("wave")
            .text(format!("Scan {folder} to build the library."))
            .child(
                ui::button(format!("Scan {folder}"))
                    .key("scan")
                    .variant("primary")
                    .keys(["r"])
                    .on_click(Msg::Rescan),
            )
            .into()
    }

    /// The tabs: one per listing.
    fn nav(&self) -> ui::Tabs<Msg> {
        ui::tabs()
            .key("nav")
            .active(self.tab.id())
            .tab("tracks", "Tracks")
            .tab("albums", "Albums")
            .tab("artists", "Artists")
            .tab("foryou", "For you")
            .on_select(|id| Msg::Tab(id.to_owned()))
    }

    /// The toolbar: the search field, the scope chip and the favorites
    /// filter of the Tracks tab, and the pager. The For you tab has its own,
    /// or none.
    fn bar(&self) -> Option<ui::Row<Msg>> {
        let (page, total, searched) = match self.tab {
            Tab::Tracks => (
                self.tracks.page,
                self.tracks.total,
                "Search titles, artists and albums",
            ),
            Tab::Albums => (
                self.albums.page,
                self.albums.total,
                "Search albums and artists",
            ),
            Tab::Artists => (self.artists.page, self.artists.total, "Search artists"),
            Tab::ForYou => return self.for_you_bar(),
        };
        let mut bar = ui::row().key("bar").gap("md").align("center").child(
            ui::input()
                .key("search")
                .text(self.query.clone())
                .cursor(self.query.encode_utf16().count())
                .placeholder(searched)
                .icon("search")
                .keys(["/"])
                .clear(true)
                .grow(1.0)
                .on_focus(Msg::Search)
                .on_action("clear", Msg::ClearSearch),
        );
        if self.tab == Tab::Tracks {
            if let Some(scope) = &self.scope {
                let label = match scope {
                    Scope::Album { album, .. } => format!("Album: {album}"),
                    Scope::Artist(name) => format!("Artist: {name}"),
                };
                bar = bar.child(
                    ui::button(label)
                        .key("scope")
                        .variant("quiet")
                        .icon("x")
                        .keys(["esc"])
                        .title("Back to the whole library")
                        .on_click(Msg::Unscope),
                );
            }
            // A filter's name, then how many tracks it lists.
            let label = |name: &str, n: u64| {
                spans![format!("{name} "), ui::span(grouped(n)).style("muted")]
            };
            let mut filter = ui::tabs()
                .key("filter")
                .variant("segmented")
                .active(match self.pick {
                    Pick::All => "all",
                    Pick::Favorites => "favorites",
                    Pick::Duplicates => "duplicates",
                })
                .tab("all", "All")
                .tab("favorites", label("Favorites", self.stats.favorites));
            if self.offers_duplicates() {
                filter = filter.tab("duplicates", label("Duplicates", self.stats.duplicates));
            }
            bar = bar.child(filter.on_select(|id| {
                Msg::Pick(match id {
                    "favorites" => Pick::Favorites,
                    "duplicates" => Pick::Duplicates,
                    _ => Pick::All,
                })
            }));
        }
        if total > PAGE {
            bar = bar.child(
                ui::pager()
                    .key("pager")
                    .variant("range")
                    .page(page + 1)
                    .total(total)
                    .size(PAGE)
                    .label(if self.lists_copies() {
                        "copies"
                    } else {
                        self.tab.noun()
                    })
                    .on_change(|change| Msg::Turn(change.value.as_u64().unwrap_or(1))),
            );
        }
        Some(bar)
    }

    /// The shown listing over the selected row's details. A stacked split is
    /// the one node that takes the height `main` has left, so the listing
    /// scrolls in its pane and the details stay in view.
    fn body(&self, cover: Option<&str>) -> Node<Msg> {
        let (table, detail): (_, Option<Node<Msg>>) = match self.tab {
            Tab::Tracks => (
                self.tracks_table(),
                self.tracks
                    .current()
                    .map(|t| self.track_detail(t, cover).key("detail").into()),
            ),
            Tab::Albums => (
                self.albums_table(),
                self.albums
                    .current()
                    .map(|a| album_detail(a).key("detail").into()),
            ),
            Tab::Artists => (
                self.artists_table(),
                self.artists
                    .current()
                    .map(|a| artist_detail(a).key("detail").into()),
            ),
            Tab::ForYou => self.for_you(),
        };
        let mut panes: Vec<Node<Msg>> = nodes![table];
        if let Some(detail) = detail {
            panes.push(detail);
        }
        // A copy's details are a line longer: they name the file shown in
        // its place.
        let detail = if self.lists_copies() {
            "7lines"
        } else {
            "6lines"
        };
        ui::split()
            .key(self.tab.id())
            .dir("col")
            .grow(1.0)
            .sizes(vec![0.9, 0.1])
            .prop("min", ["8lines", detail])
            .children(panes)
            .into()
    }

    /// A selectable table with its handlers and selection; rows are named by
    /// their place on the page.
    fn table(&self, selected: usize, empty: String) -> ui::Table<Msg> {
        ui::table()
            .key("table")
            .selectable(true)
            .selected(selected.to_string())
            .empty(empty)
            .on_select(|id| Msg::Select(id.to_owned()))
            .on_activate(|id| Msg::Open(id.to_owned()))
    }

    /// What a listing with no rows says.
    fn nothing(&self, what: &str) -> String {
        if self.query.trim().is_empty() {
            format!("No {what}")
        } else {
            format!("No {what} match \u{201c}{}\u{201d}", self.query.trim())
        }
    }

    /// The tracks table. A copy is told from the others by its folder, so
    /// the copies are listed with that in the album's place.
    fn tracks_table(&self) -> ui::Table<Msg> {
        let copies = self.lists_copies();
        let what = match self.pick {
            Pick::All => "tracks",
            Pick::Favorites => "favorite tracks",
            Pick::Duplicates => "copies",
        };
        let place = if copies {
            Column::new("place", "Folder").grow(2.0)
        } else {
            Column::new("place", "Album").grow(1.0)
        };
        let mut table = self
            .table(self.tracks.selected, self.nothing(what))
            .col(Column::new("title", "Title").grow(2.0).priority(6.0))
            .col(Column::new("artist", "Artist").grow(1.0).priority(4.0))
            .col(place.priority(3.0))
            .col(Column::new("favorite", "\u{2605}").priority(2.0))
            .col(
                Column::new("time", "Time")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            );
        for (at, track) in self.tracks.rows.iter().enumerate() {
            let title = self.marked(TextCell::new(track.title.as_str()), track.id);
            // A favorite wears a dot under the star: a star glyph is cut in a
            // column one character wide.
            let mut favorite = TextCell::new("");
            if track.favorite {
                favorite = favorite.dot(Tone::Accent).title("Favorite");
            }
            let place = if copies {
                Path::new(&track.path)
                    .parent()
                    .map(tilde)
                    .unwrap_or_default()
            } else {
                or(&track.album, "Unknown album").to_owned()
            };
            table = table.row(
                TableRow::new(at.to_string())
                    .cell("title", title)
                    .cell("artist", or(&track.artist, "Unknown artist"))
                    .cell("place", place)
                    .cell("favorite", favorite)
                    .cell("time", clock(track.duration_ms)),
            );
        }
        table
    }

    /// `title` with the mark of what plays, when track `id` is that.
    fn marked(&self, title: TextCell, id: i64) -> TextCell {
        if self.playback.loaded().is_none_or(|now| now.id != id) {
            return title;
        }
        let paused = matches!(self.playback, Playback::Paused(_));
        title
            .icon(if paused { "pause" } else { "play" })
            .tone(Tone::Accent)
    }

    /// The albums table.
    fn albums_table(&self) -> ui::Table<Msg> {
        let mut table = self
            .table(self.albums.selected, self.nothing("albums"))
            .col(Column::new("album", "Album").grow(1.0).priority(6.0))
            .col(Column::new("artist", "Artist").priority(4.0))
            .col(
                Column::new("year", "Year")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(2.0),
            )
            .col(
                Column::new("tracks", "Tracks")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(
                Column::new("time", "Time")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            );
        for (at, album) in self.albums.rows.iter().enumerate() {
            table = table.row(
                TableRow::new(at.to_string())
                    .cell("album", album.album.as_str())
                    .cell("artist", or(&album.album_artist, "Unknown artist"))
                    .cell(
                        "year",
                        album.year.map(|y| y.to_string()).unwrap_or_default(),
                    )
                    .cell("tracks", album.tracks.to_string())
                    .cell("time", clock(album.duration_ms)),
            );
        }
        table
    }

    /// The artists table.
    fn artists_table(&self) -> ui::Table<Msg> {
        let mut table = self
            .table(self.artists.selected, self.nothing("artists"))
            .col(Column::new("artist", "Artist").grow(1.0).priority(6.0))
            .col(
                Column::new("albums", "Albums")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(
                Column::new("tracks", "Tracks")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(
                Column::new("time", "Time")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            );
        for (at, artist) in self.artists.rows.iter().enumerate() {
            table = table.row(
                TableRow::new(at.to_string())
                    .cell("artist", artist.name.as_str())
                    .cell("albums", artist.albums.to_string())
                    .cell("tracks", artist.tracks.to_string())
                    .cell("time", clock(artist.duration_ms)),
            );
        }
        table
    }

    /// The selected track's cover, tags and file, Favorite and Play.
    fn track_detail(&self, track: &Track, cover: Option<&str>) -> ui::Row<Msg> {
        let mut facts = ui::kv().item("Album", or(&track.album, "Unknown album"));
        if let Some(number) = track.track_no {
            let place = match track.disc_no {
                Some(disc) => format!("{number} on disc {disc}"),
                None => number.to_string(),
            };
            facts = facts.item("Track", mono(place));
        }
        if let Some(year) = track.year {
            facts = facts.item("Year", mono(year.to_string()));
        }
        if !track.genre.is_empty() {
            facts = facts.item("Genre", track.genre.as_str());
        }
        let mut format = track.format.clone();
        if let Some(kbps) = track.bitrate_kbps {
            format.push_str(&format!(" · {kbps} kbps"));
        }
        if let Some(rate) = track.sample_rate {
            format.push_str(&format!(" · {} kHz", f64::from(rate) / 1000.0));
        }
        facts = facts
            .item("Length", mono(clock(track.duration_ms)))
            .item("Format", mono(format));
        let playing = self.playback.loaded().is_some_and(|now| now.id == track.id);
        let actions = nodes![
            ui::button("Favorite")
                .key("favorite")
                .size("sm")
                .on(track.favorite)
                .keys(["f"])
                .on_click(Msg::Favorite),
            ui::button(if playing { "Play again" } else { "Play" })
                .key("play")
                .variant("primary")
                .size("sm")
                .icon("play")
                .keys(["enter"])
                .on_click(Msg::Play),
        ];
        // A track without a cover wears a box of a cover's size, so the
        // details stay where they are from one track to the next. A row
        // centers the mark down the box, the column in it across.
        let image: Node<Msg> = cover.map_or_else(
            || {
                let mark = ui::col()
                    .grow(1.0)
                    .align(Align::Center)
                    .child(ui::icon("wave").tone(Tone::Muted));
                let space = Bound::wh(Extent::Ch(5.5), Extent::Lines(2.5));
                ui::card()
                    .child(ui::row().min(space).align(Align::Center).child(mark))
                    .into()
            },
            |blob| {
                ui::image()
                    .blob(blob)
                    .alt("Cover art")
                    .w(64.0)
                    .h(64.0)
                    .into()
            },
        );
        // A column centers its child across, which a row has no word for.
        let cover = ui::col()
            .key("cover")
            .min(Bound::w(Extent::Ch(10.0)))
            .shrink(0.0)
            .align(Align::Center)
            .child(image);
        let mut info = details(
            &track.title,
            or(&track.artist, "Unknown artist"),
            actions,
            facts,
        )
        .key("info")
        .grow(1.0)
        .basis(0.0)
        .child(
            ui::text(ui::span(tilde(Path::new(&track.path))).style("path"))
                .key("file")
                .truncate(Truncate::Start),
        );
        // A copy names the file the other listings show in its place.
        if let Some(shown) = &track.copy_of {
            let shown = spans![
                ui::span("Copy of ").style("muted"),
                ui::span(tilde(Path::new(shown))).style("path")
            ];
            info = info.child(ui::text(shown).key("copy").truncate(Truncate::Middle));
        }
        ui::row().align("center").gap("md").child(cover).child(info)
    }

    /// The transport: previous, pause and next, what plays, where it is and
    /// the volume. The slider reads its milliseconds as a duration itself.
    fn transport(&self, now: &Loaded) -> ui::Row<Msg> {
        let paused = matches!(self.playback, Playback::Paused(_));
        let length = now.duration_ms as f64;
        let position = (self.position().as_secs_f64() * 1000.0).min(length);
        let buttons = ui::buttons()
            .key("keys")
            .label("Playback")
            .child(
                ui::button("")
                    .key("prev")
                    .icon("rewind")
                    .aria("Previous")
                    .title("Previous (b)")
                    .on_click(Msg::Prev),
            )
            .child(
                ui::button("")
                    .key("toggle")
                    .icon(if paused { "play" } else { "pause" })
                    .aria(if paused { "Play" } else { "Pause" })
                    .title(if paused {
                        "Play (space)"
                    } else {
                        "Pause (space)"
                    })
                    .busy(matches!(self.playback, Playback::Loading(_)))
                    .on_click(Msg::Toggle),
            )
            .child(
                ui::button("")
                    .key("next")
                    .icon("fast-forward")
                    .aria("Next")
                    .title("Next (n)")
                    .on_click(Msg::Next),
            );
        let what = ui::text(spans![
            ui::span(now.title.as_str()).style("strong"),
            "   ",
            ui::span(or(&now.artist, "Unknown artist")).style("muted"),
        ])
        .key("what")
        .truncate(Truncate::End)
        .grow(1.0)
        .basis(0.0);
        let seek = ui::slider()
            .key("seek")
            .value(SliderValue::One(position))
            .min(0.0)
            .max(length.max(1000.0))
            .step(1000.0)
            .format("duration")
            .grow(2.0)
            .basis(0.0)
            .on_change(|change| Msg::Seek(change.value.as_f64().unwrap_or(0.0)));
        let volume =
            ui::text(ui::span(format!("Volume {}%", now.volume)).style("muted")).key("volume");
        ui::row()
            .key("transport")
            .gap("md")
            .align("center")
            .children(nodes![buttons, what, seek, volume])
    }

    /// The key legend and the last note. The legend names the keys that do
    /// something where the browser is now.
    fn legend(&self) -> ui::Row<Msg> {
        // Each hint: its keys, a space between them, and what they do.
        let mut hints: Vec<(&str, &str)> = Vec::new();
        if self.review.is_some() {
            hints.extend([
                ("tab", "release"),
                ("j k", "move"),
                ("w", "write tags"),
                ("esc", "back"),
                ("q", "quit"),
            ]);
        } else if self.stats.tracks == 0 {
            hints.extend([("r", "scan"), ("q", "quit")]);
        } else if self.searching {
            hints.extend([
                ("", "Type to search"),
                ("up down", "move"),
                ("enter", "done"),
                ("esc", "back"),
            ]);
        } else {
            if self.tab != Tab::ForYou {
                hints.push(("/", "search"));
            }
            hints.extend([
                ("tab", "views"),
                ("j k", "move"),
                ("enter", "open"),
                ("p", "play"),
            ]);
            if self.playback.loaded().is_some() {
                hints.extend([
                    ("space", "pause"),
                    ("s", "stop"),
                    ("b n", "skip"),
                    ("left right", "seek"),
                    ("- =", "volume"),
                ]);
            }
            match self.tab {
                Tab::Tracks => {
                    hints.extend([("f", "favorite"), ("shift f", "favorites")]);
                    if self.offers_duplicates() {
                        hints.push(("shift d", "duplicates"));
                    }
                }
                Tab::Albums => hints.push(("m", "tags")),
                Tab::Artists | Tab::ForYou => {}
            }
            hints.push(("q", "quit"));
        }
        let mut keys: Vec<Span> = Vec::new();
        for (at, (names, what)) in hints.iter().enumerate() {
            keys.extend(
                names
                    .split_whitespace()
                    .map(|name| ui::span(name).style("key")),
            );
            // A no-break space keeps the keys and what they do on one line.
            let gap = if names.is_empty() { "" } else { "\u{a0}" };
            let end = if at + 1 < hints.len() { "  " } else { "" };
            keys.push(ui::span(format!("{gap}{what}{end}")).style("muted"));
        }
        let note = ui::span(self.note.text.as_str()).style(if self.note.error {
            "error"
        } else {
            "muted"
        });
        ui::row()
            .key("legend")
            .justify("between")
            .align("center")
            .gap("md")
            .child(ui::text(keys).key("keys"))
            .child(ui::text(note).key("note"))
    }
}

/// A details pane: the object's name and a muted fact about it, its actions
/// at the end of that row, then its facts on a line.
fn details(name: &str, meta: &str, actions: Vec<Node<Msg>>, facts: ui::Kv<Msg>) -> ui::Col<Msg> {
    let name = ui::text(spans![
        ui::span(name).style("strong"),
        "   ",
        ui::span(meta).style("muted")
    ])
    .key("name");
    ui::col()
        .gap("sm")
        .child(
            ui::row()
                .key("head")
                .justify("between")
                .align("center")
                .gap("md")
                .child(name)
                .child(ui::row().key("actions").gap("sm").children(actions)),
        )
        .child(facts.key("facts").layout("inline"))
}

/// The two actions of an album or an artist: list its tracks, or play it.
fn collection(play: &str) -> Vec<Node<Msg>> {
    nodes![
        ui::button("Show tracks")
            .key("show")
            .size("sm")
            .keys(["enter"])
            .on_click(Msg::Show),
        ui::button(play)
            .key("play")
            .variant("primary")
            .size("sm")
            .icon("play")
            .keys(["p"])
            .on_click(Msg::Play),
    ]
}

/// The selected album's details.
fn album_detail(album: &Album) -> ui::Col<Msg> {
    let mut facts = ui::kv();
    if let Some(year) = album.year {
        facts = facts.item("Year", mono(year.to_string()));
    }
    facts = facts
        .item("Tracks", mono(album.tracks.to_string()))
        .item("Length", mono(clock(album.duration_ms)));
    let mut actions = collection("Play album");
    actions.insert(
        0,
        ui::button("Look up")
            .key("lookup")
            .size("sm")
            .icon("search")
            .keys(["m"])
            .title("Compare its tags with MusicBrainz")
            .on_click(Msg::LookUp)
            .into(),
    );
    details(
        &album.album,
        or(&album.album_artist, "Unknown artist"),
        actions,
        facts,
    )
}

/// The selected artist's details.
fn artist_detail(artist: &Artist) -> ui::Col<Msg> {
    let facts = ui::kv()
        .item("Albums", mono(artist.albums.to_string()))
        .item("Tracks", mono(artist.tracks.to_string()))
        .item("Length", mono(clock(artist.duration_ms)));
    details(&artist.name, "Artist", collection("Play all"), facts)
}

/// `value`, or `fallback` when a tag is missing.
fn or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() { fallback } else { value }
}

/// `v` in the mono face.
fn mono(v: impl Into<String>) -> Text {
    ui::span(v).style("mono").into()
}

/// `ms` as a clock: `3:07`, `1:02:45`.
fn clock(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `ms` as a total: `42 min`, `61 h 12 min`.
fn hours(ms: u64) -> String {
    let minutes = ms / 60_000;
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{} h {} min", minutes / 60, minutes % 60)
    }
}

/// `path` with the home directory written `~`.
fn tilde(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// `url` without its scheme: `https://host` as `host`.
fn host(url: &str) -> &str {
    url.split_once("://").map_or(url, |(_, host)| host)
}

/// Runs the browser in this pane, or prints the library where no terminal
/// speaks TSP.
pub fn run() -> Result<()> {
    let database = paths::database()?;
    let library = Library::open(&database)?;
    let Some(mut session) = Session::<Msg>::connect(Options::new().app("clio"))? else {
        return print(&library);
    };
    let waker = session
        .waker()
        .context("this terminal's input cannot be interrupted")?;
    let (tx, rx) = mpsc::channel();
    let mailbox = Mailbox { tx, waker };
    let mut artwork = artwork::Preview::new(mailbox.waker.clone());
    thread::spawn({
        let mailbox = mailbox.clone();
        move || {
            let lost = control::follow(|status| {
                mailbox.post(Wake::Player(Ok(status)));
                Ok(())
            });
            if let Err(e) = lost {
                mailbox.post(Wake::Player(Err(e)));
            }
        }
    });
    let mut app = App::new(library, database, mailbox)?;
    let surface = session.open(SurfaceOptions::screen().title("Clio").font(Font::Sans))?;
    let mut searching = false;
    let mut changed = true;
    loop {
        if changed {
            let track = (app.tab == Tab::Tracks && app.review.is_none())
                .then(|| app.tracks.current())
                .flatten();
            let cover = artwork.refresh(track, &mut session)?;
            session.render(surface, app.view(cover))?;
            if app.searching != searching {
                searching = app.searching;
                session.focus(surface, searching.then_some(SEARCH))?;
            }
        }
        changed = match session.next(app.tick())? {
            // The clock ticked, or another thread posted.
            None => true,
            Some(Input::Msg(msg, _)) => {
                let result = app.update(msg);
                app.report(result);
                true
            }
            Some(Input::Key(key)) => match app.key(&key) {
                Ok(Handled::Quit) => break,
                Ok(Handled::No) => false,
                Ok(Handled::Yes) => true,
                Err(e) => {
                    app.report(Err(e));
                    true
                }
            },
            Some(Input::Event(_) | Input::Clipboard(_)) => false,
        };
        for wake in rx.try_iter() {
            if matches!(&wake, Wake::Scanned(Ok(_)) | Wake::Tagged(_, Ok(_))) {
                artwork.invalidate();
            }
            let result = app.wake(wake);
            app.report(result);
            changed = true;
        }
    }
    session.close()?;
    Ok(())
}

/// Prints the library's totals and first tracks as plain text.
fn print(library: &Library) -> Result<()> {
    let stats = library.stats()?;
    say!(
        "{}, {}, {}, {}",
        counted(stats.tracks, "track"),
        counted(stats.albums, "album"),
        counted(stats.artists, "artist"),
        hours(stats.duration_ms)
    )?;
    for track in library.tracks(&Filter::default(), 0)? {
        say!(
            "{}  {} \u{2014} {}",
            clock(track.duration_ms),
            or(&track.artist, "Unknown artist"),
            track.title
        )?;
    }
    if stats.tracks > PAGE {
        say!("\u{2026} {} more", grouped(stats.tracks - PAGE))?;
    }
    say!("The browser needs a terminal that speaks TSP (Tern).")
}
