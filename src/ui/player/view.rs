//! The player surface as a view: pure functions of the app state.
//!
//! Wide panes get stats, a table beside the selected item's card and the full dock; panes under
//! [`NARROW_COLS`](super::NARROW_COLS) stack the card above the table and compact the dock. A table
//! under [`TIGHT_COLS`](super::TIGHT_COLS) folds the artist into the title and keeps one number.
//! Keycaps show only where the key is the point (the transport toggle and the selected item's
//! primary button); every other button carries its key in a tooltip, and a narrow pane shows no
//! keys at all.

use super::app::{Connection, LIST_LIMIT, Phase, PlayerApp, ToastKind};
use super::{
    Act, PlayerMsg, PlayerTab, QueueKey, Seek, SortState, Target, Volume, plural, thousands,
};
use crate::daemon::PlaybackStatusKind;
use crate::model::{CreditRole, Idiom, ProvenanceSource};
use crate::store::SortBy;
use crate::ui::{format_duration, format_specs, format_track_num, mono_span, truncate_middle};
use std::collections::{HashMap, HashSet};
use tern_sdk::ui::{
    self, Bound, ButtonSize, Column, Extent, MenuEntry, MenuItem, Node, SelectOption, Sort,
    StatItem, TableRow, TextAlign, TextCell, Tone, View,
};
use tern_sdk::wire::Action;
use tern_sdk::{nodes, spans};

/// What the stock look cannot give: the seek slider's own value would repeat the elapsed clock
/// beside it, so that text is hidden. At a phone's width the thumb and the dock's buttons grow to
/// a touchable size, and the stacked card stays at the top as the list scrolls under it, so the
/// selection's actions are in reach wherever in the list it was made.
pub const STYLE: &str = "\
.sf-slider[data-role='seek'] .sf-slider-value { display: none }
.sf-menu[data-role='more'] { align-self: center }
@media (max-width: 600px) {
  .sf-slider[data-role='seek'] .sf-slider-thumb { width: 24px; height: 24px; margin: -5px 0 0 -5px }
  [data-role='transport'] .sf-button, [data-role='more'] .sf-button { min-width: 40px; height: 40px }
  .sf-card[data-role='detail-top'] { position: sticky; top: 0; z-index: 2; background: var(--card) }
  .sf-card[data-role='detail-top'] > .sf-card-body > .sf { content-visibility: visible !important }
}";

/// Releases-table columns that sort, and the store ordering each stands for.
const RELEASE_SORTS: [(&str, SortBy); 4] = [
    ("title", SortBy::Title),
    ("artist", SortBy::Artist),
    ("year", SortBy::Year),
    ("length", SortBy::Length),
];
/// The same for the tracks table.
const TRACK_SORTS: [(&str, SortBy); 4] = [
    ("title", SortBy::Title),
    ("artist", SortBy::Artist),
    ("album", SortBy::Album),
    ("length", SortBy::Length),
];
const IDIOMS: [Idiom; 7] = [
    Idiom::Album,
    Idiom::Classical,
    Idiom::Score,
    Idiom::Compilation,
    Idiom::Live,
    Idiom::Single,
    Idiom::Spoken,
];

fn sorts(tab: PlayerTab) -> &'static [(&'static str, SortBy)] {
    match tab {
        PlayerTab::Releases => &RELEASE_SORTS,
        PlayerTab::Tracks => &TRACK_SORTS,
        PlayerTab::Queue => &[],
    }
}

/// The `sort` a table draws for the order it is in; none for the library's own order.
fn sort_prop(tab: PlayerTab, state: SortState) -> Option<Sort> {
    let col = sorts(tab).iter().find(|(_, by)| *by == state.by)?.0;
    Some(if state.desc {
        Sort::desc(col)
    } else {
        Sort::asc(col)
    })
}

/// A header click: `{col, dir}` becomes the order it asks for.
fn sort_click(tab: PlayerTab, action: &Action) -> PlayerMsg {
    let value = action.value.as_ref();
    let col = value.and_then(|v| v.get("col")).and_then(|c| c.as_str());
    let desc = value.and_then(|v| v.get("dir")).and_then(|d| d.as_str()) == Some("desc");
    sorts(tab)
        .iter()
        .find(|(id, _)| Some(*id) == col)
        .map_or(PlayerMsg::Noop, |(_, by)| {
            PlayerMsg::Sort(tab, SortState { by: *by, desc })
        })
}

/// A row menu pick: the action on the row it came from.
fn row_action(act: Act) -> impl Fn(&Action) -> PlayerMsg + Send + Sync + 'static {
    move |action| {
        action
            .item
            .as_deref()
            .and_then(Target::from_row_id)
            .map_or(PlayerMsg::Noop, |target| PlayerMsg::Act(act, target))
    }
}

fn activate_row(id: &str) -> PlayerMsg {
    Target::from_row_id(id).map_or(PlayerMsg::Noop, |target| PlayerMsg::Act(Act::Play, target))
}

/// A button's tooltip: its label and, off a narrow pane, the key that does the same.
fn hint(narrow: bool, label: &str, key: &str) -> String {
    if narrow {
        label.to_string()
    } else {
        format!("{label} ({key})")
    }
}

/// Cells cut a long title; this keeps the whole one in a tooltip.
fn cell(text: &str) -> TextCell {
    let cell = TextCell::new(text.to_string());
    if text.chars().count() > 40 {
        cell.title(text.to_string())
    } else {
        cell
    }
}

/// The one cell a tight table keeps for a name: the title, then who it is by.
fn named_cell(title: &str, by: &str) -> TextCell {
    let cell = TextCell::new(vec![ui::span(title), muted(format!("  {by}"))]);
    if title.chars().count() + by.chars().count() > 32 {
        cell.title(format!("{title} · {by}"))
    } else {
        cell
    }
}

fn title_case(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn muted(text: impl Into<String>) -> ui::Span {
    ui::span(text).style("muted")
}

impl PlayerApp {
    pub fn view(&self, now_ms: u64, plain: bool) -> View<PlayerMsg> {
        let narrow = self.narrow();
        let loading = self.library.phase == Phase::Loading;

        let mut main: Vec<Node<PlayerMsg>> = vec![self.head_row(narrow).into()];
        if !narrow {
            main.push(if loading {
                ui::skeleton()
                    .key("stats")
                    .shape("card")
                    .tiles(3_u32)
                    .into()
            } else {
                self.stats_strip(now_ms).into()
            });
        }
        main.push(self.nav_tabs().into());
        main.extend(self.toolbar(narrow));
        main.push(self.content(plain, narrow));

        let mut view = View::new()
            .main(ui::col().gap("md").children(main))
            .dock(self.dock(now_ms, narrow));

        let mut layer: Vec<Node<PlayerMsg>> = Vec::new();
        if let Some(toast) = &self.toast {
            let node = ui::toast(toast.text.clone()).key(format!("toast{}", toast.seq));
            layer.push(match toast.kind {
                ToastKind::Done => node.into(),
                ToastKind::Error => node.tone(Tone::Error).into(),
            });
        }
        if self.keys_open {
            layer.push(Self::keys_sheet().into());
        }
        if !layer.is_empty() {
            view = view.layer(ui::col().children(layer));
        }
        view
    }

    // ---- head, stats, tabs ------------------------------------------------------------------

    fn head_row(&self, narrow: bool) -> ui::Row<PlayerMsg> {
        let (state_label, state_tone) = match &self.connection {
            Connection::Connecting => ("Connecting…", Tone::Muted),
            Connection::Offline(_) => ("Offline", Tone::Error),
            Connection::Live => match self.snapshot.state {
                PlaybackStatusKind::Playing => ("Playing", Tone::Accent),
                PlaybackStatusKind::Paused => ("Paused", Tone::Neutral),
                PlaybackStatusKind::Stopped => ("Stopped", Tone::Muted),
            },
        };
        let refresh = ui::button(if narrow { "" } else { "Refresh" })
            .key("refresh")
            .icon("revert")
            .variant("quiet")
            .busy(self.refreshing)
            .title(hint(narrow, "Refresh", "⇧R"))
            .on_click(PlayerMsg::Refresh);
        let mut right = ui::row()
            .key("right")
            .align("center")
            .gap("sm")
            .child(ui::badge(state_label).key("state").tone(state_tone))
            .child(refresh);
        if !narrow {
            right = right.child(
                ui::button("Quit")
                    .key("quit")
                    .variant("quiet")
                    .title("Quit (Q) — playback continues")
                    .on_click(PlayerMsg::Quit),
            );
        }
        ui::row()
            .key("head")
            .justify("between")
            .align("center")
            .child(ui::text(ui::span("Clio").style("title")).key("title"))
            .child(right)
    }

    /// The few numbers that matter: what the library holds, where the queue stands, and how long
    /// it still plays.
    fn stats_strip(&self, now_ms: u64) -> ui::Stats<PlayerMsg> {
        let totals = self.library.totals;
        let hours = totals.length_ms / 3_600_000;
        let library = StatItem::new(
            "Library",
            mono_span(plural(totals.releases, "release", "releases")),
        )
        .sub(format!(
            "{} · {hours} h",
            plural(totals.tracks, "track", "tracks")
        ));

        let queued = self.queue.len();
        let queue = if queued == 0 {
            StatItem::new("Queue", mono_span("Empty")).sub("Play something")
        } else {
            let (value, left) = match self.snapshot.cursor.filter(|&i| i < queued) {
                Some(cursor) => (format!("{} / {queued}", cursor + 1), queued - cursor - 1),
                None => (format!("0 / {queued}"), queued),
            };
            let mut sub = format!("{left} up next");
            if self.snapshot.repeat != crate::player::queue::RepeatMode::Off {
                sub.push_str(&format!(" · repeat {}", self.snapshot.repeat));
            }
            StatItem::new("Queue", mono_span(value)).sub(sub)
        };

        let total_ms: u64 = self.queue.iter().map(|e| e.length_ms).sum();
        let time = if queued == 0 {
            StatItem::new("Time left", mono_span("–")).sub("Queue is empty")
        } else {
            StatItem::new(
                "Time left",
                mono_span(format_duration(self.queue_remaining_ms(now_ms))),
            )
            .sub(format!("of {} queued", format_duration(total_ms)))
        };
        ui::stats([library, queue, time]).key("stats")
    }

    fn nav_tabs(&self) -> ui::Tabs<PlayerMsg> {
        let ready = self.library.phase == Phase::Ready;
        let count = |n: usize, show: bool| {
            if show {
                muted(format!(" {}", thousands(n)))
            } else {
                muted("")
            }
        };
        let matched = self.library.matched;
        ui::tabs()
            .key("nav")
            .active(self.tab.id())
            .tab(
                "releases",
                spans!["Releases", count(matched.releases, ready)],
            )
            .tab("tracks", spans!["Tracks", count(matched.tracks, ready)])
            .tab("queue", spans!["Queue", count(self.queue.len(), true)])
            .on_select(|id| PlayerTab::from_id(id).map_or(PlayerMsg::Noop, PlayerMsg::Tab))
    }

    // ---- toolbars ---------------------------------------------------------------------------

    /// The row above the list: the filter, or the queue's own actions. An empty queue has none.
    fn toolbar(&self, narrow: bool) -> Option<Node<PlayerMsg>> {
        if self.tab == PlayerTab::Queue {
            return (!self.queue.is_empty()).then(|| self.queue_toolbar(narrow).into());
        }
        let mut input = ui::input()
            .key("search")
            .icon("search")
            .text(self.filter.draft())
            .cursor(self.filter.cursor_utf16())
            .placeholder("Filter, e.g. composer:bach year:1990s")
            .clear(true)
            .on_focus(PlayerMsg::FocusFilter)
            .on_action("clear", PlayerMsg::ClearFilter);
        if self.filter.is_editing() {
            input = input.mode("filter");
        }
        let field = ui::field("")
            .key("filter")
            .grow(1.0)
            .basis(0.0)
            .min(Bound::w(Extent::Ch(28.0)))
            .child(input.grow(1.0).basis(0.0));
        let field = match self.filter.error() {
            Some(error) => field.error(error),
            None => field,
        };
        Some(if narrow {
            ui::col()
                .key("toolbar")
                .gap("sm")
                .child(field)
                .child(self.idiom_select())
                .into()
        } else {
            ui::row()
                .key("toolbar")
                .align("start")
                .wrap(true)
                .gap("md")
                .child(field)
                .child(self.idiom_tabs())
                .into()
        })
    }

    fn idiom_tabs(&self) -> ui::Tabs<PlayerMsg> {
        let mut tabs = ui::tabs()
            .key("idiom")
            .variant("segmented")
            .active(self.filter.idiom().map_or("all", |i| i.as_str()))
            .tab("all", "All");
        for idiom in IDIOMS {
            tabs = tabs.tab(idiom.as_str(), title_case(idiom.as_str()));
        }
        tabs.on_select(|id| match id {
            "all" => PlayerMsg::SetIdiom(None),
            other => other
                .parse::<Idiom>()
                .map_or(PlayerMsg::Noop, |i| PlayerMsg::SetIdiom(Some(i))),
        })
    }

    /// The idiom filter where a segmented strip would not fit.
    fn idiom_select(&self) -> ui::Select<PlayerMsg> {
        let mut select = ui::select()
            .key("idiom")
            .label("Idiom")
            .value(self.filter.idiom().map_or("all", |i| i.as_str()))
            .option(SelectOption::new("all", "All"));
        for idiom in IDIOMS {
            select = select.option(SelectOption::new(
                idiom.as_str(),
                title_case(idiom.as_str()),
            ));
        }
        select.on_change(|change| match change.value.as_str() {
            Some("all") => PlayerMsg::SetIdiom(None),
            Some(other) => other
                .parse::<Idiom>()
                .map_or(PlayerMsg::Noop, |i| PlayerMsg::SetIdiom(Some(i))),
            None => PlayerMsg::Noop,
        })
    }

    /// Queue-level actions, off the per-entry card.
    fn queue_toolbar(&self, narrow: bool) -> ui::Row<PlayerMsg> {
        let total_ms: u64 = self.queue.iter().map(|e| e.length_ms).sum();
        let summary = format!(
            "{} · {}",
            plural(self.queue.len(), "track", "tracks"),
            format_duration(total_ms)
        );
        ui::row()
            .key("toolbar")
            .justify("between")
            .align("center")
            .wrap(true)
            .gap("sm")
            .child(ui::text(muted(summary)).key("summary"))
            .child(
                ui::row()
                    .key("actions")
                    .gap("sm")
                    .child(
                        ui::button("Shuffle")
                            .key("shuffle")
                            .icon("swap")
                            .disabled(self.queue.len() < 2)
                            .title(hint(narrow, "Shuffle", "S"))
                            .on_click(PlayerMsg::Shuffle),
                    )
                    .child(
                        ui::button(format!("Repeat: {}", self.snapshot.repeat))
                            .key("repeat")
                            .icon("repeat")
                            .title(hint(narrow, "Repeat", "R"))
                            .on_click(PlayerMsg::CycleRepeat),
                    )
                    .child(
                        ui::button("Clear queue")
                            .key("clear")
                            .variant("danger")
                            .title(hint(narrow, "Clear queue", "C"))
                            .on_click(PlayerMsg::AskClear),
                    ),
            )
    }

    // ---- the body: tables and cards ---------------------------------------------------------

    fn content(&self, plain: bool, narrow: bool) -> Node<PlayerMsg> {
        match &self.library.phase {
            Phase::Loading => ui::skeleton().key("body").shape("rows").rows(12_u32).into(),
            Phase::Failed(reason) => self.library_error_card(reason).into(),
            Phase::Ready => {
                if self.tab != PlayerTab::Queue && self.library.totals.tracks == 0 {
                    return ui::empty("No music in the library yet")
                        .key("body")
                        .icon("folder")
                        .text(spans![
                            "Run ",
                            mono_span("clio scan"),
                            " to index your music folder."
                        ])
                        .into();
                }
                if self.tab == PlayerTab::Queue && self.queue.is_empty() {
                    return self.empty_queue(narrow).into();
                }
                self.body(plain, narrow)
            }
        }
    }

    /// An empty queue says what puts something in it, and takes the user there.
    fn empty_queue(&self, narrow: bool) -> ui::Empty<PlayerMsg> {
        ui::empty("Nothing queued")
            .key("body")
            .icon("list")
            .text("Play a release or a track and it lands here.")
            .child(
                ui::button("Browse releases")
                    .key("browse")
                    .size(Self::button_size(narrow))
                    .on_click(PlayerMsg::Tab(PlayerTab::Releases)),
            )
    }

    fn body(&self, plain: bool, narrow: bool) -> Node<PlayerMsg> {
        let tight = self.tight();
        let (table, card): (Node<PlayerMsg>, Option<ui::Card<PlayerMsg>>) = match self.tab {
            PlayerTab::Releases => (self.releases_table(tight).into(), self.release_card(narrow)),
            PlayerTab::Tracks => (self.tracks_table(tight).into(), self.track_card(narrow)),
            PlayerTab::Queue => (self.queue_table(tight).into(), self.queue_card(narrow)),
        };
        let mut list = ui::col()
            .key("list")
            .gap("sm")
            .grow(1.0)
            .basis(0.0)
            .child(table);
        if let Some(pager) = self.pager() {
            list = list.child(pager);
        }

        if narrow {
            // The card goes above the table and stays at the top of the pane, so the selection's
            // actions are in reach however far down the list it was made.
            let mut parts: Vec<Node<PlayerMsg>> = Vec::new();
            if let Some(card) = card {
                parts.push(card.key("detail").role("detail-top").into());
            }
            parts.push(list.into());
            ui::col()
                .key(self.tab.id())
                .gap("md")
                .children(parts)
                .into()
        } else {
            let mut parts: Vec<Node<PlayerMsg>> = nodes![list];
            if let Some(card) = card {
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
    }

    /// "Show 500 more · 612 left" under a list that has more rows than it loaded.
    fn pager(&self) -> Option<ui::Pager<PlayerMsg>> {
        let (loaded, total, noun) = match self.tab {
            PlayerTab::Releases => (
                self.library.releases.len(),
                self.library.matched.releases,
                "releases",
            ),
            PlayerTab::Tracks => (
                self.library.tracks.len(),
                self.library.matched.tracks,
                "tracks",
            ),
            PlayerTab::Queue => return None,
        };
        (loaded < total).then(|| {
            ui::pager()
                .key("more")
                .variant("more")
                .page(loaded.div_ceil(LIST_LIMIT) as u64)
                .size(LIST_LIMIT as u64)
                .total(total as u64)
                .label(noun)
                .loading(self.loading_more)
                .on_action("more", PlayerMsg::More)
        })
    }

    fn playing_dot(&self) -> Tone {
        match self.snapshot.state {
            PlaybackStatusKind::Playing => Tone::Accent,
            PlaybackStatusKind::Paused => Tone::Neutral,
            PlaybackStatusKind::Stopped => Tone::Muted,
        }
    }

    /// A tight table keeps the name (with who it is by) and one number; the selected item's card has
    /// the rest.
    fn releases_table(&self, tight: bool) -> ui::Table<PlayerMsg> {
        let year = |priority: f64| {
            Column::new("year", "Year")
                .align(TextAlign::End)
                .mono(true)
                .priority(priority)
                .sortable(true)
        };
        let title = Column::new("title", "Release")
            .grow(1.0)
            .priority(6.0)
            .sortable(true);
        let mut table = ui::table()
            .key("releases_table")
            .selectable(true)
            .empty("No releases match the filter.");
        table = if tight {
            table.col(title).col(year(1.0))
        } else {
            table
                .col(title)
                .col(
                    Column::new("artist", "Artist")
                        .grow(0.5)
                        .priority(5.0)
                        .sortable(true),
                )
                .col(year(4.0))
                .col(Column::new("idiom", "Idiom").priority(2.0))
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
                        .priority(4.0)
                        .sortable(true),
                )
        };
        table = table
            .on_select(|id| match Target::from_row_id(id) {
                Some(Target::Release(id)) => PlayerMsg::SelectRelease(id),
                _ => PlayerMsg::Noop,
            })
            .on_activate(activate_row)
            .on_action_with("sort", |a| sort_click(PlayerTab::Releases, a))
            .on_action_with("play", row_action(Act::Play))
            .on_action_with("play-next", row_action(Act::PlayNext))
            .on_action_with("append", row_action(Act::Append));
        if let Some(sort) = sort_prop(PlayerTab::Releases, self.library.release_sort) {
            table = table.sort(sort);
        }
        if let Some(id) = self.library.sel_release {
            table = table.selected(format!("r{id}"));
        }

        let playing_release = self.snapshot.current.as_ref().map(|c| c.release_id);
        for rel in &self.library.releases {
            let mut title = if tight {
                named_cell(&rel.title, &rel.album_artist)
            } else {
                cell(&rel.title)
            };
            if playing_release == Some(rel.id) {
                title = title.dot(self.playing_dot());
            }
            let year = rel.year.map(|y| y.to_string()).unwrap_or_default();
            let row = TableRow::new(format!("r{}", rel.id))
                .menu("play")
                .menu("play-next")
                .menu("append")
                .cell("title", title)
                .cell("year", year);
            table = table.row(if tight {
                row
            } else {
                row.cell("artist", rel.album_artist.clone())
                    .cell("idiom", muted(rel.idiom.as_str()))
                    .cell("tracks", rel.track_count.to_string())
                    .cell("length", format_duration(rel.total_length_ms))
            });
        }
        table
    }

    fn tracks_table(&self, tight: bool) -> ui::Table<PlayerMsg> {
        let length = |priority: f64| {
            Column::new("length", "Length")
                .align(TextAlign::End)
                .mono(true)
                .priority(priority)
                .sortable(true)
        };
        let title = Column::new("title", "Title")
            .grow(1.0)
            .priority(6.0)
            .sortable(true);
        let mut table = ui::table()
            .key("tracks_table")
            .selectable(true)
            .empty("No tracks match the filter.");
        table = if tight {
            table.col(title).col(length(1.0))
        } else {
            table
                .col(
                    Column::new("num", "#")
                        .align(TextAlign::End)
                        .mono(true)
                        .priority(3.0),
                )
                .col(title)
                .col(
                    Column::new("artist", "Artist")
                        .grow(0.5)
                        .priority(5.0)
                        .sortable(true),
                )
                .col(
                    Column::new("album", "Release")
                        .grow(0.5)
                        .priority(4.0)
                        .sortable(true),
                )
                .col(length(4.0))
                .col(Column::new("fmt", "Format").mono(true).priority(2.0))
        };
        table = table
            .on_select(|id| match Target::from_row_id(id) {
                Some(Target::Track(id)) => PlayerMsg::SelectTrack(id),
                _ => PlayerMsg::Noop,
            })
            .on_activate(activate_row)
            .on_action_with("sort", |a| sort_click(PlayerTab::Tracks, a))
            .on_action_with("play", row_action(Act::Play))
            .on_action_with("play-next", row_action(Act::PlayNext))
            .on_action_with("append", row_action(Act::Append));
        if let Some(sort) = sort_prop(PlayerTab::Tracks, self.library.track_sort) {
            table = table.sort(sort);
        }
        if let Some(id) = self.library.sel_track {
            table = table.selected(format!("t{id}"));
        }

        let playing_track = self.snapshot.current.as_ref().map(|c| c.track_id);
        for tr in &self.library.tracks {
            let mut title = if tight {
                named_cell(&tr.title, &tr.artist)
            } else {
                cell(&tr.title)
            };
            if playing_track == Some(tr.id) {
                title = title.dot(self.playing_dot());
            }
            let row = TableRow::new(format!("t{}", tr.id))
                .menu("play")
                .menu("play-next")
                .menu("append")
                .cell("title", title)
                .cell("length", format_duration(tr.length_ms));
            table = table.row(if tight {
                row
            } else {
                row.cell("num", format_track_num(tr.disc_number, tr.track_number))
                    .cell("artist", tr.artist.clone())
                    .cell("album", tr.album.clone())
                    .cell("fmt", tr.format.to_ascii_uppercase())
            });
        }
        table
    }

    fn queue_table(&self, tight: bool) -> ui::Table<PlayerMsg> {
        let length = |priority: f64| {
            Column::new("length", "Length")
                .align(TextAlign::End)
                .mono(true)
                .priority(priority)
        };
        let title = Column::new("title", "Track").grow(1.0).priority(6.0);
        let mut table = ui::table()
            .key("queue_table")
            .selectable(true)
            .empty("Nothing queued. Play a release or a track to start.");
        table = if tight {
            table.col(title).col(length(1.0))
        } else {
            table
                .col(
                    Column::new("pos", "#")
                        .align(TextAlign::End)
                        .mono(true)
                        .priority(4.0),
                )
                .col(title)
                .col(Column::new("artist", "Artist").grow(0.5).priority(5.0))
                .col(Column::new("album", "Release").grow(0.5).priority(4.0))
                .col(length(4.0))
        };
        table = table
            .on_select(|id| {
                QueueKey::from_row_id(id).map_or(PlayerMsg::Noop, PlayerMsg::SelectQueue)
            })
            .on_activate(activate_row)
            .on_action_with("jump", row_action(Act::Play))
            .on_action_with("remove", row_action(Act::Remove))
            .on_action_with("move-up", row_action(Act::MoveUp))
            .on_action_with("move-down", row_action(Act::MoveDown))
            .on_action_with("play-next", row_action(Act::PlayNext));
        if let Some(key) = self.queue_sel {
            table = table.selected(key.row_id());
        }

        let mut seen: HashMap<i64, usize> = HashMap::new();
        for (idx, entry) in self.queue.iter().enumerate() {
            let occurrence = seen.entry(entry.track_id).or_insert(0);
            let key = QueueKey {
                track_id: entry.track_id,
                occurrence: *occurrence,
            };
            *occurrence += 1;
            let mut title = if tight {
                named_cell(&entry.title, &entry.artist)
            } else {
                cell(&entry.title)
            };
            if self.snapshot.cursor == Some(idx) {
                title = title.dot(self.playing_dot());
            }
            let row = TableRow::new(key.row_id())
                .menu("jump")
                .menu("remove")
                .menu("move-up")
                .menu("move-down")
                .menu("play-next")
                .cell("title", title)
                .cell("length", format_duration(entry.length_ms));
            table = table.row(if tight {
                row
            } else {
                row.cell("pos", (idx + 1).to_string())
                    .cell("artist", entry.artist.clone())
                    .cell("album", entry.album.clone())
            });
        }
        table
    }

    // ---- detail cards -----------------------------------------------------------------------

    fn button_size(narrow: bool) -> ButtonSize {
        if narrow {
            ButtonSize::Md
        } else {
            ButtonSize::Sm
        }
    }

    /// The card's primary action. It carries the Enter keycap only while Enter does it, and never
    /// on a narrow pane.
    fn primary_button(&self, target: Target, narrow: bool) -> ui::Button<PlayerMsg> {
        let label = match target {
            Target::Queue(_) => "Jump",
            _ => "Play",
        };
        let button = ui::button(label)
            .key("play")
            .icon("play")
            .variant("primary")
            .size(Self::button_size(narrow))
            .on_click(PlayerMsg::Act(Act::Play, target));
        if !narrow && self.keys_are_free() {
            button.keys(["enter"])
        } else {
            button
        }
    }

    /// Whether the keys do their usual things: no strip, sheet or field has taken them.
    fn keys_are_free(&self) -> bool {
        !self.confirm_clear && !self.keys_open && !self.filter.is_editing()
    }

    fn placement_buttons(&self, target: Target, narrow: bool) -> ui::Row<PlayerMsg> {
        let size = || Self::button_size(narrow);
        ui::row()
            .key("actions")
            .gap(if narrow { "sm" } else { "xs" })
            .wrap(true)
            .child(
                ui::button("Play next")
                    .key("next")
                    .size(size())
                    .title(hint(narrow, "Play next", "⇧N"))
                    .on_click(PlayerMsg::Act(Act::PlayNext, target)),
            )
            .child(
                ui::button("Append")
                    .key("append")
                    .size(size())
                    .title(hint(narrow, "Append", "A"))
                    .on_click(PlayerMsg::Act(Act::Append, target)),
            )
    }

    fn release_card(&self, narrow: bool) -> Option<ui::Card<PlayerMsg>> {
        let rel = self.library.release_detail.as_ref()?;
        let target = Target::Release(rel.id);
        let meta = match rel.year {
            Some(year) => format!("{} · {year}", rel.album_artist),
            None => rel.album_artist.clone(),
        };
        let card = ui::card()
            .head(rel.title.clone())
            .meta(meta)
            .end(self.primary_button(target, narrow));
        if narrow {
            return Some(card.child(self.placement_buttons(target, narrow)));
        }

        let total_ms: u64 = rel.tracks.iter().map(|t| t.length_ms).sum();
        let mut kv = ui::kv().item("Idiom", rel.idiom.as_str()).item(
            "Tracks",
            mono_span(format!(
                "{} · {}",
                rel.tracks.len(),
                format_duration(total_ms)
            )),
        );
        if let Some(label) = &rel.label {
            kv = kv.item("Label", label.clone());
        }
        if rel.provenance.source != ProvenanceSource::Local {
            kv = kv.item("Source", rel.provenance.source.as_str());
        }
        if !rel.attrs.is_empty() {
            let attrs = rel
                .attrs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            kv = kv.item("Attributes", mono_span(attrs));
        }

        let mut summary = ui::row().key("summary").gap("md").align("start");
        if let Some(blob) = rel
            .art_path
            .as_deref()
            .and_then(|art| self.covers.blob(art))
        {
            summary = summary.child(
                ui::image()
                    .key("cover")
                    .blob(blob)
                    .alt(format!("Cover of {}", rel.title))
                    .w(112.0)
                    .h(112.0),
            );
        }
        summary = summary.child(kv.key("kv").grow(1.0).basis(0.0));

        // The work is worth naming only where it changes: once per work, and only on a release
        // that holds several.
        let works: HashSet<&str> = rel
            .tracks
            .iter()
            .filter_map(|t| t.work.as_deref())
            .collect();
        let mut work_before: Option<&str> = None;
        let mut tracks = ui::list().key("tracks").max_lines(10);
        for tr in &rel.tracks {
            let num = format_track_num(tr.disc_number, tr.track_number);
            let play = PlayerMsg::Act(Act::Play, Target::Track(tr.id));
            let mut item = ui::item(spans![mono_span(format!("{num}  ")), tr.title.clone()])
                .key(format!("t{}", tr.id))
                .value(mono_span(format_duration(tr.length_ms)))
                .title(format!("Play {}", tr.title))
                .on_select({
                    let play = play.clone();
                    move |_| play.clone()
                })
                .on_activate(move |_| play.clone());
            if let Some(work) = tr.work.as_deref()
                && works.len() > 1
                && work_before != Some(work)
            {
                item = item.detail(work);
            }
            work_before = tr.work.as_deref();
            tracks = tracks.child(item);
        }
        Some(
            card.child(summary)
                .child(tracks)
                .child(self.placement_buttons(target, narrow)),
        )
    }

    fn track_card(&self, narrow: bool) -> Option<ui::Card<PlayerMsg>> {
        let tr = self.library.track_detail.as_ref()?;
        let target = Target::Track(tr.id);
        let card = ui::card()
            .head(tr.title.clone())
            .meta(format!("{} · {}", tr.artist, tr.album))
            .end(self.primary_button(target, narrow));
        if narrow {
            return Some(card.child(self.placement_buttons(target, narrow)));
        }

        let mut kv = ui::kv()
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
        let credits: Vec<String> = tr
            .credits
            .iter()
            .filter(|c| !matches!(c.role, CreditRole::Artist | CreditRole::AlbumArtist))
            .take(5)
            .map(|c| match &c.instrument {
                Some(inst) => format!("{}: {} ({inst})", c.role.as_str(), c.name),
                None => format!("{}: {}", c.role.as_str(), c.name),
            })
            .collect();
        if !credits.is_empty() {
            kv = kv.item("Credits", credits.join("; "));
        }
        kv = kv.item(
            "Path",
            ui::span(truncate_middle(&tr.rel_path, 42)).style("path"),
        );
        Some(
            card.child(kv.key("kv"))
                .child(self.placement_buttons(target, narrow)),
        )
    }

    fn queue_card(&self, narrow: bool) -> Option<ui::Card<PlayerMsg>> {
        let key = self.queue_sel?;
        let idx = key.index_in(&self.queue)?;
        let entry = self.queue.get(idx)?;
        let target = Target::Queue(key);
        let size = || Self::button_size(narrow);
        let actions = ui::row()
            .key("actions")
            .gap(if narrow { "sm" } else { "xs" })
            .wrap(true)
            .child(
                ui::button("Move up")
                    .key("up")
                    .size(size())
                    .disabled(idx == 0)
                    .title(hint(narrow, "Move up", "⇧K"))
                    .on_click(PlayerMsg::Act(Act::MoveUp, target)),
            )
            .child(
                ui::button("Move down")
                    .key("down")
                    .size(size())
                    .disabled(idx + 1 >= self.queue.len())
                    .title(hint(narrow, "Move down", "⇧J"))
                    .on_click(PlayerMsg::Act(Act::MoveDown, target)),
            )
            .child(
                ui::button("Play next")
                    .key("next")
                    .size(size())
                    .disabled(self.snapshot.cursor == Some(idx))
                    .title(hint(narrow, "Play next", "⇧N"))
                    .on_click(PlayerMsg::Act(Act::PlayNext, target)),
            )
            .child(
                ui::button("Remove")
                    .key("remove")
                    .size(size())
                    .title(hint(narrow, "Remove", "D"))
                    .on_click(PlayerMsg::Act(Act::Remove, target)),
            );
        let card = ui::card()
            .head(entry.title.clone())
            .meta(format!("{} · {}", entry.artist, entry.album))
            .end(self.primary_button(target, narrow));
        if narrow {
            return Some(card.child(actions));
        }
        let kv = ui::kv()
            .item(
                "Position",
                mono_span(format!("{} of {}", idx + 1, self.queue.len())),
            )
            .item("Length", mono_span(format_duration(entry.length_ms)))
            .item("Format", mono_span(entry.format.to_ascii_uppercase()))
            .item("Idiom", entry.idiom.as_str());
        Some(card.child(kv.key("kv")).child(actions))
    }

    // ---- states -----------------------------------------------------------------------------

    fn library_error_card(&self, reason: &str) -> ui::Card<PlayerMsg> {
        ui::card()
            .key("body")
            .tone(Tone::Error)
            .icon("warn")
            .head("Couldn't load the library")
            .end(
                ui::button("Retry")
                    .key("retry")
                    .icon("revert")
                    .title("Retry (⇧R)")
                    .on_click(PlayerMsg::Refresh),
            )
            .child(ui::code(reason.to_string()).key("reason"))
    }

    fn offline_card(&self, reason: &str) -> ui::Card<PlayerMsg> {
        ui::card()
            .key("offline")
            .tone(Tone::Error)
            .icon("warn")
            .head("Can't reach the playback daemon")
            .end(
                ui::button("Retry")
                    .key("retry")
                    .icon("revert")
                    .busy(self.refreshing)
                    .title("Retry (⇧R)")
                    .on_click(PlayerMsg::Refresh),
            )
            .child(ui::code(reason.to_string()).key("reason"))
    }

    fn confirm_clear_card(&self) -> ui::Card<PlayerMsg> {
        let narrow = self.narrow();
        let mut keep = ui::button("Keep")
            .key("keep")
            .variant("quiet")
            .on_click(PlayerMsg::CancelClear);
        let mut go = ui::button("Clear queue")
            .key("go")
            .variant("danger")
            .on_click(PlayerMsg::ConfirmClear);
        if !narrow {
            keep = keep.keys(["esc"]);
            go = go.keys(["enter"]);
        }
        ui::card()
            .key("confirm_clear")
            .tone(Tone::Error)
            .head(format!(
                "Clear {} from the queue?",
                plural(self.queue.len(), "track", "tracks")
            ))
            .end(ui::row().gap("sm").child(keep).child(go))
            .child(ui::text("Playback stops and the queue is emptied.").key("body"))
    }

    // ---- the dock ---------------------------------------------------------------------------

    fn dock(&self, now_ms: u64, narrow: bool) -> ui::Col<PlayerMsg> {
        let mut dock = ui::col().gap("sm");
        if self.confirm_clear {
            dock = dock.child(self.confirm_clear_card());
        }
        if let Connection::Offline(reason) = &self.connection {
            dock = dock.child(self.offline_card(reason));
        }
        dock = if narrow {
            dock.child(self.player_row(narrow))
                .child(self.seek_row(now_ms))
        } else {
            dock.child(self.seek_row(now_ms))
                .child(self.player_row(narrow))
        };
        if let Some(legend) = self.legend() {
            dock = dock.child(legend);
        }
        dock
    }

    fn seek_row(&self, now_ms: u64) -> ui::Row<PlayerMsg> {
        let pos = self.position_ms(now_ms);
        let current = self.snapshot.current.as_ref();
        let length = current.map_or(0, |c| c.length_ms);
        let running = self.is_live()
            && current.is_some()
            && self.snapshot.state == PlaybackStatusKind::Playing;
        let elapsed = ui::elapsed()
            .key("elapsed")
            .format("clock")
            .min(Bound::w(Extent::Ch(5.0)));
        let elapsed = if running {
            elapsed.age(pos as i64)
        } else {
            elapsed.stopped(pos)
        };

        let reason = if !self.is_live() {
            Some("The daemon is offline")
        } else if current.is_none() {
            Some("Nothing is playing")
        } else if length == 0 {
            Some("This track's length is unknown")
        } else {
            None
        };
        let mut seek = ui::slider()
            .key("seek")
            .role("seek")
            .min(0.0)
            .max(length.max(1_000) as f64)
            .step(1_000.0)
            // Whole seconds, so the thumb moves once a second and a drag is not fought.
            .value((pos / 1_000 * 1_000) as f64)
            .format("duration")
            .title(if self.narrow() {
                "Seek"
            } else {
                "Seek (← →)"
            })
            .on_change(|change| {
                change.value.as_f64().map_or(PlayerMsg::Noop, |ms| {
                    PlayerMsg::Seek(Seek::To(ms.max(0.0) as u64))
                })
            })
            .grow(1.0);
        if let Some(reason) = reason {
            seek = seek.disabled(reason);
        }
        ui::row()
            .key("seek_row")
            .align("center")
            .gap("md")
            .child(elapsed)
            .child(seek)
            .child(
                ui::text(ui::span(format_duration(length)).style("mono muted"))
                    .key("length")
                    .min(Bound::w(Extent::Ch(5.0))),
            )
    }

    fn player_row(&self, narrow: bool) -> ui::Row<PlayerMsg> {
        let mut row = ui::row()
            .key("player")
            .align("center")
            .gap("md")
            .child(self.now_playing())
            .child(self.transport(narrow));
        if !narrow {
            row = row.child(
                ui::col()
                    .key("volume_box")
                    .min(Bound::w(Extent::Ch(30.0)))
                    .max(Bound::w(Extent::Ch(36.0)))
                    .grow(1.0)
                    .child(self.volume_slider()),
            );
        }
        row.child(self.more_menu(narrow))
    }

    /// The one place the playing track is named: its cover, title and artist.
    fn now_playing(&self) -> ui::Row<PlayerMsg> {
        let mut row = ui::row()
            .key("now")
            .align("center")
            .gap("sm")
            .grow(1.0)
            .basis(0.0)
            .min(Bound::w(Extent::Ch(12.0)));
        let Some(track) = &self.snapshot.current else {
            return row.child(ui::text(muted("Nothing playing")).key("title"));
        };
        if let Some(blob) = track
            .art_path
            .as_deref()
            .and_then(|art| self.covers.blob(art))
        {
            row = row.child(
                ui::image()
                    .key("cover")
                    .blob(blob)
                    .alt(format!("Cover of {}", track.album))
                    .w(40.0)
                    .h(40.0),
            );
        }
        row.child(
            ui::col()
                .key("names")
                .grow(1.0)
                .basis(0.0)
                .child(
                    ui::text(ui::span(track.title.clone()).style("strong"))
                        .key("title")
                        .wrap("none")
                        .truncate("end"),
                )
                .child(
                    ui::text(muted(format!("{} · {}", track.artist, track.album)))
                        .key("artist")
                        .wrap("none")
                        .truncate("end"),
                ),
        )
    }

    fn transport(&self, narrow: bool) -> ui::Row<PlayerMsg> {
        let playing = self.snapshot.state == PlaybackStatusKind::Playing;
        let toggle_label = if playing { "Pause" } else { "Play" };
        let mut toggle = ui::button(if narrow { "" } else { toggle_label })
            .key("toggle")
            .icon(if playing { "pause" } else { "play" })
            .title(toggle_label)
            .on_click(PlayerMsg::TogglePause);
        if !narrow && self.keys_are_free() {
            toggle = toggle.keys(["space"]);
        }
        let mut row = ui::row()
            .key("transport")
            .role("transport")
            .align("center")
            .gap("xs")
            .child(
                ui::button("")
                    .key("prev")
                    .icon("frame-prev")
                    .title(hint(narrow, "Previous", "B"))
                    .on_click(PlayerMsg::Prev),
            )
            .child(toggle)
            .child(
                ui::button("")
                    .key("next")
                    .icon("frame-next")
                    .title(hint(narrow, "Next", "N"))
                    .on_click(PlayerMsg::Next),
            );
        if !narrow {
            row = row.child(
                ui::button("")
                    .key("stop")
                    .icon("stop")
                    .variant("quiet")
                    .title("Stop (X)")
                    .on_click(PlayerMsg::Stop),
            );
        }
        row
    }

    fn volume_slider(&self) -> ui::Slider<PlayerMsg> {
        let slider = ui::slider()
            .key("volume")
            .min(0.0)
            .max(1.0)
            .step(0.05)
            .value(self.snapshot.volume)
            .format("percent")
            .label("Volume")
            .title("Volume (- +)")
            .on_change(|change| {
                change
                    .value
                    .as_f64()
                    .map_or(PlayerMsg::Noop, |v| PlayerMsg::Volume(Volume::To(v)))
            });
        if self.is_live() {
            slider
        } else {
            slider.disabled("The daemon is offline")
        }
    }

    /// What has no room on the dock: shuffle, repeat and the small seeks, and on a narrow pane
    /// stop and volume too.
    fn more_menu(&self, narrow: bool) -> ui::Menu<PlayerMsg> {
        let mut menu = ui::menu()
            .key("more")
            .role("more")
            .title("More")
            .trigger("quiet")
            .align("end")
            .item(MenuItem::new("shuffle", "Shuffle").icon("swap"))
            .item(
                MenuItem::new("repeat", format!("Repeat: {}", self.snapshot.repeat)).icon("repeat"),
            )
            .item(MenuEntry::Separator)
            .item(MenuItem::new("back", "Back 10 seconds").icon("rewind"))
            .item(MenuItem::new("forward", "Forward 10 seconds").icon("fast-forward"));
        if narrow {
            menu = menu
                .item(MenuEntry::Separator)
                .item(MenuItem::new("stop", "Stop").icon("stop"))
                .item(MenuItem::new("volume-down", "Volume down").icon("minus"))
                .item(MenuItem::new("volume-up", "Volume up").icon("plus"));
        }
        menu.on_action("shuffle", PlayerMsg::Shuffle)
            .on_action("repeat", PlayerMsg::CycleRepeat)
            .on_action("back", PlayerMsg::Seek(Seek::By(-10_000)))
            .on_action("forward", PlayerMsg::Seek(Seek::By(10_000)))
            .on_action("stop", PlayerMsg::Stop)
            .on_action("volume-down", PlayerMsg::Volume(Volume::By(-0.05)))
            .on_action("volume-up", PlayerMsg::Volume(Volume::By(0.05)))
    }

    /// The page's keys that have no button, on one short line. None on a narrow pane, and none
    /// while a strip or the sheet holds the keys.
    fn legend(&self) -> Option<ui::TextNode<PlayerMsg>> {
        if self.narrow() || self.confirm_clear || self.keys_open {
            return None;
        }
        let keys: &[(&str, &str)] = if self.filter.is_editing() {
            &[("⏎", "apply"), ("esc", "cancel")]
        } else if self.tab == PlayerTab::Queue {
            &[("↑↓", "move"), ("⇥", "views"), ("?", "keys")]
        } else {
            &[
                ("↑↓", "move"),
                ("⇥", "views"),
                ("/", "filter"),
                ("?", "keys"),
            ]
        };
        let mut line = Vec::new();
        for (i, (key, what)) in keys.iter().enumerate() {
            if i > 0 {
                line.push(muted("  ·  "));
            }
            line.push(ui::span(*key).style("key"));
            line.push(muted(format!(" {what}")));
        }
        Some(ui::text(line).key("keys"))
    }

    // ---- the key sheet ----------------------------------------------------------------------

    /// Every binding, grouped and terse. Aliases (j k, g G, PgUp, `=`…) work but are not listed.
    fn keys_sheet() -> ui::Overlay<PlayerMsg> {
        let group = |title: &str, rows: &[(&[&str], &str)]| {
            let mut kv = ui::kv();
            for (keys, what) in rows {
                let mut caps = Vec::new();
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        caps.push(ui::span(" "));
                    }
                    caps.push(ui::span(*key).style("key"));
                }
                kv = kv.item(caps, *what);
            }
            ui::col()
                .key(title.to_lowercase())
                .gap("sm")
                .grow(1.0)
                .min(Bound::w(Extent::Ch(26.0)))
                .child(ui::text(ui::span(title).style("strong")).key("title"))
                .child(kv.key("keys"))
        };
        ui::overlay()
            .key("keys")
            .modal(true)
            .size("lg")
            .head("Keyboard shortcuts")
            .meta("esc closes")
            .end(
                ui::button("")
                    .key("close")
                    .icon("x")
                    .variant("quiet")
                    .size(ButtonSize::Sm)
                    .title("Close")
                    .on_click(PlayerMsg::ToggleKeys),
            )
            .prop("actions", serde_json::json!({ "outside": "close" }))
            .on_action("close", PlayerMsg::ToggleKeys)
            .child(
                ui::row()
                    .key("groups")
                    .wrap(true)
                    .gap("lg")
                    .align("start")
                    .child(group(
                        "Playback",
                        &[
                            (&["space"], "Play or pause"),
                            (&["n"], "Next track"),
                            (&["b"], "Previous track"),
                            (&["x"], "Stop"),
                            (&["←", "→"], "Seek 10 seconds"),
                            (&["-", "+"], "Volume"),
                            (&["s"], "Shuffle"),
                            (&["r"], "Repeat"),
                        ],
                    ))
                    .child(group(
                        "Browse",
                        &[
                            (&["↑", "↓"], "Move"),
                            (&["⇥"], "Switch view"),
                            (&["⏎"], "Play, or jump"),
                            (&["⇧N"], "Play next"),
                            (&["a"], "Append"),
                            (&["/"], "Filter"),
                            (&["⇧R"], "Refresh"),
                            (&["q"], "Quit"),
                        ],
                    ))
                    .child(group(
                        "Queue",
                        &[
                            (&["d"], "Remove"),
                            (&["⇧J", "⇧K"], "Move down, up"),
                            (&["c"], "Clear queue"),
                        ],
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::super::filter::FilterEdit;
    use super::super::shell::SEARCH_INPUT_ID;
    use super::*;
    use crate::daemon::PlaybackSnapshot;
    use crate::model::{
        Provenance, ProvenanceSource, ReleaseDetail, ReleaseRow, TrackDetail, TrackRow,
    };
    use crate::player::queue::{QueueEntry, RepeatMode};
    use crate::store::Counts;
    use crate::ui::player::app::{Connection, Phase};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use tern_sdk::reconcile::{Doc, Tree};

    const WIDE: u32 = 140;
    const PHONE: u32 = 44;

    fn entry(track_id: i64, title: &str) -> QueueEntry {
        QueueEntry {
            track_id,
            release_id: 1,
            work_id: None,
            rel_path: format!("Tyranny/{track_id:02} {title}.flac"),
            title: title.to_string(),
            artist: "Justin Bell".to_string(),
            album_artist: "Justin Bell".to_string(),
            album: "Tyranny".to_string(),
            idiom: Idiom::Score,
            disc_number: Some(1),
            track_number: Some(track_id as u32),
            length_ms: 142_000,
            format: "flac".to_string(),
            art_path: None,
        }
    }

    fn detail(id: i64, title: &str) -> TrackDetail {
        TrackDetail {
            id,
            release_id: 1,
            rel_path: format!("Tyranny/{id:02} {title}.flac"),
            size_bytes: 1_000_000,
            head_hash: "hash".to_string(),
            title: title.to_string(),
            artist: "Justin Bell".to_string(),
            album_artist: "Justin Bell".to_string(),
            album: "Tyranny".to_string(),
            genre: None,
            disc_number: Some(1),
            disc_total: None,
            track_number: Some(id as u32),
            track_total: None,
            work: Some("Kyros Theme".to_string()),
            movement: None,
            movement_number: None,
            year: Some(2016),
            length_ms: 142_000,
            format: "flac".to_string(),
            lossless: true,
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            bitrate_kbps: None,
            isrc: None,
            mb_recording_id: None,
            mb_track_id: None,
            acoustid_id: None,
            provenance: Provenance {
                source: ProvenanceSource::Local,
                confidence: None,
            },
            missing: false,
            credits: Vec::new(),
            attrs: BTreeMap::new(),
        }
    }

    /// An app mid-playback: a release and two tracks listed, the first track playing.
    fn sample_app(cols: u32) -> PlayerApp {
        let mut app = PlayerApp::new("", PlayerTab::Releases);
        app.cols = cols;
        app.connection = Connection::Live;
        app.library.phase = Phase::Ready;
        app.library.matched = Counts {
            releases: 1,
            tracks: 2,
            length_ms: 284_000,
        };
        app.library.totals = app.library.matched;
        app.library.releases = vec![ReleaseRow {
            id: 1,
            title: "Tyranny".to_string(),
            album_artist: "Justin Bell".to_string(),
            year: Some(2016),
            idiom: Idiom::Score,
            track_count: 2,
            total_length_ms: 284_000,
            formats: vec!["flac".to_string()],
            label: Some("Paradox".to_string()),
            missing_tracks: 0,
        }];
        app.library.sel_release = Some(1);
        app.library.release_detail = Some(ReleaseDetail {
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
            tracks: vec![detail(1, "Terratus"), detail(2, "Tunon")],
        });
        app.library.tracks = ["Terratus", "Tunon"]
            .iter()
            .enumerate()
            .map(|(i, title)| TrackRow {
                id: i as i64 + 1,
                release_id: 1,
                rel_path: format!("Tyranny/0{} {title}.flac", i + 1),
                title: title.to_string(),
                artist: "Justin Bell".to_string(),
                album_artist: "Justin Bell".to_string(),
                album: "Tyranny".to_string(),
                idiom: Idiom::Score,
                year: Some(2016),
                disc_number: Some(1),
                track_number: Some(i as u32 + 1),
                length_ms: 142_000,
                format: "flac".to_string(),
                lossless: true,
                missing: false,
            })
            .collect();
        app.library.sel_track = Some(1);
        app.library.track_detail = Some(detail(1, "Terratus"));
        let queue = vec![entry(1, "Terratus"), entry(2, "Tunon")];
        app.sync_queue(
            PlaybackSnapshot {
                state: PlaybackStatusKind::Playing,
                current: Some(queue[0].clone()),
                cursor: Some(0),
                queue_len: 2,
                position_ms: 35_000,
                anchor_unix_ms: 100_000,
                volume: 0.85,
                repeat: RepeatMode::All,
                backend: "null".to_string(),
            },
            Some(queue),
        );
        app
    }

    fn doc(app: &PlayerApp) -> Doc {
        Doc::from_view(app.view(105_000, false)).expect("the view reconciles")
    }

    fn find<'a>(tree: &'a Tree, id: &str) -> Option<&'a Tree> {
        if tree.id() == id {
            return Some(tree);
        }
        tree.children().iter().find_map(|c| find(c, id))
    }

    fn walk<'a>(tree: &'a Tree, out: &mut Vec<&'a Tree>) {
        out.push(tree);
        for child in tree.children() {
            walk(child, out);
        }
    }

    /// Every node of every region, in order.
    fn nodes(doc: &Doc) -> Vec<&Tree> {
        let mut out = Vec::new();
        for region in doc.regions().iter().flatten() {
            walk(region, &mut out);
        }
        out
    }

    /// The keys drawn as keycaps on buttons, sorted.
    fn keycaps(doc: &Doc) -> Vec<String> {
        let mut keys: Vec<String> = nodes(doc)
            .into_iter()
            .filter(|n| n.kind() == "button")
            .filter_map(|n| n.props().get("keys")?.as_array())
            .flatten()
            .filter_map(|k| k.as_str().map(str::to_owned))
            .collect();
        keys.sort();
        keys
    }

    /// The legend's keys, `None` when the dock has no legend.
    fn legend(doc: &Doc) -> Option<Vec<String>> {
        let nodes = nodes(doc);
        let legend = nodes.iter().find(|n| n.id() == "dock.keys")?;
        let spans = legend.props().get("spans")?.as_array()?;
        Some(
            spans
                .iter()
                .filter(|s| s.get("s").and_then(Value::as_str) == Some("key"))
                .filter_map(|s| s.get("t")?.as_str().map(str::to_owned))
                .collect(),
        )
    }

    #[test]
    fn every_tab_and_state_reconciles_at_both_widths() {
        for cols in [WIDE, PHONE] {
            let mut app = sample_app(cols);
            for tab in PlayerTab::ALL {
                app.tab = tab;
                doc(&app);
                let text = app.view(105_000, true).plain(100);
                assert!(text.contains("Terratus"), "{cols} {tab:?}: {text}");
            }

            app.confirm_clear = true;
            doc(&app);
            app.confirm_clear = false;
            app.keys_open = true;
            doc(&app);
            app.keys_open = false;

            app.connection = Connection::Offline("no daemon".to_string());
            doc(&app);
            assert!(app.view(105_000, true).plain(100).contains("Offline"));
            app.connection = Connection::Live;

            app.library.phase = Phase::Loading;
            doc(&app);
            app.library.phase = Phase::Failed("disk I/O error".to_string());
            assert!(
                app.view(105_000, true)
                    .plain(100)
                    .contains("disk I/O error")
            );
            app.library.phase = Phase::Ready;

            app.tab = PlayerTab::Queue;
            let queue = std::mem::take(&mut app.queue);
            let nothing = app.view(105_000, true).plain(100);
            assert!(nothing.contains("Browse releases"), "{nothing}");
            app.queue = queue;

            app.tab = PlayerTab::Releases;
            app.library.totals = Counts::default();
            let empty = app.view(105_000, true).plain(100);
            assert!(empty.contains("No music in the library yet"), "{empty}");
            app.library.totals = app.library.matched;

            app.filter.focus();
            app.filter.edit(FilterEdit::Insert("year:soon".to_string()));
            app.filter.edit(FilterEdit::Apply);
            doc(&app);
        }
    }

    #[test]
    fn a_tight_table_keeps_the_name_with_its_artist_and_one_number() {
        let columns = |app: &PlayerApp| -> Vec<String> {
            let doc = doc(app);
            let table = nodes(&doc)
                .into_iter()
                .find(|n| n.kind() == "table")
                .expect("a table")
                .clone();
            table.props()["cols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["id"].as_str().unwrap().to_owned())
                .collect()
        };
        for (tab, narrow, wide) in [
            (
                PlayerTab::Releases,
                vec!["title", "year"],
                vec!["title", "artist", "year", "idiom", "tracks", "length"],
            ),
            (
                PlayerTab::Tracks,
                vec!["title", "length"],
                vec!["num", "title", "artist", "album", "length", "fmt"],
            ),
            (
                PlayerTab::Queue,
                vec!["title", "length"],
                vec!["pos", "title", "artist", "album", "length"],
            ),
        ] {
            let mut app = sample_app(PHONE);
            app.tab = tab;
            assert_eq!(columns(&app), narrow, "{tab:?} on a phone");
            // The artist is not lost: it rides in the title cell.
            let doc = doc(&app);
            let nodes = nodes(&doc);
            let table = nodes.iter().find(|n| n.kind() == "table").unwrap();
            let first = &table.props()["rows"][0]["cells"]["title"];
            assert!(
                first.to_string().contains("Justin Bell"),
                "{tab:?}: {first}"
            );

            // Beside the card but too cramped for every column: the same two as on a phone.
            app.cols = 100;
            assert!(
                !app.narrow(),
                "{tab:?} keeps its card beside the table at 100 columns"
            );
            assert_eq!(columns(&app), narrow, "{tab:?} on a half-width pane");

            app.cols = WIDE;
            assert_eq!(columns(&app), wide, "{tab:?} on a desktop");
        }
    }

    #[test]
    fn keycaps_show_only_where_the_key_is_the_point() {
        let mut app = sample_app(WIDE);
        let caps = |app: &PlayerApp| keycaps(&doc(app));
        assert_eq!(caps(&app), ["enter", "space"]);

        // A confirm strip holds the keys: its two buttons wear them, nothing else does.
        app.confirm_clear = true;
        assert_eq!(caps(&app), ["enter", "esc"]);
        app.confirm_clear = false;

        // So does the key sheet and a focused filter field.
        app.keys_open = true;
        assert!(caps(&app).is_empty());
        app.keys_open = false;
        app.filter.focus();
        assert!(caps(&app).is_empty());
        app.filter.edit(FilterEdit::Revert);

        // A phone has no keyboard to show.
        let mut phone = sample_app(PHONE);
        assert!(caps(&phone).is_empty());
        phone.confirm_clear = true;
        assert!(caps(&phone).is_empty());
    }

    #[test]
    fn the_legend_names_only_the_page_keys_that_have_no_button() {
        let mut app = sample_app(WIDE);
        let keys = |app: &PlayerApp| legend(&doc(app));
        assert_eq!(keys(&app).unwrap(), ["↑↓", "⇥", "/", "?"]);

        // The queue has no filter to open.
        app.tab = PlayerTab::Queue;
        assert_eq!(keys(&app).unwrap(), ["↑↓", "⇥", "?"]);

        app.tab = PlayerTab::Releases;
        app.filter.focus();
        assert_eq!(keys(&app).unwrap(), ["⏎", "esc"]);
        app.filter.edit(FilterEdit::Revert);

        // No key is shown twice, between keycaps and the legend.
        let mut shown = keycaps(&doc(&app));
        shown.extend(keys(&app).unwrap());
        let mut unique = shown.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(shown.len(), unique.len(), "{shown:?}");

        app.confirm_clear = true;
        assert!(keys(&app).is_none());
        app.confirm_clear = false;
        app.keys_open = true;
        assert!(keys(&app).is_none());
        app.keys_open = false;
        assert!(keys(&sample_app(PHONE)).is_none());
    }

    #[test]
    fn a_filter_that_matches_nothing_leaves_no_card_behind() {
        let mut app = sample_app(WIDE);
        let has_card = |app: &PlayerApp| {
            let doc = doc(app);
            nodes(&doc).iter().any(|n| n.id().ends_with(".detail"))
        };
        for tab in [PlayerTab::Releases, PlayerTab::Tracks] {
            app.tab = tab;
            assert!(has_card(&app), "{tab:?} lists a row and shows its card");
        }
        app.library.releases.clear();
        app.library.tracks.clear();
        app.library.keep_selection();
        for tab in [PlayerTab::Releases, PlayerTab::Tracks] {
            app.tab = tab;
            assert!(!has_card(&app), "{tab:?} lists nothing, so it has no card");
        }
    }

    #[test]
    fn a_header_click_round_trips_to_the_arrow_it_draws() {
        for tab in [PlayerTab::Releases, PlayerTab::Tracks] {
            for (col, by) in sorts(tab) {
                for dir in ["asc", "desc"] {
                    let click = Action {
                        act: "sort".to_string(),
                        value: Some(json!({ "col": col, "dir": dir })),
                        ..Action::default()
                    };
                    let PlayerMsg::Sort(clicked, state) = sort_click(tab, &click) else {
                        panic!("{tab:?} {col} did not sort");
                    };
                    assert_eq!((clicked, state.by, state.desc), (tab, *by, dir == "desc"));
                    let drawn = serde_json::to_value(sort_prop(tab, state).unwrap()).unwrap();
                    assert_eq!(drawn, json!({ "col": col, "dir": dir }));
                }
            }
        }
        // A column the table does not sort by asks for nothing.
        let click = Action {
            value: Some(json!({ "col": "idiom", "dir": "asc" })),
            ..Action::default()
        };
        assert!(matches!(
            sort_click(PlayerTab::Releases, &click),
            PlayerMsg::Noop
        ));
    }

    #[test]
    fn the_filter_input_is_where_focus_is_sent() {
        let app = sample_app(WIDE);
        let doc = doc(&app);
        let main = doc.regions()[0].as_ref().unwrap();
        let input = find(main, SEARCH_INPUT_ID).expect("the search input has the focus id");
        assert_eq!(input.kind(), "input");
    }

    #[test]
    fn a_toast_is_a_new_node_each_time() {
        let mut app = sample_app(WIDE);
        let layer = |app: &PlayerApp| {
            let doc = doc(app);
            let layer = doc.regions()[2].clone().expect("a toast opens the layer");
            layer
                .children()
                .iter()
                .map(|c| c.id().to_owned())
                .collect::<Vec<_>>()
        };
        app.toast_done("Playing Tyranny · 2 tracks");
        let a = layer(&app);
        app.toast_done("Playing Tyranny · 2 tracks");
        let b = layer(&app);
        assert_ne!(a, b, "the same text shows again under a new key");
    }
}
