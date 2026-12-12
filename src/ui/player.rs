use crate::config::LoadedConfig;
use crate::daemon::{
    DaemonEvent, DaemonRequest, DaemonResponse, PlaybackSnapshot, PlaybackStatusKind, SpawnContext,
    send_request, subscribe_events, unix_now_ms,
};
use crate::model::{CreditRole, ReleaseDetail, ReleaseRow, TrackDetail, TrackRow};
use crate::player::queue::{QueueEntry, RepeatMode};
use crate::query::Query;
use crate::store::{ListOptions, SortBy, Store};
use crate::ui::{
    format_duration, format_specs, format_track_num, idiom_tone, mono_span, truncate_middle,
};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use tern_sdk::ui::{
    self, BadgeSpec, Bound, ButtonSize, Column, Extent, Node, StatItem, TableRow, TextAlign,
    TextCell, Tone, View,
};
use tern_sdk::{Font, Input, Options, Session, SurfaceOptions, nodes, spans};

const SEARCH_INPUT_ID: &str = "main.toolbar.search";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerTab {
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

#[derive(Clone, Debug)]
pub enum PlayerMsg {
    Tab(String),
    SelectRelease(i64),
    SelectTrack(i64),
    SelectQueue(usize),
    PlaySelected,
    AppendSelected,
    PlayNextSelected,
    PlayPause,
    Stop,
    Next,
    Prev,
    SeekRelative(i64),
    VolumeStep(f64),
    Shuffle,
    CycleRepeat,
    AskClearQueue,
    ConfirmClearQueue,
    CancelClearQueue,
    FocusSearch,
    ClearSearch,
    Refresh,
    Quit,
}

pub struct PlayerApp {
    pub tab: PlayerTab,
    pub query_text: String,
    pub query_cursor: usize,
    pub search_focused: bool,
    pub applied_query: String,
    pub releases: Vec<ReleaseRow>,
    pub tracks: Vec<TrackRow>,
    pub selected_release_id: Option<i64>,
    pub selected_release_detail: Option<ReleaseDetail>,
    pub selected_track_id: Option<i64>,
    pub selected_track_detail: Option<TrackDetail>,
    pub selected_queue_index: Option<usize>,
    pub snapshot: PlaybackSnapshot,
    pub queue: Vec<QueueEntry>,
    pub confirm_clear: bool,
    pub note: String,
    pub note_error: bool,
}

impl Default for PlayerApp {
    fn default() -> Self {
        Self::new(String::new())
    }
}

impl PlayerApp {
    pub fn new(initial_query: String) -> Self {
        let cursor = initial_query.chars().count();
        Self {
            tab: PlayerTab::Releases,
            query_text: initial_query.clone(),
            query_cursor: cursor,
            search_focused: false,
            applied_query: initial_query,
            releases: Vec::new(),
            tracks: Vec::new(),
            selected_release_id: None,
            selected_release_detail: None,
            selected_track_id: None,
            selected_track_detail: None,
            selected_queue_index: None,
            snapshot: PlaybackSnapshot::default(),
            queue: Vec::new(),
            confirm_clear: false,
            note: String::new(),
            note_error: false,
        }
    }

    pub fn set_note(&mut self, msg: impl Into<String>, error: bool) {
        self.note = msg.into();
        self.note_error = error;
    }

    fn query_byte(&self, chars: usize) -> usize {
        self.query_text
            .char_indices()
            .nth(chars)
            .map_or(self.query_text.len(), |(i, _)| i)
    }

    fn query_utf16_cursor(&self) -> usize {
        self.query_text
            .chars()
            .take(self.query_cursor)
            .map(char::len_utf16)
            .sum()
    }

    pub fn insert_search(&mut self, s: &str) {
        let cleaned = s.replace(['\r', '\n'], "");
        if cleaned.is_empty() {
            return;
        }
        let at = self.query_byte(self.query_cursor);
        self.query_text.insert_str(at, &cleaned);
        self.query_cursor += cleaned.chars().count();
    }

    pub fn backspace_search(&mut self) {
        if self.query_cursor == 0 {
            return;
        }
        let at = self.query_byte(self.query_cursor - 1);
        self.query_text.remove(at);
        self.query_cursor -= 1;
    }

    pub fn delete_search(&mut self) {
        if self.query_cursor >= self.query_text.chars().count() {
            return;
        }
        let at = self.query_byte(self.query_cursor);
        self.query_text.remove(at);
    }

    pub fn reload_library(&mut self, store: &Store, approx_threshold: f64) {
        let parsed = match Query::parse(&self.query_text) {
            Ok(q) => q,
            Err(e) => {
                self.set_note(format!("Query error: {e}"), true);
                return;
            }
        };
        let opts = ListOptions {
            sort: SortBy::Library,
            desc: false,
            limit: Some(500),
            include_missing: false,
            only_missing: false,
            approx_threshold,
        };
        match (
            store.query_releases(&parsed, &opts),
            store.query_tracks(&parsed, &opts),
        ) {
            (Ok(releases), Ok(tracks)) => {
                self.applied_query = self.query_text.clone();
                self.releases = releases;
                self.tracks = tracks;

                if self
                    .selected_release_id
                    .is_none_or(|id| !self.releases.iter().any(|r| r.id == id))
                {
                    self.selected_release_id = self.releases.first().map(|r| r.id);
                }
                if self
                    .selected_track_id
                    .is_none_or(|id| !self.tracks.iter().any(|t| t.id == id))
                {
                    self.selected_track_id = self.tracks.first().map(|t| t.id);
                }
                self.refresh_details(store);
                self.note_error = false;
            }
            (Err(e), _) | (_, Err(e)) => {
                self.set_note(format!("Library query failed: {e}"), true);
            }
        }
    }

    pub fn refresh_details(&mut self, store: &Store) {
        self.selected_release_detail = self
            .selected_release_id
            .and_then(|id| store.load_release_detail(id, false).ok().flatten());
        self.selected_track_detail = self
            .selected_track_id
            .and_then(|id| store.load_track_detail(id).ok().flatten());
    }

    pub fn sync_queue(&mut self, snapshot: PlaybackSnapshot, queue: Option<Vec<QueueEntry>>) {
        self.snapshot = snapshot;
        if let Some(entries) = queue {
            self.queue = entries;
        }
        if self.queue.is_empty() {
            self.selected_queue_index = None;
        } else if self
            .selected_queue_index
            .is_none_or(|idx| idx >= self.queue.len())
        {
            self.selected_queue_index = self.snapshot.cursor.or(Some(0));
        }
    }

    pub fn move_selection(&mut self, delta: isize, store: &Store) {
        match self.tab {
            PlayerTab::Releases => {
                if self.releases.is_empty() {
                    return;
                }
                let cur = self
                    .selected_release_id
                    .and_then(|id| self.releases.iter().position(|r| r.id == id))
                    .unwrap_or(0);
                let next = (cur as isize + delta).clamp(0, (self.releases.len() - 1) as isize);
                self.selected_release_id = Some(self.releases[next as usize].id);
                self.refresh_details(store);
            }
            PlayerTab::Tracks => {
                if self.tracks.is_empty() {
                    return;
                }
                let cur = self
                    .selected_track_id
                    .and_then(|id| self.tracks.iter().position(|t| t.id == id))
                    .unwrap_or(0);
                let next = (cur as isize + delta).clamp(0, (self.tracks.len() - 1) as isize);
                self.selected_track_id = Some(self.tracks[next as usize].id);
                self.refresh_details(store);
            }
            PlayerTab::Queue => {
                if self.queue.is_empty() {
                    return;
                }
                let cur = self.selected_queue_index.unwrap_or(0);
                let next = (cur as isize + delta).clamp(0, (self.queue.len() - 1) as isize);
                self.selected_queue_index = Some(next as usize);
            }
        }
    }

    pub fn view(&self, now_unix_ms: u64, plain: bool) -> View<PlayerMsg> {
        let mut main_children: Vec<Node<PlayerMsg>> = vec![
            self.head_row().into(),
            self.stats_strip(now_unix_ms).into(),
            self.nav_tabs().into(),
        ];
        if !matches!(self.tab, PlayerTab::Queue) {
            main_children.push(self.search_toolbar().into());
        }
        main_children.push(self.body(plain));

        let mut dock_children: Vec<Node<PlayerMsg>> = Vec::new();
        if self.confirm_clear {
            dock_children.push(self.confirm_clear_card().into());
        }
        dock_children.push(self.transport_dock(now_unix_ms).into());
        dock_children.push(self.legend().into());

        View::new()
            .main(ui::col().gap("md").children(main_children))
            .dock(ui::col().gap("sm").children(dock_children))
    }

    fn head_row(&self) -> ui::Row<PlayerMsg> {
        let (state_label, state_tone) = match self.snapshot.state {
            PlaybackStatusKind::Playing => ("Playing", Tone::Accent),
            PlaybackStatusKind::Paused => ("Paused", Tone::Pending),
            PlaybackStatusKind::Stopped => ("Stopped", Tone::Muted),
        };
        let meta = format!(
            "{} release(s) · {} track(s)",
            self.releases.len(),
            self.tracks.len()
        );
        ui::row()
            .key("head")
            .justify("between")
            .align("center")
            .child(
                ui::row()
                    .key("left")
                    .align("baseline")
                    .gap("md")
                    .child(ui::text(ui::span("Clio").style("title")).key("title"))
                    .child(ui::text(ui::span(meta).style("muted")).key("meta")),
            )
            .child(
                ui::row()
                    .key("right")
                    .align("center")
                    .gap("sm")
                    .child(ui::badge(state_label).key("state").tone(state_tone))
                    .child(
                        ui::button("Refresh")
                            .key("refresh")
                            .icon("repeat")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["R"])
                            .on_click(PlayerMsg::Refresh),
                    )
                    .child(
                        ui::button("Quit")
                            .key("quit")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["q"])
                            .on_click(PlayerMsg::Quit),
                    ),
            )
    }

    fn stats_strip(&self, now_unix_ms: u64) -> ui::Stats<PlayerMsg> {
        let now_stat = match &self.snapshot.current {
            Some(track) => {
                let mut item = StatItem::new("Now Playing", track.title.clone())
                    .sub(format!("{} · {}", track.artist, track.album));
                if self.snapshot.state == PlaybackStatusKind::Playing {
                    item = item.tone(Tone::Accent);
                }
                item
            }
            None => StatItem::new("Now Playing", "Idle").sub("Select a release or track"),
        };

        let pos_ms = self.snapshot.extrapolated_position_ms(now_unix_ms);
        let pos_stat = match &self.snapshot.current {
            Some(track) => {
                let pct = if track.length_ms > 0 {
                    ((pos_ms as f64 / track.length_ms as f64) * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                StatItem::new(
                    "Position",
                    mono_span(format!(
                        "{} / {}",
                        format_duration(pos_ms),
                        format_duration(track.length_ms)
                    )),
                )
                .sub(format!(
                    "{} · {:.0}%",
                    track.format.to_ascii_uppercase(),
                    pct
                ))
            }
            None => StatItem::new("Position", mono_span("0:00 / 0:00")).sub("Stopped"),
        };

        let queue_val = if self.snapshot.queue_len == 0 {
            "Empty".to_string()
        } else {
            format!(
                "{} / {}",
                self.snapshot.cursor.map(|i| i + 1).unwrap_or(0),
                self.snapshot.queue_len
            )
        };
        let queue_stat = StatItem::new("Queue", mono_span(queue_val))
            .sub(format!("Repeat: {}", self.snapshot.repeat));

        let vol_stat = StatItem::new(
            "Volume",
            mono_span(format!("{:.0}%", self.snapshot.volume * 100.0)),
        )
        .sub(format!("Backend: {}", self.snapshot.backend));

        ui::stats([now_stat, pos_stat, queue_stat, vol_stat]).key("stats")
    }

    fn nav_tabs(&self) -> ui::Tabs<PlayerMsg> {
        let count = |n: usize| ui::span(n.to_string()).style("muted");
        ui::tabs()
            .key("nav")
            .active(self.tab.id())
            .tab("releases", spans!["Releases ", count(self.releases.len())])
            .tab("tracks", spans!["Tracks ", count(self.tracks.len())])
            .tab("queue", spans!["Queue ", count(self.queue.len())])
            .on_select(|id| PlayerMsg::Tab(id.to_owned()))
    }

    fn search_toolbar(&self) -> ui::Row<PlayerMsg> {
        let mut input = ui::input()
            .key("search")
            .icon("search")
            .text(self.query_text.clone())
            .cursor(self.query_utf16_cursor())
            .placeholder("Filter library (e.g. composer:bach year:1990s idiom:score)…")
            .clear(true)
            .keys(["/"])
            .on_focus(PlayerMsg::FocusSearch)
            .on_action("clear", PlayerMsg::ClearSearch);
        if self.search_focused {
            input = input.mode("filter");
        }
        let status_label = if self.applied_query.trim().is_empty() {
            "All library items".to_string()
        } else {
            format!("Filter: {}", self.applied_query)
        };
        ui::row()
            .key("toolbar")
            .justify("between")
            .align("center")
            .gap("md")
            .child(input.grow(1.0).basis(0.0))
            .child(ui::text(ui::span(status_label).style("muted")).key("filter_note"))
    }

    fn body(&self, plain: bool) -> Node<PlayerMsg> {
        let (table_node, detail_card): (Node<PlayerMsg>, Option<ui::Card<PlayerMsg>>) =
            match self.tab {
                PlayerTab::Releases => (self.releases_table().into(), self.selected_release_card()),
                PlayerTab::Tracks => (self.tracks_table().into(), self.selected_track_card()),
                PlayerTab::Queue => (self.queue_table().into(), self.selected_queue_card()),
            };

        let mut parts: Vec<Node<PlayerMsg>> = nodes![
            ui::col()
                .key("list")
                .gap("sm")
                .grow(1.0)
                .basis(0.0)
                .child(table_node)
        ];
        if let Some(card) = detail_card {
            parts.push(
                card.key("detail")
                    .min(Bound::w(Extent::Ch(44.0)))
                    .max(Bound::w(Extent::Ch(56.0)))
                    .into(),
            );
        }

        if plain {
            ui::col()
                .key(self.tab.id())
                .gap("md")
                .children(parts)
                .into()
        } else {
            ui::row()
                .key(self.tab.id())
                .align("stretch")
                .gap("lg")
                .children(parts)
                .into()
        }
    }

    fn releases_table(&self) -> ui::Table<PlayerMsg> {
        let mut table = ui::table()
            .key("releases_table")
            .selectable(true)
            .empty("No releases match the current filter.")
            .col(Column::new("title", "Release").grow(1.0).priority(6.0))
            .col(Column::new("artist", "Artist").priority(5.0))
            .col(
                Column::new("year", "Year")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(Column::new("idiom", "Idiom").priority(3.0))
            .col(
                Column::new("tracks", "Tracks")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(
                Column::new("length", "Length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .on_select(|id| {
                let rel_id = id
                    .strip_prefix('r')
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                PlayerMsg::SelectRelease(rel_id)
            })
            .on_activate(|_| PlayerMsg::PlaySelected);

        if let Some(id) = self.selected_release_id {
            table = table.selected(format!("r{id}"));
        }

        let playing_release_id = self.snapshot.current.as_ref().map(|c| c.release_id);
        for rel in &self.releases {
            let mut title_cell = TextCell::new(rel.title.clone());
            if playing_release_id == Some(rel.id) {
                title_cell = title_cell.dot(match self.snapshot.state {
                    PlaybackStatusKind::Playing => Tone::Accent,
                    PlaybackStatusKind::Paused => Tone::Pending,
                    PlaybackStatusKind::Stopped => Tone::Muted,
                });
            }
            let year = rel
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "----".to_string());
            table = table.row(
                TableRow::new(format!("r{}", rel.id))
                    .cell("title", title_cell)
                    .cell("artist", rel.album_artist.clone())
                    .cell("year", year)
                    .cell(
                        "idiom",
                        BadgeSpec::new(rel.idiom.as_str()).tone(idiom_tone(rel.idiom)),
                    )
                    .cell("tracks", rel.track_count.to_string())
                    .cell("length", format_duration(rel.total_length_ms)),
            );
        }
        table
    }

    fn tracks_table(&self) -> ui::Table<PlayerMsg> {
        let mut table = ui::table()
            .key("tracks_table")
            .selectable(true)
            .empty("No tracks match the current filter.")
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(3.0),
            )
            .col(Column::new("title", "Title").grow(1.0).priority(6.0))
            .col(Column::new("artist", "Artist").priority(5.0))
            .col(Column::new("album", "Release").priority(4.0))
            .col(
                Column::new("length", "Length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(Column::new("fmt", "Fmt").mono(true).priority(2.0))
            .on_select(|id| {
                let track_id = id
                    .strip_prefix('t')
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                PlayerMsg::SelectTrack(track_id)
            })
            .on_activate(|_| PlayerMsg::PlaySelected);

        if let Some(id) = self.selected_track_id {
            table = table.selected(format!("t{id}"));
        }

        let playing_track_id = self.snapshot.current.as_ref().map(|c| c.track_id);
        for tr in &self.tracks {
            let mut title_cell = TextCell::new(tr.title.clone());
            if playing_track_id == Some(tr.id) {
                title_cell = title_cell.dot(match self.snapshot.state {
                    PlaybackStatusKind::Playing => Tone::Accent,
                    PlaybackStatusKind::Paused => Tone::Pending,
                    PlaybackStatusKind::Stopped => Tone::Muted,
                });
            }
            table = table.row(
                TableRow::new(format!("t{}", tr.id))
                    .cell("num", format_track_num(tr.disc_number, tr.track_number))
                    .cell("title", title_cell)
                    .cell("artist", tr.artist.clone())
                    .cell("album", tr.album.clone())
                    .cell("length", format_duration(tr.length_ms))
                    .cell("fmt", tr.format.to_ascii_uppercase()),
            );
        }
        table
    }

    fn queue_table(&self) -> ui::Table<PlayerMsg> {
        let mut table = ui::table()
            .key("queue_table")
            .selectable(true)
            .empty("Queue is empty — switch to Releases or Tracks and press Enter to play.")
            .col(
                Column::new("pos", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(Column::new("title", "Track").grow(1.0).priority(6.0))
            .col(Column::new("artist", "Artist").priority(5.0))
            .col(Column::new("album", "Release").priority(4.0))
            .col(
                Column::new("length", "Length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .on_select(|id| {
                let idx = id
                    .strip_prefix('q')
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                PlayerMsg::SelectQueue(idx)
            })
            .on_activate(|_| PlayerMsg::PlaySelected);

        if let Some(idx) = self.selected_queue_index {
            table = table.selected(format!("q{idx}"));
        }

        for (idx, entry) in self.queue.iter().enumerate() {
            let mut title_cell = TextCell::new(entry.title.clone());
            if self.snapshot.cursor == Some(idx) {
                title_cell = title_cell.dot(match self.snapshot.state {
                    PlaybackStatusKind::Playing => Tone::Accent,
                    PlaybackStatusKind::Paused => Tone::Pending,
                    PlaybackStatusKind::Stopped => Tone::Muted,
                });
            }
            table = table.row(
                TableRow::new(format!("q{idx}"))
                    .cell("pos", format!("{}", idx + 1))
                    .cell("title", title_cell)
                    .cell("artist", entry.artist.clone())
                    .cell("album", entry.album.clone())
                    .cell("length", format_duration(entry.length_ms)),
            );
        }
        table
    }

    fn selected_release_card(&self) -> Option<ui::Card<PlayerMsg>> {
        let rel = self.selected_release_detail.as_ref()?;
        let year = rel
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let total_ms: u64 = rel.tracks.iter().map(|t| t.length_ms).sum();
        let mut kv = ui::kv()
            .item("Artist", rel.album_artist.clone())
            .item("Idiom", rel.idiom.as_str())
            .item(
                "Tracks",
                mono_span(format!(
                    "{} · {}",
                    rel.tracks.len(),
                    format_duration(total_ms)
                )),
            )
            .item("Provenance", rel.provenance.source.as_str());
        if let Some(label) = &rel.label {
            kv = kv.item("Label", label.clone());
        }
        if !rel.attrs.is_empty() {
            let attrs = rel
                .attrs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            kv = kv.item("Attrs", mono_span(attrs));
        }

        let mut track_lines = Vec::new();
        for tr in rel.tracks.iter().take(8) {
            let num = format_track_num(tr.disc_number, tr.track_number);
            let work_note = tr
                .work
                .as_deref()
                .map(|w| format!(" · {w}"))
                .unwrap_or_default();
            track_lines.push(
                ui::text(spans![
                    mono_span(format!("{num:>4}  ")),
                    ui::span(tr.title.clone()),
                    ui::span(work_note).style("muted"),
                    ui::span(format!("  {}", format_duration(tr.length_ms))).style("mono muted"),
                ])
                .key(format!("tr_{}", tr.id)),
            );
        }
        if rel.tracks.len() > 8 {
            track_lines.push(
                ui::text(
                    ui::span(format!("… and {} more track(s)", rel.tracks.len() - 8))
                        .style("muted"),
                )
                .key("tr_more"),
            );
        }

        let actions = ui::row()
            .key("actions")
            .gap("xs")
            .child(
                ui::button("Play Next")
                    .key("next")
                    .size(ButtonSize::Sm)
                    .keys(["N"])
                    .on_click(PlayerMsg::PlayNextSelected),
            )
            .child(
                ui::button("Append")
                    .key("append")
                    .size(ButtonSize::Sm)
                    .keys(["a"])
                    .on_click(PlayerMsg::AppendSelected),
            );

        Some(
            ui::card()
                .head(rel.title.clone())
                .meta(format!("{} · {year}", rel.album_artist))
                .end(
                    ui::button("Play")
                        .key("play")
                        .icon("play")
                        .variant("primary")
                        .size(ButtonSize::Sm)
                        .keys(["enter"])
                        .on_click(PlayerMsg::PlaySelected),
                )
                .child(kv.key("kv"))
                .child(ui::col().key("tracklist").gap("none").children(track_lines))
                .child(actions),
        )
    }

    fn selected_track_card(&self) -> Option<ui::Card<PlayerMsg>> {
        let tr = self.selected_track_detail.as_ref()?;
        let mut kv = ui::kv()
            .item("Artist", tr.artist.clone())
            .item("Release", tr.album.clone())
            .item(
                "Track",
                mono_span(format!(
                    "{} · {}",
                    format_track_num(tr.disc_number, tr.track_number),
                    format_duration(tr.length_ms)
                )),
            )
            .item(
                "Audio",
                mono_span(format_specs(
                    &tr.format,
                    tr.sample_rate,
                    tr.bit_depth,
                    tr.bitrate_kbps,
                )),
            );
        if let Some(work) = &tr.work {
            let val = match &tr.movement {
                Some(m) => format!("{work} / {m}"),
                None => work.clone(),
            };
            kv = kv.item("Work", val);
        }
        let extra_credits: Vec<String> = tr
            .credits
            .iter()
            .filter(|c| !matches!(c.role, CreditRole::Artist | CreditRole::AlbumArtist))
            .take(5)
            .map(|c| match &c.instrument {
                Some(inst) => format!("{}: {} ({inst})", c.role.as_str(), c.name),
                None => format!("{}: {}", c.role.as_str(), c.name),
            })
            .collect();
        if !extra_credits.is_empty() {
            kv = kv.item("Credits", extra_credits.join("; "));
        }
        kv = kv.item(
            "Path",
            ui::span(truncate_middle(&tr.rel_path, 42)).style("path"),
        );

        let actions = ui::row()
            .key("actions")
            .gap("xs")
            .child(
                ui::button("Play Next")
                    .key("next")
                    .size(ButtonSize::Sm)
                    .keys(["N"])
                    .on_click(PlayerMsg::PlayNextSelected),
            )
            .child(
                ui::button("Append")
                    .key("append")
                    .size(ButtonSize::Sm)
                    .keys(["a"])
                    .on_click(PlayerMsg::AppendSelected),
            );

        Some(
            ui::card()
                .head(tr.title.clone())
                .meta(format!("{} · {}", tr.artist, tr.album))
                .end(
                    ui::button("Play")
                        .key("play")
                        .icon("play")
                        .variant("primary")
                        .size(ButtonSize::Sm)
                        .keys(["enter"])
                        .on_click(PlayerMsg::PlaySelected),
                )
                .child(kv.key("kv"))
                .child(actions),
        )
    }

    fn selected_queue_card(&self) -> Option<ui::Card<PlayerMsg>> {
        let idx = self.selected_queue_index?;
        let entry = self.queue.get(idx)?;
        let kv = ui::kv()
            .item("Artist", entry.artist.clone())
            .item("Release", entry.album.clone())
            .item("Idiom", entry.idiom.as_str())
            .item(
                "Position",
                mono_span(format!("#{} of {}", idx + 1, self.queue.len())),
            )
            .item("Length", mono_span(format_duration(entry.length_ms)))
            .item("Format", mono_span(entry.format.to_ascii_uppercase()));

        let actions = ui::row()
            .key("actions")
            .gap("xs")
            .child(
                ui::button("Shuffle")
                    .key("shuffle")
                    .size(ButtonSize::Sm)
                    .keys(["s"])
                    .on_click(PlayerMsg::Shuffle),
            )
            .child(
                ui::button(format!("Repeat: {}", self.snapshot.repeat))
                    .key("repeat")
                    .icon("repeat")
                    .size(ButtonSize::Sm)
                    .keys(["r"])
                    .on_click(PlayerMsg::CycleRepeat),
            )
            .child(
                ui::button("Clear queue")
                    .key("clear")
                    .variant("danger")
                    .size(ButtonSize::Sm)
                    .keys(["c"])
                    .on_click(PlayerMsg::AskClearQueue),
            );

        Some(
            ui::card()
                .head(entry.title.clone())
                .meta(format!("{} · {}", entry.artist, entry.album))
                .end(
                    ui::button("Jump")
                        .key("jump")
                        .icon("play")
                        .variant("primary")
                        .size(ButtonSize::Sm)
                        .keys(["enter"])
                        .on_click(PlayerMsg::PlaySelected),
                )
                .child(kv.key("kv"))
                .child(actions),
        )
    }

    fn confirm_clear_card(&self) -> ui::Card<PlayerMsg> {
        let buttons = ui::row()
            .gap("sm")
            .child(
                ui::button("Keep")
                    .key("keep")
                    .variant("quiet")
                    .size(ButtonSize::Md)
                    .keys(["esc"])
                    .on_click(PlayerMsg::CancelClearQueue),
            )
            .child(
                ui::button("Clear queue")
                    .key("go")
                    .variant("danger")
                    .size(ButtonSize::Md)
                    .keys(["enter"])
                    .on_click(PlayerMsg::ConfirmClearQueue),
            );
        ui::card()
            .key("confirm_clear")
            .tone(Tone::Error)
            .head(format!(
                "Clear all {} track(s) from queue?",
                self.queue.len()
            ))
            .end(buttons)
            .child(
                ui::text("Playback will stop and the current queue will be cleared.").key("body"),
            )
    }

    fn transport_dock(&self, now_unix_ms: u64) -> ui::Col<PlayerMsg> {
        let pos_ms = self.snapshot.extrapolated_position_ms(now_unix_ms);
        let (frac, label) = match &self.snapshot.current {
            Some(track) if track.length_ms > 0 => (
                (pos_ms as f64 / track.length_ms as f64).clamp(0.0, 1.0),
                format!(
                    "{} / {} · {} — {}",
                    format_duration(pos_ms),
                    format_duration(track.length_ms),
                    track.artist,
                    track.title
                ),
            ),
            Some(track) => (0.0, format!("{} — {}", track.artist, track.title)),
            None => (0.0, "Stopped · nothing queued".to_string()),
        };

        let is_playing = self.snapshot.state == PlaybackStatusKind::Playing;
        let controls = ui::row()
            .key("controls")
            .justify("between")
            .align("center")
            .wrap(true)
            .gap("sm")
            .child(
                ui::row()
                    .key("transport_left")
                    .gap("xs")
                    .child(
                        ui::button("Prev")
                            .key("prev")
                            .icon("frame-prev")
                            .size(ButtonSize::Md)
                            .keys(["b"])
                            .on_click(PlayerMsg::Prev),
                    )
                    .child(
                        ui::button(if is_playing { "Pause" } else { "Play" })
                            .key("toggle")
                            .icon(if is_playing { "pause" } else { "play" })
                            .size(ButtonSize::Md)
                            .keys(["space"])
                            .on_click(PlayerMsg::PlayPause),
                    )
                    .child(
                        ui::button("Next")
                            .key("next")
                            .icon("frame-next")
                            .size(ButtonSize::Md)
                            .keys(["n"])
                            .on_click(PlayerMsg::Next),
                    )
                    .child(
                        ui::button("Stop")
                            .key("stop")
                            .icon("stop")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .on_click(PlayerMsg::Stop),
                    ),
            )
            .child(
                ui::row()
                    .key("transport_right")
                    .gap("xs")
                    .child(
                        ui::button("-10s")
                            .key("seek_back")
                            .icon("rewind")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["["])
                            .on_click(PlayerMsg::SeekRelative(-10_000)),
                    )
                    .child(
                        ui::button("+10s")
                            .key("seek_fwd")
                            .icon("fast-forward")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["]"])
                            .on_click(PlayerMsg::SeekRelative(10_000)),
                    )
                    .child(
                        ui::button("Shuffle")
                            .key("shuffle")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["s"])
                            .on_click(PlayerMsg::Shuffle),
                    )
                    .child(
                        ui::button(format!("Repeat: {}", self.snapshot.repeat))
                            .key("repeat")
                            .icon("repeat")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["r"])
                            .on_click(PlayerMsg::CycleRepeat),
                    )
                    .child(
                        ui::button("−")
                            .key("vol_down")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["-"])
                            .on_click(PlayerMsg::VolumeStep(-0.05)),
                    )
                    .child(
                        ui::button("+")
                            .key("vol_up")
                            .variant("quiet")
                            .size(ButtonSize::Md)
                            .keys(["+"])
                            .on_click(PlayerMsg::VolumeStep(0.05)),
                    ),
            );

        ui::col()
            .key("transport")
            .gap("xs")
            .child(ui::progress().key("progress").value(frac).label(label))
            .child(controls)
    }

    fn legend(&self) -> ui::Row<PlayerMsg> {
        let key = |k: &str| ui::span(k).style("key");
        let muted = |t: &str| ui::span(t).style("muted");
        let keys = if self.confirm_clear {
            spans![key("enter"), muted(" clear  "), key("esc"), muted(" keep")]
        } else if self.search_focused {
            spans![
                key("enter"),
                muted(" apply filter  "),
                key("esc"),
                muted(" done")
            ]
        } else {
            spans![
                key("tab"),
                muted(" views  "),
                key("/"),
                muted(" filter  "),
                key("j"),
                key("k"),
                muted(" move  "),
                key("enter"),
                muted(" play  "),
                key("space"),
                muted(" pause  "),
                key("b"),
                key("n"),
                muted(" prev/next  "),
                key("s"),
                muted(" shuffle  "),
                key("r"),
                muted(" repeat  "),
                key("q"),
                muted(" quit"),
            ]
        };
        let note = if self.note.is_empty() {
            ui::text(muted("Connected")).key("note")
        } else if self.note_error {
            ui::text(ui::span(self.note.clone()).style("error")).key("note")
        } else {
            ui::text(ui::span(self.note.clone()).style("muted")).key("note")
        };
        ui::row()
            .key("legend")
            .justify("between")
            .align("center")
            .child(ui::text(keys).key("keys"))
            .child(note)
    }
}

fn next_repeat_mode(cur: RepeatMode) -> RepeatMode {
    match cur {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    }
}

fn send_sync(
    rt: &tokio::runtime::Runtime,
    socket_path: &Path,
    spawn_ctx: &SpawnContext,
    req: &DaemonRequest,
) -> Result<(PlaybackSnapshot, Option<Vec<QueueEntry>>), String> {
    let resp = rt
        .block_on(send_request(socket_path, spawn_ctx, req))
        .map_err(|e| e.to_string())?;
    match resp {
        DaemonResponse::Ok { snapshot, queue } => Ok((*snapshot, queue)),
        DaemonResponse::Err { message } => Err(message),
    }
}

/// Launches the fullscreen TSP `clio player` surface. Outside Tern (or `TERN_TSP=0`),
/// prints a clean plain-text rendering of the player state and library summary.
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

    let mut app = PlayerApp::new(initial_query);
    app.reload_library(&store, loaded.config.import.auto_apply_threshold);

    match send_sync(
        &rt,
        &loaded.paths.socket_path,
        spawn_ctx,
        &DaemonRequest::QueueList,
    ) {
        Ok((snap, queue)) => app.sync_queue(snap, queue),
        Err(msg) => app.set_note(msg, true),
    }

    let Some(mut session) = Session::<PlayerMsg>::connect(Options::new().app("clio-player"))
        .map_err(|e| e.to_string())?
    else {
        print!("{}", app.view(unix_now_ms(), true).plain(100));
        return Ok(());
    };

    let sf = session
        .open(SurfaceOptions::screen().title("Clio").font(Font::Sans))
        .map_err(|e| e.to_string())?;
    session
        .render(sf, app.view(unix_now_ms(), false))
        .map_err(|e| e.to_string())?;

    // Background subscriber wakes `session.next` immediately on daemon state/queue changes.
    let (ev_tx, ev_rx) = mpsc::channel::<DaemonEvent>();
    let waker = session.waker();
    let sub_sock = loaded.paths.socket_path.clone();
    let sub_ctx = spawn_ctx.clone();
    std::thread::spawn(move || {
        let Ok(sub_rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let _ = sub_rt.block_on(subscribe_events(&sub_sock, &sub_ctx, |ev| {
            if ev_tx.send(ev).is_err() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "player closed",
                ));
            }
            if let Some(w) = &waker {
                w.wake();
            }
            Ok(())
        }));
    });

    loop {
        // Drain any live daemon events before waiting.
        let mut need_queue_refresh = false;
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                DaemonEvent::State { snapshot } => {
                    app.sync_queue(*snapshot, None);
                }
                DaemonEvent::QueueChanged { .. } => {
                    need_queue_refresh = true;
                }
                DaemonEvent::Error { message } => {
                    app.set_note(message, true);
                }
            }
        }
        if need_queue_refresh
            && let Ok((snap, queue)) = send_sync(
                &rt,
                &loaded.paths.socket_path,
                spawn_ctx,
                &DaemonRequest::QueueList,
            )
        {
            app.sync_queue(snap, queue);
        }

        session
            .render(sf, app.view(unix_now_ms(), false))
            .map_err(|e| e.to_string())?;

        let timeout = if app.snapshot.state == PlaybackStatusKind::Playing {
            Some(Duration::from_millis(500))
        } else {
            None
        };

        let Some(input) = session.next(timeout).map_err(|e| e.to_string())? else {
            continue;
        };

        let action: Option<PlayerMsg> = match input {
            Input::Msg(msg, _) => Some(msg),
            Input::Key(key) => {
                if app.confirm_clear {
                    if key.is("escape") {
                        Some(PlayerMsg::CancelClearQueue)
                    } else if key.is("enter") {
                        Some(PlayerMsg::ConfirmClearQueue)
                    } else if key.is("ctrl+c") {
                        Some(PlayerMsg::Quit)
                    } else {
                        None
                    }
                } else if app.search_focused {
                    if key.is("escape") {
                        app.search_focused = false;
                        let _ = session.focus(sf, None);
                        None
                    } else if key.is("ctrl+c") {
                        Some(PlayerMsg::Quit)
                    } else if key.is("enter") {
                        app.search_focused = false;
                        let _ = session.focus(sf, None);
                        app.reload_library(&store, loaded.config.import.auto_apply_threshold);
                        None
                    } else {
                        match key.name.as_str() {
                            "backspace" => app.backspace_search(),
                            "delete" => app.delete_search(),
                            "left" => app.query_cursor = app.query_cursor.saturating_sub(1),
                            "right" => {
                                app.query_cursor =
                                    (app.query_cursor + 1).min(app.query_text.chars().count())
                            }
                            "home" => app.query_cursor = 0,
                            "end" => app.query_cursor = app.query_text.chars().count(),
                            "paste" => {
                                app.insert_search(key.text.as_deref().unwrap_or_default());
                            }
                            _ => {
                                if let Some(t) = key.typed() {
                                    app.insert_search(t);
                                }
                            }
                        }
                        None
                    }
                } else if key.is("q") || key.is("ctrl+c") {
                    Some(PlayerMsg::Quit)
                } else if key.is("escape") {
                    if !app.applied_query.is_empty() {
                        Some(PlayerMsg::ClearSearch)
                    } else {
                        Some(PlayerMsg::Quit)
                    }
                } else if key.is("/") && !matches!(app.tab, PlayerTab::Queue) {
                    Some(PlayerMsg::FocusSearch)
                } else if key.is("tab") {
                    Some(PlayerMsg::Tab(app.tab.turn(false).id().to_string()))
                } else if key.is("shift+tab") {
                    Some(PlayerMsg::Tab(app.tab.turn(true).id().to_string()))
                } else if key.is("j") || key.is("down") {
                    app.move_selection(1, &store);
                    None
                } else if key.is("k") || key.is("up") {
                    app.move_selection(-1, &store);
                    None
                } else if key.is("enter") {
                    Some(PlayerMsg::PlaySelected)
                } else if key.is("a") {
                    Some(PlayerMsg::AppendSelected)
                } else if key.is("N") {
                    Some(PlayerMsg::PlayNextSelected)
                } else if key.is("space") {
                    Some(PlayerMsg::PlayPause)
                } else if key.is("n") {
                    Some(PlayerMsg::Next)
                } else if key.is("b") {
                    Some(PlayerMsg::Prev)
                } else if key.is("[") {
                    Some(PlayerMsg::SeekRelative(-10_000))
                } else if key.is("]") {
                    Some(PlayerMsg::SeekRelative(10_000))
                } else if key.is("-") {
                    Some(PlayerMsg::VolumeStep(-0.05))
                } else if key.is("+") || key.is("=") {
                    Some(PlayerMsg::VolumeStep(0.05))
                } else if key.is("s") {
                    Some(PlayerMsg::Shuffle)
                } else if key.is("r") {
                    Some(PlayerMsg::CycleRepeat)
                } else if key.is("c") && matches!(app.tab, PlayerTab::Queue) {
                    Some(PlayerMsg::AskClearQueue)
                } else if key.is("R") {
                    Some(PlayerMsg::Refresh)
                } else {
                    None
                }
            }
            Input::Event(_) | Input::Clipboard(_) => None,
        };

        let Some(msg) = action else {
            continue;
        };

        match msg {
            PlayerMsg::Quit => break,
            PlayerMsg::Tab(id) => {
                if let Some(t) = PlayerTab::from_id(&id) {
                    app.tab = t;
                    if matches!(t, PlayerTab::Queue) && app.search_focused {
                        app.search_focused = false;
                        let _ = session.focus(sf, None);
                    }
                }
            }
            PlayerMsg::SelectRelease(id) => {
                app.selected_release_id = Some(id);
                app.refresh_details(&store);
            }
            PlayerMsg::SelectTrack(id) => {
                app.selected_track_id = Some(id);
                app.refresh_details(&store);
            }
            PlayerMsg::SelectQueue(idx) => {
                if idx < app.queue.len() {
                    app.selected_queue_index = Some(idx);
                }
            }
            PlayerMsg::FocusSearch => {
                if !matches!(app.tab, PlayerTab::Queue) {
                    app.search_focused = true;
                    let _ = session.focus(sf, Some(SEARCH_INPUT_ID));
                }
            }
            PlayerMsg::ClearSearch => {
                app.query_text.clear();
                app.query_cursor = 0;
                app.search_focused = false;
                let _ = session.focus(sf, None);
                app.reload_library(&store, loaded.config.import.auto_apply_threshold);
            }
            PlayerMsg::Refresh => {
                app.reload_library(&store, loaded.config.import.auto_apply_threshold);
                if let Ok((snap, queue)) = send_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::QueueList,
                ) {
                    app.sync_queue(snap, queue);
                    app.set_note("Refreshed library and queue.", false);
                }
            }
            PlayerMsg::PlaySelected => {
                let req = match app.tab {
                    PlayerTab::Releases => {
                        app.selected_release_id
                            .map(|id| DaemonRequest::PlayRelease {
                                release_id: id,
                                append: false,
                                next: false,
                                shuffle: false,
                            })
                    }
                    PlayerTab::Tracks => app.selected_track_id.map(|id| DaemonRequest::PlayTrack {
                        track_id: id,
                        append: false,
                        next: false,
                        shuffle: false,
                    }),
                    PlayerTab::Queue => app
                        .selected_queue_index
                        .map(|index| DaemonRequest::PlayIndex { index }),
                };
                if let Some(req) = req {
                    dispatch_and_sync(&rt, &loaded.paths.socket_path, spawn_ctx, &req, &mut app);
                }
            }
            PlayerMsg::AppendSelected => {
                let req = match app.tab {
                    PlayerTab::Releases => {
                        app.selected_release_id
                            .map(|id| DaemonRequest::PlayRelease {
                                release_id: id,
                                append: true,
                                next: false,
                                shuffle: false,
                            })
                    }
                    PlayerTab::Tracks => app.selected_track_id.map(|id| DaemonRequest::PlayTrack {
                        track_id: id,
                        append: true,
                        next: false,
                        shuffle: false,
                    }),
                    PlayerTab::Queue => None,
                };
                if let Some(req) = req {
                    dispatch_and_sync(&rt, &loaded.paths.socket_path, spawn_ctx, &req, &mut app);
                }
            }
            PlayerMsg::PlayNextSelected => {
                let req = match app.tab {
                    PlayerTab::Releases => {
                        app.selected_release_id
                            .map(|id| DaemonRequest::PlayRelease {
                                release_id: id,
                                append: false,
                                next: true,
                                shuffle: false,
                            })
                    }
                    PlayerTab::Tracks => app.selected_track_id.map(|id| DaemonRequest::PlayTrack {
                        track_id: id,
                        append: false,
                        next: true,
                        shuffle: false,
                    }),
                    PlayerTab::Queue => None,
                };
                if let Some(req) = req {
                    dispatch_and_sync(&rt, &loaded.paths.socket_path, spawn_ctx, &req, &mut app);
                }
            }
            PlayerMsg::PlayPause => {
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::Pause,
                    &mut app,
                );
            }
            PlayerMsg::Stop => {
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::Stop,
                    &mut app,
                );
            }
            PlayerMsg::Next => {
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::Next,
                    &mut app,
                );
            }
            PlayerMsg::Prev => {
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::Prev,
                    &mut app,
                );
            }
            PlayerMsg::SeekRelative(delta_ms) => {
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::SeekRelative { delta_ms },
                    &mut app,
                );
            }
            PlayerMsg::VolumeStep(delta) => {
                let vol = (app.snapshot.volume + delta).clamp(0.0, 1.0);
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::SetVolume { volume: vol },
                    &mut app,
                );
            }
            PlayerMsg::Shuffle => {
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::Shuffle,
                    &mut app,
                );
            }
            PlayerMsg::CycleRepeat => {
                let mode = next_repeat_mode(app.snapshot.repeat);
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::SetRepeat { mode },
                    &mut app,
                );
            }
            PlayerMsg::AskClearQueue => {
                if !app.queue.is_empty() {
                    app.confirm_clear = true;
                }
            }
            PlayerMsg::CancelClearQueue => {
                app.confirm_clear = false;
            }
            PlayerMsg::ConfirmClearQueue => {
                app.confirm_clear = false;
                dispatch_and_sync(
                    &rt,
                    &loaded.paths.socket_path,
                    spawn_ctx,
                    &DaemonRequest::ClearQueue,
                    &mut app,
                );
            }
        }
    }

    session.close().map_err(|e| e.to_string())
}

fn dispatch_and_sync(
    rt: &tokio::runtime::Runtime,
    socket_path: &Path,
    spawn_ctx: &SpawnContext,
    req: &DaemonRequest,
    app: &mut PlayerApp,
) {
    match send_sync(rt, socket_path, spawn_ctx, req) {
        Ok((snap, queue)) => {
            app.sync_queue(snap, queue);
            if matches!(
                req,
                DaemonRequest::PlayRelease { .. }
                    | DaemonRequest::PlayTrack { .. }
                    | DaemonRequest::PlayQuery { .. }
                    | DaemonRequest::Shuffle
                    | DaemonRequest::ClearQueue
            ) && let Ok((s2, q2)) =
                send_sync(rt, socket_path, spawn_ctx, &DaemonRequest::QueueList)
            {
                app.sync_queue(s2, q2);
            }
            app.note_error = false;
        }
        Err(msg) => app.set_note(msg, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Idiom, Provenance, ProvenanceSource};
    use std::collections::BTreeMap;

    #[test]
    fn player_views_reconcile_across_all_tabs_and_confirm_strip() {
        let mut app = PlayerApp::new("idiom:score".to_string());
        app.releases = vec![ReleaseRow {
            id: 1,
            title: "Tyranny".to_string(),
            album_artist: "Justin Bell".to_string(),
            year: Some(2016),
            idiom: Idiom::Score,
            track_count: 1,
            total_length_ms: 142_000,
            formats: vec!["flac".to_string()],
            label: Some("Paradox".to_string()),
            missing_tracks: 0,
        }];
        app.selected_release_id = Some(1);
        app.selected_release_detail = Some(ReleaseDetail {
            id: 1,
            title: "Tyranny".to_string(),
            album_artist: "Justin Bell".to_string(),
            year: Some(2016),
            original_year: None,
            idiom: Idiom::Score,
            label: Some("Paradox".to_string()),
            catalog_number: None,
            mb_release_id: None,
            mb_release_group_id: None,
            art_path: None,
            provenance: Provenance {
                source: ProvenanceSource::Local,
                confidence: None,
            },
            attrs: BTreeMap::from([("soundtrack".to_string(), "game".to_string())]),
            tracks: Vec::new(),
        });
        app.tracks = vec![TrackRow {
            id: 10,
            release_id: 1,
            rel_path: "Soundtracks/Games/T/Tyranny/01 Terratus.flac".to_string(),
            title: "Terratus".to_string(),
            artist: "Justin Bell".to_string(),
            album_artist: "Justin Bell".to_string(),
            album: "Tyranny".to_string(),
            idiom: Idiom::Score,
            year: Some(2016),
            disc_number: Some(1),
            track_number: Some(1),
            length_ms: 142_000,
            format: "flac".to_string(),
            lossless: true,
            missing: false,
        }];
        app.selected_track_id = Some(10);
        let entry = QueueEntry {
            track_id: 10,
            release_id: 1,
            work_id: None,
            rel_path: "Soundtracks/Games/T/Tyranny/01 Terratus.flac".to_string(),
            title: "Terratus".to_string(),
            artist: "Justin Bell".to_string(),
            album_artist: "Justin Bell".to_string(),
            album: "Tyranny".to_string(),
            idiom: Idiom::Score,
            disc_number: Some(1),
            track_number: Some(1),
            length_ms: 142_000,
            format: "flac".to_string(),
            art_path: None,
        };
        app.sync_queue(
            PlaybackSnapshot {
                state: PlaybackStatusKind::Playing,
                current: Some(entry.clone()),
                cursor: Some(0),
                queue_len: 1,
                position_ms: 35_000,
                anchor_unix_ms: 100_000,
                volume: 0.85,
                repeat: RepeatMode::All,
                backend: "null".to_string(),
            },
            Some(vec![entry]),
        );

        for tab in PlayerTab::ALL {
            app.tab = tab;
            let v_tsp = app.view(105_000, false);
            assert!(
                tern_sdk::reconcile::Doc::from_view(v_tsp.clone()).is_ok(),
                "tab {tab:?} failed reconcile"
            );
            let v_plain = app.view(105_000, true);
            assert!(tern_sdk::reconcile::Doc::from_view(v_plain.clone()).is_ok());
            let txt = v_plain.plain(100);
            assert!(txt.contains("Terratus"));
        }

        app.tab = PlayerTab::Queue;
        app.confirm_clear = true;
        let v_confirm = app.view(105_000, false);
        assert!(tern_sdk::reconcile::Doc::from_view(v_confirm).is_ok());
    }
}
