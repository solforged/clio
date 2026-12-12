//! `clio player`: the fullscreen TSP surface for browsing the library and driving playback.
//!
//! The state is one [`PlayerApp`]; keys and pointer events become [`PlayerMsg`]s; a [`Shell`]
//! applies each message (local database reads, daemon requests) and the surface is rendered again
//! from the state. A background feed keeps the daemon's events flowing in.

mod feed;
mod filter;
mod keys;
mod view;

use self::feed::{Feed, FeedHandle};
use self::filter::{Edited, Filter, FilterEdit};
use crate::config::LoadedConfig;
use crate::daemon::{
    DaemonEvent, DaemonRequest, DaemonResponse, PlaybackSnapshot, PlaybackStatusKind, SpawnContext,
    send_request, unix_now_ms,
};
use crate::model::{ReleaseDetail, ReleaseRow, TrackDetail, TrackRow};
use crate::player::queue::{QueueEntry, RepeatMode};
use crate::store::{ListOptions, SortBy, Store};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tern_sdk::{Error as TernError, Event, Font, Input, Options, Session, Surface, SurfaceOptions};

/// The input field's id: `main` > `toolbar` > `filter` (its field) > `search`. A test keeps it
/// in step with `view::search_toolbar`.
const SEARCH_INPUT_ID: &str = "main.toolbar.filter.search";
/// Rows a PageUp or PageDown moves.
const PAGE_ROWS: usize = 10;
/// Rows each list loads.
const LIST_LIMIT: usize = 500;
/// A pane narrower than this many columns gets the stacked, compact layout.
pub const NARROW_COLS: u32 = 90;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayerTab {
    #[default]
    Releases,
    Tracks,
    Queue,
}

impl PlayerTab {
    const ALL: [Self; 3] = [Self::Releases, Self::Tracks, Self::Queue];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Releases => "releases",
            Self::Tracks => "tracks",
            Self::Queue => "queue",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.id() == id)
    }

    pub const fn turn(self, back: bool) -> Self {
        let idx = match self {
            Self::Releases => 0,
            Self::Tracks => 1,
            Self::Queue => 2,
        };
        let n = Self::ALL.len();
        Self::ALL[(idx + if back { n - 1 } else { 1 }) % n]
    }
}

/// A queue row's identity: the track plus which occurrence of it (a track may be queued twice).
/// Unlike a position it survives other entries being added, removed or moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueKey {
    pub track_id: i64,
    pub occurrence: usize,
}

impl QueueKey {
    pub fn at(queue: &[QueueEntry], index: usize) -> Option<Self> {
        let entry = queue.get(index)?;
        let occurrence = queue[..index]
            .iter()
            .filter(|e| e.track_id == entry.track_id)
            .count();
        Some(Self {
            track_id: entry.track_id,
            occurrence,
        })
    }

    /// The position this key names now, for talking to the daemon.
    pub fn index_in(&self, queue: &[QueueEntry]) -> Option<usize> {
        queue
            .iter()
            .enumerate()
            .filter(|(_, e)| e.track_id == self.track_id)
            .nth(self.occurrence)
            .map(|(i, _)| i)
    }

    pub fn row_id(&self) -> String {
        format!("q{}.{}", self.track_id, self.occurrence)
    }

    pub fn from_row_id(id: &str) -> Option<Self> {
        let (track, occurrence) = id.strip_prefix('q')?.split_once('.')?;
        Some(Self {
            track_id: track.parse().ok()?,
            occurrence: occurrence.parse().ok()?,
        })
    }
}

/// What an action is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Release(i64),
    Track(i64),
    Queue(QueueKey),
}

impl Target {
    fn from_row_id(id: &str) -> Option<Self> {
        match id.chars().next()? {
            'r' => id[1..].parse().ok().map(Self::Release),
            't' => id[1..].parse().ok().map(Self::Track),
            'q' => QueueKey::from_row_id(id).map(Self::Queue),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Play it now, replacing the queue; on a queue entry, jump to it.
    Play,
    PlayNext,
    Append,
    Remove,
    MoveUp,
    MoveDown,
}

/// Where the tracks of a release or track go in the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Replace,
    Next,
    Append,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seek {
    By(i64),
    To(u64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Volume {
    By(f64),
    To(f64),
}

#[derive(Clone, Debug)]
pub enum PlayerMsg {
    /// An event nothing needs to act on.
    Noop,
    Quit,
    Tab(PlayerTab),
    SelectRelease(i64),
    SelectTrack(i64),
    SelectQueue(QueueKey),
    Move(Nav),
    Act(Act, Target),
    FocusFilter,
    Filter(FilterEdit),
    ClearFilter,
    TogglePause,
    Stop,
    Next,
    Prev,
    Seek(Seek),
    Volume(Volume),
    Shuffle,
    CycleRepeat,
    AskClear,
    ConfirmClear,
    CancelClear,
    Refresh,
}

impl PlayerMsg {
    /// Whether the message belongs to the filter field. Any other message takes the keys away
    /// from it.
    fn keeps_filter_focus(&self) -> bool {
        matches!(self, Self::Noop | Self::FocusFilter | Self::Filter(_))
    }
}

/// How far the library has loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Loading,
    Ready,
    Failed(String),
}

/// The player's link to the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Live,
    Offline(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Done,
    Error,
}

/// A fleeting notice. `seq` makes each one a new node, so the same text shows again.
#[derive(Clone, Debug)]
pub struct Toast {
    pub seq: u64,
    pub kind: ToastKind,
    pub text: String,
    expires: Instant,
}

pub struct Library {
    pub phase: Phase,
    pub releases: Vec<ReleaseRow>,
    pub tracks: Vec<TrackRow>,
    pub sel_release: Option<i64>,
    pub sel_track: Option<i64>,
    pub release_detail: Option<ReleaseDetail>,
    pub track_detail: Option<TrackDetail>,
    /// The ids `*_detail` was last loaded for, so a failed load is not retried on every message.
    release_detail_for: Option<i64>,
    track_detail_for: Option<i64>,
}

pub struct PlayerApp {
    /// The pane's width in columns, 0 when unknown.
    pub cols: u32,
    pub tab: PlayerTab,
    pub confirm_clear: bool,
    pub refreshing: bool,
    pub filter: Filter,
    pub library: Library,
    pub snapshot: PlaybackSnapshot,
    pub queue: Vec<QueueEntry>,
    pub queue_sel: Option<QueueKey>,
    pub connection: Connection,
    pub toast: Option<Toast>,
    toast_seq: u64,
}

impl PlayerApp {
    pub fn new(initial_query: &str, tab: PlayerTab) -> Self {
        Self {
            cols: 0,
            tab,
            confirm_clear: false,
            refreshing: false,
            filter: Filter::new(initial_query),
            library: Library {
                phase: Phase::Loading,
                releases: Vec::new(),
                tracks: Vec::new(),
                sel_release: None,
                sel_track: None,
                release_detail: None,
                track_detail: None,
                release_detail_for: None,
                track_detail_for: None,
            },
            snapshot: PlaybackSnapshot::default(),
            queue: Vec::new(),
            queue_sel: None,
            connection: Connection::Connecting,
            toast: None,
            toast_seq: 0,
        }
    }

    pub fn narrow(&self) -> bool {
        self.cols != 0 && self.cols < NARROW_COLS
    }

    /// Whether Escape has something to back out of before it quits.
    pub fn can_back_out(&self) -> bool {
        self.tab != PlayerTab::Queue && self.filter.is_applied()
    }

    // ---- notices ----------------------------------------------------------------------------

    fn toast(&mut self, kind: ToastKind, text: String) {
        self.toast_seq += 1;
        let stay = match kind {
            ToastKind::Done => Duration::from_millis(3_500),
            ToastKind::Error => Duration::from_millis(6_500),
        };
        self.toast = Some(Toast {
            seq: self.toast_seq,
            kind,
            text,
            expires: Instant::now() + stay,
        });
    }

    pub fn toast_done(&mut self, text: impl Into<String>) {
        self.toast(ToastKind::Done, text.into());
    }

    pub fn toast_error(&mut self, text: impl Into<String>) {
        self.toast(ToastKind::Error, text.into());
    }

    fn expire_toast(&mut self, now: Instant) {
        if self.toast.as_ref().is_some_and(|t| t.expires <= now) {
            self.toast = None;
        }
    }

    // ---- connection and playback ------------------------------------------------------------

    pub fn is_live(&self) -> bool {
        self.connection == Connection::Live
    }

    /// The playback position now. Only a live connection extrapolates: with the daemon gone the
    /// position stands where it was.
    pub fn position_ms(&self, now_ms: u64) -> u64 {
        if self.is_live() {
            self.snapshot.extrapolated_position_ms(now_ms)
        } else {
            self.snapshot.position_ms
        }
    }

    fn go_offline(&mut self, reason: String, now_ms: u64) {
        if self.is_live() {
            self.snapshot.position_ms = self.snapshot.extrapolated_position_ms(now_ms);
            self.snapshot.anchor_unix_ms = now_ms;
        }
        self.connection = Connection::Offline(reason);
    }

    /// The loop must wake when the clock-driven parts of the view change: the next whole second of
    /// the playing track, or the end of a toast.
    fn next_wake(&self, now_ms: u64, now: Instant) -> Option<Duration> {
        let tick = (self.is_live()
            && self.snapshot.state == PlaybackStatusKind::Playing
            && self.snapshot.current.is_some())
        .then(|| Duration::from_millis(1_000 - self.position_ms(now_ms) % 1_000 + 2));
        let toast = self
            .toast
            .as_ref()
            .map(|t| t.expires.saturating_duration_since(now));
        match (tick, toast) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn sync_snapshot(&mut self, snapshot: PlaybackSnapshot) {
        self.snapshot = snapshot;
    }

    pub fn sync_queue(&mut self, snapshot: PlaybackSnapshot, queue: Option<Vec<QueueEntry>>) {
        self.snapshot = snapshot;
        if let Some(entries) = queue {
            self.queue = entries;
        }
        let valid = self
            .queue_sel
            .is_some_and(|key| key.index_in(&self.queue).is_some());
        if !valid {
            let at = self.snapshot.cursor.filter(|&i| i < self.queue.len());
            self.queue_sel = QueueKey::at(&self.queue, at.unwrap_or(0));
        }
    }

    // ---- library ----------------------------------------------------------------------------

    pub fn reload_library(&mut self, store: &Store, approx_threshold: f64) {
        let query = match self.filter.query() {
            Ok(q) => q,
            Err(e) => {
                self.library.phase = Phase::Failed(e.to_string());
                return;
            }
        };
        let opts = ListOptions {
            sort: SortBy::Library,
            desc: false,
            limit: Some(LIST_LIMIT),
            include_missing: false,
            only_missing: false,
            approx_threshold,
        };
        match (
            store.query_releases(&query, &opts),
            store.query_tracks(&query, &opts),
        ) {
            (Ok(releases), Ok(tracks)) => {
                let lib = &mut self.library;
                lib.releases = releases;
                lib.tracks = tracks;
                if lib
                    .sel_release
                    .is_none_or(|id| !lib.releases.iter().any(|r| r.id == id))
                {
                    lib.sel_release = lib.releases.first().map(|r| r.id);
                }
                if lib
                    .sel_track
                    .is_none_or(|id| !lib.tracks.iter().any(|t| t.id == id))
                {
                    lib.sel_track = lib.tracks.first().map(|t| t.id);
                }
                // The rows may have changed under the same ids.
                lib.release_detail_for = None;
                lib.track_detail_for = None;
                lib.phase = Phase::Ready;
            }
            (Err(e), _) | (_, Err(e)) => self.library.phase = Phase::Failed(e.to_string()),
        }
    }

    /// Loads the detail card's data for the selection of the active tab, once per selection.
    pub fn ensure_details(&mut self, store: &Store) {
        let lib = &mut self.library;
        match self.tab {
            PlayerTab::Releases if lib.release_detail_for != lib.sel_release => {
                lib.release_detail_for = lib.sel_release;
                lib.release_detail = None;
                if let Some(id) = lib.sel_release {
                    match store.load_release_detail(id, false) {
                        Ok(detail) => lib.release_detail = detail,
                        Err(e) => self.toast_error(format!("Could not load the release: {e}")),
                    }
                }
            }
            PlayerTab::Tracks if lib.track_detail_for != lib.sel_track => {
                lib.track_detail_for = lib.sel_track;
                lib.track_detail = None;
                if let Some(id) = lib.sel_track {
                    match store.load_track_detail(id) {
                        Ok(detail) => lib.track_detail = detail,
                        Err(e) => self.toast_error(format!("Could not load the track: {e}")),
                    }
                }
            }
            _ => {}
        }
    }

    // ---- selection --------------------------------------------------------------------------

    pub fn selected_target(&self) -> Option<Target> {
        match self.tab {
            PlayerTab::Releases => self.library.sel_release.map(Target::Release),
            PlayerTab::Tracks => self.library.sel_track.map(Target::Track),
            PlayerTab::Queue => self.queue_sel.map(Target::Queue),
        }
    }

    fn list_len(&self) -> usize {
        match self.tab {
            PlayerTab::Releases => self.library.releases.len(),
            PlayerTab::Tracks => self.library.tracks.len(),
            PlayerTab::Queue => self.queue.len(),
        }
    }

    fn selected_index(&self) -> Option<usize> {
        match self.tab {
            PlayerTab::Releases => self
                .library
                .sel_release
                .and_then(|id| self.library.releases.iter().position(|r| r.id == id)),
            PlayerTab::Tracks => self
                .library
                .sel_track
                .and_then(|id| self.library.tracks.iter().position(|t| t.id == id)),
            PlayerTab::Queue => self.queue_sel.and_then(|key| key.index_in(&self.queue)),
        }
    }

    fn select_index(&mut self, index: usize) {
        match self.tab {
            PlayerTab::Releases => {
                self.library.sel_release = self.library.releases.get(index).map(|r| r.id);
            }
            PlayerTab::Tracks => {
                self.library.sel_track = self.library.tracks.get(index).map(|t| t.id);
            }
            PlayerTab::Queue => self.queue_sel = QueueKey::at(&self.queue, index),
        }
    }

    pub fn navigate(&mut self, nav: Nav) {
        let len = self.list_len();
        if len == 0 {
            return;
        }
        let at = self.selected_index().unwrap_or(0);
        let next = match nav {
            Nav::Up => at.saturating_sub(1),
            Nav::Down => at + 1,
            Nav::PageUp => at.saturating_sub(PAGE_ROWS),
            Nav::PageDown => at + PAGE_ROWS,
            Nav::First => 0,
            Nav::Last => len - 1,
        };
        self.select_index(next.min(len - 1));
    }

    /// A short name and a track count for what a target is, for notices.
    fn describe(&self, target: Target) -> (String, Option<usize>) {
        match target {
            Target::Release(id) => self
                .library
                .releases
                .iter()
                .find(|r| r.id == id)
                .map(|r| (r.title.clone(), Some(r.track_count)))
                .unwrap_or_else(|| ("release".to_string(), None)),
            Target::Track(id) => self
                .library
                .tracks
                .iter()
                .find(|t| t.id == id)
                .map(|t| (t.title.clone(), None))
                .unwrap_or_else(|| ("track".to_string(), None)),
            Target::Queue(key) => key
                .index_in(&self.queue)
                .and_then(|i| self.queue.get(i))
                .map(|e| (e.title.clone(), None))
                .unwrap_or_else(|| ("track".to_string(), None)),
        }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn next_repeat_mode(cur: RepeatMode) -> RepeatMode {
    match cur {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    }
}

// ---- running ---------------------------------------------------------------------------------

type Reply = (PlaybackSnapshot, Option<Vec<QueueEntry>>);

enum Flow {
    Continue,
    Quit,
}

/// The surface and its session.
struct Ui {
    session: Session<PlayerMsg>,
    sf: Surface,
}

impl Ui {
    fn render(&mut self, app: &mut PlayerApp) -> Result<(), TernError> {
        app.cols = self.session.caps().cols;
        self.session.render(self.sf, app.view(unix_now_ms(), false))
    }

    fn focus(&mut self, id: Option<&str>) -> Result<(), TernError> {
        self.session.focus(self.sf, id)
    }
}

/// What applying a message needs: the database, the daemon and the event feed.
struct Shell<'a> {
    rt: tokio::runtime::Runtime,
    store: Store,
    socket: &'a Path,
    spawn_ctx: &'a SpawnContext,
    approx_threshold: f64,
    feed: Option<FeedHandle>,
}

impl Shell<'_> {
    fn call(&self, req: &DaemonRequest) -> Result<Reply, String> {
        let resp = self
            .rt
            .block_on(send_request(self.socket, self.spawn_ctx, req))
            .map_err(|e| e.to_string())?;
        match resp {
            DaemonResponse::Ok { snapshot, queue } => Ok((*snapshot, queue)),
            DaemonResponse::Err { message } => Err(message),
        }
    }

    /// The first load: the library from the database, the queue from the daemon (which a request
    /// starts when it is not running).
    fn load(&self, app: &mut PlayerApp) {
        app.reload_library(&self.store, self.approx_threshold);
        match self.call(&DaemonRequest::QueueList) {
            Ok((snapshot, queue)) => {
                app.sync_queue(snapshot, queue);
                app.connection = Connection::Live;
            }
            Err(reason) => app.go_offline(reason, unix_now_ms()),
        }
        app.ensure_details(&self.store);
    }

    fn refresh_queue(&self, app: &mut PlayerApp) {
        match self.call(&DaemonRequest::QueueList) {
            Ok((snapshot, queue)) => app.sync_queue(snapshot, queue),
            Err(e) => app.toast_error(e),
        }
    }

    /// Sends a request and takes the reply's snapshot. With `queue_changes`, the queue is fetched
    /// again so the view is right in the same frame. Whether it worked; a failure is a notice.
    fn request(&self, app: &mut PlayerApp, req: &DaemonRequest, queue_changes: bool) -> bool {
        match self.call(req) {
            Ok((snapshot, queue)) => {
                app.sync_queue(snapshot, queue);
                if queue_changes {
                    self.refresh_queue(app);
                }
                if !app.is_live()
                    && let Some(feed) = &self.feed
                {
                    feed.retry_now();
                }
                true
            }
            Err(e) => {
                app.toast_error(e);
                false
            }
        }
    }

    fn drain_feed(&self, app: &mut PlayerApp) {
        let Some(feed) = &self.feed else { return };
        let mut resync = false;
        while let Ok(item) = feed.rx.try_recv() {
            match item {
                Feed::Connected => {
                    if !app.is_live() {
                        app.connection = Connection::Live;
                        resync = true;
                    }
                }
                Feed::Event(DaemonEvent::State { snapshot }) => app.sync_snapshot(*snapshot),
                Feed::Event(DaemonEvent::QueueChanged { .. }) => resync = true,
                Feed::Event(DaemonEvent::Error { message }) => app.toast_error(message),
                Feed::Offline(reason) => app.go_offline(reason, unix_now_ms()),
            }
        }
        if resync && app.is_live() {
            self.refresh_queue(app);
        }
    }

    fn apply(&self, app: &mut PlayerApp, ui: &mut Ui, msg: PlayerMsg) -> Result<Flow, TernError> {
        // Pointing or pressing anything but the filter takes the keys away from it.
        if !msg.keeps_filter_focus() && app.filter.is_editing() {
            app.filter.blur();
            ui.focus(None)?;
        }
        match msg {
            PlayerMsg::Noop => {}
            PlayerMsg::Quit => return Ok(Flow::Quit),
            PlayerMsg::Tab(tab) => app.tab = tab,
            PlayerMsg::SelectRelease(id) => app.library.sel_release = Some(id),
            PlayerMsg::SelectTrack(id) => app.library.sel_track = Some(id),
            PlayerMsg::SelectQueue(key) => {
                if key.index_in(&app.queue).is_some() {
                    app.queue_sel = Some(key);
                }
            }
            PlayerMsg::Move(nav) => app.navigate(nav),
            PlayerMsg::FocusFilter => {
                if app.tab != PlayerTab::Queue {
                    app.filter.focus();
                    ui.focus(Some(SEARCH_INPUT_ID))?;
                }
            }
            PlayerMsg::Filter(edit) => match app.filter.edit(edit) {
                Edited::Typing | Edited::Rejected => {}
                Edited::Left => ui.focus(None)?,
                Edited::Applied => {
                    ui.focus(None)?;
                    app.reload_library(&self.store, self.approx_threshold);
                }
            },
            PlayerMsg::ClearFilter => {
                if app.filter.clear() {
                    app.reload_library(&self.store, self.approx_threshold);
                }
                ui.focus(None)?;
            }
            PlayerMsg::Act(act, target) => self.act(app, act, target),
            PlayerMsg::TogglePause => {
                self.request(app, &DaemonRequest::Pause, false);
            }
            PlayerMsg::Stop => {
                self.request(app, &DaemonRequest::Stop, false);
            }
            PlayerMsg::Next => {
                self.request(app, &DaemonRequest::Next, false);
            }
            PlayerMsg::Prev => {
                self.request(app, &DaemonRequest::Prev, false);
            }
            PlayerMsg::Seek(seek) => {
                let req = match seek {
                    Seek::By(delta_ms) => DaemonRequest::SeekRelative { delta_ms },
                    Seek::To(position_ms) => DaemonRequest::Seek { position_ms },
                };
                self.request(app, &req, false);
            }
            PlayerMsg::Volume(volume) => {
                let volume = match volume {
                    Volume::By(step) => app.snapshot.volume + step,
                    Volume::To(level) => level,
                }
                .clamp(0.0, 1.0);
                self.request(app, &DaemonRequest::SetVolume { volume }, false);
            }
            PlayerMsg::Shuffle => {
                if self.request(app, &DaemonRequest::Shuffle, true) {
                    app.toast_done("Queue shuffled");
                }
            }
            PlayerMsg::CycleRepeat => {
                let mode = next_repeat_mode(app.snapshot.repeat);
                if self.request(app, &DaemonRequest::SetRepeat { mode }, false) {
                    app.toast_done(format!("Repeat {mode}"));
                }
            }
            PlayerMsg::AskClear => app.confirm_clear = !app.queue.is_empty(),
            PlayerMsg::CancelClear => app.confirm_clear = false,
            PlayerMsg::ConfirmClear => {
                app.confirm_clear = false;
                if self.request(app, &DaemonRequest::ClearQueue, true) {
                    app.toast_done("Queue cleared");
                }
            }
            PlayerMsg::Refresh => {
                app.refreshing = true;
                ui.render(app)?;
                self.refresh(app);
                app.refreshing = false;
            }
        }
        app.ensure_details(&self.store);
        Ok(Flow::Continue)
    }

    fn refresh(&self, app: &mut PlayerApp) {
        app.reload_library(&self.store, self.approx_threshold);
        if let Some(feed) = &self.feed {
            feed.retry_now();
        }
        match self.call(&DaemonRequest::QueueList) {
            Ok((snapshot, queue)) => app.sync_queue(snapshot, queue),
            Err(reason) => app.go_offline(reason, unix_now_ms()),
        }
        match app.library.phase.clone() {
            Phase::Failed(reason) => {
                app.toast_error(format!("Could not refresh the library: {reason}"));
            }
            _ => app.toast_done("Refreshed"),
        }
    }

    fn act(&self, app: &mut PlayerApp, act: Act, target: Target) {
        let (title, tracks) = app.describe(target);
        let of = |tracks: Option<usize>| match tracks {
            Some(n) => format!(" · {}", plural(n, "track", "tracks")),
            None => String::new(),
        };
        match (act, target) {
            (Act::Play, Target::Release(_) | Target::Track(_)) => {
                if self.place(app, target, Placement::Replace) {
                    app.toast_done(format!("Playing {title}{}", of(tracks)));
                }
            }
            (Act::PlayNext, Target::Release(_) | Target::Track(_)) => {
                if self.place(app, target, Placement::Next) {
                    app.toast_done(format!("Playing {title} next{}", of(tracks)));
                }
            }
            (Act::Append, Target::Release(_) | Target::Track(_)) => {
                if self.place(app, target, Placement::Append) {
                    app.toast_done(format!("Added {title} to the queue{}", of(tracks)));
                }
            }
            (Act::Play, Target::Queue(key)) => {
                if let Some(index) = key.index_in(&app.queue) {
                    self.request(app, &DaemonRequest::PlayIndex { index }, false);
                }
            }
            (Act::Remove, Target::Queue(key)) => {
                let Some(index) = key.index_in(&app.queue) else {
                    return;
                };
                if self.request(app, &DaemonRequest::Remove { index }, true) {
                    app.queue_sel =
                        QueueKey::at(&app.queue, index.min(app.queue.len().saturating_sub(1)));
                    app.toast_done(format!("Removed {title} from the queue"));
                }
            }
            (Act::MoveUp | Act::MoveDown, Target::Queue(key)) => {
                let Some(from) = key.index_in(&app.queue) else {
                    return;
                };
                let to = if act == Act::MoveUp {
                    from.checked_sub(1)
                } else {
                    Some(from + 1).filter(|&i| i < app.queue.len())
                };
                if let Some(to) = to
                    && self.request(app, &DaemonRequest::Move { from, to }, true)
                {
                    app.queue_sel = QueueKey::at(&app.queue, to);
                }
            }
            (Act::PlayNext, Target::Queue(key)) => {
                let Some(from) = key.index_in(&app.queue) else {
                    return;
                };
                // Right behind the current entry (or at the front when nothing is current).
                let to = match app.snapshot.cursor {
                    Some(cur) if from < cur => cur,
                    Some(cur) => cur + 1,
                    None => 0,
                }
                .min(app.queue.len().saturating_sub(1));
                if to != from && self.request(app, &DaemonRequest::Move { from, to }, true) {
                    app.queue_sel = QueueKey::at(&app.queue, to);
                    app.toast_done(format!("Playing {title} next"));
                }
            }
            // Appending a queue entry to the queue, and queue editing of library rows, have no
            // meaning.
            (Act::Append, Target::Queue(_))
            | (Act::Remove | Act::MoveUp | Act::MoveDown, Target::Release(_) | Target::Track(_)) => {
            }
        }
    }

    fn place(&self, app: &mut PlayerApp, target: Target, placement: Placement) -> bool {
        let (append, next) = match placement {
            Placement::Replace => (false, false),
            Placement::Next => (false, true),
            Placement::Append => (true, false),
        };
        let req = match target {
            Target::Release(release_id) => DaemonRequest::PlayRelease {
                release_id,
                append,
                next,
                shuffle: false,
            },
            Target::Track(track_id) => DaemonRequest::PlayTrack {
                track_id,
                append,
                next,
                shuffle: false,
            },
            Target::Queue(_) => return false,
        };
        self.request(app, &req, true)
    }
}

/// Closing the surface or its terminal is the user leaving, not a failure.
fn is_closed(err: &TernError) -> bool {
    matches!(err, TernError::SurfaceClosed(_) | TernError::InputClosed)
}

/// Launches the fullscreen TSP `clio player` surface. Outside Tern (or with `TERN_TSP=0`) it prints
/// a plain-text rendering of the player state and library summary.
pub fn run_player(
    loaded: &LoadedConfig,
    spawn_ctx: &SpawnContext,
    initial_query: String,
) -> Result<(), String> {
    let store = Store::open(&loaded.paths.database_file).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start async runtime: {e}"))?;
    let mut shell = Shell {
        rt,
        store,
        socket: &loaded.paths.socket_path,
        spawn_ctx,
        approx_threshold: loaded.config.import.auto_apply_threshold,
        feed: None,
    };
    let mut app = PlayerApp::new(&initial_query, PlayerTab::default());

    let Some(mut session) = Session::<PlayerMsg>::connect(Options::new().app("clio-player"))
        .map_err(|e| e.to_string())?
    else {
        shell.load(&mut app);
        print!("{}", app.view(unix_now_ms(), true).plain(100));
        return Ok(());
    };

    // The surface opens first, so a slow start (the daemon spawning) shows a skeleton, not a blank.
    let opened = session.open(
        SurfaceOptions::screen()
            .title("Clio")
            .font(Font::Sans)
            .closable(true),
    );
    let sf = opened.map_err(|e| e.to_string())?;
    let mut ui = Ui { session, sf };
    let outcome = (|| {
        ui.render(&mut app)?;
        shell.load(&mut app);
        shell.feed = Some(feed::spawn(
            loaded.paths.socket_path.clone(),
            ui.session.waker(),
        ));
        event_loop(&shell, &mut app, &mut ui)
    })();
    match outcome {
        Ok(Flow::Quit) => ui.session.close().map_err(|e| e.to_string()),
        Ok(Flow::Continue) => Ok(()),
        Err(e) if is_closed(&e) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Renders, waits for input and applies it, until the user quits (`Quit`) or the surface or its
/// terminal goes away (`Continue`).
fn event_loop(shell: &Shell, app: &mut PlayerApp, ui: &mut Ui) -> Result<Flow, TernError> {
    loop {
        shell.drain_feed(app);
        app.expire_toast(Instant::now());
        ui.render(app)?;

        let wait = app.next_wake(unix_now_ms(), Instant::now());
        let Some(input) = ui.session.next(wait)? else {
            continue;
        };
        let msg = match input {
            Input::Msg(msg, _) => msg,
            Input::Key(key) => {
                let msg = if app.filter.is_editing() {
                    keys::filter_key(&key)
                } else {
                    keys::map_key(app, &key)
                };
                let Some(msg) = msg else { continue };
                msg
            }
            Input::Event(Event::Gone(_)) if !ui.session.is_open(ui.sf) => {
                return Ok(Flow::Continue);
            }
            Input::Event(_) | Input::Clipboard(_) => continue,
        };
        if matches!(shell.apply(app, ui, msg)?, Flow::Quit) {
            return Ok(Flow::Quit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(track_id: i64) -> QueueEntry {
        QueueEntry {
            track_id,
            release_id: 1,
            work_id: None,
            rel_path: format!("{track_id}.flac"),
            title: format!("Track {track_id}"),
            artist: "Artist".to_string(),
            album_artist: "Artist".to_string(),
            album: "Album".to_string(),
            idiom: crate::model::Idiom::Album,
            disc_number: None,
            track_number: None,
            length_ms: 60_000,
            format: "flac".to_string(),
            art_path: None,
        }
    }

    fn queue_of(ids: &[i64]) -> Vec<QueueEntry> {
        ids.iter().copied().map(entry).collect()
    }

    #[test]
    fn queue_keys_follow_a_track_through_reorders_and_duplicates() {
        // The same track queued twice is two rows with their own keys.
        let queue = queue_of(&[5, 7, 5, 9]);
        let second_five = QueueKey::at(&queue, 2).unwrap();
        assert_eq!(
            second_five,
            QueueKey {
                track_id: 5,
                occurrence: 1
            }
        );
        assert_eq!(second_five.index_in(&queue), Some(2));
        assert_eq!(
            QueueKey::from_row_id(&second_five.row_id()),
            Some(second_five)
        );

        // After the first one is removed and another track is moved in front, the key still finds
        // the track, not the position it used to have.
        let queue = queue_of(&[9, 7, 5]);
        assert_eq!(
            QueueKey {
                track_id: 7,
                occurrence: 0
            }
            .index_in(&queue),
            Some(1)
        );
        assert_eq!(
            QueueKey {
                track_id: 5,
                occurrence: 1
            }
            .index_in(&queue),
            None
        );
    }

    #[test]
    fn queue_selection_survives_changes_and_falls_back_to_the_cursor() {
        let mut app = PlayerApp::new("", PlayerTab::Queue);
        let snap = |cursor| PlaybackSnapshot {
            cursor,
            ..PlaybackSnapshot::default()
        };
        app.sync_queue(snap(Some(1)), Some(queue_of(&[1, 2, 3])));
        assert_eq!(
            app.queue_sel,
            QueueKey::at(&app.queue, 1),
            "starts on the current entry"
        );

        app.queue_sel = QueueKey::at(&app.queue, 2);
        app.sync_queue(snap(Some(0)), Some(queue_of(&[3, 1, 2, 4])));
        assert_eq!(
            app.queue_sel.and_then(|k| k.index_in(&app.queue)),
            Some(0),
            "still on track 3 after it moved"
        );

        app.sync_queue(snap(Some(2)), Some(queue_of(&[8, 9, 10])));
        assert_eq!(
            app.queue_sel,
            QueueKey::at(&app.queue, 2),
            "track 3 is gone: the cursor again"
        );

        app.sync_queue(snap(None), Some(Vec::new()));
        assert_eq!(app.queue_sel, None);
    }

    #[test]
    fn going_offline_freezes_the_position_and_stops_extrapolating() {
        let mut app = PlayerApp::new("", PlayerTab::Releases);
        app.sync_queue(
            PlaybackSnapshot {
                state: PlaybackStatusKind::Playing,
                current: Some(entry(1)),
                cursor: Some(0),
                queue_len: 1,
                position_ms: 10_000,
                anchor_unix_ms: 1_000_000,
                ..PlaybackSnapshot::default()
            },
            Some(queue_of(&[1])),
        );
        app.connection = Connection::Live;
        assert_eq!(app.position_ms(1_005_000), 15_000);

        app.go_offline("gone".into(), 1_005_000);
        assert_eq!(app.position_ms(1_005_000), 15_000);
        assert_eq!(app.position_ms(1_500_000), 15_000, "no longer running on");
        assert_eq!(
            app.next_wake(1_500_000, Instant::now()),
            None,
            "no tick while offline"
        );
    }

    #[test]
    fn the_loop_wakes_on_the_next_second_of_the_track() {
        let mut app = PlayerApp::new("", PlayerTab::Releases);
        app.connection = Connection::Live;
        app.snapshot = PlaybackSnapshot {
            state: PlaybackStatusKind::Playing,
            current: Some(entry(1)),
            cursor: Some(0),
            position_ms: 12_250,
            anchor_unix_ms: 5_000,
            ..PlaybackSnapshot::default()
        };
        let wake = app.next_wake(5_000, Instant::now()).unwrap();
        assert!(
            (Duration::from_millis(750)..=Duration::from_millis(760)).contains(&wake),
            "{wake:?}"
        );
        app.snapshot.state = PlaybackStatusKind::Paused;
        assert_eq!(app.next_wake(5_000, Instant::now()), None);
    }
}
