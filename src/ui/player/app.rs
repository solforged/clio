//! The player's state and the rules that change it. No I/O except reading the local database.

use super::cover::Covers;
use super::filter::Filter;
use super::state::Saved;
use super::{NARROW_COLS, Nav, PlayerTab, QueueKey, SortState, TIGHT_COLS, Target};
use crate::daemon::{PlaybackSnapshot, PlaybackStatusKind};
use crate::model::{ReleaseDetail, ReleaseRow, TrackDetail, TrackRow};
use crate::player::queue::QueueEntry;
use crate::query::Query;
use crate::store::{Counts, ListOptions, Store, StoreError};
use std::time::{Duration, Instant};

/// Rows a PageUp or PageDown moves.
const PAGE_ROWS: usize = 10;
/// Rows a list loads at a time.
pub const LIST_LIMIT: usize = 500;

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
    /// Everything the filter matches, loaded into the lists or not.
    pub matched: Counts,
    /// The whole library, filter aside.
    pub totals: Counts,
    pub release_limit: usize,
    pub track_limit: usize,
    pub release_sort: SortState,
    pub track_sort: SortState,
    pub sel_release: Option<i64>,
    pub sel_track: Option<i64>,
    pub release_detail: Option<ReleaseDetail>,
    pub track_detail: Option<TrackDetail>,
    /// The ids `*_detail` was last loaded for, so a failed load is not retried on every message.
    release_detail_for: Option<i64>,
    track_detail_for: Option<i64>,
}

impl Library {
    /// Keeps the selection on a row that is still listed, else on the first row, else on none.
    /// Details are loaded again, and a selection that went empty takes its card with it.
    pub(super) fn keep_selection(&mut self) {
        if self
            .sel_release
            .is_none_or(|id| !self.releases.iter().any(|r| r.id == id))
        {
            self.sel_release = self.releases.first().map(|r| r.id);
        }
        if self
            .sel_track
            .is_none_or(|id| !self.tracks.iter().any(|t| t.id == id))
        {
            self.sel_track = self.tracks.first().map(|t| t.id);
        }
        // The rows may have changed under the same ids.
        self.release_detail_for = None;
        self.track_detail_for = None;
        if self.sel_release.is_none() {
            self.release_detail = None;
        }
        if self.sel_track.is_none() {
            self.track_detail = None;
        }
    }
}

pub struct PlayerApp {
    /// The pane's width in columns, 0 when unknown.
    pub cols: u32,
    pub tab: PlayerTab,
    pub confirm_clear: bool,
    /// The key sheet is open.
    pub keys_open: bool,
    pub refreshing: bool,
    pub loading_more: bool,
    pub filter: Filter,
    pub library: Library,
    pub snapshot: PlaybackSnapshot,
    pub queue: Vec<QueueEntry>,
    pub queue_sel: Option<QueueKey>,
    pub connection: Connection,
    pub covers: Covers,
    pub toast: Option<Toast>,
    toast_seq: u64,
    /// What the state file holds, and whether writing it has failed (told once).
    pub(super) persisted: Saved,
    pub(super) persist_failed: bool,
}

fn list_opts(sort: SortState, limit: usize, approx_threshold: f64) -> ListOptions {
    ListOptions {
        sort: sort.by,
        desc: sort.desc,
        limit: Some(limit),
        include_missing: false,
        only_missing: false,
        approx_threshold,
    }
}

impl PlayerApp {
    pub fn new(initial_query: &str, tab: PlayerTab) -> Self {
        Self {
            cols: 0,
            tab,
            confirm_clear: false,
            keys_open: false,
            refreshing: false,
            loading_more: false,
            filter: Filter::new(initial_query),
            library: Library {
                phase: Phase::Loading,
                releases: Vec::new(),
                tracks: Vec::new(),
                matched: Counts::default(),
                totals: Counts::default(),
                release_limit: LIST_LIMIT,
                track_limit: LIST_LIMIT,
                release_sort: SortState::default(),
                track_sort: SortState::default(),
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
            covers: Covers::none(),
            toast: None,
            toast_seq: 0,
            persisted: Saved::default(),
            persist_failed: false,
        }
    }

    pub fn narrow(&self) -> bool {
        self.cols != 0 && self.cols < NARROW_COLS
    }

    /// Whether the table is too cramped for its full columns (always so when narrow).
    pub fn tight(&self) -> bool {
        self.cols != 0 && self.cols < TIGHT_COLS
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

    pub(super) fn expire_toast(&mut self, now: Instant) {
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

    pub(super) fn go_offline(&mut self, reason: String, now_ms: u64) {
        if self.is_live() {
            self.snapshot.position_ms = self.snapshot.extrapolated_position_ms(now_ms);
            self.snapshot.anchor_unix_ms = now_ms;
        }
        self.connection = Connection::Offline(reason);
    }

    /// The loop must wake when the clock-driven parts of the view change: the next whole second of
    /// the playing track, or the end of a toast.
    pub(super) fn next_wake(&self, now_ms: u64, now: Instant) -> Option<Duration> {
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

    /// Time left in the queue: the rest of the current track plus every entry after it (the whole
    /// queue when nothing is current).
    pub fn queue_remaining_ms(&self, now_ms: u64) -> u64 {
        match self.snapshot.cursor.filter(|&i| i < self.queue.len()) {
            Some(cursor) => {
                let current = self.queue[cursor].length_ms;
                let rest: u64 = self.queue[cursor + 1..].iter().map(|e| e.length_ms).sum();
                current.saturating_sub(self.position_ms(now_ms)) + rest
            }
            None => self.queue.iter().map(|e| e.length_ms).sum(),
        }
    }

    // ---- library ----------------------------------------------------------------------------

    fn fail(&mut self, e: &StoreError) {
        self.library.phase = Phase::Failed(e.to_string());
    }

    /// Queries both lists and what the applied filter matches in total, from the first page.
    pub fn reload_lists(&mut self, store: &Store, approx_threshold: f64) {
        self.library.release_limit = LIST_LIMIT;
        self.library.track_limit = LIST_LIMIT;
        let query = match self.filter.query() {
            Ok(q) => q,
            Err(e) => {
                self.library.phase = Phase::Failed(e.to_string());
                return;
            }
        };
        let lib = &self.library;
        let loaded = (|| -> Result<_, StoreError> {
            Ok((
                store.count_matches(
                    &query,
                    &list_opts(SortState::default(), 0, approx_threshold),
                )?,
                store.query_releases(
                    &query,
                    &list_opts(lib.release_sort, lib.release_limit, approx_threshold),
                )?,
                store.query_tracks(
                    &query,
                    &list_opts(lib.track_sort, lib.track_limit, approx_threshold),
                )?,
            ))
        })();
        match loaded {
            Ok((matched, releases, tracks)) => {
                let lib = &mut self.library;
                lib.matched = matched;
                lib.releases = releases;
                lib.tracks = tracks;
                lib.keep_selection();
                lib.phase = Phase::Ready;
            }
            Err(e) => self.fail(&e),
        }
    }

    /// Queries one list again, with its current sort and limit.
    pub fn reload_list(&mut self, store: &Store, approx_threshold: f64, tab: PlayerTab) {
        let query = match self.filter.query() {
            Ok(q) => q,
            Err(e) => {
                self.library.phase = Phase::Failed(e.to_string());
                return;
            }
        };
        let lib = &mut self.library;
        let loaded = match tab {
            PlayerTab::Releases => store
                .query_releases(
                    &query,
                    &list_opts(lib.release_sort, lib.release_limit, approx_threshold),
                )
                .map(|rows| lib.releases = rows),
            PlayerTab::Tracks => store
                .query_tracks(
                    &query,
                    &list_opts(lib.track_sort, lib.track_limit, approx_threshold),
                )
                .map(|rows| lib.tracks = rows),
            PlayerTab::Queue => Ok(()),
        };
        match loaded {
            Ok(()) => self.library.keep_selection(),
            Err(e) => self.fail(&e),
        }
    }

    /// The first page of a list under a new order.
    pub fn sort_list(
        &mut self,
        store: &Store,
        approx_threshold: f64,
        tab: PlayerTab,
        sort: SortState,
    ) {
        match tab {
            PlayerTab::Releases => {
                self.library.release_sort = sort;
                self.library.release_limit = LIST_LIMIT;
            }
            PlayerTab::Tracks => {
                self.library.track_sort = sort;
                self.library.track_limit = LIST_LIMIT;
            }
            PlayerTab::Queue => return,
        }
        self.reload_list(store, approx_threshold, tab);
    }

    /// Asks the active list for another page.
    pub fn load_more(&mut self, store: &Store, approx_threshold: f64) {
        match self.tab {
            PlayerTab::Releases => self.library.release_limit += LIST_LIMIT,
            PlayerTab::Tracks => self.library.track_limit += LIST_LIMIT,
            PlayerTab::Queue => return,
        }
        self.reload_list(store, approx_threshold, self.tab);
    }

    /// What the whole library holds, for the stats strip.
    pub fn reload_totals(&mut self, store: &Store, approx_threshold: f64) {
        let everything = Query {
            clauses: Vec::new(),
        };
        match store.count_matches(
            &everything,
            &list_opts(SortState::default(), 0, approx_threshold),
        ) {
            Ok(totals) => self.library.totals = totals,
            Err(e) => self.fail(&e),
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

    /// Sends every cover the view is about to draw (the playing track's, and the selected
    /// release's on the Releases tab) the first time it is wanted. `send` makes a blob of the
    /// bytes and returns its id.
    pub fn load_covers(&mut self, mut send: impl FnMut(Vec<u8>, &'static str) -> Option<String>) {
        let playing = self
            .snapshot
            .current
            .as_ref()
            .and_then(|c| c.art_path.as_deref());
        let selected = (self.tab == PlayerTab::Releases)
            .then(|| {
                self.library
                    .release_detail
                    .as_ref()
                    .and_then(|d| d.art_path.as_deref())
            })
            .flatten();
        for art in [playing, selected].into_iter().flatten() {
            self.covers.ensure(art, &mut send);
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
    pub(super) fn describe(&self, target: Target) -> (String, Option<usize>) {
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

    /// What the state file should hold now.
    pub(super) fn to_save(&self) -> Saved {
        Saved {
            tab: Some(self.tab),
            query: self.filter.applied().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(track_id: i64, length_ms: u64) -> QueueEntry {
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
            length_ms,
            format: "flac".to_string(),
            art_path: None,
        }
    }

    fn queue_of(ids: &[i64]) -> Vec<QueueEntry> {
        ids.iter().map(|&id| entry(id, 60_000)).collect()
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

        // After other entries move, a key still finds its track, not the position it had.
        let queue = queue_of(&[9, 7, 5]);
        let seven = QueueKey {
            track_id: 7,
            occurrence: 0,
        };
        assert_eq!(seven.index_in(&queue), Some(1));
        let missing = QueueKey {
            track_id: 5,
            occurrence: 1,
        };
        assert_eq!(missing.index_in(&queue), None);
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

    fn playing(position_ms: u64, anchor_unix_ms: u64) -> PlaybackSnapshot {
        PlaybackSnapshot {
            state: PlaybackStatusKind::Playing,
            current: Some(entry(1, 60_000)),
            cursor: Some(0),
            queue_len: 1,
            position_ms,
            anchor_unix_ms,
            ..PlaybackSnapshot::default()
        }
    }

    #[test]
    fn going_offline_freezes_the_position_and_stops_extrapolating() {
        let mut app = PlayerApp::new("", PlayerTab::Releases);
        app.sync_queue(playing(10_000, 1_000_000), Some(queue_of(&[1])));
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
        app.snapshot = playing(12_250, 5_000);
        let wake = app.next_wake(5_000, Instant::now()).unwrap();
        assert!(
            (Duration::from_millis(750)..=Duration::from_millis(760)).contains(&wake),
            "{wake:?}"
        );
        app.snapshot.state = PlaybackStatusKind::Paused;
        assert_eq!(app.next_wake(5_000, Instant::now()), None);
    }

    #[test]
    fn time_left_counts_the_rest_of_the_track_and_everything_after_it() {
        let mut app = PlayerApp::new("", PlayerTab::Queue);
        app.connection = Connection::Live;
        let queue = vec![entry(1, 100_000), entry(2, 50_000), entry(3, 30_000)];
        let mut snap = playing(40_000, 1_000);
        snap.cursor = Some(0);
        snap.current = Some(queue[0].clone());
        app.sync_queue(snap, Some(queue));
        assert_eq!(app.queue_remaining_ms(1_000), 60_000 + 80_000);
        assert_eq!(
            app.queue_remaining_ms(11_000),
            50_000 + 80_000,
            "ten seconds on"
        );

        app.snapshot.cursor = None;
        assert_eq!(
            app.queue_remaining_ms(11_000),
            180_000,
            "nothing current: all of it"
        );
    }
}
